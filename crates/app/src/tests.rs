//! Router tests: a temp data dir, loopback sockets only, no outside network.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use domain::Candle;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use store::DataPaths;
use tower::ServiceExt;

use crate::state::AppState;

struct Env {
    _dir: tempfile::TempDir,
    app: Arc<AppState>,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let front = dir.path().join("front");
    std::fs::create_dir_all(&front).unwrap();
    std::fs::write(front.join("index.html"), "<!doctype html><title>pump-chart</title>").unwrap();
    let app = AppState::new(DataPaths::in_dir(dir.path().join("data")), front, dir.path().join("results")).unwrap();
    Env { _dir: dir, app }
}

async fn call(app: &Arc<AppState>, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    let req = req.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string()))).unwrap();
    let res = crate::routes::router(Arc::clone(app)).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// A small tape with a pump and a fade, enough for the engines to trade.
fn tape(n: i64) -> Vec<Candle> {
    let t0 = 1_800_000_000;
    (0..n)
        .map(|i| {
            let x = i as f64;
            let px = 1e-7 * (1.0 + 0.02 * x - 0.0001 * x * x + 0.01 * (x * 0.7).sin());
            Candle {
                time: t0 + i,
                open: px * 0.995,
                high: px * 1.01,
                low: px * 0.99,
                close: px,
                volume: 1.0 + (x * 0.3).cos().abs(),
                buy_volume: 0.6,
                sell_volume: 0.4,
                pool_sol: 30.0,
                market_cap_usd: 8_000.0,
            }
        })
        .collect()
}

