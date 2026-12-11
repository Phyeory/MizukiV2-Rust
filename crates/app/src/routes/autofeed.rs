//! Autofeed control, and the [`feed::Host`] that turns fed candidates into
//! live sessions.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use feed::{Candidate, Host};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{AppState_, err, ok};
use crate::create::{self, CreateReq, Outcome};
use crate::session::now;
use crate::state::{AUTOFEED_MAX_PENDING_SPAWNS, AppState};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/autofeed/status", get(status))
        .route("/api/autofeed/config", get(get_config).post(config))
        .route("/api/autofeed/start", post(start))
        .route("/api/autofeed/stop", post(stop))
        .route("/api/autofeed/tune_now", post(tune_now))
}

fn snapshot(app: &AppState) -> Value {
    let mut snap = app.autofeed.snapshot();
    let c = &app.counters;
    if let Some(m) = snap.as_object_mut() {
        m.insert("clients_connected".into(), app.autofeed_tx.receiver_count().into());
        m.insert("pending_spawns".into(), c.pending_spawns.load(Ordering::Relaxed).into());
        m.insert("spawn_queue_limit".into(), AUTOFEED_MAX_PENDING_SPAWNS.into());
        m.insert("spawn_dropped_stale".into(), c.spawn_dropped_stale.load(Ordering::Relaxed).into());
        m.insert("spawn_failed".into(), c.spawn_failed.load(Ordering::Relaxed).into());
        m.insert("sessions_started".into(), c.sessions_started.load(Ordering::Relaxed).into());
        m.insert("wallet_connected".into(), app.keys.pubkey().is_some().into());
    }
    snap
}

async fn status(State(app): AppState_) -> Response {
    ok(snapshot(&app))
}

