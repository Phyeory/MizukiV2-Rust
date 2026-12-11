//! Jupiter lite-api swap v1: quote and swap-transaction build.

use std::time::Duration;

use serde_json::{Value, json};

pub const QUOTE_URL: &str = "https://lite-api.jup.ag/swap/v1/quote";
pub const SWAP_URL: &str = "https://lite-api.jup.ag/swap/v1/swap";
pub const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";
const API_TIMEOUT: Duration = Duration::from_secs(8);
/// A quote slower than this is hedged with a second request on a fresh
/// connection; the first answer wins.
const HEDGE_AFTER: Duration = Duration::from_millis(350);

async fn fetch_quote(http: &reqwest::Client, params: &[(&str, String)]) -> Option<Value> {
    let r = http.get(QUOTE_URL).query(params).timeout(API_TIMEOUT).send().await.ok()?;
    let status = r.status();
    let body = r.text().await.ok()?;
    if !status.is_success() {
        tracing::error!("[QUOTE FAILED] HTTP {status}: {body}");
        return None;
    }
    serde_json::from_str(&body).ok()
}

/// `amount` raw units of `input` → `output`.
pub async fn quote(http: &reqwest::Client, input: &str, output: &str, amount: u64, slippage_bps: u32) -> Option<Value> {
    let params = vec![
        ("inputMint", input.to_string()),
        ("outputMint", output.to_string()),
        ("amount", amount.to_string()),
        ("slippageBps", slippage_bps.to_string()),
        ("excludeDexes", "Meteora DLMM".to_string()),
    ];
    let primary = fetch_quote(http, &params);
    tokio::pin!(primary);
    if let Ok(q) = tokio::time::timeout(HEDGE_AFTER, &mut primary).await
        && q.is_some() {
            return q;
        }
    let fresh = reqwest::Client::builder().build().ok()?;
    let hedge = fetch_quote(&fresh, &params);
    tokio::pin!(hedge);
    let (mut p_done, mut h_done) = (false, false);
    while !(p_done && h_done) {
        tokio::select! {
            q = &mut primary, if !p_done => { p_done = true; if q.is_some() { return q; } }
            q = &mut hedge, if !h_done => { h_done = true; if q.is_some() { return q; } }
        }
    }
    None
}

/// Build the swap transaction (base64) for `quote`.
pub async fn swap_tx(http: &reqwest::Client, quote: &Value, wallet: &str, cu_price: u64) -> Option<String> {
    let body = json!({
        "quoteResponse": quote,
        "userPublicKey": wallet,
        "wrapAndUnwrapSol": true,
        "computeUnitPriceMicroLamports": cu_price,
        "dynamicComputeUnitLimit": true,
    });
    let r = http.post(SWAP_URL).json(&body).timeout(API_TIMEOUT).send().await.ok()?;
    let status = r.status();
    let text = r.text().await.ok()?;
    if !status.is_success() {
        tracing::error!("[SWAP TX FAILED] HTTP {status}: {text}");
        return None;
    }
    let v: Value = serde_json::from_str(&text).ok()?;
    v["swapTransaction"].as_str().map(String::from)
}

/// `outAmount` of a quote (raw units).
pub fn out_amount(quote: &Value) -> u64 {
    match &quote["outAmount"] {
        Value::String(s) => s.parse().unwrap_or(0),
        v => v.as_u64().unwrap_or(0),
    }
}
