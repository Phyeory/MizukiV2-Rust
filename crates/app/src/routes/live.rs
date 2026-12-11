//! Live-trading control and reporting.
//!
//! `GET /api/live/private_key` reports only whether a key is set and its
//! public key; the secret is never returned.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use domain::numeric::py_round;
use live::{LiveSettings, SettingsStore};
use serde_json::{Map, Value, json};

use super::{AppState_, err, ok};
use crate::session::LiveSession;
use crate::state::{AppState, lock};

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/live/status", get(status))
        .route("/api/live/history", get(history))
        .route("/api/portfolio", get(portfolio))
        .route("/api/live/stop", post(stop))
        .route("/api/live/stop_all", post(stop_all))
        .route("/api/live/private_key", get(key_status).post(set_key))
        .route("/api/live/trade_settings", get(get_settings).post(set_settings))
        .route("/api/live/buy_size", post(set_buy_size))
}

fn sessions(app: &AppState) -> Vec<Arc<LiveSession>> {
    lock(&app.sessions).values().cloned().collect()
}

/// Hot-apply settings to `targets` (every engine of each fleet; the buy
/// size is split across the fleet so its total matches the input).
pub fn apply_settings(p: &LiveSettings, targets: &[Arc<LiveSession>]) -> usize {
    for s in targets {
        let n = s.traders.len().max(1) as f64;
        for t in &s.traders {
            let mut ts = t.settings();
            if let Some(v) = p.buy_size {
                ts.buy_size_sol = v / n;
            }
            if let Some(v) = p.buy_slippage_bps {
                ts.buy_slippage_bps = u32::try_from(v).unwrap_or(ts.buy_slippage_bps);
            }
            if let Some(v) = p.sell_slippage_bps {
                ts.slippage_bps = u32::try_from(v).unwrap_or(ts.slippage_bps);
            }
            if let Some(v) = p.priority_fee_microlamports {
                ts.priority_fee = u64::try_from(v).unwrap_or(ts.priority_fee);
            }
            t.set_settings(ts);
        }
    }
    targets.len()
}

const SUM_KEYS: [&str; 6] =
    ["total_pnl_sol", "winning_trades", "losing_trades", "total_trades", "total_cash_pnl_sol", "total_fees_sol"];

async fn status(State(app): AppState_) -> Response {
    let mut seen: HashSet<String> = HashSet::new();
    let mut sums = [0.0f64; 7];
    let mut add = |st: &Value| {
        for (i, k) in SUM_KEYS.iter().enumerate() {
            sums[i] += st[*k].as_f64().unwrap_or(0.0);
        }
        sums[6] += st["total_rent_sol"].as_f64().unwrap_or(0.0);
    };
    for c in lock(&app.completed).iter() {
        if let Some(m) = c["mint"].as_str() {
            seen.insert(m.to_string());
        }
        add(&c["stats"]);
    }
    let mut unrealized = 0.0;
    let mut traders = Vec::new();
    for s in sessions(&app) {
        let t = s.primary();
        let st = t.stats_json();
        seen.insert(s.mint.clone());
        add(&st);
        let (cur, last) = t.position();
        if let Some(c) = cur.as_ref().filter(|c| last > 0.0 && c.entry_price > 0.0) {
            unrealized += (last - c.entry_price) / c.entry_price * c.size_sol;
        }
        traders.push(json!({
            "mint": s.mint, "token_name": s.token_name, "token_symbol": s.token_symbol,
            "timeframe": s.timeframe, "engine_version": s.engine_version(),
            "status": if s.is_cancelled() { "stopping" } else { "running" },
            "recording_id": s.rec_id, "viewers": s.viewers.load(std::sync::atomic::Ordering::Relaxed),
            "stats": st, "current_trade": cur, "trade_count": t.trade_count(),
        }));
    }
    let [pnl, wins, losses, total, cash, fees, rent] = sums;
    let win_rate = if total > 0.0 { wins / total * 100.0 } else { 0.0 };
    let events = lock(&app.trade_events).clone();
    ok(json!({
        "traders": traders,
        "count": traders.len(),
        "session_summary": {
            "total_pnl_sol": py_round(pnl, 6), "unrealized_pnl_sol": py_round(unrealized, 6),
            "winning_trades": wins as u64, "losing_trades": losses as u64, "total_trades": total as u64,
            "win_rate": py_round(win_rate, 2), "tokens_traded": seen.len(),
            "total_cash_pnl_sol": py_round(cash, 6), "total_fees_sol": py_round(fees, 6), "total_rent_sol": py_round(rent, 6),
            "wallet_delta_sol": py_round(cash - fees - rent, 6), "wallet_delta_ex_rent_sol": py_round(cash - fees, 6),
        },
        "trades": events,
    }))
}

