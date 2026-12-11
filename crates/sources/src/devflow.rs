//! Chain-derived holder flow: the token creator's (dev's) buys and sells.
//!
//! The dev wallet is the PumpSwap pool's `coin_creator`; its token account
//! is watched over the shared account-subscription websocket and balance
//! changes become events.  Dev trades seen on the session's own trade feed
//! (PumpPortal carries the signer) are classified too.  The old third-party wallet
//! registry/poller is retired; only the `dev` tag remains.

use std::collections::VecDeque;
use std::time::Duration;

use chain::RpcClient;
use chain::accounts;
use chain::hub::AccountHub;
use domain::{HolderFlowEvent, Trade, TxType};
use serde_json::json;
use tokio::sync::mpsc;

const RESOLVE_RETRY: Duration = Duration::from_secs(30);
const RECENT_WINDOW_S: i64 = 60;
/// Sells at or above this USD size are logged.
pub const MIN_SELL_USD: f64 = 100.0;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Per-mint watcher.  Feed every session print to [`DevFlow::observe`];
/// events arrive on [`DevFlow::events`].
pub struct DevFlow {
    mint: String,
    dev: tokio::sync::watch::Receiver<String>,
    last_price: std::sync::Arc<std::sync::Mutex<f64>>,
    recent: VecDeque<HolderFlowEvent>,
    seen_tx: std::collections::HashSet<String>,
    out: mpsc::Sender<HolderFlowEvent>,
    pub events: mpsc::Receiver<HolderFlowEvent>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for DevFlow {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl DevFlow {
    /// Start watching (`pool`: the PumpSwap pair address, if known).
    pub fn watch(mint: &str, pool: Option<String>) -> DevFlow {
        let (out, events) = mpsc::channel(500);
        let (dev_tx, dev) = tokio::sync::watch::channel(String::new());
        let last_price = std::sync::Arc::new(std::sync::Mutex::new(0.0));
        let task = tokio::spawn(ata_loop(mint.to_string(), pool, dev_tx, last_price.clone(), out.clone()));
        DevFlow {
            mint: mint.to_string(),
            dev,
            last_price,
            recent: VecDeque::new(),
            seen_tx: Default::default(),
            out,
            events,
            task,
        }
    }

    pub fn mint(&self) -> &str {
        &self.mint
    }

    pub fn dev_wallet(&self) -> String {
        self.dev.borrow().clone()
    }

    /// Classify a feed print (dev trades only).
    pub fn observe(&mut self, t: &Trade) {
        if t.price > 0.0
            && let Ok(mut p) = self.last_price.lock()
        {
            *p = t.price;
        }
        let side = match t.tx_type {
            TxType::Buy => "buy",
            TxType::Sell => "sell",
            TxType::Update => return,
        };
        let dev = self.dev_wallet();
        if dev.is_empty() || t.trader != dev {
            return;
        }
        if !t.tx_hash.is_empty() && !self.seen_tx.insert(t.tx_hash.clone()) {
            return;
        }
        let ts = t.timestamp as i64;
        if self.recent.iter().rev().take_while(|e| (e.time - ts).abs() <= 5).any(|e| e.side == side) {
            return;
        }
        let ev = HolderFlowEvent {
            time: ts,
            wallet: dev,
            tag: "dev".into(),
            side: side.into(),
            amount_usd: t.sol_amount * crate::solusd::last().max(0.0),
            amount_sol: t.sol_amount,
            tx_hash: t.tx_hash.clone(),
        };
        self.recent.push_back(ev.clone());
        let cutoff = now() as i64 - RECENT_WINDOW_S;
        while self.recent.front().is_some_and(|e| e.time < cutoff) {
            self.recent.pop_front();
        }
        let _ = self.out.try_send(ev);
    }
}

async fn ata_loop(
    mint: String,
    pool: Option<String>,
    dev_tx: tokio::sync::watch::Sender<String>,
    last_price: std::sync::Arc<std::sync::Mutex<f64>>,
    out: mpsc::Sender<HolderFlowEvent>,
) {
    let rpc = RpcClient::public();
    let short = &mint[..mint.len().min(8)];
    // 1. dev wallet = pool coin_creator
    let dev = loop {
        let Some(pool) = pool.as_deref() else {
            tracing::info!("[DevFlow] {short}… no pool address — feed-only dev classification");
            return;
        };
        if let Ok(Some(d)) = rpc.account(pool).await
            && let Some(p) = accounts::decode_pool(&d)
        {
            break p.coin_creator.to_string();
        }
        tokio::time::sleep(RESOLVE_RETRY).await;
    };
    tracing::info!("[DevFlow] {short}… dev wallet {}…", &dev[..8.min(dev.len())]);
    let _ = dev_tx.send(dev.clone());
    // 2. dev token account
    let (ata, mut prev) = loop {
        let r = rpc
            .call(
                "getTokenAccountsByOwner",
                json!([dev, {"mint": mint}, {"encoding": "base64", "commitment": "processed"}]),
            )
            .await;
        let first = r.ok().and_then(|v| v["value"].as_array().and_then(|a| a.first().cloned()));
        if let Some(acc) = first {
            let addr = acc["pubkey"].as_str().unwrap_or_default().to_string();
            if !addr.is_empty() {
                let initial = accounts::b64_data(&acc["account"]["data"]).and_then(|d| accounts::token_amount(&d));
                break (addr, initial);
            }
        }
        tokio::time::sleep(RESOLVE_RETRY).await;
    };
    // 3. balance changes → events
    let mut sub = AccountHub::shared().subscribe(&ata);
    while let Some(u) = sub.rx.recv().await {
        let Some(amount) = accounts::token_amount(&u.data) else { continue };
        let before = prev.replace(amount);
        let Some(before) = before.filter(|b| *b != amount) else { continue };
        let delta = i128::from(amount) - i128::from(before);
        let tokens = delta.unsigned_abs() as f64 / 1e6;
        let price = last_price.lock().map_or(0.0, |p| *p);
        let sol = if price > 0.0 { tokens * price } else { 0.0 };
        let ev = HolderFlowEvent {
            time: now() as i64,
            wallet: dev.clone(),
            tag: "dev".into(),
            side: (if delta > 0 { "buy" } else { "sell" }).into(),
            amount_usd: sol * crate::solusd::last(),
            amount_sol: sol,
            tx_hash: String::new(),
        };
        if ev.side == "sell" && ev.amount_usd >= MIN_SELL_USD {
            tracing::info!("[DevFlow] SELL {short}… ${:.2}", ev.amount_usd);
        }
        if out.send(ev).await.is_err() {
            return;
        }
    }
}
