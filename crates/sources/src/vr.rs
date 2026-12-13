//! PumpSwap virtual-quote resolution per mint (DexScreener → pool account),
//! cached in memory and in the active corpus's `pool_virtual_resolves`
//! sidecar.  The backtest loader only reads that sidecar; this is the
//! network side (live hub, batch prewarm).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chain::RpcClient;
use store::basis::{self, PoolResolution};

use crate::{dexscreener, f, s};

const NEG_TTL: Duration = Duration::from_secs(6 * 3600);
const POS_TTL: Duration = Duration::from_secs(14 * 86_400);

static SIDECAR: OnceLock<PathBuf> = OnceLock::new();
/// mint → (resolved at, resolution).
type Cache = HashMap<String, (Instant, Option<PoolResolution>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// Point the resolver at the active corpus (call once at startup).
pub fn set_sidecar(path: PathBuf) {
    let _ = SIDECAR.set(path);
}

fn sidecar_load(mint: &str) -> Option<PoolResolution> {
    basis::load_resolution(SIDECAR.get()?, mint)
}

fn sidecar_store(mint: &str, r: &PoolResolution) {
    if let Some(p) = SIDECAR.get() {
        let _ = basis::store_resolution(p, mint, r);
    }
}

fn remember(mint: &str, r: Option<PoolResolution>) {
    if let Ok(mut c) = CACHE.lock() {
        c.get_or_insert_with(HashMap::new).insert(mint.to_string(), (Instant::now(), r));
    }
}

fn created_at(pair: &serde_json::Value) -> Option<f64> {
    let c = f(&pair["pairCreatedAt"]);
    (c != 0.0).then_some(c / 1000.0)
}

/// Resolve a mint's pool basis (`None`: no PumpSwap pool known).
pub async fn resolve(mint: &str, force: bool) -> Option<PoolResolution> {
    if !basis::enabled() {
        return None;
    }
    if !force {
        let hit = CACHE.lock().ok().and_then(|c| c.as_ref()?.get(mint).cloned());
        if let Some((at, r)) = hit {
            let ttl = if r.as_ref().is_some_and(|r| r.v_sol != 0.0) { POS_TTL } else { NEG_TTL };
            if at.elapsed() < ttl {
                return r;
            }
        }
        if let Some(r) = sidecar_load(mint) {
            remember(mint, Some(r.clone()));
            return Some(r);
        }
    }
    let search = crate::http::get_json(
        &format!("{}/latest/dex/search", dexscreener::BASE),
        &[("q", mint)],
        Duration::from_secs(15),
    )
    .await;
    let pair = search.and_then(|d| d["pairs"].as_array()?.iter().find(|p| p["dexId"] == "pumpswap").cloned());
    let mut resolved = None;
    if let Some(pair) = pair.filter(|p| !s(&p["pairAddress"]).is_empty()) {
        let addr = s(&pair["pairAddress"]);
        if let Ok(Some(data)) = RpcClient::public().account(&addr).await {
            let vq = basis::decode_virtual_quote_lamports(&data);
            let base_ok = basis::pool_base_mint(&data).is_some_and(|b| chain::Pubkey(b).to_string() == mint);
            if vq == 0 || base_ok {
                resolved = Some(PoolResolution {
                    pool_address: addr,
                    v_sol: vq as f64 / 1e9,
                    pair_created_at: created_at(&pair),
                });
            }
        }
    }
    if let Some(r) = &resolved {
        sidecar_store(mint, r);
    }
    remember(mint, resolved.clone());
    resolved
}

/// Batch-resolve uncached mints (DexScreener tokens/v1 + getMultipleAccounts);
/// negatives are stored too.  Returns how many were stored.
pub async fn prewarm(mints: &[String]) -> usize {
    if !basis::enabled() {
        return 0;
    }
    let cached = |m: &String| CACHE.lock().ok().is_some_and(|c| c.as_ref().is_some_and(|c| c.contains_key(m)));
    let mut fresh: Vec<&String> =
        mints.iter().filter(|m| !m.is_empty() && !cached(m) && sidecar_load(m).is_none()).collect();
    fresh.sort();
    fresh.dedup();
    let rpc = RpcClient::public();
    let mut stored = 0;
    for group in fresh.chunks(30) {
        let ids: Vec<&str> = group.iter().map(|m| m.as_str()).collect();
        let mut by_mint: HashMap<String, serde_json::Value> = HashMap::new();
        for p in dexscreener::tokens_v1(&ids).await {
            let m = s(&p["baseToken"]["address"]);
            if p["dexId"] == "pumpswap" && !m.is_empty() {
                by_mint.entry(m).or_insert(p);
            }
        }
        let addrs: Vec<String> = ids.iter().filter_map(|m| by_mint.get(*m)).map(|p| s(&p["pairAddress"])).collect();
        let mut vq: HashMap<String, u64> = HashMap::new();
        for chunk in addrs.chunks(100) {
            if let Ok(datas) = rpc.accounts(chunk).await {
                for (a, d) in chunk.iter().zip(datas) {
                    if let Some(d) = d {
                        vq.insert(a.clone(), basis::decode_virtual_quote_lamports(&d));
                    }
                }
            }
        }
        for m in ids {
            let r = match by_mint.get(m).filter(|p| !s(&p["pairAddress"]).is_empty()) {
                Some(p) => {
                    let addr = s(&p["pairAddress"]);
                    PoolResolution {
                        v_sol: vq.get(&addr).copied().unwrap_or(0) as f64 / 1e9,
                        pool_address: addr,
                        pair_created_at: created_at(p),
                    }
                }
                None => PoolResolution { pool_address: String::new(), v_sol: 0.0, pair_created_at: None },
            };
            sidecar_store(m, &r);
            remember(m, Some(r));
            stored += 1;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    stored
}

/// In-memory or sidecar `v_sol` without any network call.
pub fn cached_v_sol(mint: &str) -> Option<f64> {
    let hit = CACHE.lock().ok().and_then(|c| c.as_ref()?.get(mint).cloned()).and_then(|(_, r)| r);
    hit.or_else(|| sidecar_load(mint)).map(|r| r.v_sol)
}

/// In-memory or sidecar pool address without any network call (sidecar
/// fallback for delisted pools, 2026-12-13 Python parity).
pub fn cached_pool_address(mint: &str) -> Option<String> {
    let hit = CACHE.lock().ok().and_then(|c| c.as_ref()?.get(mint).cloned()).and_then(|(_, r)| r);
    let addr = hit.map(|r| r.pool_address).or_else(|| sidecar_load(mint).map(|r| r.pool_address)).unwrap_or_default();
    (!addr.is_empty()).then_some(addr)
}
