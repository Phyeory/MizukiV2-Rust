//! One new-pair recording session: PumpPortal trade stream → candle
//! aggregator → `newpairs_data.db`, with a birth-candle seed, a
//! no-motion stop (the only termination policy), and a silence-gated
//! DexScreener fallback.  No engine is attached (old `_NewPairSession`).

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use domain::{CandleAggregator, Timeframe, TxType};
use serde_json::{Value, json};
use sources::feeds::PriceFeed;
use store::newpairs::BirthMeta;
use tokio::sync::{broadcast, watch};

use crate::state::{AppState, lock};

/// PumpPortal silence before the DexScreener fallback speaks.
const NP_FALLBACK_AFTER_S: f64 = 20.0;
/// Fallback poll cadence once engaged.
const NP_FALLBACK_POLL_S: Duration = Duration::from_secs(5);

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

pub struct NewPairSession {
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub token_info: Option<Value>,
    pub rec_id: i64,
    pub no_motion_stop_seconds: f64,
    stop: watch::Sender<Option<String>>,
    out: broadcast::Sender<String>,
    pub viewers: AtomicUsize,
    pub birth_meta: BirthMeta,
    pub birth_market_cap_sol: f64,
    candle_count: std::sync::Mutex<i64>,
    trade_count: std::sync::Mutex<i64>,
    last_price: std::sync::Mutex<f64>,
    first_price: std::sync::Mutex<f64>,
    peak_price: std::sync::Mutex<f64>,
    last_motion: std::sync::Mutex<(f64, f64)>,
}

pub struct NewSessionInit {
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub token_info: Option<Value>,
    pub rec_id: i64,
    pub no_motion_stop_seconds: f64,
    pub birth_meta: BirthMeta,
    pub birth_market_cap_sol: f64,
}

