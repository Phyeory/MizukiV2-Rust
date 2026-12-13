//! WebSocket endpoints.  Every socket is accepted first and refused with a
//! close code (4000 bad timeframe, 4001 no key / buy size, 1013 at the
//! session cap, 1011 creation failed) so browsers see the reason.
//!
//! * `/ws/{mint}` — paper chart: candles + a forward-tested engine.
//! * `/ws/live/{mint}` — attach to (or start) the mint's live session;
//!   `attach=1` only attaches (4004 when none is running).
//! * `/ws/autofeed` — autofeed candidates and session starts.
//!
//! The live socket takes no private key: the backend key is set through
//! `POST /api/live/private_key` and never travels in a URL.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::Response;
use domain::{Candle, CandleAggregator, Timeframe};
use serde_json::{Value, json};
use simulate::{Action, Costs, ForwardTester};
use tokio::sync::broadcast;

use crate::create::{self, CreateReq, Outcome, Refused};
use crate::session::{aggregate, candle_frame, price_feed};
use crate::state::AppState;

type Params = Query<HashMap<String, String>>;

async fn send(ws: &mut WebSocket, v: &Value) -> bool {
    ws.send(Message::Text(v.to_string().into())).await.is_ok()
}

async fn close(mut ws: WebSocket, code: u16, reason: &str) {
    let _ = ws.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
}

fn param<T: std::str::FromStr>(q: &HashMap<String, String>, k: &str) -> Option<T> {
    q.get(k).and_then(|v| v.trim().parse().ok())
}

pub async fn chart(
    ws: WebSocketUpgrade,
    Path(mint): Path<String>,
    Query(q): Params,
    State(app): State<Arc<AppState>>,
) -> Response {
    ws.on_upgrade(move |socket| async move {
        match mint.as_str() {
            "autofeed" => autofeed_socket(socket, app).await,
            "live" | "newpairs" => close(socket, 4004, &format!("Use /ws/{mint} dedicated endpoint")).await,
            _ => paper_socket(socket, app, mint, q).await,
        }
    })
}

pub async fn autofeed(ws: WebSocketUpgrade, State(app): State<Arc<AppState>>) -> Response {
    ws.on_upgrade(move |socket| autofeed_socket(socket, app))
}

/// Forward-tested chart over completed candles: the same 4-state expansion
/// the backtester and live trader use.
struct Paper {
    ft: ForwardTester,
}

impl Paper {
    fn candle(&mut self, c: &Candle) -> Value {
        let mut first = None;
        for s in c.states() {
            if let Some(o) = self.ft.update(&s) {
                first.get_or_insert(o);
            }
        }
        let step = self.ft.last_step.clone().unwrap_or_default();
        let mut f = live::book::frame(&step, &self.ft.engine.snapshot());
        if let Some(m) = f.as_object_mut() {
            m.insert(
                "trade_action".into(),
                json!(first.as_ref().map(|o| if o.action == Action::Buy { "buy" } else { "exit" })),
            );
            m.insert("trade_label".into(), json!(first.as_ref().map_or("", |o| o.label.as_str())));
            m.insert("balance".into(), json!(domain::numeric::py_round(self.ft.balance, 6)));
            m.insert("stats".into(), serde_json::to_value(&self.ft.stats).unwrap_or_default());
            m.insert("current_trade".into(), serde_json::to_value(&self.ft.current).unwrap_or_default());
        }
        f
    }
}

