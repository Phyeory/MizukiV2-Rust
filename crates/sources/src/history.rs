//! Same-mint chain history for tick-0 calibration: walk the bonding curve's
//! (and the PumpSwap pool's) signatures inside the lookback window, parse
//! the swaps and persist 1-second candles to `mint_history_candles`.

use std::time::{Duration, Instant};

use chain::swaps;
use chain::{RpcClient, WSOL_MINT};
use domain::Candle;
use serde_json::{Value, json};
use store::RecordingsDb;

use crate::{dexscreener, f, s};

const MAX_SIGS: usize = 1000;
const MAX_PAGES: usize = 32;
const FETCH_CONCURRENCY: usize = 4;
/// Providers keep about two days of signatures.
const RETENTION_SECONDS: f64 = 2.0 * 86_400.0;
/// Used when no pool resolution is cached.
const VR_FALLBACK_SOL: f64 = 17.584_505_637;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// `[ceil(before - lookback), floor(min(before, now)))`.
pub fn bounds(before: f64, lookback: f64) -> Option<(i64, i64)> {
    (before.is_finite() && lookback.is_finite() && lookback > 0.0)
        .then(|| ((before - lookback).ceil() as i64, before.min(now()).floor() as i64))
}

/// One bounded walk over an account's signatures inside `[lower, upper)`.
pub struct Scan<'a> {
    pub rpc: &'a RpcClient,
    pub deadline: Instant,
    pub lower: i64,
    pub upper: i64,
    /// Newest in-window signatures to fetch at most.
    pub max_sigs: usize,
}

impl Scan<'_> {
    async fn call(&self, method: &str, params: Value) -> Option<Value> {
        let left = self.deadline.checked_duration_since(Instant::now())?;
        tokio::time::timeout(left, self.rpc.call(method, params)).await.ok()?.ok()
    }

    /// Parsed in-window transactions of one account, oldest first; `None`
    /// when the scan produced no usable data.  `parse` sees every fetched
    /// transaction whose block time is inside the window.
    pub async fn account<T, F>(&self, account: &str, parse: F) -> Option<Vec<T>>
    where
        T: Clone,
        F: Fn(&Value) -> Option<T> + Sync,
    {
        let (lower, upper) = (self.lower, self.upper);
        let mut sigs: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursors = std::collections::HashSet::new();
        let mut before: Option<String> = None;
        let mut complete = false;
        for _ in 0..MAX_PAGES {
            let mut q = json!({"limit": 1000, "commitment": "finalized"});
            if let Some(b) = &before {
                q["before"] = json!(b);
            }
            let Some(Value::Array(page)) = self.call("getSignaturesForAddress", json!([account, q])).await else {
                break;
            };
            if page.is_empty() {
                complete = true;
                break;
            }
            let mut bad = false;
            for e in &page {
                let (Some(bt), Some(sig)) = (e["blockTime"].as_i64(), e["signature"].as_str()) else {
                    bad = true;
                    break;
                };
                if !seen.contains(sig) && e["err"].is_null() && lower <= bt && bt < upper {
                    sigs.push(sig.to_string());
                }
                seen.insert(sig.to_string());
            }
            if bad {
                break;
            }
            if sigs.len() >= self.max_sigs {
                sigs.truncate(self.max_sigs);
                complete = true;
                break;
            }
            let last = &page[page.len() - 1];
            if last["blockTime"].as_i64().is_some_and(|t| t < lower) {
                complete = true;
                break;
            }
            let next = s(&last["signature"]);
            if !cursors.insert(next.clone()) {
                break;
            }
            before = Some(next);
        }
        if !complete && sigs.is_empty() {
            return None;
        }
        // Fetch transactions with bounded concurrency; keep the newest
        // contiguous prefix if the budget runs out.
        let sem = tokio::sync::Semaphore::new(FETCH_CONCURRENCY);
        let grabs = sigs.iter().map(|sig| {
            let sem = &sem;
            let parse = &parse;
            async move {
                let _permit = sem.acquire().await.ok()?;
                for attempt in 0..3u32 {
                    if Instant::now() >= self.deadline {
                        return None;
                    }
                    let p = json!([sig, {"encoding": "jsonParsed", "maxSupportedTransactionVersion": 1, "commitment": "finalized"}]);
                    if let Some(tx) = self.call("getTransaction", p).await.filter(|t| t["blockTime"].is_i64()) {
                        let bt = tx["blockTime"].as_i64().unwrap_or(0);
                        return Some((lower <= bt && bt < upper).then(|| parse(&tx)).flatten());
                    }
                    tokio::time::sleep(Duration::from_millis(250 * u64::from(attempt + 1))).await;
                }
                None
            }
        });
        let results: Vec<Option<Option<T>>> = futures_util::future::join_all(grabs).await;
        let keep = results.iter().position(Option::is_none).unwrap_or(results.len());
        if keep == 0 && !results.is_empty() {
            return None;
        }
        Some(results[..keep].iter().rev().filter_map(|r| r.clone().flatten()).collect())
    }
}

