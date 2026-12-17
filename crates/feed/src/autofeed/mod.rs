//! The autofeed runtime: three tasks (tick loop, pulse discovery, migration
//! stream) over one shared state.  The state lock is never held across an
//! await.

mod pulse;
mod queue;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::future::BoxFuture;
use screen::OrganicScreen;
use serde_json::{Value, json};
use store::{FeedDb, FeedEvent, RecordingsDb};
use tokio::sync::watch as signal;
use tokio::task::JoinHandle;

use crate::candidate::Candidate;
use crate::config::AutofeedConfig;
use crate::tune::{self, Conditions, GRAD_MCAP_USD_PER_SOL, Gates};
use crate::watch::Watch;

/// What the feed needs from the application.
pub trait Host: Send + Sync + 'static {
    /// Live sessions currently running.
    fn active_sessions(&self) -> BoxFuture<'_, usize>;
    /// Hand a candidate to the session spawner; `true` only when a spawn
    /// was actually enqueued.
    fn forward(&self, cand: Candidate) -> BoxFuture<'_, bool>;
}

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn bump(m: &mut BTreeMap<String, u64>, k: &str) {
    *m.entry(k.to_string()).or_default() += 1;
}

/// An insertion-ordered candidate map (re-insertion keeps the position).
#[derive(Debug, Default)]
pub(crate) struct Queue {
    seq: u64,
    items: HashMap<String, (u64, Candidate)>,
}

impl Queue {
    pub(crate) fn insert(&mut self, c: Candidate) {
        let seq = match self.items.get(&c.mint) {
            Some((s, _)) => *s,
            None => {
                self.seq += 1;
                self.seq
            }
        };
        self.items.insert(c.mint.clone(), (seq, c));
    }

    pub(crate) fn remove(&mut self, mint: &str) -> Option<Candidate> {
        self.items.remove(mint).map(|x| x.1)
    }

    pub(crate) fn get(&self, mint: &str) -> Option<&Candidate> {
        self.items.get(mint).map(|x| &x.1)
    }

    pub(crate) fn contains(&self, mint: &str) -> bool {
        self.items.contains_key(mint)
    }

    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Candidates in insertion order.
    pub(crate) fn ordered(&self) -> Vec<Candidate> {
        let mut v: Vec<&(u64, Candidate)> = self.items.values().collect();
        v.sort_by_key(|x| x.0);
        v.into_iter().map(|x| x.1.clone()).collect()
    }

    pub(crate) fn retain(&mut self, f: impl Fn(&Candidate) -> bool) {
        self.items.retain(|_, (_, c)| f(c));
    }
}

#[derive(Debug, Default)]
pub(crate) struct Stats {
    pub last_error: String,
    pub last_poll_at: f64,
    pub total_seen: u64,
    pub total_fed: u64,
    pub total_rejected_screen: u64,
    pub total_screen_unavailable: u64,
    pub screen_unavailable_tally: BTreeMap<String, u64>,
    pub screen_reject_tally: BTreeMap<String, u64>,
    pub total_rejected_tape: u64,
    pub tape_reject_tally: BTreeMap<String, u64>,
    pub tape_unavailable_tally: BTreeMap<String, u64>,
    pub total_fed_not_started: u64,
    pub fed_not_started_tally: BTreeMap<String, u64>,
    pub total_dropped_stale: u64,
    pub total_dropped_blacklist: u64,
    pub total_dropped_recorded: u64,
    /// Legacy compat counters (Python keeps them at zero post-GMGN).
    pub total_dropped_non_sol: u64,
    pub total_trenches_seen: u64,
    pub last_trenches_error: String,
    pub shape_report: Value,
    pub shape_raw_rows: u64,
    pub shape_rows_missing_required: u64,
    pub reject_tally_total: BTreeMap<String, u64>,
}

