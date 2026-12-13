//! The new-pairs feed engine: discovery loop + fees qualification sweeper.
//! Callbacks replace the old `forward_fn`/`notify_fn`/`active_count_fn`:
//! `on_spawn` (qualified birth → recording session), `on_notify` (viewer
//! fan-out), `active_count` (backpressure).

use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value, json};
use sources::pumpportal::NewToken;
use tokio::sync::{Mutex, watch};

use super::config::NewPairsConfig;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// One accepted birth (old `NewPairCandidate`).
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub mint: String,
    pub name: String,
    pub symbol: String,
    pub twitter: String,
    pub telegram: String,
    pub website: String,
    pub creator: String,
    pub initial_sol: f64,
    pub market_cap_sol: f64,
    pub market_cap_usd: f64,
    pub pool_sol: f64,
    pub global_fees_sol: f64,
    pub reason: String,
    pub first_seen: f64,
}

impl Candidate {
    /// Old `_to_candidate` filters over a raw birth event.
    fn from_event(raw: &NewToken, cfg: &NewPairsConfig) -> Option<Candidate> {
        let mint = raw.mint.trim();
        if mint.is_empty() || mint.len() < 32 || mint.len() > 44 {
            return None;
        }
        if cfg.excluded_set().iter().any(|x| x == &mint.to_lowercase()) {
            return None;
        }
        let initial_sol = raw.sol_amount;
        let mcap_sol = raw.market_cap_sol;
        let mcap_usd = if mcap_sol > 0.0 { mcap_sol * 150.0 } else { 0.0 };
        if cfg.min_initial_buy_sol > 0.0 && initial_sol < cfg.min_initial_buy_sol {
            return None;
        }
        if cfg.max_initial_buy_sol > 0.0 && initial_sol > cfg.max_initial_buy_sol {
            return None;
        }
        if cfg.min_mcap_usd > 0.0 && mcap_usd > 0.0 && mcap_usd < cfg.min_mcap_usd {
            return None;
        }
        if cfg.max_mcap_usd > 0.0 && mcap_usd > cfg.max_mcap_usd {
            return None;
        }
        if cfg.require_social && raw.twitter.is_empty() && raw.telegram.is_empty() && raw.website.is_empty() {
            return None;
        }
        Some(Candidate {
            mint: mint.to_string(),
            name: raw.name.trim().to_string(),
            symbol: raw.symbol.trim().to_string(),
            twitter: raw.twitter.clone(),
            telegram: raw.telegram.clone(),
            website: raw.website.clone(),
            creator: raw.creator.clone(),
            initial_sol,
            market_cap_sol: mcap_sol,
            market_cap_usd: mcap_usd,
            pool_sol: raw.v_sol_in_bonding_curve,
            global_fees_sol: 0.0,
            reason: "pumpportal_new_token".into(),
            first_seen: 0.0,
        })
    }

    /// Global fees paid from DexScreener pairs (old `_fees_from_pairs`).
    fn fees_from_pairs(pairs: &[Value], fee_rate: f64) -> Option<f64> {
        let (mut vol_usd, mut sol_usd) = (0.0f64, 0.0f64);
        for p in pairs {
            vol_usd += sources::f(&p["volume"]["h24"]);
            if sol_usd <= 0.0 {
                let pu = sources::f(&p["priceUsd"]);
                let pn = sources::f(&p["priceNative"]);
                if pu > 0.0 && pn > 0.0 {
                    sol_usd = pu / pn;
                }
            }
        }
        if sol_usd <= 0.0 {
            return None;
        }
        if vol_usd <= 0.0 {
            return Some(0.0);
        }
        Some((vol_usd / sol_usd) * fee_rate)
    }
}

#[derive(Default)]
struct State {
    seen: HashMap<String, Candidate>,
    last_fed: HashMap<String, f64>,
    pending: HashMap<String, Candidate>,
    last_error: String,
    last_event_at: f64,
    last_sweep_at: f64,
    last_sweep_checked: usize,
    total_seen: usize,
    total_fed: usize,
    total_qualified: usize,
}

