//! DexScreener (public, no key).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};

use crate::http::get_json;
use crate::{f, s};

pub const BASE: &str = "https://api.dexscreener.com";
const T: Duration = Duration::from_secs(8);

fn solana_pairs(d: &Value) -> Vec<Value> {
    d["pairs"].as_array().into_iter().flatten().filter(|p| p["chainId"] == "solana").cloned().collect()
}

fn lower(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_lowercase()
}

/// Search; prefers an exact pair-address or base-mint match.
pub async fn search(query: &str) -> Option<Value> {
    let d = get_json(&format!("{BASE}/latest/dex/search"), &[("q", query)], T).await?;
    let pairs = solana_pairs(&d);
    let q = query.to_lowercase();
    pairs
        .iter()
        .find(|p| lower(&p["pairAddress"]) == q || lower(&p["baseToken"]["address"]) == q)
        .or(pairs.first())
        .cloned()
}

/// First Solana pair of a token.
pub async fn token(mint: &str) -> Option<Value> {
    let d = get_json(&format!("{BASE}/latest/dex/tokens/{mint}"), &[], T).await?;
    solana_pairs(&d).into_iter().next()
}

/// A pair by address.
pub async fn pair(address: &str) -> Option<Value> {
    let d = get_json(&format!("{BASE}/latest/dex/pairs/solana/{address}"), &[], T).await?;
    let pairs = solana_pairs(&d);
    let q = address.to_lowercase();
    pairs.iter().find(|p| lower(&p["pairAddress"]) == q).or(pairs.first()).cloned()
}

/// Every Solana pair per mint (30 mints per request).
pub async fn pairs_by_mints(mints: &[String]) -> HashMap<String, Vec<Value>> {
    let mut out: HashMap<String, Vec<Value>> = HashMap::new();
    for chunk in mints.chunks(30) {
        let chunk: Vec<&str> = chunk.iter().map(String::as_str).filter(|m| !m.is_empty()).collect();
        if chunk.is_empty() {
            continue;
        }
        let url = format!("{BASE}/latest/dex/tokens/{}", chunk.join(","));
        let Some(d) = get_json(&url, &[], Duration::from_secs(10)).await else { continue };
        for p in solana_pairs(&d) {
            let m = s(&p["baseToken"]["address"]);
            if !m.is_empty() {
                out.entry(m).or_default().push(p);
            }
        }
    }
    out
}

/// `tokens/v1` batch endpoint (array response).
pub async fn tokens_v1(mints: &[&str]) -> Vec<Value> {
    let url = format!("{BASE}/tokens/v1/solana/{}", mints.join(","));
    get_json(&url, &[], Duration::from_secs(25)).await.and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

/// Token info in the pump.fun `coins` shape from a DexScreener pair.
pub fn info_from_pair(pair: &Value) -> Value {
    let base = &pair["baseToken"];
    let info = &pair["info"];
    let social = |kind: &str| {
        info["socials"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|x| x["type"] == kind)
            .map(|x| s(&x["url"]))
            .unwrap_or_default()
    };
    let site = info["websites"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| s(&w["url"]))
        .find(|u| !u.is_empty())
        .unwrap_or_default();
    let mcap = if f(&pair["marketCap"]) != 0.0 { f(&pair["marketCap"]) } else { f(&pair["fdv"]) };
    json!({
        "mint": s(&base["address"]),
        "pair_address": s(&pair["pairAddress"]),
        "name": s(&base["name"]),
        "symbol": s(&base["symbol"]),
        "image_uri": s(&info["imageUrl"]),
        "description": "",
        "twitter": social("twitter"),
        "telegram": social("telegram"),
        "website": site,
        "usd_market_cap": mcap,
        "price_usd": pair["priceUsd"].clone(),
        "price_sol": pair["priceNative"].clone(),
        "virtual_sol_reserves": f(&pair["liquidity"]["quote"]) * 1e9,
        "_source": "dexscreener",
    })
}

/// Market cap (USD) of a pair, falling back to FDV.
pub fn market_cap(pair: &Value) -> f64 {
    let m = f(&pair["marketCap"]);
    if m != 0.0 { m } else { f(&pair["fdv"]) }
}
