//! Market-condition auto-tune: SOL price/momentum (CoinGecko) and PumpSwap
//! venue volume (DeFiLlama) float the four USD/swap discovery levers.
//! Quality gates are never touched, every lever is clamped, and stale or
//! missing conditions fall back to the user's static gates exactly.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sources::f;

use crate::config::AutofeedConfig;

/// $69k graduation mcap at SOL=$168 (85-SOL curve).
pub const GRAD_MCAP_USD_PER_SOL: f64 = 410.7;
/// Older conditions → user-only gates.
pub const MAX_CONDITION_AGE_S: f64 = 6.0 * 3600.0;
const MOMENTUM_WEIGHT: f64 = 0.3;
const RATIO_MIN: f64 = 0.5;
const RATIO_MAX: f64 = 1.5;
const VOL_CAP_USD: f64 = 200_000.0;
const SWAPS_CAP: f64 = 5_000.0;
const LIQ_CAP_USD: f64 = 100_000.0;
const MCAP_CAP_USD: f64 = 250_000.0;
const COINGECKO_SOL_CHART: &str = "https://api.coingecko.com/api/v3/coins/solana/market_chart";
const LLAMA_DEXS_SOLANA: &str = "https://api.llama.fi/overview/dexs/solana";
/// DeFiLlama rows younger than this may still be filling.
const LLAMA_SETTLED_MIN_AGE_S: f64 = 26.0 * 3600.0;

/// A market snapshot (every field but `fetched_at` optional).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Conditions {
    pub fetched_at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sol_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sol_chg_24h_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub venue_vol_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub venue_ratio: Option<f64>,
}

/// The gates actually enforced.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Gates {
    pub min_mcap_usd: f64,
    pub min_volume_usd: f64,
    pub min_swaps: i64,
    pub min_liquidity_usd: f64,
}

impl Gates {
    pub fn user(cf: &AutofeedConfig) -> Gates {
        Gates {
            min_mcap_usd: cf.min_mcap_usd,
            min_volume_usd: cf.min_volume_usd,
            min_swaps: cf.min_swaps,
            min_liquidity_usd: cf.min_liquidity_usd,
        }
    }
}

fn clamp(x: f64, lo: f64, hi: f64) -> f64 {
    lo.max(hi.min(x))
}

/// Map conditions → effective gates (pure).
pub fn tuned_gates(c: &Conditions, cf: &AutofeedConfig) -> Gates {
    let min_mcap = match c.sol_usd {
        Some(sol) => {
            clamp(cf.min_mcap_usd.max(GRAD_MCAP_USD_PER_SOL * sol * cf.auto_tune_mcap_grad_discount), 0.0, MCAP_CAP_USD)
        }
        None => cf.min_mcap_usd,
    };
    let scale = match c.venue_ratio {
        Some(ratio) => {
            let momentum = c.sol_chg_24h_pct.map_or(1.0, |chg| 1.0 + MOMENTUM_WEIGHT * clamp(chg / 10.0, -1.0, 1.0));
            clamp(ratio * momentum, RATIO_MIN, RATIO_MAX)
        }
        None => 1.0,
    };
    Gates {
        min_mcap_usd: min_mcap,
        min_volume_usd: clamp(cf.min_volume_usd * scale, cf.min_volume_usd, VOL_CAP_USD),
        min_swaps: cf.min_swaps.max(clamp(cf.min_swaps as f64 * scale, 0.0, SWAPS_CAP).round_ties_even() as i64),
        min_liquidity_usd: clamp(cf.min_liquidity_usd, cf.min_liquidity_usd, LIQ_CAP_USD),
    }
}

/// Effective gates given the last conditions (user gates when tuning is off
/// or the conditions are stale).
pub fn effective_gates(c: Option<&Conditions>, cf: &AutofeedConfig, now: f64) -> Gates {
    match c {
        Some(c) if cf.auto_tune_enabled && now - c.fetched_at <= MAX_CONDITION_AGE_S => tuned_gates(c, cf),
        _ => Gates::user(cf),
    }
}

/// Current-activity (5 m) floors: explicit settings, else the effective
/// 1 h floors as a 5-minute pace (÷12).
pub fn live_flow_floor_5m(eff: &Gates, cf: &AutofeedConfig) -> (f64, i64) {
    let vol5 = if cf.min_live_volume_5m_usd > 0.0 { cf.min_live_volume_5m_usd } else { eff.min_volume_usd / 12.0 };
    let sw5 = if cf.min_live_swaps_5m > 0 { cf.min_live_swaps_5m } else { (eff.min_swaps / 12).max(1) };
    (vol5, sw5)
}

