//! Pre-feed trade-flow quality: read the candidate's recent PumpSwap swaps
//! from the chain and reject mechanical markets (thin tape, dust farming,
//! too few actors, one wallet supplying the volume) before a session opens.
//! Price direction is deliberately not a reason here.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chain::swaps::{self, Side};
use chain::{RpcClient, WSOL_MINT};
use domain::numeric::{median, py_round, py_sum};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sources::history::Scan;
use sources::{dexscreener, f, s};

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct QualityConfig {
    pub enabled: bool,
    pub max_swaps: usize,
    pub lookback_seconds: f64,
    pub timeout_seconds: f64,
    pub min_swaps: usize,
    pub min_unique_traders: usize,
    pub min_median_trade_sol: f64,
    pub dust_threshold_sol: f64,
    pub max_dust_share: f64,
    pub max_top_wallet_volume_share: f64,
    // Continuity gate (2026-12-13): 90 s buckets over the sampled span;
    // samples spanning < `motion_min_span_seconds` are a truncated burst
    // and skip the coverage rules (recency still applies).
    pub motion_bucket_seconds: i64,
    pub motion_min_bucket_coverage: f64,
    pub motion_max_quiet_bucket_run: i64,
    pub motion_max_recency_seconds: f64,
    pub motion_min_span_seconds: f64,
}

impl Default for QualityConfig {
    fn default() -> Self {
        QualityConfig {
            enabled: true,
            max_swaps: 600,
            lookback_seconds: 1800.0,
            timeout_seconds: 20.0,
            min_swaps: 12,
            min_unique_traders: 6,
            min_median_trade_sol: 0.005,
            dust_threshold_sol: 0.005,
            max_dust_share: 0.60,
            max_top_wallet_volume_share: 0.65,
            motion_bucket_seconds: 90,
            motion_min_bucket_coverage: 0.50,
            motion_max_quiet_bucket_run: 3,
            motion_max_recency_seconds: 180.0,
            motion_min_span_seconds: 600.0,
        }
    }
}

/// `verdict`: pass | reject | unavailable.
#[derive(Debug, Clone, Serialize)]
pub struct QualityVerdict {
    pub mint: String,
    pub verdict: String,
    pub reasons: Vec<String>,
    pub metrics: Map<String, Value>,
    pub source: String,
}

impl QualityVerdict {
    fn new(mint: &str) -> Self {
        QualityVerdict {
            mint: mint.into(),
            verdict: "unavailable".into(),
            reasons: Vec::new(),
            metrics: Map::new(),
            source: "chain".into(),
        }
    }

    fn unavailable(mint: &str, reason: &str) -> Self {
        QualityVerdict { reasons: vec![reason.into()], ..Self::new(mint) }
    }
}

/// One normalised pool swap.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Swap {
    #[serde(default)]
    pub time: f64,
    #[serde(default)]
    pub price: f64,
    #[serde(default)]
    pub sol: f64,
    #[serde(default)]
    pub side: String,
    #[serde(default)]
    pub trader: String,
}