impl NewPairSession {
    pub fn new(n: NewSessionInit) -> Arc<Self> {
        let (out, _) = broadcast::channel(1000);
        let (stop, _) = watch::channel(None);
        Arc::new(NewPairSession {
            mint: n.mint,
            token_name: n.token_name,
            token_symbol: n.token_symbol,
            timeframe: n.timeframe,
            token_info: n.token_info,
            rec_id: n.rec_id,
            no_motion_stop_seconds: n.no_motion_stop_seconds,
            stop,
            out,
            viewers: AtomicUsize::new(0),
            birth_meta: n.birth_meta,
            birth_market_cap_sol: n.birth_market_cap_sol,
            candle_count: std::sync::Mutex::new(0),
            trade_count: std::sync::Mutex::new(0),
            last_price: std::sync::Mutex::new(0.0),
            first_price: std::sync::Mutex::new(0.0),
            peak_price: std::sync::Mutex::new(0.0),
            last_motion: std::sync::Mutex::new((now(), 0.0)),
        })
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

    pub fn stats(&self) -> (i64, i64, f64, f64, f64, f64) {
        (
            *self.candle_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            *self.trade_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            *self.last_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            *self.first_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            *self.peak_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            self.last_motion.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0,
        )
    }

    async fn stopped(&self) {
        let mut rx = self.stop.subscribe();
        let _ = rx.wait_for(Option::is_some).await;
    }

    fn note_motion(&self, price: f64) {
        let mut m = self.last_motion.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if m.1 != price {
            m.1 = price;
            m.0 = now();
        }
    }

    /// Run until stopped or the trade stream ends, then finalise.
    async fn teardown(self: &Arc<Self>, app: &AppState) {
        let reason = {
            let r = self.stop_reason();
            if r.is_empty() { "session_ended".to_string() } else { r }
        };
        let _ = app.newpairs.stop(self.rec_id);
        self.broadcast(&json!({"type": "session_ended", "reason": reason}));
        lock(&app.newpair_completed).push(json!({
            "mint": self.mint, "token_name": self.token_name, "token_symbol": self.token_symbol,
            "rec_id": self.rec_id,
            "candles": *self.candle_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            "trades": *self.trade_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            "ended_at": now(), "stop_reason": reason,
        }));
        let mut sessions = lock(&app.newpair_sessions);
        if sessions.get(&self.mint).is_some_and(|s| Arc::ptr_eq(s, &self)) {
            sessions.remove(&self.mint);
        }
    }

    /// Run with panic containment (old runner's try/except/finally):
    /// a panic still finalises the recording, marked `runner_error`.
    pub async fn run(self: Arc<Self>, app: Arc<AppState>) {
        let me = Arc::clone(&self);
        let app2 = Arc::clone(&app);
        let spawned = tokio::spawn(async move { me.run_inner(app2).await });
        match spawned.await {
            Ok(()) => {}
            Err(e) if e.is_panic() => {
                tracing::error!(mint = %self.mint[..self.mint.len().min(8)], "newpair runner panicked — tearing down");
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

    async fn run_inner(self: Arc<Self>, app: Arc<AppState>) {
        let tf = Timeframe::parse(&self.timeframe).unwrap_or(Timeframe(1));
        let mut agg = CandleAggregator::new(tf, 2000);
        let db = app.newpairs.clone();
        let rec_id = self.rec_id;

        // ── Birth-candle seed ──────────────────────────────────────────
        // Old logic: price = mcap_sol/1e9 when known, else pool_sol/793.1
        // (pump.fun curve: 793.1 SOL fill ≈ $69k graduation).
        let b_price = if self.birth_market_cap_sol > 0.0 {
            self.birth_market_cap_sol / 1_000_000_000.0
        } else if self.birth_meta.market_cap_sol0 > 0.0 {
            self.birth_meta.market_cap_sol0 / 1_000_000_000.0
        } else if self.birth_meta.pool_sol > 0.0 {
            self.birth_meta.pool_sol / 793.1
        } else {
            0.0
        };
        if b_price > 0.0 {
            let seed_ts = if self.birth_meta.first_seen > 0.0 { self.birth_meta.first_seen } else { now() };
            let u = agg.process(
                b_price,
                self.birth_meta.initial_sol,
                seed_ts,
                false,
                Some(true),
                self.birth_meta.pool_sol,
                self.birth_meta.market_cap_usd,
            );
            let _ = tokio::task::spawn_blocking({
                let (db, c) = (db.clone(), u.candle.clone());
                move || {
                    let _ = db.upsert_candle(rec_id, &c);
                }
            })
            .await;
            *self.first_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = u.candle.close;
            *self.last_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = u.candle.close;
            *self.peak_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = u.candle.close;
            *self.trade_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            *self.candle_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            self.note_motion(u.candle.close);
            self.broadcast(&json!({
                "type": "candle", "candle": u.candle, "is_new": true,
                "market_cap_sol": self.birth_meta.market_cap_sol0,
                "market_cap_usd": self.birth_meta.market_cap_usd, "trade": Value::Null,
            }));
        }

        // ── No-motion watch (the only termination policy) ──────────────
        let watch_task = {
            let me = Arc::clone(&self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    if me.is_cancelled() {
                        return;
                    }
                    let last = me.last_motion.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0;
                    if now() - last > me.no_motion_stop_seconds {
                        tracing::warn!(mint = %me.mint[..me.mint.len().min(8)], "no-motion stop");
                        me.stop("no_motion");
                        return;
                    }
                }
            })
        };

        // ── Silence-gated DexScreener fallback ─────────────────────────
        let ds_task = {
            let me = Arc::clone(&self);
            let db = db.clone();
            tokio::spawn(async move {
                let mut local_agg = CandleAggregator::new(tf, 2000);
                loop {
                    tokio::time::sleep(NP_FALLBACK_POLL_S).await;
                    if me.is_cancelled() {
                        return;
                    }
                    let last = me.last_motion.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0;
                    if now() - last < NP_FALLBACK_AFTER_S {
                        continue;
                    }
                    let Some(pair) = sources::dexscreener::pair(&me.mint).await else { continue };
                    let price = sources::f(&pair["priceNative"]);
                    if price <= 0.0 {
                        continue;
                    }
                    let mcap_usd = {
                        let m = sources::f(&pair["marketCap"]);
                        if m > 0.0 { m } else { sources::f(&pair["fdv"]) }
                    };
                    let u = local_agg.process(price, 0.0, now(), true, None, 0.0, mcap_usd);
                    let _ = db.upsert_candle(me.rec_id, &u.candle);
                    if u.is_new {
                        *me.candle_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                    }
                    {
                        let mut fp = me.first_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *fp <= 0.0 {
                            *fp = price;
                        }
                    }
                    *me.last_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = price;
                    {
                        let mut pk = me.peak_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        *pk = pk.max(price);
                    }
                    me.note_motion(price);
                    me.broadcast(&json!({
                        "type": "candle", "candle": u.candle, "is_new": u.is_new,
                        "market_cap_sol": 0, "market_cap_usd": mcap_usd, "trade": Value::Null,
                    }));
                }
            })
        };

        // ── Trade stream ───────────────────────────────────────────────
        let feed = PriceFeed::PumpPortal { mint: self.mint.clone() };
        let mut rx = feed.start();
        let mut got = false;
        loop {
            let t = tokio::select! {
                _ = self.stopped() => break,
                t = rx.recv() => match t { Some(t) => t, None => break },
            };
            got = true;
            let is_synth = t.synthetic;
            if !is_synth {
                *self.trade_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            }
            let u = agg.process(t.price, t.sol_amount, t.timestamp, is_synth, t.is_buy(), t.pool_sol, t.market_cap_usd);
            let _ = db.upsert_candle(rec_id, &u.candle);
            self.note_motion(u.candle.close);
            {
                let mut fp = self.first_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if *fp <= 0.0 {
                    *fp = u.candle.close;
                }
            }
            *self.last_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = u.candle.close;
            {
                let mut pk = self.peak_price.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                *pk = pk.max(u.candle.close);
            }
            if u.is_new {
                *self.candle_count.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            }
            let trade_json = if is_synth {
                Value::Null
            } else {
                let side = match t.tx_type {
                    TxType::Buy => "buy",
                    TxType::Sell => "sell",
                    TxType::Update => "update",
                };
                json!({"price": t.price, "sol_amount": t.sol_amount, "tx_type": side, "trader": t.trader, "tx_hash": t.tx_hash})
            };
            self.broadcast(&json!({
                "type": "candle", "candle": u.candle, "is_new": u.is_new,
                "market_cap_sol": t.market_cap_sol, "market_cap_usd": t.market_cap_usd,
                "trade": trade_json,
            }));
        }
        if !self.is_cancelled() {
            self.stop("stream_ended");
        }
        let _ = got;
        watch_task.abort();
        ds_task.abort();
        let _ = rec_id;
        self.teardown(&app).await;
    }
}

/// Create (or fetch) the recording session for a mint.  Mirrors
/// `_get_or_create_newpair_session`: dedupe under the app lock happens in
/// the caller; this inserts the recording row and spawns the runner.
pub fn spawn_session(app: &Arc<AppState>, init: NewSessionInit) -> (Arc<NewPairSession>, bool) {
    let mint = init.mint.clone();
    {
        let sessions = lock(&app.newpair_sessions);
        if let Some(s) = sessions.get(&mint)
            && !s.is_cancelled()
        {
            return (Arc::clone(s), false);
        }
    }
    let meta = init.birth_meta.clone();
    let rec_id = match app.newpairs.create(&init.mint, &init.timeframe, &init.token_name, &init.token_symbol, &meta) {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(mint = %mint[..mint.len().min(8)], "newpair recording create failed: {e}");
            return (Arc::clone(&lock(&app.newpair_sessions).get(&mint).cloned().unwrap_or_else(|| {
                // Should be unreachable; return a placeholder-free error path
                // by panicking in debug-only fashion is avoided — instead the
                // caller checks rec_id via the returned session's rec_id.
                NewPairSession::new(NewSessionInit {
                    mint: mint.clone(),
                    token_name: init.token_name.clone(),
                    token_symbol: init.token_symbol.clone(),
                    timeframe: init.timeframe.clone(),
                    token_info: None,
                    rec_id: -1,
                    no_motion_stop_seconds: init.no_motion_stop_seconds,
                    birth_meta: BirthMeta::default(),
                    birth_market_cap_sol: 0.0,
                })
            })), false);
        }
    };
    let mut init = init;
    init.rec_id = rec_id;
    let session = NewPairSession::new(init);
    lock(&app.newpair_sessions).insert(mint, Arc::clone(&session));
    let app2 = Arc::clone(app);
    let runner = Arc::clone(&session);
    tokio::spawn(async move {
        runner.run(app2).await;
    });
    (session, true)
}