#[derive(Debug, Default)]
pub(crate) struct PulseStats {
    pub last_poll_at: f64,
    pub last_backfill_at: f64,
    pub backfill_idx: usize,
    pub geo_backoff_until: f64,
    pub last_error: String,
    pub total_pools: u64,
    pub total_backfill: u64,
    pub total_emitted: u64,
    pub source_tally: BTreeMap<String, u64>,
    pub gate_tally: BTreeMap<String, u64>,
    pub total_migration_events: u64,
    pub last_migration_event_at: f64,
    /// Alternating new_pools page cursor (2026-12-13): page 1 one poll,
    /// page 2 the next — 2 calls/30 s stays inside the Gecko burst quota.
    pub new_pool_page_idx: u64,
    pub watch_last_persist: f64,
    pub watch_dirty: bool,
    pub watch_restored: u64,
}

#[derive(Debug, Default)]
pub(crate) struct State {
    pub watch: Watch,
    pub seen: Queue,
    pub pending: Queue,
    pub fed_mints: HashMap<String, f64>,
    pub feed_retry_after: HashMap<String, f64>,
    pub tape_retry_after: HashMap<String, f64>,
    pub tape_ok_until: HashMap<String, f64>,
    pub last_fed_at: f64,
    pub conditions: Option<Conditions>,
    pub last_tune_at: f64,
    pub last_tune_refresh_at: f64,
    pub tune_history: VecDeque<Value>,
    pub stats: Stats,
    pub pulse: PulseStats,
}

#[derive(Default)]
struct Run {
    stop: Option<signal::Sender<bool>>,
    main: Option<JoinHandle<()>>,
    side: Vec<JoinHandle<()>>,
}

/// The autofeed (one per process).
pub struct AutoFeed {
    cfg: Mutex<AutofeedConfig>,
    /// Watch persistence file (Python `_pulse_watch_path`).
    watch_path: std::path::PathBuf,
    screen: OrganicScreen,
    feed: FeedDb,
    /// The live corpus, for the recently-recorded dedupe.
    recordings: Option<RecordingsDb>,
    state: Mutex<State>,
    run: Mutex<Run>,
}

impl AutoFeed {
    pub fn new(cfg: AutofeedConfig, feed: FeedDb, recordings: Option<RecordingsDb>) -> Arc<AutoFeed> {
        let screen = OrganicScreen::new(cfg.screen(), feed.clone());
        Arc::new(AutoFeed {
            cfg: Mutex::new(cfg),
            watch_path: crate::watch::watch_path(),
            screen,
            feed,
            recordings,
            state: Mutex::default(),
            run: Mutex::default(),
        })
    }

    pub fn config(&self) -> AutofeedConfig {
        self.cfg.lock().map(|c| c.clone()).unwrap_or_default()
    }

    pub(crate) fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn screen(&self) -> &OrganicScreen {
        &self.screen
    }

    /// Apply a partial settings update; returns the changed keys.
    pub fn set_config(&self, partial: &serde_json::Map<String, Value>) -> Result<Vec<String>, serde_json::Error> {
        let mut cfg = self.config();
        let changed = cfg.merge(partial)?;
        if !changed.is_empty() {
            self.screen.set_config(cfg.screen());
            if let Ok(mut c) = self.cfg.lock() {
                *c = cfg;
            }
        }
        Ok(changed)
    }

    pub(crate) fn event(
        &self,
        mint: &str,
        decision: &str,
        reason: &str,
        cand: Option<&Candidate>,
        risk_score: f64,
        vector: Value,
    ) {
        let e = FeedEvent {
            mint: mint.into(),
            source: "autofeed".into(),
            decision: decision.into(),
            reason: reason.into(),
            symbol: cand.map(|c| c.symbol.clone()).unwrap_or_default(),
            market_cap: cand.map_or(0.0, |c| c.market_cap),
            risk_score,
            vector,
        };
        if let Err(err) = self.feed.record_event(&e, None) {
            tracing::debug!("[AutoFeed] event write failed: {err}");
        }
    }