/// Callbacks supplied by the host (the app's session spawner + fan-out).
#[derive(Clone)]
pub struct Callbacks {
    pub on_spawn: Arc<dyn Fn(Candidate) + Send + Sync>,
    pub on_notify: Arc<dyn Fn(Candidate) + Send + Sync>,
    pub active_count: Arc<dyn Fn() -> usize + Send + Sync>,
}

pub struct NewPairsFeed {
    config: watch::Sender<NewPairsConfig>,
    state: Arc<Mutex<State>>,
    callbacks: Arc<Mutex<Option<Callbacks>>>,
    stop: watch::Sender<bool>,
}

impl Default for NewPairsFeed {
    fn default() -> Self {
        Self::new(NewPairsConfig::default())
    }
}

impl NewPairsFeed {
    pub fn new(config: NewPairsConfig) -> Self {
        let (cfg_tx, _) = watch::channel(config);
        let (stop_tx, _) = watch::channel(false);
        NewPairsFeed { config: cfg_tx, state: Arc::new(Mutex::new(State::default())), callbacks: Arc::new(Mutex::new(None)), stop: stop_tx }
    }

    pub fn config(&self) -> NewPairsConfig {
        self.config.borrow().clone()
    }

    /// Hot-update returning the changed keys (old `set_config` semantics).
    pub fn set_config(&self, partial: &Map<String, Value>) -> Vec<String> {
        let mut cfg = self.config.borrow().clone();
        let changed = cfg.merge(partial);
        let _ = self.config.send(cfg);
        changed
    }

    pub async fn set_callbacks(&self, cb: Callbacks) {
        *self.callbacks.lock().await = Some(cb);
    }

    async fn callbacks(&self) -> Option<Callbacks> {
        self.callbacks.lock().await.clone()
    }

    pub fn is_running(&self) -> bool {
        self.config.borrow().enabled
    }

    /// Start the discovery + qualification loops (idempotent-ish: callers
    /// gate on `enabled`; tasks end when the stop watch flips).
    pub async fn start(&self) {
        let _ = self.stop.send(false);
        let state = Arc::clone(&self.state);
        let mut feed = FeedHandle { config: self.config.clone(), state: Arc::clone(&state), callbacks: Arc::clone(&self.callbacks), stop: self.stop.subscribe() };
        tokio::spawn(async move { feed.discovery_loop().await });
        let mut feed2 = FeedHandle { config: self.config.clone(), state, callbacks: Arc::clone(&self.callbacks), stop: self.stop.subscribe() };
        tokio::spawn(async move { feed2.qualification_loop().await });
        tracing::info!("[NewPairs] Started");
    }

    pub async fn stop(&self) {
        let _ = self.stop.send(true);
        tracing::info!("[NewPairs] Stopped");
    }

    pub async fn note_spawned(&self, mint: &str) {
        let mut st = self.state.lock().await;
        st.last_fed.insert(mint.to_string(), now());
        st.total_fed += 1;
    }

    pub async fn can_spawn(&self, mint: &str) -> bool {
        let cfg = self.config();
        let st = self.state.lock().await;
        if let Some(&last) = st.last_fed.get(mint)
            && now() - last < cfg.cooldown_seconds
        {
            return false;
        }
        drop(st);
        let active = self.callbacks().await.map_or(0, |cb| (cb.active_count)());
        active < cfg.max_concurrent_sessions
    }