#[tokio::test]
async fn engine_defaults_cover_both_engines() {
    let e = env();
    let (st, v) = call(&e.app, Method::GET, "/api/engine/defaults", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["default_version"], 2);
    assert!(v["engines"]["1"].as_object().is_some_and(|m| !m.is_empty()));
    assert!(v["engines"]["2"].as_object().is_some_and(|m| !m.is_empty()));
    assert_eq!(v["costs"]["buy_size_sol"], 0.1);
    let (st, _) = call(&e.app, Method::GET, "/api/engine/defaults?version=9", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn recordings_crud_and_backtest() {
    let e = env();
    let id = e.app.recordings.create("MintAAA", "1s", "Alpha", "AAA", Some(1_800_000_000.0)).unwrap();
    e.app.recordings.insert_candles(id, &tape(400)).unwrap();
    e.app.recordings.stop(id).unwrap();

    let (st, v) = call(&e.app, Method::GET, "/api/recordings", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v.as_array().map(Vec::len), Some(1));
    let (_, v) = call(&e.app, Method::GET, &format!("/api/recordings/{id}"), None).await;
    assert_eq!(v["token_symbol"], "AAA");
    let (_, v) = call(&e.app, Method::GET, &format!("/api/recordings/{id}/candles"), None).await;
    assert_eq!(v.as_array().map(Vec::len), Some(400));
    let (st, _) = call(&e.app, Method::GET, "/api/recordings?recordings_db=nope", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let body = json!({"recording_id": id, "engine_version": 1});
    let (st, v) = call(&e.app, Method::POST, "/api/backtest", Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["recording_id"], id);
    let bt = v["backtest_id"].as_i64().unwrap();
    let (st, saved) = call(&e.app, Method::GET, &format!("/api/backtests/{bt}"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(saved["recording_id"], id);
    let (_, list) = call(&e.app, Method::GET, "/api/backtests", None).await;
    assert_eq!(list.as_array().map(Vec::len), Some(1));

    let (st, _) = call(&e.app, Method::POST, "/api/backtest", Some(json!({"recording_id": 999_999}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let body = json!({"recording_ids": [id], "engine_version": 1});
    let (st, v) = call(&e.app, Method::POST, "/api/backtest/batch", Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!((v["total"].as_u64(), v["succeeded"].as_u64()), (Some(1), Some(1)));

    let (st, _) = call(&e.app, Method::DELETE, "/api/backtests", None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(&e.app, Method::DELETE, &format!("/api/recordings/{id}"), None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(&e.app, Method::GET, &format!("/api/recordings/{id}"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn finish_stale_closes_dead_recordings_only() {
    let e = env();
    let old = e.app.recordings.create("MintOld", "1s", "", "", Some(1_000.0)).unwrap();
    let ancient: Vec<Candle> = tape(5).into_iter().map(|c| Candle { time: c.time - 1_000_000_000, ..c }).collect();
    e.app.recordings.insert_candles(old, &ancient).unwrap();
    let live = e.app.recordings.create("MintLive", "1s", "", "", Some(1_000.0)).unwrap();
    crate::state::lock(&e.app.live_recording_ids).insert(live);
    let (st, v) = call(&e.app, Method::POST, "/api/recordings/finish_stale?stale_seconds=60", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["fixed"], json!([old]));
}

#[tokio::test]
async fn key_is_never_returned() {
    let e = env();
    let (_, v) = call(&e.app, Method::GET, "/api/live/private_key", None).await;
    assert_eq!(v["connected"], false);
    let secret = bs58::encode([7u8; 32]).into_string();
    let (st, v) =
        call(&e.app, Method::POST, "/api/live/private_key", Some(json!({"connected": true, "private_key": secret})))
            .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["connected"], true);
    let (_, v) = call(&e.app, Method::GET, "/api/live/private_key", None).await;
    assert_eq!(v["connected"], true);
    assert!(!v.to_string().contains(&secret));
    let (st, _) =
        call(&e.app, Method::POST, "/api/live/private_key", Some(json!({"connected": true, "private_key": "bad"})))
            .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (_, v) = call(&e.app, Method::POST, "/api/live/private_key", Some(json!({"connected": false}))).await;
    assert_eq!(v["connected"], false);
    assert!(e.app.keys.get().is_none());
}

#[tokio::test]
async fn trade_settings_validate_and_persist() {
    let e = env();
    let (st, _) = call(&e.app, Method::POST, "/api/live/trade_settings", Some(json!({"buy_size": -1}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let body = json!({"buy_size": 0.2, "buy_slippage_bps": 3000});
    let (st, v) = call(&e.app, Method::POST, "/api/live/trade_settings", Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["settings"]["buy_size"], 0.2);
    let (_, v) = call(&e.app, Method::GET, "/api/live/trade_settings", None).await;
    assert_eq!(v["settings"]["buy_slippage_bps"], 3000);
    assert_eq!(e.app.settings.buy_size(), Some(0.2));
}

#[tokio::test]
async fn live_and_autofeed_status_when_idle() {
    let e = env();
    let (st, v) = call(&e.app, Method::GET, "/api/live/status", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["count"], 0);
    let (st, _) = call(&e.app, Method::POST, "/api/live/stop", Some(json!({"mint": "nope"}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, v) = call(&e.app, Method::GET, "/api/autofeed/status", None).await;
    assert_eq!(v["spawn_queue_limit"], 4);
    assert_eq!(v["wallet_connected"], false);
    let (st, _) = call(&e.app, Method::POST, "/api/autofeed/start", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, v) =
        call(&e.app, Method::POST, "/api/autofeed/config", Some(json!({"enabled": true, "max_concurrent_feed": 7})))
            .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(e.app.session_cap(), 7);
    let (_, v) = call(&e.app, Method::GET, "/api/autofeed/config", None).await;
    assert_eq!(
        (v["config"]["max_concurrent_feed"].as_i64(), v["defaults"]["max_concurrent_feed"].as_i64()),
        (Some(7), Some(20))
    );
    assert!(!e.app.autofeed.config().enabled);
}

#[tokio::test]
async fn static_index_served_without_cache() {
    let e = env();
    let req = Request::builder().uri("/").body(Body::empty()).unwrap();
    let res = crate::routes::router(Arc::clone(&e.app)).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers()["cache-control"].to_str().unwrap().contains("no-cache"));
}

/// Serve on loopback; return the base ws URL.
async fn serve(app: &Arc<AppState>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = crate::routes::router(Arc::clone(app));
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("ws://{addr}")
}

async fn close_code(url: &str) -> (u16, String) {
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    while let Some(m) = ws.next().await {
        if let Ok(tokio_tungstenite::tungstenite::Message::Close(Some(f))) = m {
            return (u16::from(f.code), f.reason.to_string());
        }
    }
    (0, String::new())
}

#[tokio::test]
async fn newpairs_status_and_recordings() {
    let e = env();
    let (s, v) = call(&e.app, Method::GET, "/api/newpairs/status", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["min_global_fees_sol"], 0.5);
    assert_eq!(v["clients_connected"], 0);
    // Config hot-update (enabled stripped, unknown keys ignored).
    let (s, v) = call(
        &e.app,
        Method::POST,
        "/api/newpairs/config",
        Some(json!({"min_global_fees_sol": 0.25, "enabled": true, "bogus": 1})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["changed"], json!(["min_global_fees_sol"]));
    assert!(!e.app.newpair_feed.config().enabled);
    // Manual session start validation.
    let (s, _) = call(&e.app, Method::POST, "/api/newpairs/session/start", Some(json!({}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(
        &e.app,
        Method::POST,
        "/api/newpairs/session/start",
        Some(json!({"mint": "So11111111111111111111111111111111111111112", "timeframe": "7q"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v) = call(&e.app, Method::GET, "/api/newpairs/recordings", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v.is_array());
    let (s, _) = call(&e.app, Method::GET, "/api/newpairs/recordings/999999", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn live_socket_refusals_are_close_codes() {
    let e = env();
    let base = serve(&e.app).await;
    // No key: accepted, then closed with 4001.
    assert_eq!(close_code(&format!("{base}/ws/live/MintX?timeframe=1s")).await.0, 4001);
    assert_eq!(close_code(&format!("{base}/ws/live/MintX?timeframe=7q")).await.0, 4000);
    // The chart wildcard still refuses reserved segments with 4004.
    assert_eq!(close_code(&format!("{base}/ws/newpairs")).await.0, 4004);
    assert_eq!(close_code(&format!("{base}/ws/live/MintX?attach=1")).await.0, 4004);
    // Key + buy size but the cap is full: 1013 with the reason.
    e.app.keys.set(&bs58::encode([7u8; 32]).into_string()).unwrap();
    let mut m = serde_json::Map::new();
    m.insert("max_concurrent_feed".into(), 1.into());
    e.app.autofeed.set_config(&m).unwrap();
    e.app.counters.pending_spawns.store(1, Ordering::Relaxed);
    let (code, reason) = close_code(&format!("{base}/ws/live/MintX?timeframe=1s&buy_size=0.1")).await;
    assert_eq!(code, 1013);
    assert!(reason.starts_with("At capacity"), "{reason}");
}