    pub fn effective_gates(&self) -> Gates {
        let cfg = self.config();
        tune::effective_gates(self.st().conditions.as_ref(), &cfg, now())
    }

    pub fn is_running(&self) -> bool {
        let alive = self.run.lock().is_ok_and(|r| r.main.as_ref().is_some_and(|h| !h.is_finished()));
        alive && self.config().enabled
    }

    /// Start the loops (false when already running).
    pub fn start(self: &Arc<Self>, host: Arc<dyn Host>) -> bool {
        let Ok(mut run) = self.run.lock() else { return false };
        if run.main.as_ref().is_some_and(|h| !h.is_finished()) {
            tracing::warn!("[AutoFeed] Already running — ignoring duplicate start()");
            return false;
        }
        // Restore the persisted watch buffer before the loops start.
        let restored = self.watch_restore();
        if restored > 0 {
            tracing::info!("[AutoFeed] Restored {restored} watch entries from {}", self.watch_path.display());
        }
        let cfg = self.config();
        let (tx, rx) = signal::channel(false);
        run.stop = Some(tx);
        run.main = Some(tokio::spawn(self.clone().main_loop(host, rx.clone())));
        run.side.clear();
        if cfg.pulse_discovery_enabled {
            run.side.push(tokio::spawn(self.clone().pulse_loop(rx.clone())));
        }
        if cfg.migration_discovery_enabled {
            run.side.push(tokio::spawn(self.clone().migration_loop(rx)));
        }
        let eff = self.effective_gates();
        tracing::info!(
            "[AutoFeed] Started source=pulse poll={}s pulse={}s mcap≥${:.0} liq≥${:.0} holders≥{} screen={}",
            cfg.poll_seconds,
            cfg.pulse_poll_seconds,
            cfg.min_mcap_usd,
            cfg.min_liquidity_usd,
            cfg.min_holders,
            if cfg.organic_screen_enabled { "chain" } else { "off" }
        );
        // Stale-dashboard guard (2026-12-08): the browser form is the source
        // of truth for gates, and an old tab can push the GMGN-era 75k/750
        // floors into the new pulse, which then looks "starved".
        if cfg.min_mcap_usd > 50_000.0 || cfg.min_holders > 700 || cfg.min_liquidity_usd > 15_000.0 {
            tracing::warn!(
                "[AutoFeed] STALE GATES from dashboard: mcap>={:.0} liq>={:.0} holders>={} (backend pulse defaults are 20000/5000/150). Hard-refresh the dashboard (app.js?v=150) and re-save the autofeed panel, or the feed will look starved.",
                cfg.min_mcap_usd,
                cfg.min_liquidity_usd,
                cfg.min_holders
            );
        }
        // 2026-12-17: the opposite drift is just as costly — a cached tab
        // from the 12-13 continuous-motion build pushes the relaxed $2.5k/60
        // existence floors, which let mature low-flow tokens dominate the
        // feed (and the V2 engine traded almost none of them).  Warn but do
        // not override explicit config (the operator may be A/B testing).
        if cfg.min_volume_usd < 20_000.0 || cfg.min_swaps < 250 {
            tracing::warn!(
                "[AutoFeed] LOOSE/STALE FLOW GATES: vol>={:.0} swaps>={} (backend tradeability defaults are 25000/300). A cached dashboard form from the 12-13 continuous-motion build may have pushed these — hard-refresh and re-save, or the feed will select low-flow tokens the engine rarely trades.",
                cfg.min_volume_usd,
                cfg.min_swaps
            );
        }
        self.event(
            "__config__",
            "config",
            "start",
            None,
            0.0,
            json!({
                "effective_gates": eff,
                "user_gates": {
                    "min_mcap_usd": cfg.min_mcap_usd, "min_liquidity_usd": cfg.min_liquidity_usd,
                    "min_holders": cfg.min_holders, "min_volume_usd": cfg.min_volume_usd, "min_swaps": cfg.min_swaps,
                    "min_live_volume_5m_usd": cfg.min_live_volume_5m_usd, "min_live_swaps_5m": cfg.min_live_swaps_5m,
                    "max_price_change_1h_pct": cfg.max_price_change_1h_pct, "max_price_change_5m_pct": cfg.max_price_change_5m_pct,
                    "max_migrated_age_minutes": cfg.max_migrated_age_minutes,
                },
                "pulse": {
                    "poll_seconds": cfg.pulse_poll_seconds,
                    "backfill_hours": cfg.pulse_backfill_max_age_hours,
                    "max_token_age_hours": cfg.pulse_max_token_age_hours,
                },
                "screen": cfg.screen(),
            }),
        );
        true
    }