fn without_enabled(b: &Map<String, Value>) -> Map<String, Value> {
    b.iter().filter(|(k, _)| k.as_str() != "enabled").map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Current config and the frozen defaults (the dashboard form is built
/// from these).
async fn get_config(State(app): AppState_) -> Response {
    ok(json!({"config": app.autofeed.config(), "defaults": feed::AutofeedConfig::default()}))
}

/// Hot-update config keys; `enabled` is only changed by start/stop.
async fn config(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    match app.autofeed.set_config(&without_enabled(&b)) {
        Ok(changed) => ok(json!({"status": "updated", "changed": changed, "snapshot": snapshot(&app)})),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn start(State(app): AppState_, body: Option<axum::Json<Map<String, Value>>>) -> Response {
    if app.keys.pubkey().is_none() {
        return err(StatusCode::BAD_REQUEST, "Cannot start autofeed without a private key set.");
    }
    let mut patch = body.map(|b| without_enabled(&b.0)).unwrap_or_default();
    patch.insert("enabled".into(), true.into());
    if let Err(e) = app.autofeed.set_config(&patch) {
        return err(StatusCode::BAD_REQUEST, e);
    }
    app.autofeed.start(Arc::new(Spawner(Arc::clone(&app))));
    ok(json!({"status": "started", "snapshot": snapshot(&app)}))
}

async fn stop(State(app): AppState_) -> Response {
    crate::routes::live::disable_autofeed(&app).await;
    ok(json!({"status": "stopped", "snapshot": snapshot(&app)}))
}

/// Force a market-conditions refresh and gate recompute.
async fn tune_now(State(app): AppState_) -> Response {
    let mut out = json!({"status": "ok"});
    if let (Some(o), Value::Object(r)) = (out.as_object_mut(), app.autofeed.tune_now().await) {
        o.extend(r);
    }
    ok(out)
}

/// Broadcasts candidates to `/ws/autofeed` viewers and starts a live
/// session for each when the backend has a key and a buy size.
pub struct Spawner(pub Arc<AppState>);

impl Host for Spawner {
    fn active_sessions(&self) -> BoxFuture<'_, usize> {
        Box::pin(async move { self.0.active_count() })
    }

    fn forward(&self, cand: Candidate) -> BoxFuture<'_, bool> {
        Box::pin(async move { forward(&self.0, cand) })
    }
}

fn forward(app: &Arc<AppState>, cand: Candidate) -> bool {
    let pushed =
        app.autofeed_tx.send(json!({"type": "autofeed_candidate", "candidate": cand, "timestamp": now()}).to_string());
    tracing::info!("[AutoFeed] Forward ${} to {} WS clients", cand.symbol, pushed.unwrap_or(0));
    if app.keys.pubkey().is_none() {
        tracing::warn!("[AutoFeed] No backend private key — skipping server-side spawn");
        return false;
    }
    let Some(buy_size) = app.settings.buy_size() else {
        tracing::warn!(
            "[AutoFeed] No buy size pushed from the dashboard (POST /api/live/trade_settings) — skipping spawn"
        );
        return false;
    };
    let pending = &app.counters.pending_spawns;
    if pending.load(Ordering::Relaxed) >= AUTOFEED_MAX_PENDING_SPAWNS {
        tracing::info!("[AutoFeed] Spawn queue full — ${} released for a later tick", cand.symbol);
        return false;
    }
    pending.fetch_add(1, Ordering::Relaxed);
    tokio::spawn(spawn(Arc::clone(app), cand, buy_size));
    true
}

async fn spawn(app: Arc<AppState>, cand: Candidate, buy_size: f64) {
    let outcome = {
        let Ok(_permit) = app.spawn_gate.acquire().await else { return };
        // A candidate that waited behind earlier calibrations may be stale.
        let ttl = app.autofeed.config().feed_candidate_ttl_seconds;
        let waited = if cand.first_discovered > 0.0 { now() - cand.first_discovered } else { 0.0 };
        if ttl > 0.0 && waited > ttl {
            app.counters.spawn_dropped_stale.fetch_add(1, Ordering::Relaxed);
            tracing::info!("[AutoFeed] Dropping stale spawn ${} — waited {waited:.0}s > {ttl:.0}s", cand.symbol);
            app.counters.pending_spawns.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let s = app.settings.get();
        let mut req = CreateReq::new(&cand.mint);
        req.buy_size = Some(buy_size);
        req.sell_slippage_bps = Some(s.sell_slippage_bps.and_then(|v| u32::try_from(v).ok()).unwrap_or(1000));
        req.buy_slippage_bps = s.buy_slippage_bps.and_then(|v| u32::try_from(v).ok());
        req.priority_fee = s.priority_fee_microlamports.and_then(|v| u64::try_from(v).ok());
        req.token_name = cand.name.clone();
        req.token_symbol = cand.symbol.clone();
        req.reserved_spawn = true;
        req.creator = cand.creator.clone();
        create::get_or_create(&app, req).await
    };
    app.counters.pending_spawns.fetch_sub(1, Ordering::Relaxed);
    match outcome {
        Outcome::Created(s) => {
            app.counters.sessions_started.fetch_add(1, Ordering::Relaxed);
            tracing::info!("[AutoFeed] Auto-started server-side session for ${}", cand.symbol);
            let _ = app.autofeed_tx.send(
                json!({
                    "type": "session_started", "mint": s.mint, "token_name": s.token_name, "token_symbol": s.token_symbol,
                    "timeframe": s.timeframe, "engine_version": s.engine_version(), "timestamp": now(),
                })
                .to_string(),
            );
        }
        Outcome::Existing(_) => {}
        Outcome::Refused(r) => {
            app.counters.spawn_failed.fetch_add(1, Ordering::Relaxed);
            let reason = match &r {
                create::Refused::Failed(m) if m.contains("mint_history_required") => {
                    "mint_history_required".to_string()
                }
                create::Refused::Failed(_) => "creation_error".to_string(),
                _ => "not_started".to_string(),
            };
            tracing::warn!("[AutoFeed] ${} not started ({r:?})", cand.symbol);
            // Release the mint so a transient refusal can be retried.
            app.autofeed.note_spawn_refused(&cand.mint, &reason);
        }
    }
}
