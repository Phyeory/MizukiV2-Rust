//! New-pairs REST surface (old `main.py` `/api/newpairs/*`): feed control,
//! manual recording sessions, and the separate-DB recordings mirror.
//! The feed callbacks (spawn/notify/backpressure) are installed here so
//! the handlers and the sockets share one wiring.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use domain::Timeframe;
use feed::newpairs::{Callbacks, Candidate};
use serde_json::{Map, Value, json};
use store::BirthMeta;

use super::{AppState_, err, ok};
use crate::newpairs_session::{NewSessionInit, spawn_session};
use crate::state::{AppState, lock};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/newpairs/status", get(status))
        .route("/api/newpairs/config", post(config))
        .route("/api/newpairs/start", post(start))
        .route("/api/newpairs/stop", post(stop))
        .route("/api/newpairs/session/start", post(session_start))
        .route("/api/newpairs/session/stop", post(session_stop))
        .route("/api/newpairs/session/stop_all", post(session_stop_all))
        .route("/api/newpairs/recordings", get(list_recordings))
        .route("/api/newpairs/recordings/{id}", get(get_recording).delete(delete_recording))
        .route("/api/newpairs/recordings/{id}/candles", get(get_candles))
        .route("/api/newpairs/recordings/cleanup", post(cleanup).delete(cleanup_fallback))
}

/// Install the feed callbacks (spawn/notify/backpressure) once.
async fn install_callbacks(app: &Arc<AppState>) {
    let app2 = Arc::clone(app);
    let on_spawn = {
        let app = Arc::clone(app);
        Arc::new(move |cand: Candidate| {
            let app = Arc::clone(&app);
            tokio::spawn(async move {
                let cfg = app.newpair_feed.config();
                let meta = BirthMeta {
                    creator: cand.creator.clone(),
                    twitter: cand.twitter.clone(),
                    telegram: cand.telegram.clone(),
                    website: cand.website.clone(),
                    initial_sol: cand.initial_sol,
                    market_cap_sol0: cand.market_cap_sol,
                    global_fees_sol: cand.global_fees_sol,
                    pool_sol: cand.pool_sol,
                    market_cap_usd: cand.market_cap_usd,
                    first_seen: cand.first_seen,
                };
                let (session, created) = spawn_session(
                    &app,
                    NewSessionInit {
                        mint: cand.mint.clone(),
                        token_name: cand.name.clone(),
                        token_symbol: cand.symbol.clone(),
                        timeframe: cfg.session_timeframe.clone(),
                        token_info: None,
                        rec_id: 0,
                        no_motion_stop_seconds: if cfg.no_motion_stop_seconds > 0.0 {
                            cfg.no_motion_stop_seconds
                        } else {
                            120.0
                        },
                        birth_meta: meta,
                        birth_market_cap_sol: cand.market_cap_sol,
                    },
                );
                if created {
                    app.newpair_feed.note_spawned(&cand.mint).await;
                    let _ = app.newpair_feed_tx.send(
                        json!({
                            "type": "session_started", "mint": session.mint,
                            "token_name": session.token_name, "token_symbol": session.token_symbol,
                            "timeframe": session.timeframe, "timestamp": crate::newpairs_session::now(),
                        })
                        .to_string(),
                    );
                }
            });
        })
    };
    let on_notify = {
        let app = Arc::clone(app);
        Arc::new(move |cand: Candidate| {
            let payload = json!({
                "type": "newpair_candidate",
                "candidate": serde_json::to_value(&cand).unwrap_or(Value::Null),
                "timestamp": crate::newpairs_session::now(),
            });
            let _ = app.newpair_feed_tx.send(payload.to_string());
        })
    };
    let active_count = {
        let app = Arc::clone(&app2);
        Arc::new(move || lock(&app.newpair_sessions).len())
    };
    app.newpair_feed.set_callbacks(Callbacks { on_spawn, on_notify, active_count }).await;
}

fn active_sessions_json(app: &AppState) -> Vec<Value> {
    lock(&app.newpair_sessions)
        .iter()
        .map(|(mint, s)| {
            let (candles, trades, last, first, _peak, last_motion) = s.stats();
            json!({
                "mint": mint,
                "token_name": s.token_name,
                "token_symbol": s.token_symbol,
                "timeframe": s.timeframe,
                "status": if s.is_cancelled() { "stopping" } else { "recording" },
                "recording_id": s.rec_id,
                "viewers": s.viewers.load(std::sync::atomic::Ordering::Relaxed),
                "trade_count": trades,
                "last_price": last,
                "first_price": first,
                "change_pct": if first > 0.0 && last > 0.0 { (last - first) / first * 100.0 } else { 0.0 },
                "last_motion_ts": last_motion,
                "candle_count": candles,
            })
        })
        .collect()
}

async fn status(State(app): AppState_) -> Response {
    let mut snap = app.newpair_feed.snapshot().await;
    if let Some(m) = snap.as_object_mut() {
        m.insert("clients_connected".into(), json!(app.newpair_feed_tx.receiver_count()));
        let sessions = active_sessions_json(&app);
        m.insert("active_sessions".into(), json!(sessions.len()));
        m.insert("sessions".into(), Value::Array(sessions));
        let completed: Vec<Value> = lock(&app.newpair_completed).iter().rev().take(50).rev().cloned().collect();
        m.insert("completed".into(), Value::Array(completed));
    }
    ok(snap)
}

