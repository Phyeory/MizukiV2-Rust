//! pump.fun frontend API (coin metadata, candlesticks) and input resolution.

use std::time::Duration;

use domain::Candle;
use serde_json::{Value, json};

use crate::{dexscreener, f, s};

pub const API_V3: &str = "https://frontend-api-v3.pump.fun";

fn browser(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header("Accept", "application/json, */*")
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Cache-Control", "no-cache")
        .header("Origin", "https://pump.fun")
        .header("Referer", "https://pump.fun/")
}

async fn get_text(url: &str, query: &[(&str, String)]) -> Option<String> {
    let r = browser(crate::http::client().get(url).query(query)).timeout(Duration::from_secs(10)).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.text().await.ok()
}

/// `coins/{mint}` (None unless a JSON object carrying `mint`).
pub async fn coin(mint: &str) -> Option<Value> {
    let text = get_text(&format!("{API_V3}/coins/{mint}"), &[]).await?;
    if !text.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str::<Value>(&text).ok().filter(|d| d["mint"].as_str().is_some_and(|m| !m.is_empty()))
}

/// Whether coin metadata says the bonding curve completed.
pub fn is_migrated(info: &Value) -> bool {
    const FLAGS: [&str; 11] = [
        "complete",
        "is_complete",
        "isComplete",
        "bonding_curve_complete",
        "bondingCurveComplete",
        "migrated",
        "is_migrated",
        "isMigrated",
        "graduated",
        "is_graduated",
        "isGraduated",
    ];
    if let Some(v) = FLAGS.iter().find_map(|k| info.get(*k)) {
        return match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
            Value::String(s) => !s.is_empty(),
            Value::Null => false,
            _ => true,
        };
    }
    ["raydium_pool", "raydiumPool", "amm_pool", "ammPool", "pool_address", "poolAddress"]
        .iter()
        .any(|k| info[*k].as_str().is_some_and(|s| !s.trim().is_empty()))
}

/// Pump.fun 1m+ candlesticks (sub-minute timeframes have none).
pub async fn historical_candles(mint: &str, timeframe: &str, limit: u32) -> Vec<Candle> {
    let tf = match timeframe {
        "1s" | "5s" | "15s" => return Vec::new(),
        "5m" => 5,
        "15m" => 15,
        "1h" => 60,
        _ => 1,
    };
    let q = [
        ("mint", mint.to_string()),
        ("offset", "0".into()),
        ("limit", limit.to_string()),
        ("timeframe", tf.to_string()),
    ];
    let Some(text) = get_text(&format!("{API_V3}/candlesticks"), &q).await else { return Vec::new() };
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    let mut out: Vec<Candle> = rows
        .iter()
        .filter_map(|r| {
            let time = r.get("timestamp").or(r.get("time")).map(f)? as i64;
            Some(Candle {
                time,
                open: r["open"].as_f64().or_else(|| r["open"].as_str()?.parse().ok())?,
                high: r["high"].as_f64().or_else(|| r["high"].as_str()?.parse().ok())?,
                low: r["low"].as_f64().or_else(|| r["low"].as_str()?.parse().ok())?,
                close: r["close"].as_f64().or_else(|| r["close"].as_str()?.parse().ok())?,
                volume: f(&r["volume"]),
                ..Candle::default()
            })
        })
        .collect();
    out.sort_by_key(|c| c.time);
    out
}

/// Where a resolved token's live prints come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveSource {
    /// Bonding-curve trades (PumpPortal websocket).
    Pumpportal,
    /// PumpSwap pool vault diffs (Solana account subscription).
    SolanaRpc,
    /// Polled DexScreener price.
    Dexscreener,
}

fn overlay_pair(info: &mut Value, pair: &Value) {
    info["pair_address"] = json!(s(&pair["pairAddress"]));
    let mcap = dexscreener::market_cap(pair);
    if mcap != 0.0 {
        info["usd_market_cap"] = json!(mcap);
    }
    if !pair["priceUsd"].is_null() {
        info["price_usd"] = pair["priceUsd"].clone();
    }
    if !pair["priceNative"].is_null() {
        info["price_sol"] = pair["priceNative"].clone();
    }
}

/// Resolve user input (mint or pair address) to `(mint, info, source)`.
pub async fn resolve_input(input: &str) -> (String, Option<Value>, LiveSource) {
    let route = |info: &mut Value, pair: Option<&Value>, own: &str| {
        let migrated = is_migrated(info);
        match pair.filter(|p| migrated && p["pairAddress"].as_str().is_some_and(|a| !a.is_empty() && a != own)) {
            Some(p) => {
                overlay_pair(info, p);
                LiveSource::SolanaRpc
            }
            None => LiveSource::Pumpportal,
        }
    };
    if let Some(mut info) = coin(input).await {
        let pair = dexscreener::search(input).await;
        let src = route(&mut info, pair.as_ref(), input);
        return (input.to_string(), Some(info), src);
    }
    let Some(pair) = dexscreener::search(input).await else {
        tracing::warn!("resolve_input: unresolved {}", &input[..input.len().min(8)]);
        return (input.to_string(), None, LiveSource::Dexscreener);
    };
    let base = s(&pair["baseToken"]["address"]);
    if !base.is_empty() && base != input {
        if let Some(mut info) = coin(&base).await {
            let src = if is_migrated(&info) {
                overlay_pair(&mut info, &pair);
                LiveSource::SolanaRpc
            } else {
                LiveSource::Pumpportal
            };
            return (base, Some(info), src);
        }
        return (base, Some(dexscreener::info_from_pair(&pair)), LiveSource::Dexscreener);
    }
    let mut info = dexscreener::info_from_pair(&pair);
    let addr = s(&pair["pairAddress"]);
    let dex = s(&pair["dexId"]).to_lowercase();
    let src = if dex.contains("pump") && !addr.is_empty() && addr != input {
        info["pair_address"] = json!(addr);
        LiveSource::SolanaRpc
    } else {
        LiveSource::Dexscreener
    };
    (input.to_string(), Some(info), src)
}

/// Token metadata (pump.fun, else DexScreener).
pub async fn token_info(mint: &str) -> Option<Value> {
    if let Some(info) = coin(mint).await {
        return Some(info);
    }
    dexscreener::search(mint).await.map(|p| dexscreener::info_from_pair(&p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_flags() {
        assert!(is_migrated(&json!({"complete": true})));
        assert!(!is_migrated(&json!({"complete": false, "pool_address": "x"})));
        assert!(is_migrated(&json!({"poolAddress": "abc"})));
        assert!(!is_migrated(&json!({"name": "x"})));
    }
}