    /// Stop the loops (the tick gets 10 s to finish).
    pub async fn stop(&self) {
        let (stop, main, side) = match self.run.lock() {
            Ok(mut r) => (r.stop.take(), r.main.take(), std::mem::take(&mut r.side)),
            Err(_) => return,
        };
        if let Some(s) = stop {
            let _ = s.send(true);
        }
        if let Some(mut h) = main
            && tokio::time::timeout(Duration::from_secs(10), &mut h).await.is_err()
        {
            h.abort();
        }
        for h in side {
            h.abort();
        }
        // Final forced persist so a clean stop loses nothing.
        self.watch_persist(true);
        tracing::info!("[AutoFeed] Stopped");
    }

    /// Wait `d` or until stopped; true when stopped.
    async fn sleep_or_stop(stop: &mut signal::Receiver<bool>, d: Duration) -> bool {
        if *stop.borrow() {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep(d) => *stop.borrow(),
            r = stop.changed() => r.is_err() || *stop.borrow(),
        }
    }

    async fn main_loop(self: Arc<Self>, host: Arc<dyn Host>, mut stop: signal::Receiver<bool>) {
        tracing::info!("[AutoFeed] Poll loop entered");
        self.refresh_market_conditions().await;
        loop {
            let t0 = std::time::Instant::now();
            self.tick(host.as_ref()).await;
            let cfg = self.config();
            let due = now() - self.st().last_tune_refresh_at >= cfg.auto_tune_refresh_seconds;
            if cfg.auto_tune_enabled && due {
                self.st().last_tune_refresh_at = now();
                self.refresh_market_conditions().await;
            }
            let wait = (cfg.poll_seconds - t0.elapsed().as_secs_f64()).max(5.0);
            if Self::sleep_or_stop(&mut stop, Duration::from_secs_f64(wait)).await {
                break;
            }
        }
        tracing::info!("[AutoFeed] Poll loop exited");
    }

    /// Fetch conditions and recompute the gates; true when new conditions
    /// landed.
    pub async fn refresh_market_conditions(&self) -> bool {
        let cfg = self.config();
        if !cfg.auto_tune_enabled {
            return false;
        }
        let Some(cond) = tune::fetch_conditions(now()).await else { return false };
        let gates = tune::tuned_gates(&cond, &cfg);
        tracing::info!(
            "[AutoFeed] Auto-tune: SOL=${:.1} 24h={:+.1}% venue_ratio={:.2} → mcap≥${:.0} vol≥${:.0} swaps≥{} liq≥${:.0}",
            cond.sol_usd.unwrap_or(0.0),
            cond.sol_chg_24h_pct.unwrap_or(0.0),
            cond.venue_ratio.unwrap_or(0.0),
            gates.min_mcap_usd,
            gates.min_volume_usd,
            gates.min_swaps,
            gates.min_liquidity_usd
        );
        let mut st = self.st();
        st.last_tune_at = now();
        let entry = json!({"ts": st.last_tune_at, "conditions": cond, "gates": gates});
        st.tune_history.push_back(entry);
        while st.tune_history.len() > 50 {
            st.tune_history.pop_front();
        }
        st.conditions = Some(cond);
        true
    }