async fn config(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let mut safe = b.clone();
    safe.remove("enabled");
    let changed = app.newpair_feed.set_config(&safe);
    ok(json!({"status": "updated", "changed": changed, "snapshot": app.newpair_feed.snapshot().await}))
}

async fn start(State(app): AppState_, body: Option<axum::Json<Map<String, Value>>>) -> Response {
    install_callbacks(&app).await;
    if let Some(axum::Json(b)) = &body {
        let mut safe = b.clone();
        safe.remove("enabled");
        app.newpair_feed.set_config(&safe);
    }
    app.newpair_feed.set_config(&json!({"enabled": true}).as_object().cloned().unwrap_or_default());
    app.newpair_feed.start().await;
    ok(json!({"status": "started", "snapshot": app.newpair_feed.snapshot().await}))
}

async fn stop(State(app): AppState_) -> Response {
    app.newpair_feed.set_config(&json!({"enabled": false}).as_object().cloned().unwrap_or_default());
    app.newpair_feed.stop().await;
    ok(json!({"status": "stopped", "snapshot": app.newpair_feed.snapshot().await}))
}

async fn session_start(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let mint = b.get("mint").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if mint.is_empty() {
        return err(StatusCode::BAD_REQUEST, "mint is required");
    }
    let cfg = app.newpair_feed.config();
    let timeframe = b.get("timeframe").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| cfg.session_timeframe.clone());
    if Timeframe::parse(&timeframe).is_none() {
        return err(StatusCode::BAD_REQUEST, format!("Unknown timeframe: {timeframe}"));
    }
    if !app.newpair_feed.can_spawn(&mint).await {
        return err(StatusCode::CONFLICT, "Session cap reached or mint in cooldown");
    }
    let (real_mint, info, _source) = crate::create::resolve(&app, &mint).await;
    let token_name = info.as_ref().and_then(|i| i["name"].as_str()).unwrap_or("").to_string();
    let token_symbol = info.as_ref().and_then(|i| i["symbol"].as_str()).unwrap_or("").to_string();
    let (session, created) = spawn_session(
        &app,
        NewSessionInit {
            mint: real_mint.clone(),
            token_name,
            token_symbol,
            timeframe: timeframe.clone(),
            token_info: info,
            rec_id: 0,
            no_motion_stop_seconds: if cfg.no_motion_stop_seconds > 0.0 {
                cfg.no_motion_stop_seconds
            } else {
                120.0
            },
            birth_meta: BirthMeta::default(),
            birth_market_cap_sol: 0.0,
        },
    );
    if created {
        app.newpair_feed.note_spawned(&real_mint).await;
    }
    ok(json!({
        "status": if created { "recording" } else { "already_recording" },
        "mint": real_mint,
        "recording_id": session.rec_id,
        "timeframe": timeframe,
    }))
}

async fn session_stop(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let mint = b.get("mint").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let session = lock(&app.newpair_sessions).get(&mint).cloned();
    match session {
        Some(s) if !mint.is_empty() => {
            s.stop("manual_stop");
            ok(json!({"status": "stopping", "mint": mint}))
        }
        _ => err(StatusCode::NOT_FOUND, "No active new-pair session for this mint"),
    }
}

async fn session_stop_all(State(app): AppState_) -> Response {
    let sessions: Vec<_> = lock(&app.newpair_sessions).values().cloned().collect();
    for s in &sessions {
        s.stop("manual_stop");
    }
    ok(json!({"status": "all_stopped", "count": sessions.len()}))
}

async fn list_recordings(State(app): AppState_) -> Response {
    match tokio::task::spawn_blocking({
        let db = app.newpairs.clone();
        move || db.list()
    })
    .await
    {
        Ok(Ok(rows)) => ok(json!(rows)),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn get_recording(State(app): AppState_, Path(id): Path<i64>) -> Response {
    match tokio::task::spawn_blocking({
        let db = app.newpairs.clone();
        move || db.get(id)
    })
    .await
    {
        Ok(Ok(Some(rec))) => ok(json!(rec)),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, "not found"),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn get_candles(State(app): AppState_, Path(id): Path<i64>) -> Response {
    match tokio::task::spawn_blocking({
        let db = app.newpairs.clone();
        move || db.candles(id)
    })
    .await
    {
        Ok(Ok(rows)) => ok(json!(rows)),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn delete_recording(State(app): AppState_, Path(id): Path<i64>) -> Response {
    match tokio::task::spawn_blocking({
        let db = app.newpairs.clone();
        move || db.delete(id)
    })
    .await
    {
        Ok(Ok(())) => ok(json!({"status": "deleted"})),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
struct CleanupQ {
    min_candles: Option<i64>,
}

async fn cleanup(State(app): AppState_, Query(q): Query<CleanupQ>) -> Response {
    cleanup_impl(&app, q.min_candles.unwrap_or(30)).await
}

async fn cleanup_fallback(State(app): AppState_, Query(q): Query<CleanupQ>) -> Response {
    cleanup_impl(&app, q.min_candles.unwrap_or(30)).await
}

async fn cleanup_impl(app: &AppState, min_candles: i64) -> Response {
    match tokio::task::spawn_blocking({
        let db = app.newpairs.clone();
        move || db.cleanup_small(min_candles)
    })
    .await
    {
        Ok(Ok(n)) => ok(json!({"status": "cleaned", "deleted_count": n, "min_candles": min_candles})),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
