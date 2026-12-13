//! PumpPortal websocket: one shared connection for every bonding-curve
//! trade subscriber, plus a standalone migration stream.
//!
//! Curve prints are priced on the executable basis: once a mint's PumpSwap
//! pool resolves with a virtual quote credit `V`, prints at or after the
//! pool's creation use `(vSol + V) / vTokens` and the market cap is scaled
//! by the same wedge.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use domain::{Trade, TxType};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use store::basis::PoolResolution;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::{f, s};

pub const WS_URL: &str = "wss://pumpportal.fun/api/data";
/// Re-resolve cadence while a mint's pool basis is still unknown.
const VQ_POLL: Duration = Duration::from_secs(120);

/// Normalise a PumpPortal trade message (`None` when unpriceable).
pub fn normalise(msg: &Value, vq: Option<&PoolResolution>) -> Option<Trade> {
    let ts = match f(msg.get("timestamp").unwrap_or(&msg["tradeCreatedAt"])) {
        0.0 => now(),
        t if t > 1e12 => t / 1000.0,
        t => t,
    };
    let (v_sol, v_tok) = (f(&msg["vSolInBondingCurve"]), f(&msg["vTokensInBondingCurve"]));
    let sol_raw = f(msg.get("solAmount").unwrap_or(&msg["sol_amount"]));
    let tok_raw = f(msg.get("tokenAmount").unwrap_or(&msg["token_amount"]));
    let mut wedge = 1.0;
    let price = if v_sol > 0.0 && v_tok > 0.0 {
        let mut sol_term = v_sol / 1e9;
        if let Some(r) = vq.filter(|r| r.v_sol != 0.0)
            && r.pair_created_at.is_none_or(|c| ts >= c - 1.0)
        {
            sol_term += r.v_sol;
            wedge = sol_term / (v_sol / 1e9);
        }
        sol_term / (v_tok / 1e6)
    } else {
        let (sol, tok) = (sol_raw / 1e9, tok_raw / 1e6);
        if tok <= 0.0 || sol <= 0.0 {
            return None;
        }
        sol / tok
    };
    let mcap = f(&msg["marketCapSol"]);
    let tx_type = match msg["txType"].as_str().unwrap_or("buy") {
        "sell" => TxType::Sell,
        "buy" => TxType::Buy,
        _ => TxType::Update,
    };
    Some(Trade {
        mint: s(&msg["mint"]),
        tx_type,
        sol_amount: sol_raw / 1e9,
        token_amount: tok_raw / 1e6,
        price,
        timestamp: ts,
        trader: s(&msg["traderPublicKey"]),
        tx_hash: s(&msg["signature"]),
        market_cap_sol: if mcap > 0.0 { mcap * wedge } else { price * 1e9 },
        market_cap_usd: 0.0,
        synthetic: false,
        pool_sol: if v_sol > 0.0 { v_sol / 1e9 } else { 0.0 },
    })
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

enum Cmd {
    Register { mint: String, id: u64, tx: mpsc::Sender<Trade> },
    Unregister { mint: String, id: u64 },
    Basis { mint: String, res: Option<PoolResolution> },
}

/// Handle to the shared trade hub.
#[derive(Clone)]
pub struct TradeHub {
    cmd: mpsc::UnboundedSender<Cmd>,
}

/// Drop to unsubscribe.
pub struct TradeStream {
    pub rx: mpsc::Receiver<Trade>,
    mint: String,
    id: u64,
    cmd: mpsc::UnboundedSender<Cmd>,
}

impl Drop for TradeStream {
    fn drop(&mut self) {
        let _ = self.cmd.send(Cmd::Unregister { mint: std::mem::take(&mut self.mint), id: self.id });
    }
}

static HUB: OnceLock<TradeHub> = OnceLock::new();
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl TradeHub {
    pub fn shared() -> TradeHub {
        HUB.get_or_init(|| {
            let (cmd, rx) = mpsc::unbounded_channel();
            tokio::spawn(run(rx, cmd.clone()));
            TradeHub { cmd }
        })
        .clone()
    }

    pub fn subscribe(&self, mint: &str) -> TradeStream {
        let (tx, rx) = mpsc::channel(512);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.cmd.send(Cmd::Register { mint: mint.to_string(), id, tx });
        TradeStream { rx, mint: mint.to_string(), id, cmd: self.cmd.clone() }
    }
}

#[derive(Default)]
struct HubState {
    subs: HashMap<String, Vec<(u64, mpsc::Sender<Trade>)>>,
    basis: HashMap<String, Option<PoolResolution>>,
    refresh: HashMap<String, tokio::task::JoinHandle<()>>,
}

impl HubState {
    /// Keep re-resolving the pool basis until it is positive or nobody
    /// listens any more.
    fn schedule_refresh(&mut self, mint: &str, me: &mpsc::UnboundedSender<Cmd>) {
        if self.basis.get(mint).is_some_and(|b| b.as_ref().is_some_and(|r| r.v_sol != 0.0)) {
            return;
        }
        if self.refresh.get(mint).is_some_and(|h| !h.is_finished()) {
            return;
        }
        let (mint_owned, me) = (mint.to_string(), me.clone());
        let task = tokio::spawn(async move {
            loop {
                let res = crate::vr::resolve(&mint_owned, true).await;
                let done = res.as_ref().is_some_and(|r| r.v_sol != 0.0);
                if me.send(Cmd::Basis { mint: mint_owned.clone(), res }).is_err() || done {
                    return;
                }
                tokio::time::sleep(VQ_POLL).await;
            }
        });
        self.refresh.insert(mint.to_string(), task);
    }

    fn cancel_refresh(&mut self, mint: &str) {
        if let Some(h) = self.refresh.remove(mint) {
            h.abort();
        }
    }
}

fn frame(method: &str, keys: &[String]) -> Message {
    Message::Text(json!({"method": method, "keys": keys}).to_string().into())
}

async fn run(mut cmds: mpsc::UnboundedReceiver<Cmd>, me: mpsc::UnboundedSender<Cmd>) {
    let mut st = HubState::default();
    let mut backoff = 0.1f64;
    loop {
        match tokio_tungstenite::connect_async(WS_URL).await {
            Ok((ws, _)) => {
                backoff = 0.1;
                tracing::info!("[PumpHub] connected");
                let (mut sink, mut stream) = ws.split();
                let all: Vec<String> = st.subs.keys().cloned().collect();
                if !all.is_empty() {
                    let _ = sink.send(frame("subscribeTokenTrade", &all)).await;
                    let _ = sink.send(frame("subscribeMigration", &all)).await;
                    all.iter().for_each(|m| st.schedule_refresh(m, &me));
                }
                let mut ping = tokio::time::interval(Duration::from_secs(20));
                loop {
                    tokio::select! {
                        cmd = cmds.recv() => {
                            let Some(cmd) = cmd else { return };
                            if let Some(m) = apply(&mut st, cmd, &me)
                                && sink.send(m).await.is_err() { break; }
                        }
                        msg = stream.next() => match msg {
                            Some(Ok(Message::Text(t))) => on_message(&mut st, &t, &me),
                            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                            _ => {}
                        },
                        _ = ping.tick() => {
                            if sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                        }
                    }
                }
                tracing::warn!("[PumpHub] disconnected — reconnecting in {backoff:.1}s");
            }
            Err(e) => tracing::warn!("[PumpHub] connect failed: {e}"),
        }
        let until = tokio::time::Instant::now() + Duration::from_secs_f64(backoff);
        loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd { Some(c) => { apply(&mut st, c, &me); } None => return },
                _ = tokio::time::sleep_until(until) => break,
            }
        }
        backoff = (backoff * 2.0).min(30.0);
    }
}

