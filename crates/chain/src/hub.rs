//! One shared `accountSubscribe` websocket for every account watcher (pool
//! vaults, dev token accounts).  Subscribers get raw account data; the hub
//! reconnects with backoff and re-subscribes everything it holds.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// One account-data notification.
#[derive(Debug, Clone)]
pub struct AccountUpdate {
    pub account: String,
    pub data: Vec<u8>,
}

enum Cmd {
    Subscribe { account: String, id: u64, tx: mpsc::Sender<AccountUpdate> },
    Unsubscribe { account: String, id: u64 },
}

/// Handle to the shared hub.
#[derive(Clone)]
pub struct AccountHub {
    cmd: mpsc::UnboundedSender<Cmd>,
}

/// Drop to unsubscribe.
pub struct Subscription {
    pub rx: mpsc::Receiver<AccountUpdate>,
    account: String,
    id: u64,
    cmd: mpsc::UnboundedSender<Cmd>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.cmd.send(Cmd::Unsubscribe { account: std::mem::take(&mut self.account), id: self.id });
    }
}

static SHARED: OnceLock<AccountHub> = OnceLock::new();
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl AccountHub {
    /// The process-wide hub on [`crate::RPC_WS`] (spawned on first use; must
    /// be called inside a tokio runtime).
    pub fn shared() -> AccountHub {
        SHARED.get_or_init(|| AccountHub::spawn(crate::RPC_WS.to_string())).clone()
    }

    pub fn spawn(url: String) -> AccountHub {
        let (cmd, rx) = mpsc::unbounded_channel();
        tokio::spawn(run(url, rx));
        AccountHub { cmd }
    }

    pub fn subscribe(&self, account: &str) -> Subscription {
        let (tx, rx) = mpsc::channel(256);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.cmd.send(Cmd::Subscribe { account: account.to_string(), id, tx });
        Subscription { rx, account: account.to_string(), id, cmd: self.cmd.clone() }
    }
}

#[derive(Default)]
struct State {
    subs: HashMap<String, Vec<(u64, mpsc::Sender<AccountUpdate>)>>,
    by_sub: HashMap<u64, String>,
    sub_of: HashMap<String, u64>,
    pending: HashMap<u64, String>,
    next_req: u64,
}

impl State {
    fn subscribe_msg(&mut self, account: &str) -> Message {
        self.next_req += 1;
        self.pending.insert(self.next_req, account.to_string());
        let m = json!({"jsonrpc": "2.0", "id": self.next_req, "method": "accountSubscribe",
                       "params": [account, {"encoding": "base64", "commitment": "processed"}]});
        Message::Text(m.to_string().into())
    }
}

async fn run(url: String, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
    let mut st = State { next_req: 100, ..State::default() };
    let mut backoff = 1.0f64;
    loop {
        match tokio_tungstenite::connect_async(url.as_str()).await {
            Ok((ws, _)) => {
                backoff = 1.0;
                tracing::info!("[AccountHub] connected");
                let (mut sink, mut stream) = ws.split();
                st.by_sub.clear();
                st.sub_of.clear();
                st.pending.clear();
                let accounts: Vec<String> = st.subs.keys().cloned().collect();
                for a in accounts {
                    let m = st.subscribe_msg(&a);
                    let _ = sink.send(m).await;
                }
                let mut ping = tokio::time::interval(Duration::from_secs(20));
                loop {
                    tokio::select! {
                        cmd = cmds.recv() => {
                            let Some(cmd) = cmd else { return };
                            if let Some(m) = apply(&mut st, cmd)
                                && sink.send(m).await.is_err() { break; }
                        }
                        msg = stream.next() => {
                            match msg {
                                Some(Ok(Message::Text(t))) => on_message(&mut st, &t),
                                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                                _ => {}
                            }
                        }
                        _ = ping.tick() => {
                            if sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                        }
                    }
                }
                tracing::warn!("[AccountHub] disconnected — reconnecting in {backoff:.0}s");
            }
            Err(e) => tracing::warn!("[AccountHub] connect failed: {e} — retry in {backoff:.0}s"),
        }
        // Keep serving commands while disconnected.
        let until = tokio::time::Instant::now() + Duration::from_secs_f64(backoff);
        loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd { Some(c) => { apply(&mut st, c); } None => return },
                _ = tokio::time::sleep_until(until) => break,
            }
        }
        backoff = (backoff * 2.0).min(30.0);
    }
}

/// Apply a command; returns a frame to send while connected.
fn apply(st: &mut State, cmd: Cmd) -> Option<Message> {
    match cmd {
        Cmd::Subscribe { account, id, tx } => {
            let list = st.subs.entry(account.clone()).or_default();
            list.push((id, tx));
            (list.len() == 1).then(|| st.subscribe_msg(&account))
        }
        Cmd::Unsubscribe { account, id } => {
            let list = st.subs.get_mut(&account)?;
            list.retain(|(i, _)| *i != id);
            if !list.is_empty() {
                return None;
            }
            st.subs.remove(&account);
            let sub = st.sub_of.remove(&account)?;
            st.by_sub.remove(&sub);
            st.next_req += 1;
            let m = json!({"jsonrpc": "2.0", "id": st.next_req, "method": "accountUnsubscribe", "params": [sub]});
            Some(Message::Text(m.to_string().into()))
        }
    }
}

fn on_message(st: &mut State, text: &str) {
    let Ok(msg) = serde_json::from_str::<Value>(text) else { return };
    if let (Some(id), Some(sub)) = (msg.get("id").and_then(Value::as_u64), msg.get("result").and_then(Value::as_u64)) {
        if let Some(account) = st.pending.remove(&id) {
            st.by_sub.insert(sub, account.clone());
            st.sub_of.insert(account, sub);
        }
        return;
    }
    if msg.get("method").and_then(Value::as_str) != Some("accountNotification") {
        return;
    }
    let params = &msg["params"];
    let Some(account) = params["subscription"].as_u64().and_then(|s| st.by_sub.get(&s)).cloned() else { return };
    let Some(data) = crate::accounts::b64_data(&params["result"]["value"]["data"]) else { return };
    if let Some(list) = st.subs.get(&account) {
        for (_, tx) in list {
            // A slow consumer drops updates rather than stalling the hub.
            let _ = tx.try_send(AccountUpdate { account: account.clone(), data: data.clone() });
        }
    }
}