/// Classify normalised pool swaps.
pub fn evaluate_trades(trades: &[Swap], cfg: &QualityConfig, mint: &str) -> QualityVerdict {
    let mut v = QualityVerdict::new(mint);
    if trades.is_empty() {
        v.reasons = vec!["no_trade_data".into()];
        return v;
    }
    let valid: Vec<&Swap> = trades.iter().filter(|t| t.sol > 0.0).collect();
    let n = valid.len();
    v.metrics.insert("swaps".into(), json!(n));
    if n < cfg.min_swaps {
        v.verdict = "reject".into();
        v.reasons = vec![format!("thin_tape_{n}")];
        return v;
    }
    let amounts: Vec<f64> = valid.iter().map(|t| t.sol).collect();
    let total = py_sum(amounts.iter().copied());
    let med = median(&amounts);
    let dust = amounts.iter().filter(|a| **a < cfg.dust_threshold_sol).count() as f64 / n as f64;
    let mut per_wallet: HashMap<&str, f64> = HashMap::new();
    for t in &valid {
        if !t.trader.is_empty() {
            *per_wallet.entry(t.trader.as_str()).or_insert(0.0) += t.sol;
        }
    }
    let unique = per_wallet.len();
    let top_wallet = if total > 0.0 { per_wallet.values().copied().fold(0.0, f64::max) / total } else { 0.0 };
    let buy = py_sum(valid.iter().filter(|t| t.side == "buy").map(|t| t.sol));
    let first = valid.iter().fold(valid[0], |a, b| if b.time < a.time { b } else { a });
    let last = valid.iter().fold(valid[0], |a, b| if b.time > a.time { b } else { a });
    let (p0, p1) = (first.price, last.price);
    // ── Continuity of motion (2026-12-13) ────────────────────────────────
    let (t_first, t_last) = (first.time, last.time);
    let span = (t_last - t_first).max(0.0);
    let bucket_s = cfg.motion_bucket_seconds.max(10) as f64;
    let n_buckets = if span > 0.0 { (span / bucket_s) as i64 + 1 } else { 1 };
    let traded_buckets: std::collections::HashSet<i64> =
        valid.iter().map(|t| (((t.time - t_first) / bucket_s) as i64).max(0)).collect();
    let coverage = if n_buckets > 0 { traded_buckets.len() as f64 / n_buckets as f64 } else { 0.0 };
    let (mut longest_quiet, mut run) = (0i64, 0i64);
    for b in 0..n_buckets {
        if traded_buckets.contains(&b) {
            run = 0;
        } else {
            run += 1;
            longest_quiet = longest_quiet.max(run);
        }
    }
    let mut times: Vec<f64> = valid.iter().map(|t| t.time).collect();
    times.sort_by(|a, b| a.total_cmp(b));
    let max_gap = if times.len() > 1 { times.windows(2).map(|w| w[1] - w[0]).fold(0.0f64, f64::max) } else { span };
    let recency = if t_last > 0.0 { Some((now() - t_last).max(0.0)) } else { None };
    let motion_judged = span >= cfg.motion_min_span_seconds;
    let m = &mut v.metrics;
    m.insert("volume_sol".into(), json!(py_round(total, 6)));
    m.insert("buy_volume_sol".into(), json!(py_round(buy, 6)));
    m.insert("sell_volume_sol".into(), json!(py_round(total - buy, 6)));
    m.insert("median_trade_sol".into(), json!(py_round(med, 8)));
    m.insert("dust_share".into(), json!(py_round(dust, 6)));
    m.insert("unique_traders".into(), json!(unique));
    m.insert("top_wallet_volume_share".into(), json!(py_round(top_wallet, 6)));
    m.insert("window_seconds".into(), json!((span as i64).max(0)));
    m.insert(
        "price_change_pct".into(),
        if p0 > 0.0 { json!(py_round((p1 / p0 - 1.0) * 100.0, 4)) } else { Value::Null },
    );
    m.insert("motion_span_seconds".into(), json!(py_round(span, 1)));
    m.insert("motion_buckets".into(), json!(n_buckets));
    m.insert("motion_bucket_coverage".into(), json!(py_round(coverage, 4)));
    m.insert("motion_longest_quiet_run".into(), json!(longest_quiet));
    m.insert("motion_max_gap_seconds".into(), json!(py_round(max_gap, 1)));
    m.insert("motion_recency_seconds".into(), recency.map_or(Value::Null, |r| json!(py_round(r, 1))));
    m.insert("motion_judged".into(), json!(motion_judged));

    if dust > cfg.max_dust_share && med < cfg.min_median_trade_sol {
        v.reasons.push(format!("dust_farm_{:.0}pct_med{med:.5}", dust * 100.0));
    }
    if unique < cfg.min_unique_traders {
        v.reasons.push(format!("single_actor_tape_{unique}wallets"));
    }
    if top_wallet > cfg.max_top_wallet_volume_share {
        v.reasons.push(format!("wallet_volume_control_{:.0}pct", top_wallet * 100.0));
    }
    if motion_judged {
        if coverage < cfg.motion_min_bucket_coverage {
            v.reasons.push(format!("no_motion_coverage_{:.0}pct_{n_buckets}buckets", coverage * 100.0));
        } else if longest_quiet > cfg.motion_max_quiet_bucket_run {
            v.reasons.push(format!("no_motion_gap_{longest_quiet}quiet_buckets"));
        } else if let Some(r) = recency
            && r > cfg.motion_max_recency_seconds
        {
            v.reasons.push(format!("no_motion_stale_{r:.0}s"));
        }
    } else if let Some(r) = recency
        && r > cfg.motion_max_recency_seconds
        && cfg.motion_max_recency_seconds > 0.0
    {
        v.reasons.push(format!("no_motion_stale_{r:.0}s"));
    }
    v.verdict = (if v.reasons.is_empty() { "pass" } else { "reject" }).into();
    v
}