fn apply(st: &mut HubState, cmd: Cmd, me: &mpsc::UnboundedSender<Cmd>) -> Option<Message> {
    match cmd {
        Cmd::Register { mint, id, tx } => {
            let list = st.subs.entry(mint.clone()).or_default();
            list.push((id, tx));
            let first = list.len() == 1;
            st.schedule_refresh(&mint, me);
            first.then(|| frame("subscribeTokenTrade", &[mint]))
        }
        Cmd::Unregister { mint, id } => {
            let list = st.subs.get_mut(&mint)?;
            list.retain(|(i, _)| *i != id);
            if !list.is_empty() {
                return None;
            }
            st.subs.remove(&mint);
            st.cancel_refresh(&mint);
            Some(frame("unsubscribeTokenTrade", &[mint]))
        }
        Cmd::Basis { mint, res } => {
            if let Some(r) = res.as_ref().filter(|r| r.v_sol != 0.0) {
                tracing::info!(
                    "[PumpHub] {}… pumpswap V={:.4} SOL — effective basis",
                    &mint[..mint.len().min(8)],
                    r.v_sol
                );
            }
            st.basis.insert(mint, res);
            None
        }
    }
}

fn on_message(st: &mut HubState, text: &str, me: &mpsc::UnboundedSender<Cmd>) {
    let Ok(msg) = serde_json::from_str::<Value>(text) else { return };
    let mint = s(&msg["mint"]);
    if msg.get("txType").is_some() {
        let basis = st.basis.get(&mint).cloned().flatten();
        let Some(trade) = normalise(&msg, basis.as_ref()) else { return };
        if let Some(list) = st.subs.get(&mint) {
            for (_, tx) in list {
                let _ = tx.try_send(trade.clone());
            }
        }
    } else if !mint.is_empty() && st.subs.contains_key(&mint) {
        // Migration / lifecycle: the pool basis may have changed.
        tracing::info!("[PumpHub] lifecycle event for {}… — re-resolving pool basis", &mint[..mint.len().min(8)]);
        st.basis.remove(&mint);
        st.cancel_refresh(&mint);
        st.schedule_refresh(&mint, me);
    }
}

