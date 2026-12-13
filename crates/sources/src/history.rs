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

/// In-window transaction cap per account (was 1000; the calibration caller
/// passed 700 before 2026-12-13).
const MAX_SIGS: usize = 6000;
/// In-window signature pages per account (was 32). Post-window pages are
/// waived from this budget — see [`Scan::account`].
const MAX_PAGES: usize = 256;
const SIG_PAGE_LIMIT: usize = 1000;
/// Parallel `getTransaction` singles (was 4). Measured on publicnode:
/// concurrency 4/16/32 all land at ~10 tx/s (the endpoint quota binds, not
/// the semaphore); JSON-RPC batches are refused by both free legs.
const FETCH_CONCURRENCY: usize = 16;
/// Floor for the stride-sampling fetchable estimate.
const FETCHABLE_FLOOR: usize = 25;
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
    ///
    /// Signature walk (2026-12-13, Python `df01fb4` parity): providers cap
    /// `limit` at 1000 with no offset parameter, so a pre-cutoff window
    /// behind a hot head (~70k post-cutoff signatures) is reached by paging
    /// through it (~0.2–0.4 s/page). The page budget therefore counts only
    /// pages that can contain in-window signatures; purely post-window
    /// pages are bounded by the wall clock and an absolute cap. Collection
    /// stops fail-fast when post-window paging has consumed 60% of the
    /// budget with nothing collected, or (once collecting) at 40% of the
    /// budget — the remainder is reserved for transaction fetches. Failed
    /// pages retry the same cursor (3×, backoff) instead of aborting the
    /// surface. When the collected signatures overflow the fetchable budget
    /// (≈ timeout × 8 tx/s), the list is stride-sampled across the whole
    /// window so the budget buys span; fetches then keep the newest
    /// gap-free prefix of the sample.
    pub async fn account<T, F>(&self, account: &str, parse: F) -> Option<Vec<T>>
    where
        T: Clone,
        F: Fn(&Value) -> Option<T> + Sync,
    {
        let (lower, upper) = (self.lower, self.upper);
        let timeout = self.deadline.saturating_duration_since(Instant::now());
        let collect_deadline = Instant::now() + timeout.mul_f64(0.4);
        let walk_start = Instant::now();
        let mut sigs: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursors = std::collections::HashSet::new();
        let mut before: Option<String> = None;
        let mut complete = false;
        let mut pages = 0usize;
        while !complete && pages < 256 {
            if !sigs.is_empty() && Instant::now() > collect_deadline {
                break;
            }
            if sigs.is_empty() && walk_start.elapsed() > timeout.mul_f64(0.6) {
                break;
            }
            let page = {
                let mut q = json!({"limit": SIG_PAGE_LIMIT, "commitment": "finalized"});
                if let Some(b) = &before {
                    q["before"] = json!(b.clone());
                }
                let mut p = self.call("getSignaturesForAddress", json!([account, q])).await;
                let mut retries = 0;
                while p.is_none() && retries < 3 && Instant::now() < self.deadline {
                    retries += 1;
                    tokio::time::sleep(Duration::from_millis(500 * u64::try_from(retries).unwrap_or(0))).await;
                    let mut q = json!({"limit": SIG_PAGE_LIMIT, "commitment": "finalized"});
                    if let Some(b) = &before {
                        q["before"] = json!(b.clone());
                    }
                    p = self.call("getSignaturesForAddress", json!([account, q])).await;
                }
                p
            };
            let Some(Value::Array(page)) = page else { break };
            if page.is_empty() {
                complete = true;
                break;
            }
            pages += 1;
            let page_in_window =
                page.iter().any(|e| e["blockTime"].as_i64().is_some_and(|bt| lower <= bt && bt < upper));
            let _ = page_in_window; // waived from MAX_PAGES; stops are wall-clock + max_sigs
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
            if pages >= MAX_PAGES && !sigs.is_empty() {
                break;
            }
        }
        if !complete && sigs.is_empty() {
            return None;
        }
        // Stride-sample when the window overflows the fetchable budget.
        let fetchable = (timeout.as_secs_f64() * 8.0) as usize;
        let fetchable = fetchable.max(FETCHABLE_FLOOR);
        if sigs.len() > fetchable {
            let stride = sigs.len().div_ceil(fetchable).max(1);
            let mut picked: Vec<String> = sigs.iter().step_by(stride).cloned().collect();
            if picked.last() != sigs.last() {
                if let Some(last) = sigs.last() {
                    picked.push(last.clone());
                }
            }
            tracing::info!(
                "[MintChain] stride-sampling {} signatures (stride {stride}) to fit the fetch budget",
                picked.len()
            );
            sigs = picked;
        }
        // Fetch transactions with bounded concurrency; keep the newest
        // contiguous prefix if the budget runs out.
        let sem = tokio::sync::Semaphore::new(FETCH_CONCURRENCY);
        let grabs = sigs.iter().map(|sig| {
            let sem = &sem;
            let parse = &parse;
            async move {
                let _permit = sem.acquire().await.ok()?;
                for attempt in 0..4u32 {
                    if Instant::now() >= self.deadline {
                        return None;
                    }
                    let p = json!([sig, {"encoding": "jsonParsed", "maxSupportedTransactionVersion": 1, "commitment": "finalized"}]);
                    if let Some(tx) = self.call("getTransaction", p).await.filter(|t| t["blockTime"].is_i64()) {
                        let bt = tx["blockTime"].as_i64().unwrap_or(0);
                        return Some((lower <= bt && bt < upper).then(|| parse(&tx)).flatten());
                    }
                    tokio::time::sleep(Duration::from_millis(300 * u64::try_from(attempt + 1).unwrap_or(0))).await;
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
    if pool.is_none() {
        // Sidecar fallback (Python df01fb4): DexScreener delists dead pools,
        // so a graduated-and-died token resolves to no pair exactly when its
        // history matters. The VR sidecar persisted the pool address at
        // live-record time — scan it on the WSOL basis.
        if let Some(addr) = crate::vr::cached_pool_address(mint) {
            tracing::info!("[MintChain] {}… pool via VR sidecar (DexScreener delisted)", &mint[..mint.len().min(8)]);
            pool = Some((addr, WSOL_MINT.to_string(), 1.0));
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
    let candles = fetch(mint, upper as f64, (upper - lower) as f64, Duration::from_secs(120), None).await;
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
            tokio::time::timeout(Duration::from_secs(135), fetch_and_persist(mint, before_unix, lookback_s, db))
                .await
                .map_err(|_| "TimeoutError".to_string())
        })
    }
}
