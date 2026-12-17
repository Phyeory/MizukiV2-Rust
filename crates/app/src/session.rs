//! One live trading session: a price feed, the candle aggregator, the
//! recording, one trader per engine (the fleet), the holder-flow channel
//! and the viewers watching it.  The session outlives its viewers; it ends
//! on a stop (manual, mcap floor, pool drain, idle, tape integrity) or when
//! the feed ends.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use domain::{Candle, CandleAggregator, Timeframe, Trade, TxType};
use live::Trader;
use serde_json::{Value, json};
use sources::feeds::PriceFeed;
use sources::pumpfun::LiveSource;
use store::FeedEvent;
use tokio::sync::{broadcast, mpsc, watch};

use crate::state::{AppState, lock};

const TRIPWIRE_INTERVAL: Duration = Duration::from_secs(60);

pub fn now() -> f64 {
    live::trader::now()
}

pub struct LiveSession {
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub creator: String,
    pub token_info: Option<Value>,
    pub source: LiveSource,
    pub traders: Vec<Arc<Trader>>,
    pub engine_versions: Vec<u8>,
    pub rec_id: i64,
    pub calibration: Value,
    /// Seconds without a real trade (while every trader is flat) before the
    /// session stops itself.  DISABLED 2026-12-15 (Python parity): 0.0, so
    /// a started tape is never terminated for silence/motion reasons; the
    /// mcap floor, pool drain and rug tripwire still terminate sessions.
    pub no_trade_stop_seconds: f64,
    stop: watch::Sender<Option<String>>,
    pub warmed: watch::Sender<bool>,
    out: broadcast::Sender<String>,
    warmup: Mutex<(Vec<Candle>, Vec<Value>)>,
    last_strategy: Mutex<Option<Value>>,
    last_real_trade: Mutex<f64>,
    pub viewers: AtomicUsize,
}

/// Feed for a resolved token.
pub fn price_feed(mint: &str, info: Option<&Value>, source: &LiveSource, timeframe: &str) -> PriceFeed {
    let pair = info.and_then(|i| i["pair_address"].as_str()).filter(|p| !p.is_empty());
    match (source, pair) {
        (LiveSource::SolanaRpc, Some(pair)) => PriceFeed::PumpSwap { pair: pair.to_string() },
        (LiveSource::Dexscreener, _) => {
            let poll = if matches!(timeframe, "1s" | "5s" | "15s") { 250 } else { 500 };
            PriceFeed::DexScreener { query: pair.unwrap_or(mint).to_string(), poll: Duration::from_millis(poll) }
        }
        _ => PriceFeed::PumpPortal { mint: mint.to_string() },
    }
}

/// The wire candle frame shared by the paper and live sockets.
pub fn candle_frame(c: &Candle, is_new: bool, t: &Trade, strategy: &Value) -> Value {
    let trade = (!t.synthetic).then(|| {
        let side = match t.tx_type {
            TxType::Buy => "buy",
            TxType::Sell => "sell",
            TxType::Update => "update",
        };
        json!({"price": t.price, "sol_amount": t.sol_amount, "tx_type": side, "trader": t.trader, "tx_hash": t.tx_hash})
    });
    json!({
        "type": "candle", "candle": c, "is_new": is_new,
        "market_cap_sol": t.market_cap_sol, "market_cap_usd": t.market_cap_usd,
        "trade": trade, "strategy": strategy,
    })
}

/// Fold one print into the aggregator.
pub fn aggregate(agg: &mut CandleAggregator, t: &Trade) -> domain::aggregate::Update {
    agg.process(t.price, t.sol_amount, t.timestamp, t.synthetic, t.is_buy(), t.pool_sol, t.market_cap_usd)
}

pub struct NewSession {
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub creator: String,
    pub token_info: Option<Value>,
    pub source: LiveSource,
    pub traders: Vec<Arc<Trader>>,
    pub engine_versions: Vec<u8>,
    pub rec_id: i64,
    pub calibration: Value,
}