/// A newborn token creation (`subscribeNewToken`), normalised fields.
#[derive(Debug, Clone, serde::Serialize)]
pub struct NewToken {
    pub mint: String,
    pub name: String,
    pub symbol: String,
    pub twitter: String,
    pub telegram: String,
    pub website: String,
    pub uri: String,
    pub sol_amount: f64,
    pub initial_buy: f64,
    pub market_cap_sol: f64,
    pub v_sol_in_bonding_curve: f64,
    pub v_tokens_in_bonding_curve: f64,
    pub creator: String,
    pub bonding_curve_key: String,
    pub timestamp: f64,
}

/// Normalise a raw `subscribeNewToken` message (old `NewPairsStream` shapes).
pub fn normalise_new_token(msg: &Value) -> Option<NewToken> {
    let mint = s(&msg["mint"]);
    if mint.is_empty() {
        return None;
    }
    let ts_raw = f(msg.get("timestamp").unwrap_or(&msg["blockTime"]));
    let ts = if ts_raw > 0.0 {
        if ts_raw > 1e12 { ts_raw / 1000.0 } else { ts_raw }
    } else {
        now()
    };
    Some(NewToken {
        mint,
        name: s(&msg["name"]),
        symbol: s(&msg["symbol"]),
        twitter: s(&msg["twitter"]),
        telegram: s(&msg["telegram"]),
        website: s(&msg["website"]),
        uri: s(&msg["uri"]),
        sol_amount: f(&msg["solAmount"]),
        initial_buy: f(&msg["initialBuy"]),
        market_cap_sol: f(&msg["marketCapSol"]),
        v_sol_in_bonding_curve: f(&msg["vSolInBondingCurve"]),
        v_tokens_in_bonding_curve: f(&msg["vTokensInBondingCurve"]),
        creator: {
            let trader = s(&msg["traderPublicKey"]);
            if trader.is_empty() { s(&msg["creator"]) } else { trader }
        },
        bonding_curve_key: s(&msg["bondingCurveKey"]),
        timestamp: ts,
    })
}