#[derive(serde::Deserialize)]
struct LimitQ {
    limit: Option<usize>,
}

async fn history(Query(q): Query<LimitQ>, State(app): AppState_) -> Response {
    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    let root = app.log_root.clone();
    let sessions =
        tokio::task::spawn_blocking(move || live::journal::load_sessions(&root, limit)).await.unwrap_or_default();
    ok(json!({"count": sessions.len(), "sessions": sessions}))
}

async fn wallet_balance(pubkey: &str) -> Option<f64> {
    let rpc = chain::RpcClient::public().with_timeout(Duration::from_secs(3));
    let v = rpc.call("getBalance", json!([pubkey, {"commitment": "confirmed"}])).await.ok()?;
    v["value"].as_u64().or_else(|| v["result"]["value"].as_u64()).map(|l| l as f64 / 1e9)
}

async fn portfolio(State(app): AppState_) -> Response {
    let active: Vec<Arc<LiveSession>> = sessions(&app).into_iter().filter(|s| !s.is_cancelled()).collect();
    let (pubkey, sol) = match active.first() {
        Some(s) => (s.primary().wallet.clone(), Some(s.primary().cached_sol_balance())),
        None => match app.keys.pubkey() {
            Some(pk) => {
                let bal = wallet_balance(&pk).await;
                (pk, bal)
            }
            None => (String::new(), None),
        },
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut positions = Vec::new();
    let mut unrealized = 0.0;
    for s in sessions(&app) {
        seen.insert(s.mint.clone());
        let (Some(c), last) = s.primary().position() else { continue };
        let (mut upnl, mut upct) = (0.0, 0.0);
        if last > 0.0 && c.entry_price > 0.0 {
            upct = (last - c.entry_price) / c.entry_price * 100.0;
            upnl = upct / 100.0 * c.size_sol;
        }
        unrealized += upnl;
        positions.push(json!({
            "mint": s.mint, "token_name": s.token_name, "token_symbol": s.token_symbol,
            "size_sol": c.size_sol, "size_tokens": c.size_tokens, "entry_price": c.entry_price, "last_price": last,
            "unrealized_pnl_sol": upnl, "unrealized_pnl_pct": upct, "entry_time": c.entry_time, "entry_reason": c.entry_reason,
        }));
    }
    let mut closed: Vec<Value> = Vec::new();
    let mut sigs: HashSet<String> = HashSet::new();
    let mut add = |item: Value| {
        let sig = item["tx_hash"].as_str().unwrap_or("").to_string();
        if !sig.is_empty() && !sigs.insert(sig) {
            return;
        }
        closed.push(item);
    };
    for ev in lock(&app.trade_events).iter().filter(|e| e["action"] == "SELL") {
        add(json!({
            "mint": ev["mint"], "token_symbol": ev["token_symbol"], "ts": ev["timestamp"], "pnl_sol": ev["pnl_sol"],
            "pnl_pct": ev["pnl_pct"], "cash_pnl_sol": ev.get("cash_pnl_sol").unwrap_or(&ev["pnl_sol"]), "tx_hash": ev["tx_hash"],
        }));
    }
    let root = app.log_root.clone();
    let ledger =
        tokio::task::spawn_blocking(move || live::journal::load_sessions(&root, 100)).await.unwrap_or_default();
    for sess in &ledger {
        let mint = sess["token_mint"].as_str().unwrap_or("").to_string();
        seen.insert(mint.clone());
        for t in sess["trades"].as_array().into_iter().flatten() {
            let ts = if t["exit_time"].is_null() { &t["event_ts"] } else { &t["exit_time"] };
            add(json!({
                "mint": t["token_mint"].as_str().filter(|m| !m.is_empty()).unwrap_or(&mint), "token_symbol": "", "ts": ts,
                "entry_price": t["entry_price"], "exit_price": t["exit_price"],
                "pnl_sol": t["pnl_sol"].as_f64().unwrap_or(0.0), "pnl_pct": t["pnl_pct"].as_f64().unwrap_or(0.0),
                "cash_pnl_sol": t.get("cash_pnl_sol").unwrap_or(&t["pnl_sol"]),
                "exit_reason": t["exit_reason"], "tx_hash": t["tx_hash_sell"].as_str().unwrap_or(""),
            }));
        }
    }
    let ts = |v: &Value| v["ts"].as_f64().unwrap_or(0.0);
    closed.sort_by(|a, b| ts(b).total_cmp(&ts(a)));
    let pnl = |v: &Value| v["pnl_sol"].as_f64().unwrap_or(0.0);
    let realized: f64 = closed.iter().map(pnl).sum();
    let realized_cash: f64 = closed.iter().map(|v| v["cash_pnl_sol"].as_f64().unwrap_or_else(|| pnl(v))).sum();
    let winning = closed.iter().filter(|v| pnl(v) > 0.0).count();
    let n = closed.len();
    let mut curve = Vec::new();
    let mut cum = 0.0;
    for t in closed.iter().rev() {
        cum += pnl(t);
        if ts(t) > 0.0 {
            curve.push(json!({"time": ts(t) as i64, "value": py_round(cum, 6)}));
        }
    }
    ok(json!({
        "wallet": {"pubkey": pubkey, "connected": !pubkey.is_empty(), "sol_balance": sol},
        "positions": positions,
        "trades": closed,
        "summary": {
            "realized_pnl_sol": py_round(realized, 6), "unrealized_pnl_sol": py_round(unrealized, 6),
            "total_pnl_sol": py_round(realized + unrealized, 6), "realized_cash_pnl_sol": py_round(realized_cash, 6),
            "winning_trades": winning, "losing_trades": n - winning, "total_trades": n,
            "win_rate": py_round(if n > 0 { winning as f64 / n as f64 * 100.0 } else { 0.0 }, 2),
            "tokens_traded": seen.len(),
        },
        "equity_curve": curve,
    }))
}

async fn stop(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let mint = b.get("mint").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let s = lock(&app.sessions).get(&mint).cloned();
    match s.filter(|_| !mint.is_empty()) {
        Some(s) => {
            s.stop("manual_stop");
            ok(json!({"status": "stopping", "mint": mint}))
        }
        None => err(StatusCode::NOT_FOUND, "No active trader for this mint"),
    }
}

async fn stop_all(State(app): AppState_) -> Response {
    let all = sessions(&app);
    for s in &all {
        s.stop("manual_stop");
    }
    ok(json!({"status": "all_stopped", "count": all.len()}))
}

async fn key_status(State(app): AppState_) -> Response {
    let pk = app.keys.pubkey();
    ok(
        json!({"connected": pk.is_some(), "pubkey": pk.unwrap_or_default(), "autofeed_running": app.autofeed.is_running()}),
    )
}

/// Set (`{connected: true, private_key}`), re-affirm (`{connected: true}`)
/// or clear (`{connected: false}`) the backend wallet key.  Clearing also
/// stops the autofeed.
async fn set_key(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let connected = b.get("connected").and_then(Value::as_bool).unwrap_or(false);
    let pk = b.get("private_key").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if !connected || (pk.is_empty() && app.keys.get().is_none()) {
        app.keys.clear();
        disable_autofeed(&app).await;
        return ok(json!({"connected": false, "autofeed_running": false}));
    }
    let pubkey = if pk.is_empty() {
        app.keys.pubkey().unwrap_or_default()
    } else {
        match app.keys.set(&pk) {
            Ok(p) => p,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("Invalid private key: {e}")),
        }
    };
    ok(json!({"connected": true, "pubkey": pubkey, "autofeed_running": app.autofeed.is_running()}))
}