async fn paper_socket(mut ws: WebSocket, app: Arc<AppState>, input: String, q: HashMap<String, String>) {
    let tf_name = q.get("timeframe").cloned().unwrap_or_else(|| "1s".into());
    let Some(tf) = Timeframe::parse(&tf_name) else { return close(ws, 4000, "Unknown timeframe").await };
    let params: domain::ParamMap = q.get("params").and_then(|p| serde_json::from_str(p).ok()).unwrap_or_default();
    let version = engines::parse_version(q.get("engine_version").map(|v| json!(v)).as_ref()).unwrap_or(1);
    let costs = Costs {
        buy_size_sol: param(&q, "buy_size").unwrap_or(0.1),
        slippage_pct: param(&q, "slippage_pct").unwrap_or(1.0),
        priority_fee: param(&q, "priority_fee").unwrap_or(0.0001),
        bribe_fee: param(&q, "bribe_fee").unwrap_or(0.0),
        ..Costs::default()
    };
    let Ok(engine) = engines::create(version, &params) else { return close(ws, 4000, "Unknown engine_version").await };
    let mut paper = Paper { ft: ForwardTester::new(engine, costs) };
    let (mint, info, source) = create::resolve(&app, &input).await;
    match &info {
        Some(i) => {
            send(&mut ws, &json!({"type": "token_info", "data": i})).await;
        }
        None => {
            if let Some(i) = sources::pumpfun::token_info(&mint).await {
                send(&mut ws, &json!({"type": "token_info", "data": i})).await;
            }
        }
    }
    let mut agg = CandleAggregator::new(tf, 2000);
    let hist =
        tokio::time::timeout(Duration::from_secs(15), sources::pumpfun::historical_candles(&mint, &tf_name, 500))
            .await
            .unwrap_or_default();
    if let Some(last) = hist.last() {
        let strategy: Vec<Value> = hist.iter().map(|c| paper.candle(c)).collect();
        send(&mut ws, &json!({"type": "historical", "candles": hist, "strategy": strategy})).await;
        agg.process(last.close, 0.0, last.time as f64, false, None, 0.0, 0.0);
    } else {
        send(&mut ws, &json!({"type": "error", "message": "No historical data found. Waiting for live trades…"})).await;
    }

    let mut rx = price_feed(&mint, info.as_ref(), &source, &tf_name).start();
    let mut fell_back = matches!(source, sources::pumpfun::LiveSource::Pumpportal);
    let mut got = false;
    let mut last_sent: Option<f64> = None;
    let mut last_result = Value::Null;
    let mut ping = tokio::time::interval(Duration::from_secs(15));
    ping.tick().await;
    loop {
        tokio::select! {
            msg = ws.recv() => match msg {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
            _ = ping.tick() => if !send(&mut ws, &json!({"type": "ping"})).await { break },
            t = rx.recv() => {
                let Some(t) = t else {
                    if !got && !fell_back {
                        fell_back = true;
                        rx = sources::feeds::PriceFeed::PumpPortal { mint: mint.clone() }.start();
                        continue;
                    }
                    break;
                };
                got = true;
                let u = aggregate(&mut agg, &t);
                if let Some(closed) = u.closed.as_ref() {
                    last_result = paper.candle(closed);
                }
                if last_sent == Some(u.candle.close) && !u.is_new {
                    continue;
                }
                last_sent = Some(u.candle.close);
                if !send(&mut ws, &candle_frame(&u.candle, u.is_new, &t, &last_result)).await {
                    break;
                }
            }
        }
    }
    let _ = ws.send(Message::Close(Some(CloseFrame { code: 1000, reason: "Session stopped".into() }))).await;
}

pub async fn live(
    ws: WebSocketUpgrade,
    Path(mint): Path<String>,
    Query(q): Params,
    State(app): State<Arc<AppState>>,
) -> Response {
    ws.on_upgrade(move |socket| live_socket(socket, app, mint, q))
}

async fn live_socket(mut ws: WebSocket, app: Arc<AppState>, input: String, q: HashMap<String, String>) {
    let tf = q.get("timeframe").cloned().unwrap_or_else(|| "1s".into());
    if Timeframe::parse(&tf).is_none() {
        return close(ws, 4000, "Unknown timeframe").await;
    }
    // Viewers re-attaching (reconnects, page reloads) must never start a
    // fresh session for a mint whose session has ended.
    let attach_only = q.get("attach").is_some_and(|v| v == "1" || v == "true");
    if attach_only && app.active_session(&input).is_none() {
        return close(ws, 4004, "No running session for this mint").await;
    }
    let mut req = CreateReq::new(&input);
    req.timeframe = tf;
    req.buy_size = param(&q, "buy_size").or_else(|| app.settings.buy_size());
    req.sell_slippage_bps = param(&q, "sell_slippage_bps").or_else(|| param(&q, "slippage_bps"));
    req.buy_slippage_bps = param(&q, "buy_slippage_bps");
    req.priority_fee = param(&q, "priority_fee_microlamports");
    req.skip_sim = q.get("skip_sim").is_none_or(|v| !matches!(v.as_str(), "false" | "0"));
    req.params = q.get("params").and_then(|p| serde_json::from_str(p).ok()).unwrap_or_default();
    req.engine_version = param(&q, "engine_version").unwrap_or(2);
    req.engine_versions = q
        .get("engine_versions")
        .map(|s| s.split(',').filter_map(|v| v.trim().parse().ok()).collect())
        .unwrap_or_default();
    if let Some(s) = app.active_session(&input) {
        req.resolved = Some((s.token_info.clone(), s.source));
    }
    let (session, created) = match create::get_or_create(&app, req).await {
        Outcome::Existing(s) => (s, false),
        Outcome::Created(s) => (s, true),
        Outcome::Refused(Refused::AtCapacity(cap)) => {
            let why = format!(
                "At capacity: {cap} live session(s) already running — raise 'Max Concurrent Feeds' to start more"
            );
            return close(ws, 1013, &why).await;
        }
        Outcome::Refused(Refused::Failed(_)) => return close(ws, 1011, "Session creation failed").await,
        Outcome::Refused(_) => {
            return close(
                ws,
                4001,
                "Session requires a connected wallet key and a valid buy_size from the dashboard input field",
            )
            .await;
        }
    };
    let mut rx = session.subscribe();
    session.viewers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    attach(&mut ws, &app, &session, created, &mut rx).await;
    session.viewers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
}

async fn attach(
    ws: &mut WebSocket,
    app: &AppState,
    session: &Arc<crate::session::LiveSession>,
    created: bool,
    rx: &mut broadcast::Receiver<String>,
) {
    if session.is_cancelled() {
        send(ws, &json!({"type": "session_ended", "reason": session.stop_reason()})).await;
        return;
    }
    if let Some(i) = &session.token_info {
        send(ws, &json!({"type": "token_info", "data": i})).await;
    }
    send(
        ws,
        &json!({
            "type": "session_info", "real_mint": session.mint, "token_name": session.token_name,
            "token_symbol": session.token_symbol, "timeframe": session.timeframe,
            "engine_version": session.engine_version(), "engine_versions": session.engine_versions,
            "recording_id": session.rec_id, "created": created, "calibration": session.calibration,
        }),
    )
    .await;
    let (candles, strategy) = if created {
        let mut warmed = session.warmed.subscribe();
        let _ = tokio::time::timeout(Duration::from_secs(45), warmed.wait_for(|w| *w)).await;
        session.warmup()
    } else {
        (
            app.recordings.candles(session.rec_id, false).unwrap_or_default(),
            session.last_strategy().into_iter().collect(),
        )
    };
    if !candles.is_empty() {
        send(ws, &json!({"type": "historical", "candles": candles, "strategy": strategy})).await;
    }
    loop {
        tokio::select! {
            msg = tokio::time::timeout(Duration::from_secs(30), rx.recv()) => match msg {
                Err(_) => if !send(ws, &json!({"type": "ping"})).await { return },
                Ok(Ok(text)) => if ws.send(Message::Text(text.into())).await.is_err() { return },
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => return,
            },
            msg = ws.recv() => match msg {
                Some(Ok(Message::Text(t))) => command(app, session, &t).await,
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                _ => {}
            },
        }
    }
}

/// Viewer commands: `update_config` (hot settings) and `manual_trade`.
async fn command(app: &AppState, session: &Arc<crate::session::LiveSession>, text: &str) {
    let Ok(msg) = serde_json::from_str::<Value>(text) else { return };
    match msg["type"].as_str() {
        Some("update_config") => {
            let mut patch = serde_json::Map::new();
            if let Some(v) = msg["buy_size"].as_f64().filter(|v| *v > 0.0) {
                patch.insert("buy_size".into(), v.into());
            }
            let sell =
                if msg.get("sell_slippage_bps").is_some() { &msg["sell_slippage_bps"] } else { &msg["slippage_bps"] };
            if !sell.is_null() {
                patch.insert("sell_slippage_bps".into(), sell.clone());
            }
            for k in ["buy_slippage_bps", "priority_fee_microlamports"] {
                if !msg[k].is_null() {
                    patch.insert(k.into(), msg[k].clone());
                }
            }
            if let Ok(p) = live::SettingsStore::validate(&patch) {
                crate::routes::live::apply_settings(&p, std::slice::from_ref(session));
            }
            let _ = app;
        }
        Some("manual_trade") => {
            let t = Arc::clone(session.primary());
            match msg["action"].as_str() {
                Some("buy") => {
                    t.force_buy().await;
                }
                Some("sell") => {
                    t.force_sell().await;
                }
                _ => {}
            }
        }
        _ => {}
    }
}

pub async fn newpairs_feed(
    ws: WebSocketUpgrade,
    State(app): State<Arc<AppState>>,
) -> Response {
    ws.on_upgrade(move |socket| newpairs_feed_socket(socket, app))
}

async fn newpairs_feed_socket(mut ws: WebSocket, app: Arc<AppState>) {
    let mut rx = app.newpair_feed_tx.subscribe();
    let snap = app.newpair_feed.snapshot().await;
    send(&mut ws, &json!({"type": "newpairs_status", "data": snap})).await;
    for c in app.newpair_feed.recent(5).await {
        send(
            &mut ws,
            &json!({"type": "newpair_candidate", "candidate": c, "timestamp": crate::newpairs_session::now()}),
        )
        .await;
    }
    loop {
        tokio::select! {
            m = tokio::time::timeout(Duration::from_secs(30), rx.recv()) => match m {
                Err(_) => if !send(&mut ws, &json!({"type": "ping"})).await { return },
                Ok(Ok(text)) => if ws.send(Message::Text(text.into())).await.is_err() { return },
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => return,
            },
            m = ws.recv() => match m {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                _ => {}
            },
        }
    }
}

pub async fn newpairs_session(
    ws: WebSocketUpgrade,
    Path(mint): Path<String>,
    Query(q): Params,
    State(app): State<Arc<AppState>>,
) -> Response {
    ws.on_upgrade(move |socket| newpairs_session_socket(socket, app, mint, q))
}

async fn newpairs_session_socket(
    mut ws: WebSocket,
    app: Arc<AppState>,
    input: String,
    q: HashMap<String, String>,
) {
    let tf = q.get("timeframe").cloned().unwrap_or_else(|| "1s".into());
    if Timeframe::parse(&tf).is_none() {
        return close(ws, 4000, "Unknown timeframe").await;
    }
    let existing = crate::state::lock(&app.newpair_sessions).get(&input).cloned().filter(|s| !s.is_cancelled());
    let (session, created) = match existing {
        Some(s) => (s, false),
        None => {
            let (real_mint, info, _src) = crate::create::resolve(&app, &input).await;
            if !app.newpair_feed.can_spawn(&real_mint).await {
                return close(ws, 4009, "Session cap reached or mint in cooldown").await;
            }
            let cfg = app.newpair_feed.config();
            let token_name = info.as_ref().and_then(|i| i["name"].as_str()).unwrap_or("").to_string();
            let token_symbol = info.as_ref().and_then(|i| i["symbol"].as_str()).unwrap_or("").to_string();
            let (s, created) = crate::newpairs_session::spawn_session(
                &app,
                crate::newpairs_session::NewSessionInit {
                    mint: real_mint.clone(),
                    token_name,
                    token_symbol,
                    timeframe: tf.clone(),
                    token_info: info,
                    rec_id: 0,
                    no_motion_stop_seconds: if cfg.no_motion_stop_seconds > 0.0 {
                        cfg.no_motion_stop_seconds
                    } else {
                        120.0
                    },
                    birth_meta: store::BirthMeta::default(),
                    birth_market_cap_sol: 0.0,
                },
            );
            if created {
                app.newpair_feed.note_spawned(&real_mint).await;
            }
            (s, created)
        }
    };
    if session.rec_id < 0 {
        return close(ws, 4001, "Failed to create session").await;
    }
    let mut rx = session.subscribe();
    session.viewers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if session.is_cancelled() {
        send(&mut ws, &json!({"type": "session_ended", "reason": session.stop_reason()})).await;
        session.viewers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    if let Some(i) = &session.token_info {
        send(&mut ws, &json!({"type": "token_info", "data": i})).await;
    }
    send(
        &mut ws,
        &json!({
            "type": "session_info", "real_mint": session.mint, "token_name": session.token_name,
            "token_symbol": session.token_symbol, "timeframe": session.timeframe,
            "recording_id": session.rec_id, "no_motion_stop_seconds": session.no_motion_stop_seconds,
            "created": created,
        }),
    )
    .await;
    let candles = app.newpairs.candles(session.rec_id).unwrap_or_default();
    if !candles.is_empty() {
        send(&mut ws, &json!({"type": "historical", "candles": candles, "strategy": []})).await;
    }
    loop {
        tokio::select! {
            m = tokio::time::timeout(Duration::from_secs(30), rx.recv()) => match m {
                Err(_) => if !send(&mut ws, &json!({"type": "ping"})).await { break },
                Ok(Ok(text)) => if ws.send(Message::Text(text.into())).await.is_err() { break },
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
            },
            m = ws.recv() => match m {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
    session.viewers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
}

async fn autofeed_socket(mut ws: WebSocket, app: Arc<AppState>) {
    let mut rx = app.autofeed_tx.subscribe();
    let snap = app.autofeed.snapshot();
    send(&mut ws, &json!({"type": "autofeed_status", "data": snap})).await;
    let recent = snap["recent_candidates"].as_array().cloned().unwrap_or_default();
    for c in recent.iter().rev().take(5).rev() {
        send(&mut ws, &json!({"type": "autofeed_candidate", "candidate": c, "timestamp": crate::session::now()})).await;
    }
    loop {
        tokio::select! {
            m = tokio::time::timeout(Duration::from_secs(30), rx.recv()) => match m {
                Err(_) => if !send(&mut ws, &json!({"type": "ping"})).await { return },
                Ok(Ok(text)) => if ws.send(Message::Text(text.into())).await.is_err() { return },
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => return,
            },
            m = ws.recv() => match m {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                _ => {}
            },
        }
    }
}