/// Every new-token birth, on its own connection (reconnects forever;
/// ends when the receiver is dropped).
pub fn new_tokens() -> mpsc::Receiver<NewToken> {
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        let mut backoff = 1.0f64;
        while !tx.is_closed() {
            if let Ok((ws, _)) = tokio_tungstenite::connect_async(WS_URL).await {
                backoff = 1.0;
                tracing::info!("[NewPairsStream] connected — subscribed to new token events");
                let (mut sink, mut stream) = ws.split();
                let sub = Message::Text(json!({"method": "subscribeNewToken"}).to_string().into());
                if sink.send(sub).await.is_ok() {
                    while let Some(Ok(m)) = stream.next().await {
                        let Message::Text(t) = m else { continue };
                        let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                        if !v.is_object() || v.get("mint").is_none() {
                            continue;
                        }
                        let Some(ev) = normalise_new_token(&v) else { continue };
                        if tx.send(ev).await.is_err() {
                            return;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
            backoff = (backoff * 2.0).min(30.0);
        }
    });
    rx
}

/// A curve graduation seen on the migration channel.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Migration {
    pub mint: String,
    pub pool: String,
    pub signature: String,
    pub tx_type: String,
    pub timestamp: f64,
}

/// Every migration, on its own connection (reconnects forever; ends when
/// the receiver is dropped).
pub fn migrations() -> mpsc::Receiver<Migration> {
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        let mut backoff = 1.0f64;
        while !tx.is_closed() {
            if let Ok((ws, _)) = tokio_tungstenite::connect_async(WS_URL).await {
                backoff = 1.0;
                let (mut sink, mut stream) = ws.split();
                let sub = Message::Text(json!({"method": "subscribeMigration"}).to_string().into());
                if sink.send(sub).await.is_ok() {
                    while let Some(Ok(m)) = stream.next().await {
                        let Message::Text(t) = m else { continue };
                        let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                        let mint = s(&v["mint"]).trim().to_string();
                        if mint.is_empty() {
                            continue;
                        }
                        let ts = f(&v["timestamp"]);
                        let ev = Migration {
                            mint,
                            pool: s(&v["pool"]),
                            signature: s(&v["signature"]),
                            tx_type: s(&v["txType"]),
                            timestamp: if ts != 0.0 { ts } else { now() },
                        };
                        if tx.send(ev).await.is_err() {
                            return;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
            backoff = (backoff * 2.0).min(30.0);
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_basis_after_graduation() {
        let msg = json!({"mint": "M", "txType": "buy", "timestamp": 2_000_000, "vSolInBondingCurve": 40e9,
                         "vTokensInBondingCurve": 1e15, "solAmount": 1e9, "tokenAmount": 2.5e13, "marketCapSol": 40.0});
        let raw = normalise(&msg, None).unwrap_or_default();
        assert_eq!(raw.price, 40.0 / 1e9);
        let r = PoolResolution { pool_address: "P".into(), v_sol: 10.0, pair_created_at: Some(1_000_000.0) };
        let eff = normalise(&msg, Some(&r)).unwrap_or_default();
        assert_eq!(eff.price, 50.0 / 1e9);
        assert_eq!(eff.market_cap_sol, 40.0 * 50.0 / 40.0);
        assert_eq!((eff.tx_type, eff.sol_amount, eff.pool_sol), (TxType::Buy, 1.0, 40.0));
        let early = PoolResolution { pair_created_at: Some(3_000_000.0), ..r };
        assert_eq!(normalise(&msg, Some(&early)).unwrap_or_default().price, 40.0 / 1e9);
    }
}
