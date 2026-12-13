//! Backtests: single runs (full chart series persisted), batches (rayon)
//! and the saved-run store.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, post};
use backtest::BacktestError;
use backtest::run::{Context, Options, Persist, Window, run_batch, run_one, select};
use serde_json::{Map, Value, json};
use simulate::{Costs, ExecMode};

use super::{AppState_, err, ok};
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/backtest", post(run))
        .route("/api/backtest/batch", post(batch))
        .route("/api/backtests", get(list).delete(delete_all))
        .route("/api/backtests/{id}", get(get_one).delete(delete_one))
        .route("/api/backtests/batch/{batch_id}", delete(delete_batch))
}

fn f(b: &Map<String, Value>, k: &str, d: f64) -> f64 {
    b.get(k).and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(d)
}

/// Request body → context + options (the original field names).
fn options(app: &AppState, b: &Map<String, Value>, persist: Persist) -> Result<(Context, Options), Response> {
    let db = b.get("recordings_db").or_else(|| b.get("dataset")).and_then(Value::as_str);
    let corpus = store::RecordingsCorpus::parse(db).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let version = engines::parse_version(b.get("engine_version")).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let ctx = Context::new(&app.paths, corpus, Some(app.results_dir.clone()));
    let opts = Options {
        version,
        params: b.get("engine_params").and_then(Value::as_object).cloned().unwrap_or_default(),
        costs: Costs {
            starting_balance: f(b, "starting_balance", 1.0),
            buy_size_sol: f(b, "buy_size_sol", 0.1),
            priority_fee: f(b, "priority_fee", 0.0001),
            bribe_fee: f(b, "bribe_fee", 0.0),
            slippage_pct: f(b, "slippage_pct", 1.0),
            ..Costs::default()
        },
        entry_latency_seconds: f(b, "entry_latency_seconds", 0.0),
        exit_latency_seconds: f(b, "exit_latency_seconds", 0.0),
        exec_mode: match b.get("exec_model").and_then(Value::as_str) {
            Some("legacy") => ExecMode::Legacy,
            Some("latency") => ExecMode::Latency,
            _ => ExecMode::Instant,
        },
        persist,
        ..Options::default()
    };
    Ok((ctx, opts))
}

async fn run(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let Some(id) = b.get("recording_id").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
    else {
        return err(StatusCode::BAD_REQUEST, "recording_id is required");
    };
    let (ctx, opts) = match options(&app, &b, Persist::Full) {
        Ok(x) => x,
        Err(r) => return r,
    };
    // Calibration may fetch chain history, which needs the runtime handle.
    match tokio::task::spawn_blocking(move || run_one(&ctx, id, &opts)).await {
        Ok(Ok(s)) => ok(json!(s)),
        Ok(Err(e @ (BacktestError::NotFound(_) | BacktestError::NoCandles(_)))) => err(StatusCode::NOT_FOUND, e),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn batch(State(app): AppState_, body: Option<axum::Json<Map<String, Value>>>) -> Response {
    let b = body.map(|j| j.0).unwrap_or_default();
    let (ctx, mut opts) = match options(&app, &b, Persist::Summary) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let batch_id = (crate::session::now() * 1000.0).floor().to_string();
    opts.batch_id = Some(batch_id.clone());
    let ids: Option<Vec<i64>> =
        b.get("recording_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect());
    let truthy =
        |k: &str| b.get(k).is_some_and(|v| v.as_bool().unwrap_or(false) || v.as_f64().is_some_and(|x| x != 0.0));
    let days = f(&b, "last_days", 0.0);
    let window = if truthy("last_night") {
        Window::LastNight
    } else if truthy("last_12h") {
        Window::LastDays(0.5)
    } else if days > 0.0 {
        Window::LastDays(days)
    } else {
        Window::All
    };
    let res = tokio::task::spawn_blocking(move || -> Result<Value, BacktestError> {
        let recs = select(&ctx, window, ids.as_deref())?;
        let items = run_batch(&ctx, &recs, &opts, 0);
        let results: Vec<Value> = items
            .into_iter()
            .map(|r| match r {
                Ok(s) => json!(s),
                Err((id, e)) => json!({"error": e, "recording_id": id}),
            })
            .collect();
        let failed = results.iter().filter(|r| r.get("error").is_some()).count();
        Ok(json!({
            "batch_id": batch_id, "total": results.len(), "succeeded": results.len() - failed,
            "failed": failed, "results": results,
        }))
    })
    .await;
    match res {
        Ok(Ok(v)) => ok(v),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(serde::Deserialize)]
struct ListQ {
    market_type: Option<String>,
}

async fn list(Query(q): Query<ListQ>, State(app): AppState_) -> Response {
    match app.backtests.list() {
        Ok(rows) => {
            let rows: Vec<Value> = rows
                .into_iter()
                .map(|r| json!(r))
                .filter(|r| q.market_type.as_deref().is_none_or(|m| r["market_type"].as_str().unwrap_or("spot") == m))
                .collect();
            ok(json!(rows))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn get_one(Path(id): Path<i64>, State(app): AppState_) -> Response {
    match app.backtests.get(id) {
        Ok(Some(v)) => ok(v),
        Ok(None) => err(StatusCode::NOT_FOUND, "not found"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn delete_one(Path(id): Path<i64>, State(app): AppState_) -> Response {
    match app.backtests.delete(id) {
        Ok(()) => ok(json!({"status": "deleted"})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn delete_all(State(app): AppState_) -> Response {
    match app.backtests.delete_all() {
        Ok(()) => ok(json!({"status": "deleted_all"})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn delete_batch(Path(batch_id): Path<String>, State(app): AppState_) -> Response {
    match app.backtests.delete_batch(&batch_id) {
        Ok(()) => ok(json!({"status": "deleted"})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
