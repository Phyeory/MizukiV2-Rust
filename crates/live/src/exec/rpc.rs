//! Multi-endpoint Solana RPC for the hot path: reads try the fastest
//! endpoint first and fan out on failure; transactions broadcast to every
//! endpoint at once.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::future::join_all;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};

pub const SOLANA_RPCS: [&str; 3] = [
    "https://solana-rpc.publicnode.com",
    "https://api.mainnet-beta.solana.com",
    "https://api.tatum.io/v3/blockchain/node/solana-mainnet",
];

pub struct Rpcs {
    http: reqwest::Client,
    urls: Vec<String>,
    fast: AtomicUsize,
}

impl Rpcs {
    pub fn new(http: reqwest::Client, urls: &[&str]) -> Self {
        Rpcs { http, urls: urls.iter().map(|s| s.to_string()).collect(), fast: AtomicUsize::new(0) }
    }

    async fn post(&self, url: &str, payload: &Value, timeout: Duration) -> Option<Value> {
        let r = self.http.post(url).json(payload).timeout(timeout).send().await.ok()?;
        if !r.status().is_success() {
            return None;
        }
        let v: Value = r.json().await.ok()?;
        v.get("error").is_none().then_some(v)
    }

    /// Ask the fastest endpoint, then all others in parallel; the first
    /// `extract`ed value wins (and becomes the new fastest).
    pub async fn first_wins<T>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        extract: impl Fn(&Value) -> Option<T>,
    ) -> Option<T> {
        let payload = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let fast = self.fast.load(Ordering::Relaxed).min(self.urls.len().saturating_sub(1));
        if let Some(v) = self.post(&self.urls[fast], &payload, timeout).await.and_then(|v| extract(&v)) {
            return Some(v);
        }
        let others: Vec<usize> = (0..self.urls.len()).filter(|i| *i != fast).collect();
        let results = join_all(others.iter().map(|&i| self.post(&self.urls[i], &payload, timeout))).await;
        for (i, r) in others.into_iter().zip(results) {
            if let Some(v) = r.as_ref().and_then(&extract) {
                self.fast.store(i, Ordering::Relaxed);
                return Some(v);
            }
        }
        None
    }

    /// `sendTransaction` to every endpoint (skip preflight, no retries);
    /// returns the first accepted signature within 2.5 s.
    pub async fn broadcast(&self, signed_b64: &str) -> Result<String, String> {
        let payload = json!({
            "jsonrpc": "2.0", "id": 1, "method": "sendTransaction",
            "params": [signed_b64, {"encoding": "base64", "skipPreflight": true, "preflightCommitment": "processed", "maxRetries": 0}],
        });
        let mut pending: FuturesUnordered<_> = self
            .urls
            .iter()
            .map(|u| {
                let payload = &payload;
                async move {
                    let r = self.http.post(u).json(payload).timeout(Duration::from_secs(2)).send().await;
                    match r {
                        Ok(r) => match r.json::<Value>().await {
                            Ok(v) if v.get("error").is_some() => {
                                Err(v["error"].to_string().chars().take(200).collect())
                            }
                            Ok(v) => v["result"].as_str().map(String::from).ok_or_else(|| "no result".to_string()),
                            Err(e) => Err(format!("{u}: {e}")),
                        },
                        Err(e) => Err(format!("{u}: {e}")),
                    }
                }
            })
            .collect();
        let mut errors = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        while let Ok(Some(r)) = tokio::time::timeout_at(deadline, pending.next()).await {
            match r {
                Ok(sig) if !sig.is_empty() => return Ok(sig),
                Ok(_) => {}
                Err(e) => errors.push(e),
            }
        }
        Err(if errors.is_empty() { "all timed out".into() } else { errors.join("; ") })
    }

    pub async fn signature_status(&self, sig: &str) -> Option<Value> {
        self.first_wins(
            "getSignatureStatuses",
            json!([[sig], {"searchTransactionHistory": false}]),
            Duration::from_millis(1200),
            |d| d["result"]["value"][0].as_object().map(|_| d["result"]["value"][0].clone()),
        )
        .await
    }

    pub async fn transaction(&self, sig: &str) -> Option<Value> {
        self.first_wins(
            "getTransaction",
            json!([sig, {"encoding": "jsonParsed", "maxSupportedTransactionVersion": 0, "commitment": "confirmed"}]),
            Duration::from_secs(2),
            |d| d["result"].as_object().filter(|o| !o.is_empty()).map(|_| d["result"].clone()),
        )
        .await
    }

    pub async fn sol_balance(&self, wallet: &str, timeout: Duration) -> Option<f64> {
        self.first_wins("getBalance", json!([wallet, {"commitment": "processed"}]), timeout, |d| {
            d["result"]["value"].as_u64().map(|l| l as f64 / 1e9)
        })
        .await
    }

    pub async fn latest_blockhash(&self) -> Option<(String, Option<u64>)> {
        self.first_wins("getLatestBlockhash", json!([{"commitment": "processed"}]), Duration::from_millis(1200), |d| {
            let v = &d["result"]["value"];
            v["blockhash"].as_str().map(|b| (b.to_string(), v["lastValidBlockHeight"].as_u64()))
        })
        .await
    }

    pub async fn block_height(&self) -> Option<u64> {
        self.first_wins("getBlockHeight", json!([{"commitment": "processed"}]), Duration::from_millis(1200), |d| {
            d["result"].as_u64()
        })
        .await
    }

    pub async fn recent_signatures(&self, wallet: &str, limit: u32) -> Option<Vec<Value>> {
        self.first_wins(
            "getSignaturesForAddress",
            json!([wallet, {"limit": limit, "commitment": "confirmed"}]),
            Duration::from_secs(2),
            |d| d["result"].as_array().filter(|a| !a.is_empty()).cloned(),
        )
        .await
    }

    /// Token balance (raw units, decimals) of `mint` held by `wallet`: the
    /// largest positive read across endpoints.  An empty answer from one
    /// endpoint is corroborated by the others before trusting it.
    pub async fn token_balance(&self, wallet: &str, mint: &str, commitment: &str) -> Option<(u64, u8)> {
        let payload = json!({
            "jsonrpc": "2.0", "id": 1, "method": "getTokenAccountsByOwner",
            "params": [wallet, {"mint": mint}, {"encoding": "jsonParsed", "commitment": commitment}],
        });
        let reads = join_all(self.urls.iter().map(|u| {
            let payload = &payload;
            async move {
                let v = tokio::time::timeout(
                    Duration::from_millis(2300),
                    self.post(u, payload, Duration::from_millis(1500)),
                )
                .await
                .ok()
                .flatten()?;
                let accounts = v["result"]["value"].as_array()?;
                let Some(first) = accounts.first() else { return Some((0u64, None)) };
                let amt = &first["account"]["data"]["parsed"]["info"]["tokenAmount"];
                let raw = amt["amount"].as_str()?.parse::<u64>().ok()?;
                Some((raw, amt["decimals"].as_u64().and_then(|d| u8::try_from(d).ok())))
            }
        }))
        .await;
        let best = reads.iter().flatten().filter(|(a, _)| *a > 0).max_by_key(|(a, _)| *a);
        if let Some((a, d)) = best {
            return Some((*a, d.unwrap_or(6)));
        }
        reads.iter().flatten().next().map(|_| (0, 6))
    }

    /// Fallback: `getTokenAccountBalance` on the derived ATAs.
    pub async fn ata_balance(&self, atas: &[String], commitment: &str) -> Option<(u64, u8)> {
        let calls = self.urls.iter().flat_map(|u| atas.iter().map(move |a| (u, a)));
        let reads = join_all(calls.map(|(u, a)| async move {
            let payload = json!({"jsonrpc": "2.0", "id": 1, "method": "getTokenAccountBalance", "params": [a, {"commitment": commitment}]});
            let v = self.post(u, &payload, Duration::from_millis(1500)).await?;
            let val = &v["result"]["value"];
            let raw = val["amount"].as_str()?.parse::<u64>().ok()?;
            Some((raw, val["decimals"].as_u64().and_then(|d| u8::try_from(d).ok()).unwrap_or(6)))
        }))
        .await;
        reads.into_iter().flatten().max_by_key(|(a, _)| *a)
    }

    pub async fn simulate(&self, signed_b64: &str) -> Result<(), String> {
        let payload = json!({
            "jsonrpc": "2.0", "id": 1, "method": "simulateTransaction",
            "params": [signed_b64, {"encoding": "base64", "commitment": "processed", "replaceRecentBlockhash": true}],
        });
        let Some(v) = self.post(&self.urls[0], &payload, Duration::from_secs(7)).await else {
            return Ok(());
        };
        match &v["result"]["value"]["err"] {
            Value::Null => Ok(()),
            e => Err(e.to_string()),
        }
    }
}