pub async fn disable_autofeed(app: &AppState) {
    let mut m = Map::new();
    m.insert("enabled".into(), false.into());
    let _ = app.autofeed.set_config(&m);
    app.autofeed.stop().await;
}

async fn get_settings(State(app): AppState_) -> Response {
    let d = live::TradeSettings::default();
    ok(json!({
        "settings": app.settings.get(),
        "defaults": {
            "buy_slippage_bps": d.buy_slippage_bps, "sell_slippage_bps": d.slippage_bps,
            "priority_fee_microlamports": d.priority_fee,
        },
    }))
}

async fn set_settings(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let patch = match SettingsStore::validate(&b) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let settings = app.settings.update(&patch);
    let n = apply_settings(&patch, &sessions(&app));
    tracing::info!("[LIVE] trade settings set from dashboard ({n} active session(s) synced)");
    ok(json!({"status": "updated", "settings": settings, "sessions_synced": n}))
}

/// Legacy buy-size-only endpoint (delegates to the settings store).
async fn set_buy_size(State(app): AppState_, axum::Json(b): axum::Json<Map<String, Value>>) -> Response {
    let mut m = Map::new();
    m.insert("buy_size".into(), b.get("buy_size").cloned().unwrap_or(Value::Null));
    let patch = match SettingsStore::validate(&m) {
        Ok(p) if p.buy_size.is_some() => p,
        _ => return err(StatusCode::BAD_REQUEST, "buy_size must be a positive number of SOL"),
    };
    app.settings.update(&patch);
    let n = apply_settings(&patch, &sessions(&app));
    ok(json!({"status": "updated", "buy_size": patch.buy_size, "sessions_synced": n}))
}