    pub async fn snapshot(&self) -> Value {
        let cfg = self.config();
        let st = self.state.lock().await;
        let mut newest: Vec<&Candidate> = st.seen.values().collect();
        newest.sort_by(|a, b| b.first_seen.partial_cmp(&a.first_seen).unwrap_or(std::cmp::Ordering::Equal));
        newest.truncate(10);
        let mut hot: Vec<&Candidate> = st.pending.values().filter(|c| c.global_fees_sol > 0.0).collect();
        hot.sort_by(|a, b| b.global_fees_sol.partial_cmp(&a.global_fees_sol).unwrap_or(std::cmp::Ordering::Equal));
        hot.truncate(10);
        let mut merged: HashMap<String, &Candidate> = HashMap::new();
        for c in newest.into_iter().chain(hot) {
            merged.entry(c.mint.clone()).or_insert(c);
        }
        json!({
            "enabled": cfg.enabled,
            "is_running": cfg.enabled,
            "min_initial_buy_sol": cfg.min_initial_buy_sol,
            "max_initial_buy_sol": cfg.max_initial_buy_sol,
            "min_mcap_usd": cfg.min_mcap_usd,
            "max_mcap_usd": cfg.max_mcap_usd,
            "require_social": cfg.require_social,
            "exclude_mints": cfg.excluded_set(),
            "min_global_fees_sol": cfg.min_global_fees_sol,
            "pump_fun_fee_rate": cfg.pump_fun_fee_rate,
            "qualification_poll_seconds": cfg.qualification_poll_seconds,
            "qualification_timeout_seconds": cfg.qualification_timeout_seconds,
            "pending_qualification": st.pending.len(),
            "last_sweep_at": st.last_sweep_at,
            "last_sweep_checked": st.last_sweep_checked,
            "max_concurrent_sessions": cfg.max_concurrent_sessions,
            "session_timeframe": cfg.session_timeframe,
            "cooldown_seconds": cfg.cooldown_seconds,
            "no_motion_stop_seconds": cfg.no_motion_stop_seconds,
            "last_event_at": st.last_event_at,
            "last_error": st.last_error,
            "total_seen": st.total_seen,
            "total_fed": st.total_fed,
            "total_qualified": st.total_qualified,
            "active_tracked": st.seen.len(),
            "recent_candidates": merged.values().map(|c| serde_json::to_value(*c).unwrap_or(Value::Null)).collect::<Vec<_>>(),
        })
    }

    /// Recent candidates for the feed socket replay (oldest-first tail).
    pub async fn recent(&self, n: usize) -> Vec<Value> {
        let st = self.state.lock().await;
        let mut all: Vec<&Candidate> = st.seen.values().collect();
        all.sort_by(|a, b| a.first_seen.partial_cmp(&b.first_seen).unwrap_or(std::cmp::Ordering::Equal));
        let start = all.len().saturating_sub(n);
        all[start..].iter().map(|c| serde_json::to_value(*c).unwrap_or(Value::Null)).collect()
    }
}

struct FeedHandle {
    config: watch::Sender<NewPairsConfig>,
    state: Arc<Mutex<State>>,
    callbacks: Arc<Mutex<Option<Callbacks>>>,
    stop: watch::Receiver<bool>,
}