/// Lexicographically first signer (the taker of a normal PumpSwap swap).
/// Mirrors Python `_signer` exactly: object-form keys contribute their
/// `pubkey` only when `signer` is true, but a BARE STRING key counts as a
/// signer unconditionally (legacy-format transactions).  The asymmetry is
/// a Python quirk replicated for parity — bare-string account keys from
/// legacy txs are all "signers" in the oracle, so the lexicographic min
/// over the whole key list is what Python returns for those payloads.
fn signer(tx: &Value) -> String {
    let mut signers: Vec<&str> = tx["transaction"]["message"]["accountKeys"]
        .as_array()
        .map(|keys| {
            keys.iter()
                .filter_map(|k| match k {
                    Value::Object(_) => (k["signer"] == true).then(|| k["pubkey"].as_str()).flatten(),
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                })
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    signers.sort_unstable();
    signers.first().map_or_else(String::new, |s| (*s).to_string())
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Read the newest in-window pool swaps and judge them.  When a recordings
/// DB is supplied, probed trades are also persisted as `source='watch'`
/// 1-second candles (2026-12-13, Python parity) so tick-0 calibration unions
/// this tail instead of refetching it; persistence failure never changes
/// the verdict.
///
/// Python wraps the whole body in try/except → `unavailable/probe_unavailable`
/// on ANY failure.  Rust surfaces are infallible (`Value` indexing, empty
/// scans), so the only equivalent failure channel is a panic; poison the
/// future into `tokio::task::JoinError` and map it the same way rather
/// than letting the caller observe a wedged probe.  (Callers already
/// timeout-guard at 30 s; a panic there still lands fail-closed.)
pub async fn probe(mint: &str, cfg: &QualityConfig) -> QualityVerdict {
    probe_with_db(mint, cfg, None).await
}

/// [`probe`] plus optional watch persistence into `db`
/// (`source='watch'`, best-effort).
pub async fn probe_with_db(mint: &str, cfg: &QualityConfig, db: Option<&store::RecordingsDb>) -> QualityVerdict {
    if !cfg.enabled {
        return QualityVerdict { verdict: "pass".into(), source: "disabled".into(), ..QualityVerdict::new(mint) };
    }
    let db_path = db.map(|d| d.path().to_path_buf());
    match tokio::spawn(probe_inner(mint.to_string(), cfg.clone(), db_path)).await {
        Ok(v) => v,
        Err(_) => QualityVerdict::unavailable(mint, "probe_unavailable"),
    }
}

async fn probe_inner(mint: String, cfg: QualityConfig, db_path: Option<std::path::PathBuf>) -> QualityVerdict {
    let mint = &mint;
    let cfg = &cfg;
    let pairs = dexscreener::pairs_by_mints(&[mint.to_string()]).await.remove(mint).unwrap_or_default();
    let pumps: Vec<&Value> =
        pairs.iter().filter(|p| p["dexId"] == "pumpswap" && !s(&p["pairAddress"]).is_empty()).collect();
    let pair = pumps
        .iter()
        .find(|p| p["quoteToken"]["address"] == WSOL_MINT)
        .or_else(|| pumps.iter().max_by(|a, b| f(&a["liquidity"]["usd"]).total_cmp(&f(&b["liquidity"]["usd"]))));
    let Some(pair) = pair else { return QualityVerdict::unavailable(mint, "no_pumpswap_pair") };
    let quote_mint = s(&pair["quoteToken"]["address"]);
    let mut q2s = 1.0;
    if quote_mint != WSOL_MINT {
        let (pn, pu) = (f(&pair["priceNative"]), f(&pair["priceUsd"]));
        let quote_usd = if pn > 0.0 && pu > 0.0 { pu / pn } else { 0.0 };
        let sol = sources::solusd::spot().await;
        q2s = if quote_usd > 0.0 && sol > 0.0 { quote_usd / sol } else { 0.0 };
        if q2s <= 0.0 {
            return QualityVerdict::unavailable(mint, "no_quote_sol_price");
        }
    }
    if quote_mint.is_empty() {
        return QualityVerdict::unavailable(mint, "no_pumpswap_pair");
    }
    let Some((lower, upper)) = sources::history::bounds(now(), cfg.lookback_seconds) else {
        return QualityVerdict::unavailable(mint, "no_trade_data");
    };
    let rpc = RpcClient::public();
    let scan = Scan {
        rpc: &rpc,
        deadline: Instant::now() + Duration::from_secs_f64(cfg.timeout_seconds),
        lower,
        upper,
        max_sigs: cfg.max_swaps,
    };
    let parse = |tx: &Value| {
        swaps::parse_pool_swap(tx, mint, &quote_mint, q2s, 0.0).map(|p| Swap {
            time: p.time as f64,
            price: p.price,
            sol: p.sol,
            side: (if p.side == Side::Buy { "buy" } else { "sell" }).into(),
            trader: signer(tx),
        })
    };
    match scan.account(&s(&pair["pairAddress"]), parse).await {
        Some(trades) if !trades.is_empty() => {
            // Persist the probe tail for tick-0 calibration (best-effort;
            // the verdict is computed from `trades` regardless).
            if let Some(path) = &db_path {
                let prints: Vec<swaps::Print> = trades
                    .iter()
                    .map(|t| swaps::Print {
                        time: t.time as i64,
                        price: t.price,
                        sol: t.sol,
                        side: if t.side == "buy" { Side::Buy } else { Side::Sell },
                        pool_sol: 0.0,
                    })
                    .collect();
                let candles = swaps::candles_from_prints(prints);
                if !candles.is_empty() {
                    let db = store::RecordingsDb::new(path.as_path(), store::RecordingsCorpus::Unseen, path.as_path());
                    let _ = &db;
                    if let Err(e) = db.save_mint_history_source(mint, &candles, "watch") {
                        tracing::debug!("[MarketQuality] {}… watch persist failed: {e}", &mint[..mint.len().min(8)]);
                    }
                }
            }
            evaluate_trades(&trades, cfg, mint)
        }
        _ => QualityVerdict::unavailable(mint, "no_trade_data"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn tape(n: usize, wallets: usize, t0: f64, step: f64) -> Vec<Swap> {
        (0..n)
            .map(|i| Swap {
                time: t0 + i as f64 * step,
                price: 1.0 + i as f64 * 0.001,
                sol: 0.05,
                side: if i % 3 == 0 { "sell".into() } else { "buy".into() },
                trader: format!("W{}", i % wallets),
            })
            .collect()
    }

    /// The user's motion definition: a print every ~30 s with ordinary
    /// pauses — continuous, not hyperactive — must pass.
    #[test]
    fn slow_but_continuous_tape_passes() {
        let t = now();
        let rows = tape(40, 30, t - 40.0 * 30.0, 30.0);
        let v = evaluate_trades(&rows, &QualityConfig::default(), "M");
        assert_eq!(v.verdict, "pass", "{:?}", v.reasons);
        assert_eq!(v.metrics["motion_bucket_coverage"], json!(1.0));
    }

    #[test]
    fn burst_then_silence_is_rejected() {
        let t = now();
        let mut rows = tape(30, 25, t - 1800.0, 5.0);
        rows.extend(tape(3, 3, t - 60.0, 30.0));
        let v = evaluate_trades(&rows, &QualityConfig::default(), "M");
        assert_eq!(v.verdict, "reject");
        assert!(v.reasons.iter().any(|r| r.starts_with("no_motion_")), "{:?}", v.reasons);
    }

    #[test]
    fn stale_last_print_is_rejected() {
        let t = now();
        // ends ~10 min ago
        let rows = tape(40, 30, t - 1800.0, 30.0);
        let v = evaluate_trades(&rows, &QualityConfig::default(), "M");
        assert_eq!(v.verdict, "reject");
        assert!(v.reasons.iter().any(|r| r.starts_with("no_motion_stale_")), "{:?}", v.reasons);
    }

    #[test]
    fn truncated_burst_sample_skips_coverage_rules() {
        let t = now();
        let rows = tape(60, 40, t - 120.0, 2.0);
        let v = evaluate_trades(&rows, &QualityConfig::default(), "M");
        assert_eq!(v.metrics["motion_judged"], json!(false));
        assert_eq!(v.verdict, "pass", "{:?}", v.reasons);
    }
}