    /// `POST /api/autofeed/tune_now`.
    pub async fn tune_now(&self) -> Value {
        let ok = self.refresh_market_conditions().await;
        json!({
            "refreshed": ok,
            "auto_tune_enabled": self.config().auto_tune_enabled,
            "conditions": self.st().conditions,
            "effective_gates": self.effective_gates(),
        })
    }

    /// Release a mint whose session spawn was refused or failed, so the
    /// pulse can re-emit it after `feed_retry_seconds`.
    pub fn note_spawn_refused(&self, mint: &str, reason: &str) {
        let mint = mint.trim();
        if mint.is_empty() {
            return;
        }
        let key: String = reason.split_whitespace().next().unwrap_or("not_started").chars().take(80).collect();
        let retry = self.config().feed_retry_seconds.max(30.0);
        {
            let mut st = self.st();
            st.stats.total_fed_not_started += 1;
            bump(&mut st.stats.fed_not_started_tally, &key);
            st.stats.total_fed = st.stats.total_fed.saturating_sub(1);
            st.fed_mints.remove(mint);
            st.seen.remove(mint);
            let until = now() + retry;
            st.feed_retry_after.insert(mint.to_string(), until);
            if let Some(e) = st.watch.get_mut(mint) {
                e.next_refresh = until;
            }
            // the failed feed must not hold the cooldown
            st.last_fed_at = 0.0;
        }
        self.event(mint, "fed_not_started", &key, None, 0.0, json!({"retry_after_s": retry}));
        tracing::info!("[AutoFeed] RELEASED {}… ({key}) — retry in {retry:.0}s", &mint[..mint.len().min(8)]);
    }

