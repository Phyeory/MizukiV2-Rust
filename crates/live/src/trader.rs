//! One live session: the book, the executor state and the journal.
//!
//! Locking: the book and wallet state sit behind `std::sync::Mutex`es that
//! are never held across an `.await`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chain::tx::Keypair;
use domain::{Candle, Engine, HolderFlowEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::book::{Book, BookConfig, Command, Effect};
use crate::exec::rpc::{Rpcs, SOLANA_RPCS};
use crate::fleet::Member;
use crate::journal::Journal;

/// Dashboard-adjustable execution settings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TradeSettings {
    pub buy_size_sol: f64,
    /// Sell slippage, bps (escalates while a sell keeps failing).
    pub slippage_bps: u32,
    pub buy_slippage_bps: u32,
    /// Compute-unit price, micro-lamports.
    pub priority_fee: u64,
    pub skip_simulation: bool,
}

impl Default for TradeSettings {
    fn default() -> Self {
        TradeSettings {
            buy_size_sol: 0.1,
            slippage_bps: 1500,
            buy_slippage_bps: 3500,
            priority_fee: 100_000,
            skip_simulation: true,
        }
    }
}

/// Wallet-side state the executor caches between RPC calls.
#[derive(Debug, Default)]
pub(crate) struct WalletState {
    pub sol: f64,
    pub sol_ts: f64,
    /// Raw token units believed held.
    pub token: u64,
    pub token_verified: bool,
    pub decimals: u8,
    pub decimals_verified: bool,
    pub blockhash: Option<(String, Option<u64>, f64)>,
    pub pre_buy_sol: f64,
    pub post_buy_sol: f64,
    pub pre_sell_sol: f64,
    pub last_sell_sig: String,
    pub signed_buy: Option<String>,
    pub sol_reserved: f64,
    pub slippage_bps: u32,
}

pub struct Trader {
    pub mint: String,
    pub wallet: String,
    pub(crate) key: Keypair,
    pub(crate) book: Mutex<Book>,
    pub journal: Journal,
    pub(crate) fleet: Member,
    pub(crate) http: reqwest::Client,
    pub(crate) rpcs: Rpcs,
    pub(crate) w: Mutex<WalletState>,
    pub(crate) settings: Mutex<TradeSettings>,
    pub(crate) alive: AtomicBool,
    out: broadcast::Sender<String>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Trader {
    /// Open the session journal and build the trader.  Background tasks
    /// start with [`Trader::start_watchdog`].
    pub fn new(
        engine: Box<dyn Engine>,
        cfg: BookConfig,
        settings: TradeSettings,
        key: Keypair,
        log_root: &Path,
        meta: Value,
    ) -> std::io::Result<Arc<Self>> {
        let wallet = key.pubkey().to_string();
        let mut meta = meta;
        if let Some(m) = meta.as_object_mut() {
            m.insert("buy_size_sol".into(), settings.buy_size_sol.into());
            m.insert("slippage_bps".into(), settings.slippage_bps.into());
            m.insert("buy_slippage_bps".into(), settings.buy_slippage_bps.into());
            m.insert("priority_fee_microlamports".into(), settings.priority_fee.into());
            m.insert("engine_version".into(), engine.version().into());
            m.insert("min_market_cap_usd".into(), cfg.min_market_cap_usd.into());
            m.insert("skip_simulation".into(), settings.skip_simulation.into());
        }
        let journal = Journal::open(log_root, &cfg.mint, &wallet, meta)?;
        journal.info(&format!("[SESSION] Logging to {} (console.log + trades.jsonl)", journal.dir.display()));
        let http = reqwest::Client::builder().build().map_err(std::io::Error::other)?;
        let mut cfg = cfg;
        cfg.buy_size_sol = settings.buy_size_sol;
        cfg.priority_fee = settings.priority_fee;
        let (out, _) = broadcast::channel(256);
        Ok(Arc::new(Trader {
            mint: cfg.mint.clone(),
            fleet: Member::new(&wallet, &cfg.mint),
            wallet,
            key,
            book: Mutex::new(Book::new(engine, cfg, now())),
            journal,
            rpcs: Rpcs::new(http.clone(), &SOLANA_RPCS),
            http,
            w: Mutex::new(WalletState { decimals: 6, slippage_bps: settings.slippage_bps, ..WalletState::default() }),
            settings: Mutex::new(settings),
            alive: AtomicBool::new(true),
            out,
            tasks: Mutex::new(Vec::new()),
        }))
    }

    pub(crate) fn book(&self) -> MutexGuard<'_, Book> {
        lock(&self.book)
    }