/// DeFiLlama daily (ts, PumpSwap volume) rows → (latest volume, ratio to
/// the settled median).
///
/// DeFiLlama appends an exact duplicate of yesterday as today's row (a
/// copy-forward placeholder): an exact-equal latest is used as-is.  A
/// genuinely fresh partial day is projected to a full day (≥6 h elapsed).
/// Echoed settled rows count once.
pub fn parse_llama_breakdown(rows: &[(i64, f64)], now: f64) -> Option<(f64, f64)> {
    let pts: Vec<(f64, f64)> = rows.iter().filter(|(_, v)| *v > 0.0).map(|(t, v)| (*t as f64, *v)).collect();
    let &(latest_ts, mut latest) = pts.last()?;
    let echo = pts.len() >= 2 && pts[pts.len() - 2].1 == latest;
    let day = 24.0 * 3600.0;
    if latest_ts > now - day && !echo {
        let elapsed = (now - latest_ts).max(0.25 * day).min(day);
        latest = latest * day / elapsed;
    }
    let mut settled: Vec<f64> = Vec::new();
    for &(ts, v) in &pts {
        if now - ts < LLAMA_SETTLED_MIN_AGE_S || settled.last() == Some(&v) {
            continue;
        }
        settled.push(v);
    }
    if settled.is_empty() || latest <= 0.0 {
        return None;
    }
    settled.sort_by(f64::total_cmp);
    let (n, mid) = (settled.len(), settled.len() / 2);
    let median = if n % 2 == 1 { settled[mid] } else { (settled[mid - 1] + settled[mid]) / 2.0 };
    (median > 0.0).then(|| (latest, latest / median))
}

/// Fetch fresh conditions (`None` when nothing usable came back).
pub async fn fetch_conditions(now: f64) -> Option<Conditions> {
    let mut out = Conditions { fetched_at: now, ..Default::default() };
    let timeout = Duration::from_secs(8);
    if let Some(chart) =
        sources::http::get_json(COINGECKO_SOL_CHART, &[("vs_currency", "usd"), ("days", "8")], timeout).await
    {
        let prices: Vec<(f64, f64)> =
            chart["prices"].as_array().into_iter().flatten().map(|p| (f(&p[0]), f(&p[1]))).collect();
        if let Some(&(_, sol_now)) = prices.last() {
            let day_ago = prices.iter().rev().find(|(t, _)| t / 1000.0 <= now - 86_400.0);
            if let (true, Some(&(_, then))) = (sol_now > 0.0, day_ago) {
                out.sol_usd = Some(sol_now);
                out.sol_chg_24h_pct = Some((sol_now / then - 1.0) * 100.0);
            }
        }
    }
    if let Some(data) = sources::http::get_json(LLAMA_DEXS_SOLANA, &[], timeout).await {
        let rows: Vec<(i64, f64)> = data["totalDataChartBreakdown"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|pt| (pt[0].as_f64().unwrap_or(0.0) as i64, f(pt.get(1).map_or(&Value::Null, |b| &b["PumpSwap"]))))
            .collect();
        if let Some((vol, ratio)) = parse_llama_breakdown(&rows, now) {
            out.venue_vol_usd = Some(vol);
            out.venue_ratio = Some(ratio);
        }
    }
    (out.sol_usd.is_some() || out.venue_ratio.is_some()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llama_echo_and_projection() {
        let day = 86_400i64;
        let now = (10 * day + 12 * 3600) as f64;
        // settled days 100/200/300, then a fresh half day of 50 → 100 projected
        let rows = [(6 * day, 100.0), (7 * day, 200.0), (8 * day, 300.0), (10 * day, 50.0)];
        let (vol, ratio) = parse_llama_breakdown(&rows, now).unwrap_or_default();
        assert_eq!((vol, ratio), (100.0, 0.5));
        // echo: today's row equals yesterday's → used as-is, counted once
        let rows = [(7 * day, 200.0), (8 * day, 300.0), (9 * day, 300.0), (10 * day, 300.0)];
        assert_eq!(parse_llama_breakdown(&rows, now), Some((300.0, 1.2)));
    }

    #[test]
    fn tuned_gates_clamp() {
        let cf = AutofeedConfig::default();
        let hot = Conditions {
            fetched_at: 0.0,
            sol_usd: Some(200.0),
            sol_chg_24h_pct: Some(50.0),
            venue_ratio: Some(3.0),
            ..Default::default()
        };
        let g = tuned_gates(&hot, &cf);
        // $25k / 300 floors (2026-12-17 tradeability restore) × 1.5 hot scale = $37,500 / 450.
        assert_eq!((g.min_mcap_usd, g.min_volume_usd, g.min_swaps), (20_000.0, 37_500.0, 450));
        let cold = Conditions { venue_ratio: Some(0.1), ..hot };
        assert_eq!(tuned_gates(&cold, &cf).min_swaps, 300);
        assert_eq!(effective_gates(Some(&hot), &cf, MAX_CONDITION_AGE_S + 1.0), Gates::user(&cf));
    }
}
