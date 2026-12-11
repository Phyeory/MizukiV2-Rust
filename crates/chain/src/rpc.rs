//! Failover JSON-RPC over a pool of endpoints.
//!
//! Every call tries each endpoint at most once.  A 429, an HTTP error or a
//! JSON-RPC error puts that endpoint on a growing cooldown.  Indexed
//! methods (signature/account indexes) are special: an empty page from one
//! endpoint is not trusted as "no history" while another endpoint may
//! still answer — `[]` is returned only when every endpoint said so.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::Mutex;

const INDEXED_METHODS: [&str; 4] =
    ["getSignaturesForAddress", "getTokenLargestAccounts", "getProgramAccounts", "getTokenAccountsByOwner"];

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("{method}: every endpoint failed")]
    Failed { method: String },
    #[error("{method}: {message}")]
    Rpc { method: String, message: String },
}

#[derive(Default)]
struct EndpointState {
    last: Option<Instant>,
    fails: u32,
    cooldown_until: Option<Instant>,
}

/// Endpoint rotation with per-endpoint pacing and failure cooldowns.
pub struct EndpointPool {
    endpoints: Vec<String>,
    min_interval: Duration,
    state: Mutex<HashMap<String, EndpointState>>,
}

impl EndpointPool {
    pub fn new(endpoints: &[&str], min_interval: Duration) -> Self {
        EndpointPool {
            endpoints: endpoints.iter().map(|s| s.to_string()).collect(),
            min_interval,
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn len(&self) -> usize {
        self.endpoints.len()
    }

    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    /// Reserve the endpoint that can be used soonest (skipping `exclude`
    /// unless nothing else is left) and the wait before using it.
    async fn acquire(&self, exclude: &[String]) -> (String, Duration) {
        let mut st = self.state.lock().await;
        let now = Instant::now();
        let pool: Vec<&String> = {
            let p: Vec<&String> = self.endpoints.iter().filter(|e| !exclude.contains(e)).collect();
            if p.is_empty() { self.endpoints.iter().collect() } else { p }
        };
        let ready_at = |e: &String, st: &HashMap<String, EndpointState>| {
            let s = st.get(e);
            let paced = s.and_then(|s| s.last).map_or(now, |l| (l + self.min_interval).max(now));
            let cool = s.and_then(|s| s.cooldown_until).unwrap_or(now);
            (cool > now, paced.max(cool))
        };
        // Prefer endpoints out of cooldown; among them the earliest paced slot.
        let pick = pool
            .iter()
            .map(|e| (*e, ready_at(e, &st)))
            .min_by_key(|(_, (cooling, at))| (*cooling, *at))
            .map(|(e, (_, at))| (e.clone(), at));
        let (ep, at) = pick.unwrap_or_else(|| (self.endpoints.first().cloned().unwrap_or_default(), now));
        st.entry(ep.clone()).or_default().last = Some(at);
        (ep, at.saturating_duration_since(now))
    }

    async fn success(&self, ep: &str) {
        let mut st = self.state.lock().await;
        let s = st.entry(ep.to_string()).or_default();
        s.fails = 0;
        s.cooldown_until = None;
    }

    async fn failure(&self, ep: &str) {
        let mut st = self.state.lock().await;
        let s = st.entry(ep.to_string()).or_default();
        s.fails += 1;
        s.cooldown_until = Some(Instant::now() + Duration::from_secs_f64((2.0 * f64::from(s.fails)).min(30.0)));
    }
}

/// JSON-RPC client over an [`EndpointPool`].
#[derive(Clone)]
pub struct RpcClient {
    http: reqwest::Client,
    pool: Arc<EndpointPool>,
    timeout: Duration,
}

impl RpcClient {
    pub fn new(endpoints: &[&str], min_interval: Duration) -> Self {
        RpcClient {
            http: reqwest::Client::builder().user_agent("pump-chart/2").build().unwrap_or_default(),
            pool: Arc::new(EndpointPool::new(endpoints, min_interval)),
            timeout: Duration::from_secs(8),
        }
    }

    /// The default read client (public endpoints, light pacing).
    pub fn public() -> Self {
        Self::new(&crate::READ_RPCS, Duration::from_millis(80))
    }

    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let indexed = INDEXED_METHODS.contains(&method);
        let payload = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut tried = Vec::new();
        let mut empty = false;
        let mut last_error = None;
        for _ in 0..self.pool.len().max(1) {
            let (ep, wait) = self.pool.acquire(&tried).await;
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            tried.push(ep.clone());
            let resp = self.http.post(&ep).json(&payload).timeout(self.timeout).send().await;
            let resp = match resp {
                Ok(r) if r.status().as_u16() == 429 => {
                    self.pool.failure(&ep).await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                Ok(r) if r.status().is_success() => r,
                _ => {
                    self.pool.failure(&ep).await;
                    continue;
                }
            };
            let Ok(body) = resp.json::<Value>().await else {
                self.pool.failure(&ep).await;
                continue;
            };
            if let Some(err) = body.get("error") {
                self.pool.failure(&ep).await;
                last_error = Some(err.to_string());
                continue;
            }
            let result = body.get("result").cloned().unwrap_or(Value::Null);
            self.pool.success(&ep).await;
            if indexed && result.as_array().is_some_and(Vec::is_empty) {
                empty = true;
                continue;
            }
            return Ok(result);
        }
        if empty {
            return Ok(Value::Array(Vec::new()));
        }
        match last_error {
            Some(message) => Err(RpcError::Rpc { method: method.into(), message }),
            None => Err(RpcError::Failed { method: method.into() }),
        }
    }

    /// `getAccountInfo` → raw data (None when the account does not exist).
    pub async fn account(&self, address: &str) -> Result<Option<Vec<u8>>, RpcError> {
        let r =
            self.call("getAccountInfo", json!([address, {"encoding": "base64", "commitment": "processed"}])).await?;
        Ok(r.get("value").filter(|v| !v.is_null()).and_then(|v| crate::accounts::b64_data(&v["data"])))
    }

    /// `getMultipleAccounts` → raw data per address.
    pub async fn accounts(&self, addresses: &[String]) -> Result<Vec<Option<Vec<u8>>>, RpcError> {
        let r = self
            .call("getMultipleAccounts", json!([addresses, {"encoding": "base64", "commitment": "processed"}]))
            .await?;
        let vals = r.get("value").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(vals.iter().map(|v| v.get("data").and_then(crate::accounts::b64_data)).collect())
    }
}