/// Fetch in-window history of `mint` (curve + PumpSwap pool) as candles.
pub async fn fetch(mint: &str, before: f64, lookback: f64, timeout: Duration, v_sol: Option<f64>) -> Vec<Candle> {
    let Some((lower, upper)) = bounds(before, lookback) else { return Vec::new() };
    let Some(curve) = chain::pubkey::bonding_curve(mint).map(|p| p.to_string()) else { return Vec::new() };
    if lower >= upper {
        return Vec::new();
    }
    let rpc = RpcClient::public();
    let scan = Scan { rpc: &rpc, deadline: Instant::now() + timeout, lower, upper, max_sigs: MAX_SIGS };

    // Pool surface: prefer a WSOL-quoted PumpSwap pair, else the deepest one.
    let is_pump =
        |p: &Value| !s(&p["pairAddress"]).is_empty() && p["dexId"].as_str().unwrap_or("pumpswap") == "pumpswap";
    let is_wsol = |p: &Value| is_pump(p) && p["quoteToken"]["address"] == WSOL_MINT;
    let mut pair = dexscreener::token(mint).await;
    if !pair.as_ref().is_some_and(is_wsol) {
        let pairs = dexscreener::pairs_by_mints(&[mint.to_string()]).await.remove(mint).unwrap_or_default();
        let pumps: Vec<&Value> = pairs.iter().filter(|p| is_pump(p)).collect();
        pair = pumps
            .iter()
            .find(|p| is_wsol(p))
            .or_else(|| pumps.iter().max_by(|a, b| f(&a["liquidity"]["usd"]).total_cmp(&f(&b["liquidity"]["usd"]))))
            .map(|p| (*p).clone());
    }
    let mut pool = None;
    if let Some(p) = pair.filter(is_pump) {
        let qm = s(&p["quoteToken"]["address"]);
        let q2s = if qm.is_empty() || qm == WSOL_MINT {
            1.0
        } else {
            let (pn, pu) = (f(&p["priceNative"]), f(&p["priceUsd"]));
            let qusd = if pn > 0.0 && pu > 0.0 { pu / pn } else { 0.0 };
            let sol = crate::solusd::spot().await;
            if qusd > 0.0 && sol > 0.0 { qusd / sol } else { 0.0 }
        };
        if !qm.is_empty() && q2s > 0.0 {
            pool = Some((s(&p["pairAddress"]), qm, q2s));
        }
    }
    let v_quote = v_sol.unwrap_or_else(|| crate::vr::cached_v_sol(mint).unwrap_or(VR_FALLBACK_SOL));
    let curve_scan = scan.account(&curve, |tx| swaps::parse_curve_swap(tx, &curve));
    let mut prints = Vec::new();
    match &pool {
        Some((addr, qm, q2s)) => {
            let vq = if qm == WSOL_MINT { v_quote } else { 0.0 };
            let pool_scan = scan.account(addr, |tx| swaps::parse_pool_swap(tx, mint, qm, *q2s, vq));
            let (a, b) = tokio::join!(curve_scan, pool_scan);
            prints.extend(a.unwrap_or_default());
            prints.extend(b.unwrap_or_default());
        }
        None => prints.extend(curve_scan.await.unwrap_or_default()),
    }
    let candles: Vec<Candle> =
        swaps::candles_from_prints(prints).into_iter().filter(|c| lower <= c.time && c.time < upper).collect();
    tracing::info!("[MintChain] {}… → {} candles [{lower}..{upper})", &mint[..mint.len().min(8)], candles.len());
    candles
}

/// Fetch and store; returns candles inserted.  Skips cutoffs beyond
/// provider retention.
pub async fn fetch_and_persist(mint: &str, before: f64, lookback: f64, db: &RecordingsDb) -> usize {
    let Some((lower, upper)) = bounds(before, lookback) else { return 0 };
    if lower >= upper || (upper as f64) < now() - RETENTION_SECONDS {
        return 0;
    }
    let candles = fetch(mint, upper as f64, (upper - lower) as f64, Duration::from_secs(90), None).await;
    db.save_mint_history(mint, &candles).unwrap_or(0)
}

/// The calibration ladder's live chain-fetch hook.  Must be called from a
/// blocking thread inside a tokio runtime (`spawn_blocking`).
pub struct ChainFetch;

impl calibration::ChainHistory for ChainFetch {
    fn fetch_and_persist(
        &self,
        mint: &str,
        before_unix: f64,
        lookback_s: f64,
        db: &RecordingsDb,
    ) -> Result<usize, String> {
        let handle = tokio::runtime::Handle::try_current().map_err(|e| e.to_string())?;
        handle.block_on(async {
            tokio::time::timeout(Duration::from_secs(105), fetch_and_persist(mint, before_unix, lookback_s, db))
                .await
                .map_err(|_| "TimeoutError".to_string())
        })
    }
}