impl FeedHandle {
    fn cfg(&self) -> NewPairsConfig {
        self.config.borrow().clone()
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    async fn callbacks(&self) -> Option<Callbacks> {
        self.callbacks.lock().await.clone()
    }

    async fn discovery_loop(&mut self) {
        let mut rx = sources::pumpportal::new_tokens();
        loop {
            tokio::select! {
                _ = self.stop.changed() => {
                    if self.stopped() { return; }
                }
                ev = rx.recv() => {
                    let Some(ev) = ev else { return };
                    self.handle_event(ev).await;
                }
            }
        }
    }

    async fn handle_event(&self, ev: NewToken) {
        let cfg = self.cfg();
        let Some(mut cand) = Candidate::from_event(&ev, &cfg) else { return };
        {
            let st = self.state.lock().await;
            if st.pending.contains_key(&cand.mint) {
                return;
            }
            if let Some(&last) = st.last_fed.get(&cand.mint)
                && now() - last < cfg.cooldown_seconds
            {
                drop(st);
                let mut st = self.state.lock().await;
                st.seen.insert(cand.mint.clone(), cand);
                return;
            }
        }
        cand.first_seen = now();
        {
            let mut st = self.state.lock().await;
            st.total_seen += 1;
            st.last_event_at = cand.first_seen;
            st.seen.insert(cand.mint.clone(), cand.clone());
            if st.seen.len() > 500 {
                let mut ordered: Vec<(String, f64)> = st.seen.iter().map(|(m, c)| (m.clone(), c.first_seen)).collect();
                ordered.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                for (m, _) in ordered.into_iter().take(125) {
                    st.seen.remove(&m);
                    st.last_fed.remove(&m);
                }
            }
        }
        let Some(cb) = self.callbacks().await else { return };
        (cb.on_notify)(cand.clone());
        if cfg.min_global_fees_sol > 0.0 {
            let mut st = self.state.lock().await;
            st.pending.insert(cand.mint.clone(), cand);
            return;
        }
        if !(cb.active_count)() < cfg.max_concurrent_sessions {
            return;
        }
        {
            let st = self.state.lock().await;
            if let Some(&last) = st.last_fed.get(&cand.mint)
                && now() - last < cfg.cooldown_seconds
            {
                return;
            }
        }
        (cb.on_spawn)(cand);
    }

    async fn qualification_loop(&mut self) {
        loop {
            if self.stopped() {
                return;
            }
            if let Err(e) = self.sweep().await {
                let mut st = self.state.lock().await;
                st.last_error = format!("sweep error: {e}");
                tracing::warn!("[NewPairs] qualification sweep error: {e}");
            }
            let wait = self.cfg().qualification_poll_seconds.max(2.0);
            tokio::select! {
                _ = self.stop.changed() => { if self.stopped() { return; } }
                _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {}
            }
        }
    }

    async fn sweep(&self) -> Result<(), String> {
        let cfg = self.cfg();
        let Some(cb) = self.callbacks().await else { return Ok(()) };
        if cfg.min_global_fees_sol <= 0.0 {
            let pending: Vec<Candidate> = {
                let mut st = self.state.lock().await;
                std::mem::take(&mut st.pending).into_values().collect()
            };
            for cand in pending {
                if (cb.active_count)() >= cfg.max_concurrent_sessions {
                    continue;
                }
                (cb.on_spawn)(cand);
            }
            return Ok(());
        }
        let mut ordered: Vec<Candidate> = {
            let st = self.state.lock().await;
            st.pending.values().cloned().collect()
        };
        if ordered.is_empty() {
            return Ok(());
        }
        ordered.sort_by(|a, b| a.first_seen.partial_cmp(&b.first_seen).unwrap_or(std::cmp::Ordering::Equal));
        let max_mints = 30 * (1.max(((ordered.len() + 29) / 30).min(8)));
        let batch: Vec<Candidate> = ordered.into_iter().take(max_mints).collect();
        let now_ts = now();
        {
            let mut st = self.state.lock().await;
            st.last_sweep_at = now_ts;
        }
        let (mut checked, mut qualified, mut expired) = (0usize, 0usize, 0usize);
        for chunk in batch.chunks(30) {
            let mints: Vec<String> = chunk.iter().map(|c| c.mint.clone()).collect();
            let by_mint = sources::dexscreener::pairs_by_mints(&mints).await;
            checked += chunk.len();
            for cand in chunk {
                let fees = by_mint.get(&cand.mint).and_then(|pairs| Candidate::fees_from_pairs(pairs, cfg.pump_fun_fee_rate));
                if let Some(f) = fees {
                    let mut st = self.state.lock().await;
                    if let Some(p) = st.pending.get_mut(&cand.mint) {
                        p.global_fees_sol = f;
                    }
                    if let Some(s2) = st.seen.get_mut(&cand.mint) {
                        s2.global_fees_sol = f;
                    }
                }
                if now_ts - cand.first_seen > cfg.qualification_timeout_seconds {
                    let mut st = self.state.lock().await;
                    st.pending.remove(&cand.mint);
                    expired += 1;
                    continue;
                }
                let Some(f) = fees else { continue };
                if f <= cfg.min_global_fees_sol {
                    continue;
                }
                if (cb.active_count)() >= cfg.max_concurrent_sessions {
                    continue;
                }
                let mut spawn_cand = cand.clone();
                spawn_cand.global_fees_sol = f;
                (cb.on_spawn)(spawn_cand);
                let mut st = self.state.lock().await;
                st.pending.remove(&cand.mint);
                st.total_qualified += 1;
                qualified += 1;
            }
            if batch.len() > checked {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        }
        let mut st = self.state.lock().await;
        st.last_sweep_checked = checked;
        if checked > 0 || qualified > 0 || expired > 0 {
            tracing::info!("[NewPairs] Fees sweep: checked={checked} pool={} qualified={qualified} expired={expired}", st.pending.len());
        }
        Ok(())
    }
}