    pub(crate) fn wallet(&self) -> MutexGuard<'_, WalletState> {
        lock(&self.w)
    }

    pub fn settings(&self) -> TradeSettings {
        *lock(&self.settings)
    }

    /// Apply new settings (buy size takes effect on the next buy).
    pub fn set_settings(&self, s: TradeSettings) {
        *lock(&self.settings) = s;
        self.wallet().slippage_bps = s.slippage_bps;
        let mut b = self.book();
        b.cfg.buy_size_sol = s.buy_size_sol;
        b.cfg.priority_fee = s.priority_fee;
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Status / trade-update frames (`trade_update` JSON).
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.out.subscribe()
    }

    pub(crate) fn spawn<F>(self: &Arc<Self>, f: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let h = tokio::spawn(f);
        let mut tasks = lock(&self.tasks);
        tasks.retain(|t| !t.is_finished());
        tasks.push(h);
    }

    /// Carry out what the book asked for.
    pub(crate) fn handle(self: &Arc<Self>, effects: Vec<Effect>) {
        for e in effects {
            match e {
                Effect::Launch(Command::Buy { reason }) => {
                    let t = Arc::clone(self);
                    self.spawn(async move {
                        t.execute_buy(&reason).await;
                    });
                }
                Effect::Launch(Command::Sell { reason }) => {
                    let t = Arc::clone(self);
                    self.spawn(async move {
                        t.execute_sell(&reason).await;
                    });
                }
                Effect::Journal(kind, data) => self.journal.event(&kind, data),
                Effect::Signal(rec) => self.journal.side("signals.jsonl", &rec),
                Effect::Intake(rec) => self.journal.side("intake_audit.jsonl", &rec),
                Effect::Tick(line) => self.journal.side_raw("engine_ticks.jsonl", &line),
                Effect::Log(level, msg) => self.journal.log(level, &msg),
            }
        }
    }

    /// Run `f` on the book, then act on its effects.
    pub(crate) fn with_book<R>(self: &Arc<Self>, f: impl FnOnce(&mut Book) -> R) -> R {
        let (r, effects) = {
            let mut b = self.book();
            let r = f(&mut b);
            (r, b.drain())
        };
        self.handle(effects);
        r
    }

    /// Journal record with the current trade attached.
    pub(crate) fn event(&self, kind: &str, mut data: Value) {
        if let Some(m) = data.as_object_mut()
            && !m.contains_key("trade")
            && let Some(t) = self.book().current.clone()
        {
            m.insert("trade".into(), serde_json::to_value(t).unwrap_or_default());
        }
        self.journal.event(kind, data);
    }

    /// One feed update of the accumulating candle.
    pub fn update(self: &Arc<Self>, c: &Candle, is_new: bool) -> Value {
        self.with_book(|b| b.update(c, is_new, now()))
    }

    /// Warm the engine on a historical candle (no trading).
    pub fn update_historical(self: &Arc<Self>, c: &Candle) -> Value {
        self.with_book(|b| b.update_historical(c, now()))
    }

    /// New holder-flow events; fires a dev-sell exit at once when one
    /// qualifies while holding.
    pub fn append_holder_flow(self: &Arc<Self>, events: &[HolderFlowEvent]) {
        self.with_book(|b| {
            b.engine.append_holder_flow(events);
            if let Some(reason) = b.holder_flow_exit(now()) {
                b.fire_immediate_exit(&reason);
            }
        });
    }

    /// Market-cap / pool-depth observation.  Returns true once the session
    /// must terminate (the emergency sell has then been attempted).
    pub async fn market_cap(self: &Arc<Self>, mcap_usd: f64, pool_sol: f64) -> bool {
        let stop = {
            let mut b = self.book();
            if b.mcap_stop {
                return true;
            }
            b.market_cap(mcap_usd, pool_sol, now())
        };
        match stop {
            Some(s) => {
                self.emergency_stop(&s).await;
                true
            }
            None => false,
        }
    }

    pub fn no_motion_stopped(&self) -> bool {
        self.book().no_motion_stop
    }

    /// No position, nothing pending, no swap running.
    pub fn is_flat(&self) -> bool {
        let b = self.book();
        let (pb, pe) = b.has_pending();
        b.current.is_none() && !pb && !pe && !b.swap_in_flight
    }

    /// `(current trade, last price)` for status views.
    pub fn position(&self) -> (Option<crate::LiveTrade>, f64) {
        let b = self.book();
        (b.current.clone(), b.last_price)
    }

    pub fn stats_json(&self) -> Value {
        self.book().stats.to_json()
    }

    pub fn trade_count(&self) -> usize {
        self.book().history.len()
    }

    pub fn cached_sol_balance(&self) -> f64 {
        self.wallet().sol
    }

    pub fn stop_requested(&self) -> bool {
        let b = self.book();
        b.mcap_stop || b.no_motion_stop
    }

    /// `trade_update` frame to every subscriber.
    pub(crate) fn status(
        &self,
        event: &str,
        detail: &str,
        reason: &str,
        tokens: f64,
        sol_received: f64,
        closed: Option<&crate::LiveTrade>,
    ) {
        let (current, stats) = {
            let b = self.book();
            (b.current.clone(), b.stats.to_json())
        };
        let msg = json!({
            "type": "trade_update",
            "token": self.mint,
            "event": event,
            "detail": detail,
            "reason": reason,
            "tokens": tokens,
            "sol_received": sol_received,
            "timestamp": now(),
            "current_trade": current,
            "closed_trade": closed,
            "stats": stats,
        });
        let _ = self.out.send(msg.to_string());
    }

    /// Session summary for `/api/live/status`.
    pub fn snapshot(&self) -> Value {
        let s = self.settings();
        let b = self.book();
        json!({
            "token_mint": self.mint,
            "wallet": self.wallet,
            "alive": self.is_alive(),
            "current_trade": b.current,
            "trade_history": b.history,
            "stats": b.stats.to_json(),
            "completed_candles": b.completed,
            "last_price": b.last_price,
            "last_market_cap_usd": b.last_market_cap_usd,
            "mcap_stop_triggered": b.mcap_stop,
            "no_motion_stop_triggered": b.no_motion_stop,
            "buy_size_sol": s.buy_size_sol,
            "slippage_bps": s.slippage_bps,
            "buy_slippage_bps": s.buy_slippage_bps,
            "priority_fee": s.priority_fee,
            "session_dir": self.journal.dir.display().to_string(),
        })
    }

    /// Manual buy outside the signal path.
    pub async fn force_buy(self: &Arc<Self>) -> Option<String> {
        if !self.with_book(|b| b.begin_manual_buy(now())) {
            self.journal.warn("[MANUAL BUY] Already in a trade (or buy pending) — ignoring");
            return None;
        }
        let sig = self.execute_buy("manual_test_buy").await;
        if sig.is_none() {
            self.event("manual_buy_failed", json!({}));
            let mut b = self.book();
            if b.current.as_ref().is_some_and(|t| t.tx_hash_buy.is_empty()) {
                b.current = None;
            }
        }
        sig
    }

    /// Manual sell of the open position.
    pub async fn force_sell(self: &Arc<Self>) -> Option<String> {
        if !self.with_book(|b| b.begin_close("manual_test_sell")) {
            self.journal.warn("[MANUAL SELL] No position open — ignoring");
            return None;
        }
        self.event("manual_sell_triggered", json!({}));
        let sig = self.execute_sell("manual_test_sell").await;
        if sig.is_none() {
            self.event("manual_sell_failed", json!({}));
            self.book().confirm_failed(false);
        }
        sig
    }

    /// Teardown: wait out in-flight swaps, emergency-sell any open position
    /// (90 s cap; the watchdog keeps trying afterwards), then close.
    pub async fn cleanup(self: &Arc<Self>, reason: &str) {
        let wait = |cond: fn(&Book) -> bool, secs: f64| async move {
            let deadline = now() + secs;
            while cond(&self.book()) && now() < deadline {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        wait(|b| b.swap_in_flight, 20.0).await;
        wait(Book::is_buy_pending, 20.0).await;
        if self.with_book(|b| b.begin_close(reason)) {
            self.journal.warn(&format!(
                "[CLEANUP] Position still open at session teardown ({reason}) for {} — launching emergency sell",
                self.mint
            ));
            self.event("emergency_cleanup_sell", json!({"reason": reason}));
            match tokio::time::timeout(Duration::from_secs(90), self.execute_sell("connection_closed")).await {
                Ok(Some(sig)) => self.journal.info(&format!("[CLEANUP] Emergency sell completed: {sig}")),
                Ok(None) => self.journal.error("[CLEANUP] Emergency sell gave up — watchdog will keep trying"),
                Err(_) => self.journal.error("[CLEANUP] Emergency sell timed out after 90s"),
            }
        }
        self.close();
    }

    /// Stop background tasks and close the journal.
    pub fn close(&self) {
        if !self.alive.swap(false, Ordering::Relaxed) {
            return;
        }
        for t in lock(&self.tasks).drain(..) {
            t.abort();
        }
        let (stats, open) = {
            let b = self.book();
            (b.stats.to_json(), b.current.clone())
        };
        self.fleet.release_claim();
        let reserved = std::mem::take(&mut self.wallet().sol_reserved);
        self.fleet.release_reserve(reserved);
        self.journal.close(json!({"stats": stats, "open_trade": open}));
    }
}
