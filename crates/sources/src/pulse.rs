//! GeckoTerminal pulse discovery (new / trending / top PumpSwap pools).
//! Parses and coalesces only; quality decisions live in `screen`.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::Pacer;
use crate::{f, s};

pub const BASE: &str = "https://api.geckoterminal.com/api/v2";
pub const NETWORK: &str = "solana";
pub const PUMPSWAP_DEX: &str = "pumpswap";

/// One discovered pool.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PulsePool {
    pub mint: String,
    pub pool: String,
    pub quote_mint: String,
    pub created_at: f64,
    pub name: String,
    pub symbol: String,
    pub source: String,
    pub first_seen: f64,
    pub fdv_usd: f64,
    pub volume_1h: f64,
    pub swaps_1h: i64,
    pub unique_traders_1h: i64,
    pub price_change_1h: f64,
    pub price_change_5m: f64,
}

fn strip_network(id: &str) -> String {
    id.strip_prefix("solana_").unwrap_or(id).to_string()
}

/// ISO-8601 → Unix seconds (0 when unparseable).
pub fn parse_iso_ts(v: &str) -> f64 {
    let t = v.trim();
    if t.is_empty() {
        return 0.0;
    }
    chrono::DateTime::parse_from_rfc3339(t)
        .map(|d| d.timestamp_micros() as f64 / 1e6)
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f")
                .map(|d| d.and_utc().timestamp_micros() as f64 / 1e6)
        })
        .unwrap_or(0.0)
}

fn int(v: &Value) -> i64 {
    f(v) as i64
}

/// PumpSwap pools of a GeckoTerminal pools payload, optionally age-capped.
pub fn parse_pools(payload: &Value, source: &str, max_age_seconds: f64, now: f64) -> Vec<PulsePool> {
    payload["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let a = &item["attributes"];
            let rel = &item["relationships"];
            if rel["dex"]["data"]["id"].as_str() != Some(PUMPSWAP_DEX) {
                return None;
            }
            let mint = strip_network(rel["base_token"]["data"]["id"].as_str().unwrap_or_default());
            if mint.is_empty() {
                return None;
            }
            let created = parse_iso_ts(a["pool_created_at"].as_str().unwrap_or_default());
            if created <= 0.0 || (max_age_seconds > 0.0 && now - created > max_age_seconds) {
                return None;
            }
            let tx = &a["transactions"]["h1"];
            let name = s(&a["name"]);
            Some(PulsePool {
                mint,
                pool: s(&a["address"]),
                quote_mint: strip_network(rel["quote_token"]["data"]["id"].as_str().unwrap_or_default()),
                created_at: created,
                symbol: name.split('/').next().unwrap_or_default().trim().to_string(),
                name,
                source: source.to_string(),
                first_seen: now,
                fdv_usd: f(&a["fdv_usd"]),
                volume_1h: f(&a["volume_usd"]["h1"]),
                swaps_1h: int(&tx["buys"]) + int(&tx["sells"]),
                unique_traders_1h: int(&tx["unique_traders"]),
                price_change_1h: f(&a["price_change_percentage"]["h1"]),
                price_change_5m: f(&a["price_change_percentage"]["m5"]),
            })
        })
        .collect()
}

static PACER: Pacer = Pacer::new(Duration::from_secs(2));
static LAST_STATUS: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// HTTP status of the most recent GeckoTerminal call (429: back off).
pub fn last_status() -> u16 {
    LAST_STATUS.load(std::sync::atomic::Ordering::Relaxed)
}

async fn get(path: &str, q: &[(&str, &str)]) -> Option<Value> {
    PACER.wait().await;
    let (status, body) = crate::http::get_json_status(&format!("{BASE}{path}"), q, Duration::from_secs(15)).await;
    LAST_STATUS.store(status, std::sync::atomic::Ordering::Relaxed);
    body
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Newest pools (first `pages` pages, de-duplicated by mint).
pub async fn new_pools(pages: u32) -> Vec<PulsePool> {
    let mut out: Vec<PulsePool> = Vec::new();
    for page in 1..=pages.max(1) {
        let Some(p) = get(&format!("/networks/{NETWORK}/new_pools"), &[("page", &page.to_string())]).await else {
            continue;
        };
        for pool in parse_pools(&p, "gecko_new_pool", 0.0, now()) {
            if !out.iter().any(|x| x.mint == pool.mint) {
                out.push(pool);
            }
        }
    }
    out
}

pub async fn trending_pools(duration: &str, max_age_seconds: f64, page: u32) -> Vec<PulsePool> {
    let page = page.max(1).to_string();
    let Some(p) = get(&format!("/networks/{NETWORK}/trending_pools"), &[("duration", duration), ("page", &page)]).await
    else {
        return Vec::new();
    };
    parse_pools(&p, &format!("gecko_trending_{duration}_p{page}"), max_age_seconds, now())
}

pub async fn top_pools(sort: &str, max_age_seconds: f64, page: u32) -> Vec<PulsePool> {
    let page = page.max(1).to_string();
    let Some(p) = get(&format!("/networks/{NETWORK}/pools"), &[("sort", sort), ("page", &page)]).await else {
        return Vec::new();
    };
    parse_pools(&p, &format!("gecko_top_{sort}_p{page}"), max_age_seconds, now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_pumpswap_rows_only() {
        let payload = json!({"data": [
            {"attributes": {"address": "P1", "name": "DOG / SOL", "pool_created_at": "2026-12-01T00:00:00Z",
                            "fdv_usd": "12345.5", "volume_usd": {"h1": "100"},
                            "transactions": {"h1": {"buys": 3, "sells": 2, "unique_traders": 4}},
                            "price_change_percentage": {"h1": "5.5", "m5": "-1"}},
             "relationships": {"dex": {"data": {"id": "pumpswap"}}, "base_token": {"data": {"id": "solana_MINT"}},
                               "quote_token": {"data": {"id": "solana_So11111111111111111111111111111111111111112"}}}},
            {"attributes": {"pool_created_at": "2026-12-01T00:00:00Z"},
             "relationships": {"dex": {"data": {"id": "raydium"}}, "base_token": {"data": {"id": "solana_X"}}}}
        ]});
        let rows = parse_pools(&payload, "t", 0.0, 1.0);
        assert_eq!(rows.len(), 1);
        let p = &rows[0];
        assert_eq!((p.mint.as_str(), p.symbol.as_str(), p.swaps_1h, p.fdv_usd), ("MINT", "DOG", 5, 12345.5));
        assert_eq!(p.created_at, 1_796_083_200.0);
    }
}