    /// Throttled atomic write of the watch buffer (tmp + rename).
    /// Persist failure never breaks the feed (debug-logged, as in Python).
    pub(crate) fn watch_persist(&self, force: bool) {
        let cfg = self.config();
        if !cfg.pulse_watch_persist {
            return;
        }
        let t = now();
        let interval = cfg.pulse_watch_persist_seconds.max(5.0);
        let rows = {
            let mut st = self.st();
            if !force && !st.pulse.watch_dirty {
                return;
            }
            if !force && t - st.pulse.watch_last_persist < interval {
                return;
            }
            st.pulse.watch_last_persist = t;
            st.pulse.watch_dirty = false;
            st.watch.snapshot()
        };
        let path = self.watch_path.clone();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        let body = match serde_json::to_string(&rows) {
            Ok(b) => b,
            Err(e) => {
                tracing::debug!("[AutoFeed] pulse watch persist failed: {e}");
                return;
            }
        };
        if let Err(e) = std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, &path)) {
            tracing::debug!("[AutoFeed] pulse watch persist failed: {e}");
        }
    }

    /// Restore persisted watch entries; stale/corrupt snapshots degrade
    /// to an empty watch (the poll loop refills within a minute).
    pub(crate) fn watch_restore(&self) -> u64 {
        let cfg = self.config();
        if !cfg.pulse_watch_persist {
            return 0;
        }
        let restored = (|| -> Option<usize> {
            let body = std::fs::read_to_string(&self.watch_path).ok()?;
            let rows: Vec<crate::watch::WatchSnapshot> = serde_json::from_str(&body).ok()?;
            Some(self.st().watch.restore(rows, now(), cfg.pulse_watch_hours))
        })()
        .unwrap_or(0);
        self.st().pulse.watch_restored = restored as u64;
        restored as u64
    }

    pub fn snapshot(&self) -> Value {
        let cfg = self.config();
        let running = self.is_running();
        let eff = self.effective_gates();
        let (vol5, sw5) = tune::live_flow_floor_5m(&eff, &cfg);
        let screen = self.screen.snapshot();
        let st = self.st();
        let (s, p) = (&st.stats, &st.pulse);
        let grad = st.conditions.as_ref().and_then(|c| c.sol_usd).map(|sol| GRAD_MCAP_USD_PER_SOL * sol);
        let seen = st.seen.ordered();
        let recent: Vec<&Candidate> = seen.iter().rev().take(10).rev().collect();
        let pending: Vec<Candidate> = st.pending.ordered().into_iter().take(10).collect();
        let mut out = match serde_json::to_value(&cfg) {
            Ok(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        let extra = json!({
            "is_running": running,
            "discovery_source": "pulse (GeckoTerminal new_pools + PumpPortal)",
            "pulse_watch": st.watch.len(),
            "pulse_watch_persist": cfg.pulse_watch_persist,
            "pulse_watch_restored": p.watch_restored,
            "tape_motion": {
                "bucket_seconds": 90,
                "min_bucket_coverage": 0.50,
                "max_quiet_bucket_run": 3,
                "max_recency_seconds": 180.0,
                "min_span_seconds": 600.0,
                "min_swaps": 12,
                "min_unique_traders": 6,
            },
            "pulse_last_poll_at": p.last_poll_at,
            "pulse_last_backfill_at": p.last_backfill_at,
            "pulse_last_error": p.last_error,
            "pulse_source_tally": p.source_tally,
            "pulse_gate_tally": p.gate_tally,
            "effective_min_volume_5m_usd": vol5,
            "effective_min_swaps_5m": sw5,
            "total_pulse_pools": p.total_pools,
            "total_pulse_backfill": p.total_backfill,
            "total_pulse_emitted": p.total_emitted,
            "exclude_mints": cfg.exclude_mints.split(',').map(str::trim).filter(|x| !x.is_empty()).collect::<Vec<_>>(),
            "grad_mcap_usd": grad,
            "organic_screen": screen,
            "total_rejected_screen": s.total_rejected_screen,
            "total_screen_unavailable": s.total_screen_unavailable,
            "screen_unavailable_tally": s.screen_unavailable_tally,
            "total_rejected_tape": s.total_rejected_tape,
            "tape_reject_tally": s.tape_reject_tally,
            "tape_unavailable_tally": s.tape_unavailable_tally,
            "total_migration_events": p.total_migration_events,
            "last_migration_event_at": p.last_migration_event_at,
            "cli_version": "retired",
            "cli_command": "pulse",
            "cli_configured": true,
            "completed_trenches_enabled": false,
            "total_trenches_seen": s.total_trenches_seen,
            "total_trenches_queued": 0,
            "last_trenches_error": s.last_trenches_error,
            "total_dropped_non_sol": s.total_dropped_non_sol,
            "total_fed_not_started": s.total_fed_not_started,
            "total_dropped_stale": s.total_dropped_stale,
            "total_dropped_blacklist": s.total_dropped_blacklist,
            "total_dropped_recorded": s.total_dropped_recorded,
            "screen_reject_tally": s.screen_reject_tally,
            "fed_not_started_tally": s.fed_not_started_tally,
            "market_conditions": st.conditions,
            "effective_gates": eff,
            "last_tune_at": st.last_tune_at,
            "tune_history": st.tune_history.iter().rev().take(10).rev().collect::<Vec<_>>(),
            "last_poll_at": s.last_poll_at,
            "last_error": s.last_error,
            "total_seen": s.total_seen,
            "total_fed": s.total_fed,
            "active_tracked": st.seen.len(),
            "pending_screen": st.pending.len(),
            "pending_candidates": pending,
            "recent_candidates": recent,
            "last_shape_report": s.shape_report,
            "shape_totals": {"raw_rows": s.shape_raw_rows, "rows_missing_required": s.shape_rows_missing_required},
            "reject_tally_total": s.reject_tally_total,
        });
        if let Value::Object(m) = extra {
            out.extend(m);
        }
        Value::Object(out)
    }
}
