//! Parse confirmed swap transactions (`getTransaction`, jsonParsed) into
//! prints, and prints into 1-second candles.

use std::collections::{BTreeMap, HashSet};

use domain::Candle;
use serde_json::Value;

/// pump.fun curve constants (1B supply, ~85.0054 SOL virtual credit).
pub const CURVE_VIRTUAL_SOL: f64 = 85.0054;
pub const CURVE_SUPPLY_TOKENS: f64 = 1_000_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

/// One on-chain swap print.
#[derive(Debug, Clone, PartialEq)]
pub struct Print {
    pub time: i64,
    pub price: f64,
    /// Quote leg in SOL.
    pub sol: f64,
    pub side: Side,
    pub pool_sol: f64,
}

fn account_keys(tx: &Value) -> Vec<(&str, bool)> {
    tx["transaction"]["message"]["accountKeys"]
        .as_array()
        .map(|keys| {
            keys.iter()
                .filter_map(|k| match k {
                    Value::String(s) => Some((s.as_str(), false)),
                    Value::Object(_) => Some((k["pubkey"].as_str()?, k["signer"].as_bool().unwrap_or(false))),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn ui_amount(tb: &Value, default_decimals: i32) -> Option<(f64, i32)> {
    let ui = &tb["uiTokenAmount"];
    let raw: f64 = ui["amount"].as_str()?.parse().ok()?;
    let dec = ui["decimals"].as_i64().map_or(default_decimals, |d| d as i32);
    Some((raw, dec))
}

/// A bonding-curve swap seen from the curve PDA's SOL and token balances.
pub fn parse_curve_swap(tx: &Value, curve_pda: &str) -> Option<Print> {
    let block_time = tx["blockTime"].as_i64()?;
    let meta = tx.get("meta").filter(|m| !m.is_null())?;
    let idx = account_keys(tx).iter().position(|(k, _)| *k == curve_pda)?;
    let pre = meta["preBalances"].as_array().filter(|a| !a.is_empty())?;
    let post = meta["postBalances"].as_array().filter(|a| !a.is_empty())?;
    let sol_pre = pre.get(idx)?.as_f64()? / 1e9;
    let sol_post = post.get(idx)?.as_f64()? / 1e9;
    let sol_delta = sol_post - sol_pre;
    let mut decimals = 6;
    let mut find = |key: &str| -> Option<f64> {
        let mut out = None;
        for tb in meta[key].as_array().into_iter().flatten() {
            if tb["owner"].as_str() == Some(curve_pda) {
                let (raw, dec) = ui_amount(tb, 6)?;
                decimals = dec;
                out = Some(raw);
            }
        }
        out
    };
    let tok_pre = find("preTokenBalances")?;
    let tok_post = find("postTokenBalances")?;
    let scale = 10f64.powi(decimals.max(1));
    let tok_delta = (tok_post - tok_pre) / scale;
    if tok_delta.abs() < 1.0 || sol_delta.abs() < 1e-9 {
        return None;
    }
    let price = (sol_post + CURVE_VIRTUAL_SOL) / (CURVE_SUPPLY_TOKENS - tok_post / scale).max(1.0);
    Some(Print {
        time: block_time,
        price,
        sol: sol_delta.abs(),
        side: if tok_delta < 0.0 { Side::Buy } else { Side::Sell },
        pool_sol: sol_post,
    })
}

/// A pool swap: the unique non-signer owner holding both legs is the pool.
/// `v_quote` is the pool's virtual quote credit (quote units) and
/// `quote_to_sol` converts the quote leg to SOL.
pub fn parse_pool_swap(
    tx: &Value,
    token_mint: &str,
    quote_mint: &str,
    quote_to_sol: f64,
    v_quote: f64,
) -> Option<Print> {
    let block_time = tx["blockTime"].as_i64()?;
    let meta = tx.get("meta").filter(|m| !m.is_null())?;
    let q2s = if quote_to_sol == 0.0 || quote_to_sol.is_nan() { 1.0 } else { quote_to_sol }.max(0.0);
    let signers: HashSet<&str> = account_keys(tx).into_iter().filter(|(_, s)| *s).map(|(k, _)| k).collect();
    let empty = Vec::new();
    let pre = meta["preTokenBalances"].as_array().unwrap_or(&empty);
    let post = meta["postTokenBalances"].as_array().unwrap_or(&empty);
    let owners = |entries: &Vec<Value>, mint: &str| -> HashSet<String> {
        entries
            .iter()
            .filter(|tb| tb["mint"].as_str() == Some(mint))
            .filter_map(|tb| tb["owner"].as_str().filter(|o| !o.is_empty()).map(str::to_string))
            .collect()
    };
    let mut cands = owners(pre, token_mint);
    for set in [owners(pre, quote_mint), owners(post, token_mint), owners(post, quote_mint)] {
        cands.retain(|o| set.contains(o));
    }
    cands.retain(|o| !signers.contains(o.as_str()));
    if cands.len() != 1 {
        return None;
    }
    let pool = cands.into_iter().next()?;
    let owned = |entries: &Vec<Value>, mint: &str| -> Option<f64> {
        let tb = entries.iter().find(|tb| tb["mint"].as_str() == Some(mint) && tb["owner"].as_str() == Some(&pool))?;
        let (raw, dec) = ui_amount(tb, 9)?;
        Some(raw / 10f64.powi(dec))
    };
    let (tok_pre, tok_post) = (owned(pre, token_mint)?, owned(post, token_mint)?);
    let (q_pre, q_post) = (owned(pre, quote_mint)?, owned(post, quote_mint)?);
    let (tok_delta, q_delta) = (tok_post - tok_pre, q_post - q_pre);
    if tok_delta.abs() < 1.0 || q_delta.abs() < 1e-9 || tok_post <= 0.0 || q_post <= 0.0 {
        return None;
    }
    Some(Print {
        time: block_time,
        price: (q_post + v_quote) * q2s / tok_post,
        sol: q_delta.abs() * q2s,
        side: if tok_delta > 0.0 { Side::Sell } else { Side::Buy },
        pool_sol: q_post * q2s,
    })
}

/// 1-second OHLCV candles from prints (stable time order).
pub fn candles_from_prints(mut prints: Vec<Print>) -> Vec<Candle> {
    prints.sort_by_key(|p| p.time);
    let mut out: BTreeMap<i64, Candle> = BTreeMap::new();
    for p in prints {
        let c = out.entry(p.time).or_insert(Candle {
            time: p.time,
            open: p.price,
            high: p.price,
            low: p.price,
            close: p.price,
            pool_sol: p.pool_sol,
            ..Candle::default()
        });
        c.high = c.high.max(p.price);
        c.low = c.low.min(p.price);
        c.close = p.price;
        c.volume += p.sol;
        if p.pool_sol != 0.0 {
            c.pool_sol = p.pool_sol;
        }
        match p.side {
            Side::Buy => c.buy_volume += p.sol,
            Side::Sell => c.sell_volume += p.sol,
        }
    }
    out.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tb(owner: &str, mint: &str, amount: u64, dec: i64) -> Value {
        json!({"owner": owner, "mint": mint, "uiTokenAmount": {"amount": amount.to_string(), "decimals": dec}})
    }

    #[test]
    fn curve_buy() {
        let tx = json!({
            "blockTime": 100,
            "transaction": {"message": {"accountKeys": [{"pubkey": "user", "signer": true}, {"pubkey": "curve", "signer": false}]}},
            "meta": {"preBalances": [5e9, 10e9], "postBalances": [4e9, 11e9],
                     "preTokenBalances": [tb("curve", "M", 800_000_000_000_000, 6)],
                     "postTokenBalances": [tb("curve", "M", 790_000_000_000_000, 6)]}
        });
        let p = parse_curve_swap(&tx, "curve").unwrap_or_else(|| unreachable!());
        assert_eq!(p.side, Side::Buy);
        assert_eq!(p.sol, 1.0);
        assert_eq!(p.price, (11.0 + CURVE_VIRTUAL_SOL) / (1e9 - 790_000_000.0));
    }

    #[test]
    fn pool_sell_and_candles() {
        let q = crate::WSOL_MINT;
        let tx = json!({
            "blockTime": 7,
            "transaction": {"message": {"accountKeys": [{"pubkey": "user", "signer": true}]}},
            "meta": {"preTokenBalances": [tb("pool", "M", 1_000_000_000, 6), tb("pool", q, 50_000_000_000, 9), tb("user", "M", 5_000_000, 6)],
                     "postTokenBalances": [tb("pool", "M", 1_005_000_000, 6), tb("pool", q, 49_000_000_000, 9), tb("user", q, 1, 9)]}
        });
        let p = parse_pool_swap(&tx, "M", q, 1.0, 17.5).unwrap_or_else(|| unreachable!());
        assert_eq!(p.side, Side::Sell);
        assert_eq!(p.price, (49.0 + 17.5) / 1005.0);
        let c = candles_from_prints(vec![p.clone(), Print { price: 2.0, side: Side::Buy, ..p }]);
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].high, c[0].close, c[0].buy_volume, c[0].sell_volume), (2.0, 2.0, 1.0, 1.0));
    }
}