impl LiveSession {
    pub fn new(n: NewSession) -> Arc<Self> {
        let (out, _) = broadcast::channel(1000);
        Arc::new(LiveSession {
            mint: n.mint,
            token_name: n.token_name,
            token_symbol: n.token_symbol,
            timeframe: n.timeframe,
            creator: n.creator,
            token_info: n.token_info,
            source: n.source,
            traders: n.traders,
            engine_versions: n.engine_versions,
            rec_id: n.rec_id,
            calibration: n.calibration,
            no_trade_stop_seconds: 0.0,
            stop: watch::channel(None).0,
            warmed: watch::channel(false).0,
            out,
            warmup: Mutex::default(),
            last_strategy: Mutex::default(),
            last_real_trade: Mutex::new(now()),
            viewers: AtomicUsize::new(0),
        })
    }

    pub fn primary(&self) -> &Arc<Trader> {
        &self.traders[0]
    }

    pub fn engine_version(&self) -> u8 {
        self.engine_versions.first().copied().unwrap_or(2)
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.borrow().is_some()
    }

    pub fn stop_reason(&self) -> String {
        self.stop.borrow().clone().unwrap_or_default()
    }

    pub fn stop(&self, reason: &str) {
        self.stop.send_if_modified(|r| {
            if r.is_some() {
                return false;
            }
            *r = Some(reason.to_string());
            true
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.out.subscribe()
    }

    fn broadcast(&self, v: &Value) {
        let _ = self.out.send(v.to_string());
    }

    pub fn warmup(&self) -> (Vec<Candle>, Vec<Value>) {
        lock(&self.warmup).clone()
    }

    pub fn last_strategy(&self) -> Option<Value> {
        lock(&self.last_strategy).clone()
    }

    fn traders_flat(&self) -> bool {
        self.traders.iter().all(|t| t.is_flat())
    }

    async fn stopped(&self) {
        let mut rx = self.stop.subscribe();
        let _ = rx.wait_for(Option::is_some).await;
    }

    /// Run until stopped or the feed ends, then tear down.  Mirrors the
    /// old runner's try/except/finally: a panic in the body still runs
    /// teardown (bounded by the caller's join), marked `runner_error`.
    pub async fn run(self: Arc<Self>, app: Arc<AppState>) {
        let me = Arc::clone(&self);
        let app2 = Arc::clone(&app);
        let spawned = tokio::spawn(async move { me.run_inner(app2).await });
        match spawned.await {
            Ok(()) => {}
            Err(e) if e.is_panic() => {
                tracing::error!(mint = %self.mint[..self.mint.len().min(8)], "session runner panicked — tearing down");
                if !self.is_cancelled() {
                    self.stop("runner_error");
                }
                self.teardown(&app).await;
            }
            Err(_) => {
                if !self.is_cancelled() {
                    self.stop("server_shutdown");
                }
                self.teardown(&app).await;
            }
        }
    }

    async fn teardown(self: &Arc<Self>, app: &AppState) {
        let reason = self.stop_reason();
        let reason = if reason.is_empty() { "session_ended".to_string() } else { reason };
        futures_util::future::join_all(self.traders.iter().map(|t| t.cleanup(&reason))).await;
        let _ = app.recordings.stop(self.rec_id);
        lock(&app.live_recording_ids).remove(&self.rec_id);
        self.broadcast(&json!({"type": "session_ended", "reason": reason}));
        lock(&app.completed).push(json!({
            "mint": self.mint, "token_name": self.token_name, "token_symbol": self.token_symbol,
            "stats": self.fleet_stats(), "rec_id": self.rec_id, "ended_at": now(),
        }));
        let mut sessions = lock(&app.sessions);
        if sessions.get(&self.mint).is_some_and(|s| Arc::ptr_eq(s, &self)) {
            sessions.remove(&self.mint);
        }
        tracing::info!(mint = %self.mint, %reason, "[LIVE] session ended");
    }

    async fn run_inner(self: Arc<Self>, app: Arc<AppState>) {
        tracing::info!(mint = %self.mint, tf = %self.timeframe, engines = ?self.engine_versions, "[LIVE] session runner started");
        let (db_tx, db_rx) = mpsc::unbounded_channel::<DbWrite>();
        let writer = tokio::task::spawn_blocking({
            let db = app.recordings.clone();
            let rec = self.rec_id;
            move || db_writer(db, rec, db_rx)
        });
        let mut aux = Vec::new();
        for t in &self.traders {
            aux.push(tokio::spawn(forward_trader(Arc::clone(&self), Arc::clone(&app), t.subscribe())));
        }
        let pool = (self.source == LiveSource::SolanaRpc)
            .then(|| self.token_info.as_ref().and_then(|i| i["pair_address"].as_str()).map(String::from))
            .flatten();
        let mut devflow = sources::devflow::DevFlow::watch(&self.mint, pool);
        if let Ok(existing) = app.recordings.holder_flow(self.rec_id, None, None)
            && !existing.is_empty()
        {
            for t in &self.traders {
                t.append_holder_flow(&existing);
            }
        }
        aux.push(tokio::spawn(idle_watch(Arc::clone(&self))));

        let tf = Timeframe::parse(&self.timeframe).unwrap_or(Timeframe(1));
        let mut agg = CandleAggregator::new(tf, 2000);
        let hist = tokio::time::timeout(
            Duration::from_secs(15),
            sources::pumpfun::historical_candles(&self.mint, &self.timeframe, 500),
        )
        .await
        .unwrap_or_default();
        if let Some(last) = hist.last() {
            let _ = db_tx.send(DbWrite::Batch(hist.clone()));
            let mut strategy = Vec::with_capacity(hist.len());
            for c in &hist {
                let mut first = None;
                for t in &self.traders {
                    let r = t.update_historical(c);
                    first.get_or_insert(r);
                }
                strategy.push(first.unwrap_or(Value::Null));
            }
            *lock(&self.last_strategy) = strategy.last().cloned();
            *lock(&self.warmup) = (hist.clone(), strategy);
            agg.process(last.close, 0.0, last.time as f64, false, None, 0.0, 0.0);
        }
        self.warmed.send_replace(true);

        let feed = price_feed(&self.mint, self.token_info.as_ref(), &self.source, &self.timeframe);
        let is_portal = matches!(feed, PriceFeed::PumpPortal { .. });
        let got = self.stream(feed, &mut agg, &mut devflow, &db_tx, &app).await;
        if !got && !is_portal && !self.is_cancelled() {
            tracing::warn!(mint = %self.mint, "primary feed yielded no trades — falling back to PumpPortal");
            self.stream(PriceFeed::PumpPortal { mint: self.mint.clone() }, &mut agg, &mut devflow, &db_tx, &app).await;
        }
        if !self.is_cancelled() {
            self.stop("stream_ended");
        }
        drop(devflow);
        for h in &aux {
            h.abort();
        }
        drop(db_tx);
        let _ = writer.await;
        self.teardown(&app).await;
    }

    /// Consume one feed; returns whether any print arrived.
    async fn stream(
        &self,
        feed: PriceFeed,
        agg: &mut CandleAggregator,
        devflow: &mut sources::devflow::DevFlow,
        db_tx: &mpsc::UnboundedSender<DbWrite>,
        app: &AppState,
    ) -> bool {
        let mut rx = feed.start();
        let mut got = false;
        let mut last_sent: Option<f64> = None;
        loop {
            let mut t = tokio::select! {
                _ = self.stopped() => return got,
                ev = devflow.events.recv() => {
                    if let Some(ev) = ev {
                        let _ = app.recordings.insert_holder_flow(self.rec_id, &ev);
                        for tr in &self.traders {
                            tr.append_holder_flow(std::slice::from_ref(&ev));
                        }
                    }
                    continue;
                }
                t = rx.recv() => match t { Some(t) => t, None => return got },
            };
            got = true;
            if !t.synthetic {
                *lock(&self.last_real_trade) = now();
                devflow.observe(&t);
            }
            if t.market_cap_usd <= 0.0 && t.market_cap_sol > 0.0 {
                t.market_cap_usd = live::trade::trade_mcap_usd(0.0, t.market_cap_sol, sources::solusd::spot().await);
            }
            let u = aggregate(agg, &t);
            let _ = db_tx.send(DbWrite::Candle(u.candle));
            let results: Vec<Value> = self.traders.iter().map(|tr| tr.update(&u.candle, u.is_new)).collect();
            let mut strategy = results.first().cloned().unwrap_or(Value::Null);
            if results.len() > 1
                && let Some(m) = strategy.as_object_mut()
            {
                let fleet: Vec<Value> = self
                    .engine_versions
                    .iter()
                    .zip(&results)
                    .map(|(v, r)| json!({"engine_version": v, "live_trade": r.get("live_trade").cloned().unwrap_or(json!({}))}))
                    .collect();
                m.insert("fleet".into(), fleet.into());
            }
            *lock(&self.last_strategy) = Some(strategy.clone());
            if last_sent != Some(u.candle.close) || u.is_new {
                self.broadcast(&candle_frame(&u.candle, u.is_new, &t, &strategy));
            }
            last_sent = Some(u.candle.close);
            if t.market_cap_usd > 0.0 {
                let mut stop = false;
                for tr in &self.traders {
                    stop |= tr.market_cap(t.market_cap_usd, t.pool_sol).await;
                }
                if stop {
                    self.stop("mcap_floor");
                    return got;
                }
            }
            if self.traders.iter().any(|tr| tr.no_motion_stopped()) {
                self.stop("no_motion");
                return got;
            }
        }
    }

    /// Summed stats over the fleet.
    pub fn fleet_stats(&self) -> Value {
        let keys = [
            "total_pnl_sol",
            "total_cash_pnl_sol",
            "total_fees_sol",
            "total_rent_sol",
            "wallet_delta_sol",
            "wallet_delta_ex_rent_sol",
        ];
        let mut sums = [0.0f64; 6];
        let (mut trades, mut wins, mut losses) = (0u64, 0u64, 0u64);
        let mut engines = Vec::new();
        for (v, t) in self.engine_versions.iter().zip(&self.traders) {
            let s = t.stats_json();
            for (i, k) in keys.iter().enumerate() {
                sums[i] += s[*k].as_f64().unwrap_or(0.0);
            }
            trades += s["total_trades"].as_u64().unwrap_or(0);
            wins += s["winning_trades"].as_u64().unwrap_or(0);
            losses += s["losing_trades"].as_u64().unwrap_or(0);
            engines.push(json!({"engine_version": v, "stats": s}));
        }
        let mut out =
            json!({"total_trades": trades, "winning_trades": wins, "losing_trades": losses, "engines": engines});
        for (i, k) in keys.iter().enumerate() {
            out[*k] = sums[i].into();
        }
        out
    }
}

enum DbWrite {
    Candle(Candle),
    Batch(Vec<Candle>),
}

/// One blocking writer per session keeps SQLite off the async workers
/// and preserves write order.
fn db_writer(db: store::RecordingsDb, rec: i64, mut rx: mpsc::UnboundedReceiver<DbWrite>) {
    while let Some(w) = rx.blocking_recv() {
        let r = match w {
            DbWrite::Candle(c) => db.upsert_candle(rec, &c),
            DbWrite::Batch(cs) => db.insert_candles(rec, &cs),
        };
        if let Err(e) = r {
            tracing::warn!(rec, "candle write failed: {e}");
        }
    }
}

/// Relay a trader's `trade_update` frames to viewers and the server's
/// trade-event list.
async fn forward_trader(s: Arc<LiveSession>, app: Arc<AppState>, mut rx: broadcast::Receiver<String>) {
    loop {
        let msg = match rx.recv().await {
            Ok(m) => m,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if let Ok(v) = serde_json::from_str::<Value>(&msg) {
            record_trade_event(&app, &s, &v);
        }
        let _ = s.out.send(msg);
    }
}

fn record_trade_event(app: &AppState, s: &LiveSession, v: &Value) {
    let event = v["event"].as_str().unwrap_or("");
    let ts = v["timestamp"].as_f64().unwrap_or_else(now);
    let sig = v["detail"].as_str().unwrap_or("");
    let mut events = lock(&app.trade_events);
    let id = events.len() + 1;
    match event {
        "buy_confirmed" => {
            let ct = &v["current_trade"];
            events.push(json!({
                "id": id, "mint": s.mint, "token_symbol": s.token_symbol, "action": "BUY", "timestamp": ts,
                "price": ct["entry_price"].as_f64().unwrap_or(0.0), "pnl_sol": 0.0, "pnl_pct": 0.0,
                "tx_hash": sig, "status": "confirmed",
            }));
        }
        "sell_confirmed" => {
            let ct = if v["closed_trade"].is_object() { &v["closed_trade"] } else { &v["current_trade"] };
            let pnl = ct["pnl_sol"].as_f64().unwrap_or(0.0);
            events.push(json!({
                "id": id, "mint": s.mint, "token_symbol": s.token_symbol, "action": "SELL", "timestamp": ts,
                "price": ct["exit_price"].as_f64().unwrap_or(0.0), "pnl_sol": pnl,
                "pnl_pct": ct["pnl_pct"].as_f64().unwrap_or(0.0),
                "cash_pnl_sol": ct["cash_pnl_sol"].as_f64().unwrap_or(pnl), "tx_hash": sig, "status": "confirmed",
            }));
        }
        _ => {}
    }
}

/// Stop an idle session: a trader's no-motion stop, or (when
/// `no_trade_stop_seconds` > 0) no real trade while every trader is flat.
async fn idle_watch(s: Arc<LiveSession>) {
    while !s.is_cancelled() {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if s.traders.iter().any(|t| t.no_motion_stopped()) {
            s.stop("no_motion");
            return;
        }
        let quiet = now() - *lock(&s.last_real_trade);
        if s.no_trade_stop_seconds > 0.0 && quiet > s.no_trade_stop_seconds && s.traders_flat() {
            tracing::info!(mint = %s.mint, "[LIVE] no real trades for {quiet:.0}s — stopping");
            s.stop("no_trade_volume");
            return;
        }
    }
}

/// Every 60 s (and once after the session stops) score the recorded tape;
/// a live-kill reason stops the session, and a rug blacklists the mint and
/// its creator.  Mirrors Python `_tape_tripwire`: a scoring failure on a
/// cancelled session exits quietly, otherwise it logs and keeps looping —
/// and exactly ONE final verdict pass runs after cancellation so a
/// collapse in the tape's final 60 s still blacklists the mint.
pub async fn tape_tripwire(s: Arc<LiveSession>, app: Arc<AppState>) {
    loop {
        tokio::time::sleep(TRIPWIRE_INTERVAL).await;
        let cancelled = s.is_cancelled();
        // Python catches scoring exceptions per iteration; containment here
        // is by construction (spawned task + JoinError => score error).
        let scored = tokio::spawn({
            let recs = app.recordings.clone();
            let rec_id = s.rec_id;
            async move {
                let candles = recs.candles(rec_id, false).unwrap_or_default();
                if candles.len() < 20 {
                    return None;
                }
                let feats = screen::tape_features(&candles);
                let reasons = screen::classify(&feats);
                let mut kill: Vec<&str> =
                    reasons.iter().copied().filter(|r| screen::LIVE_KILL_REASONS.contains(r)).collect();
                if !kill.contains(&"rug_pull") && screen::is_rug(&feats) {
                    kill.push("rug_pull");
                }
                Some((feats, reasons, kill))
            }
        })
        .await;
        let (feats, reasons, kill) = match scored {
            Ok(Some(t)) => t,
            Ok(None) => {
                if cancelled {
                    return;
                }
                continue;
            }
            Err(e) => {
                tracing::debug!(mint = %s.mint, "[Tripwire] score error: {e}");
                if cancelled {
                    return;
                }
                continue;
            }
        };
        if kill.is_empty() {
            if cancelled {
                return;
            }
            continue;
        }
        let joined = kill.join(",");
        tracing::warn!(mint = %s.mint, "[TRIPWIRE] tape integrity: {joined}");
        let ev = FeedEvent {
            mint: s.mint.clone(),
            source: "tripwire".into(),
            decision: "stopped".into(),
            reason: joined.clone(),
            symbol: s.token_symbol.clone(),
            market_cap: 0.0,
            risk_score: 0.0,
            vector: json!({"reasons": reasons, "features": feats, "recording_id": s.rec_id, "final_pass": cancelled}),
        };
        let _ = app.feed_db.record_event(&ev, None);
        if kill.contains(&"rug_pull") {
            let why = format!("rug_pull:{joined}");
            let _ = app.feed_db.blacklist_add("mint", &s.mint, &s.mint, &why);
            if !s.creator.is_empty() {
                let _ = app.feed_db.blacklist_add("creator", &s.creator, &s.mint, &why);
            }
        }
        if !cancelled {
            s.stop(&format!("tape_integrity:{joined}"));
        }
        return;
    }
}
