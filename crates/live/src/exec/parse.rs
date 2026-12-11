//! Pure readers over `getTransaction` (jsonParsed) results.

use serde_json::Value;

fn wallet_index(result: &Value, wallet: &str) -> usize {
    result["transaction"]["message"]["accountKeys"]
        .as_array()
        .and_then(|keys| {
            keys.iter().position(|k| k.as_str().or_else(|| k["pubkey"].as_str()) == Some(wallet))
        })
        .unwrap_or(0)
}

fn ok_meta(result: &Value) -> Option<&Value> {
    let meta = result.get("meta")?;
    meta.get("err").is_none_or(Value::is_null).then_some(meta)
}

/// SOL the wallet received in a sell (balance delta + fee) and the fee.
pub fn sol_proceeds(result: &Value, wallet: &str) -> Option<(f64, f64)> {
    let meta = ok_meta(result)?;
    let pre = meta["preBalances"].as_array()?;
    let post = meta["postBalances"].as_array()?;
    let fee = meta["fee"].as_i64().unwrap_or(0);
    let i = wallet_index(result, wallet);
    let (pre_w, post_w) = (pre.get(i)?.as_i64()?, post.get(i)?.as_i64()?);
    let received = (post_w - pre_w + fee) as f64 / 1e9;
    Some((received.max(0.0), fee as f64 / 1e9))
}

/// Raw token units of `mint` delivered to `wallet` by a buy.
pub fn token_delivered(result: &Value, mint: &str, wallet: &str) -> Option<i64> {
    let meta = ok_meta(result)?;
    let ours = |tb: &&Value| tb["mint"].as_str() == Some(mint) && tb["owner"].as_str() == Some(wallet);
    let amount = |tb: &Value| tb["uiTokenAmount"]["amount"].as_str().and_then(|s| s.parse::<i64>().ok());
    let pre: std::collections::HashMap<i64, i64> = meta["preTokenBalances"]
        .as_array()
        .map(|a| a.iter().filter(ours).filter_map(|tb| Some((tb["accountIndex"].as_i64()?, amount(tb)?))).collect())
        .unwrap_or_default();
    let mut total = 0;
    let mut found = false;
    for tb in meta["postTokenBalances"].as_array().into_iter().flatten().filter(ours) {
        if let Some(a) = amount(tb) {
            found = true;
            total += a - tb["accountIndex"].as_i64().and_then(|i| pre.get(&i)).copied().unwrap_or(0);
        }
    }
    found.then_some(total)
}

/// Account rent created by a buy: `(gross, net of the swap input, fee)`.
/// `net` is what actually left the wallet beyond `input_sol` and the fee.
pub fn rent_net_fee(result: &Value, wallet: &str, input_sol: f64) -> (f64, f64, f64) {
    let Some(meta) = ok_meta(result) else { return (0.0, 0.0, 0.0) };
    let fee = meta["fee"].as_i64().unwrap_or(0) as f64 / 1e9;
    let gross: i64 = meta["innerInstructions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|inner| inner["instructions"].as_array().into_iter().flatten())
        .filter(|ins| matches!(ins["parsed"]["type"].as_str(), Some("createAccount" | "create")))
        .filter_map(|ins| ins["parsed"]["info"]["lamports"].as_i64())
        .sum();
    let mut net = 0.0;
    if input_sol > 0.0 {
        let i = wallet_index(result, wallet);
        if let (Some(pre), Some(post)) =
            (meta["preBalances"][i].as_i64(), meta["postBalances"][i].as_i64())
        {
            let delta = (post - pre) as f64 / 1e9;
            net = (-delta - fee - input_sol).max(0.0);
        }
    }
    (gross as f64 / 1e9, net, fee)
}

/// Custom program error code in an RPC error value
/// (`{"InstructionError":[3,{"Custom":6024}]}` → 6024).
pub fn custom_error_code(err: &str) -> Option<i64> {
    let at = err.find("Custom")? + "Custom".len();
    let rest = err[at..].trim_start_matches(['\'', '"']).trim_start();
    let rest = rest.strip_prefix([':', '=']).unwrap_or(rest).trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Error codes after which a failed sell re-quotes (slippage / amount).
pub const NONSIMULATION_ABORT_CODES: [i64; 3] = [6024, 1, 0x1771];

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tx() -> Value {
        json!({
            "meta": {
                "err": null, "fee": 5000,
                "preBalances": [1_000_000_000i64, 0], "postBalances": [1_499_995_000i64, 0],
                "preTokenBalances": [{"accountIndex": 3, "mint": "M", "owner": "W", "uiTokenAmount": {"amount": "100"}}],
                "postTokenBalances": [
                    {"accountIndex": 3, "mint": "M", "owner": "W", "uiTokenAmount": {"amount": "350"}},
                    {"accountIndex": 4, "mint": "M", "owner": "X", "uiTokenAmount": {"amount": "999"}}
                ],
                "innerInstructions": [{"instructions": [
                    {"parsed": {"type": "createAccount", "info": {"lamports": 2_039_280}}},
                    {"parsed": {"type": "transfer", "info": {"lamports": 7}}}
                ]}]
            },
            "transaction": {"message": {"accountKeys": [{"pubkey": "W"}, {"pubkey": "P"}]}}
        })
    }

    #[test]
    fn reads_proceeds_delivery_and_rent() {
        let (rx, fee) = sol_proceeds(&tx(), "W").unwrap();
        assert!((rx - 0.5).abs() < 1e-12);
        assert!((fee - 0.000005).abs() < 1e-15);
        assert_eq!(token_delivered(&tx(), "M", "W"), Some(250));
        assert_eq!(token_delivered(&tx(), "Z", "W"), None);
        let (gross, net, _) = rent_net_fee(&tx(), "W", 0.0);
        assert!((gross - 0.00203928).abs() < 1e-12);
        assert_eq!(net, 0.0);
        let mut failed = tx();
        failed["meta"]["err"] = json!({"InstructionError": [3, {"Custom": 6024}]});
        assert!(sol_proceeds(&failed, "W").is_none());
    }

    #[test]
    fn extracts_custom_codes() {
        assert_eq!(custom_error_code("{'InstructionError': [3, {'Custom': 6024}]}"), Some(6024));
        assert_eq!(custom_error_code(r#"{"InstructionError":[2,{"Custom":1}]}"#), Some(1));
        assert_eq!(custom_error_code("timeout"), None);
    }
}
