//! Recorder and recordings.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use domain::{CandleAggregator, Timeframe};
use serde_json::{Value, json};

use super::{AppState_, err, ok};
use crate::session::{aggregate, now, price_feed};
use crate::state::{AppState, Recorder, lock};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/recorder/start", post(start))
        .route("/api/recorder/stop", post(stop))
        .route("/api/recorder/status", get(status))
        .route("/api/recordings", get(list))
        .route("/api/recordings/finish_stale", post(finish_stale).delete(finish_stale))
        .route("/api/recordings/cleanup", post(cleanup).delete(cleanup))
        .route("/api/recordings/{id}", get(get_one).delete(delete_one))
        .route("/api/recordings/{id}/candles", get(candles))
}

type Q = Query<HashMap<String, String>>;

fn corpus(app: &AppState, q: &HashMap<String, String>) -> Result<store::RecordingsDb, Response> {
    app.recordings_for(q.get("recordings_db").map(String::as_str)).map_err(|e| err(StatusCode::BAD_REQUEST, e))
}

async fn list(Query(q): Q, State(app): AppState_) -> Response {
    let db = match corpus(&app, &q) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match db.list() {
        Ok(v) => ok(json!(v)),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn get_one(Path(id): Path<i64>, Query(q): Q, State(app): AppState_) -> Response {
    let db = match corpus(&app, &q) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match db.get(id) {
        Ok(Some(r)) => ok(json!(r)),
        Ok(None) => err(StatusCode::NOT_FOUND, "not found"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn candles(Path(id): Path<i64>, Query(q): Q, State(app): AppState_) -> Response {
    let db = match corpus(&app, &q) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match db.candles(id, false) {
        Ok(c) => ok(json!(c)),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn delete_one(Path(id): Path<i64>, State(app): AppState_) -> Response {
    match app.recordings.delete(id) {
        Ok(()) => ok(json!({"status": "deleted"})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn cleanup(Query(q): Q, State(app): AppState_) -> Response {
    let min: i64 = q.get("min_candles").and_then(|v| v.parse().ok()).unwrap_or(100);
    match app.recordings.cleanup_small(min) {
        Ok(n) => ok(json!({"status": "cleaned", "deleted_count": n, "min_candles": min})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// Mark recordings still `recording` with no recent candle as completed
/// (crashed recorders, restarts).  Active recorders and live sessions are
/// skipped; fresh recordings get a grace period.
pub fn finish_stale_now(app: &AppState, stale_seconds: f64) -> Value {
    let t = now();
    let mut fixed = Vec::new();
    let recs = app.recordings.list().unwrap_or_default();
    let active: Vec<i64> =
        lock(&app.recorders).keys().copied().chain(lock(&app.live_recording_ids).iter().copied()).collect();
    for r in recs.iter().filter(|r| r.status == "recording" && !active.contains(&r.id)) {
        if r.started_at > 0.0 && t - r.started_at < stale_seconds.max(30.0) {
            continue;
        }
        let last = app.recordings.candles(r.id, false).ok().and_then(|c| c.last().map(|c| c.time as f64));
        if last.is_none_or(|l| l < t - stale_seconds) && app.recordings.stop(r.id).is_ok() {
            fixed.push(r.id);
        }
    }
    json!({"fixed": fixed, "checked": recs.len(), "stale_seconds": stale_seconds})
}

async fn finish_stale(Query(q): Q, State(app): AppState_) -> Response {
    let secs = q.get("stale_seconds").and_then(|v| v.parse().ok()).unwrap_or(60.0);
    let app2 = Arc::clone(&app);
    match tokio::task::spawn_blocking(move || finish_stale_now(&app2, secs)).await {
        Ok(v) => ok(v),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
struct StartBody {
    #[serde(default)]
    mint: String,
    #[serde(default = "one_s")]
    timeframe: String,
}

fn one_s() -> String {
    "1s".into()
}

async fn start(State(app): AppState_, axum::Json(b): axum::Json<StartBody>) -> Response {
    let input = b.mint.trim().to_string();
    if input.is_empty() {
        return err(StatusCode::BAD_REQUEST, "mint is required");
    }
    let Some(tf) = Timeframe::parse(&b.timeframe) else {
        return err(StatusCode::BAD_REQUEST, format!("Unknown timeframe: {}", b.timeframe));
    };
    if let Some((id, _)) = lock(&app.recorders).iter().find(|(_, r)| r.mint == input && r.timeframe == b.timeframe) {
        return (
            StatusCode::CONFLICT,
            axum::Json(json!({"error": "Already recording this coin on this timeframe", "recording_id": id})),
        )
            .into_response();
    }
    let (mint, info, source) = crate::create::resolve(&app, &input).await;
    let field = |k: &str| info.as_ref().and_then(|i| i[k].as_str()).unwrap_or("").to_string();
    let (name, symbol) = (field("name"), field("symbol"));
    let rec_id = match app.recordings.create(&mint, &b.timeframe, &name, &symbol, None) {
        Ok(id) => id,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    lock(&app.recorders).insert(
        rec_id,
        Recorder {
            mint: mint.clone(),
            token_name: name.clone(),
            token_symbol: symbol.clone(),
            timeframe: b.timeframe.clone(),
            stop: stop_tx,
        },
    );
    tokio::spawn(record(Arc::clone(&app), rec_id, mint.clone(), info, source, b.timeframe.clone(), tf, stop_rx));
    ok(json!({
        "status": "recording", "recording_id": rec_id, "mint": mint,
        "token_name": name, "token_symbol": symbol, "timeframe": b.timeframe,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn record(
    app: Arc<AppState>,
    rec_id: i64,
    mint: String,
    info: Option<Value>,
    source: sources::pumpfun::LiveSource,
    tf_name: String,
    tf: Timeframe,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let pool = (source == sources::pumpfun::LiveSource::SolanaRpc)
        .then(|| info.as_ref().and_then(|i| i["pair_address"].as_str()).map(String::from))
        .flatten();
    let mut devflow = sources::devflow::DevFlow::watch(&mint, pool);
    let mut agg = CandleAggregator::new(tf, 2000);
    let hist =
        tokio::time::timeout(Duration::from_secs(15), sources::pumpfun::historical_candles(&mint, &tf_name, 500))
            .await
            .unwrap_or_default();
    if let Some(last) = hist.last() {
        let _ = app.recordings.insert_candles(rec_id, &hist);
        agg.process(last.close, 0.0, last.time as f64, false, None, 0.0, 0.0);
    }
    let mut rx = price_feed(&mint, info.as_ref(), &source, &tf_name).start();
    loop {
        tokio::select! {
            _ = stop.wait_for(|s| *s) => break,
            ev = devflow.events.recv() => if let Some(ev) = ev {
                let _ = app.recordings.insert_holder_flow(rec_id, &ev);
            },
            t = rx.recv() => {
                let Some(t) = t else { break };
                if !t.synthetic {
                    devflow.observe(&t);
                }
                let u = aggregate(&mut agg, &t);
                let _ = app.recordings.upsert_candle(rec_id, &u.candle);
            }
        }
    }
    let _ = app.recordings.stop(rec_id);
    lock(&app.recorders).remove(&rec_id);
    tracing::info!(rec_id, %mint, "[Recorder] stopped");
}

#[derive(serde::Deserialize)]
struct StopBody {
    recording_id: Option<i64>,
}

async fn stop(State(app): AppState_, body: Option<axum::Json<StopBody>>) -> Response {
    let Some(id) = body.and_then(|b| b.0.recording_id) else {
        return err(StatusCode::BAD_REQUEST, "recording_id required to stop a specific recording");
    };
    let Some(r) = lock(&app.recorders).remove(&id) else {
        return err(StatusCode::NOT_FOUND, "No active recording with that id");
    };
    let _ = r.stop.send(true);
    let _ = app.recordings.update_candle_count(id);
    ok(json!({"status": "stopped", "recording_id": id}))
}

async fn status(State(app): AppState_) -> Response {
    let recs: Vec<(i64, String, String, String, String)> = lock(&app.recorders)
        .iter()
        .map(|(id, r)| (*id, r.mint.clone(), r.token_name.clone(), r.token_symbol.clone(), r.timeframe.clone()))
        .collect();
    if recs.is_empty() {
        return ok(json!({"active": false, "count": 0}));
    }
    let rows: Vec<Value> = recs
        .into_iter()
        .map(|(id, mint, name, symbol, tf)| {
            let count = app.recordings.get(id).ok().flatten().map_or(0, |r| r.candle_count);
            json!({"recording_id": id, "mint": mint, "token_name": name, "token_symbol": symbol, "timeframe": tf, "candle_count": count})
        })
        .collect();
    ok(json!({"active": true, "count": rows.len(), "recordings": rows}))
}
