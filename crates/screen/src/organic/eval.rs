//! The holder verdict: a pure function of normalised holder rows.
//!
//! Some bundling is fine.  Coordination fingerprints (identical holdings,
//! shared funders, funding bursts, similar SOL balances, launch-window
//! co-buys, fresh wallets) feed the risk score; a candidate is rejected only
//! when a cluster or the top holders control a dominant share of supply, a
//! single holder or the dev is dominant, or the opt-in score gate trips.

use std::collections::{HashMap, HashSet};

use domain::numeric::{py_round, py_sum};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Funders whose name marks a CEX hot wallet (not a cluster).
pub const EXCHANGE_FUNDER_TOKENS: [&str; 19] = [
    "coinbase",
    "kraken",
    "binance",
    "okx",
    "bybit",
    "kucoin",
    "gate",
    "mexc",
    "bitget",
    "crypto.com",
    "fixedfloat",
    "changenow",
    "simpleswap",
    "robinhood",
    "revolut",
    "bitfinex",
    "htx",
    "upbit",
    "bithumb",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenConfig {
    pub enabled: bool,
    pub enforce_hard: bool,
    pub enforce_score: bool,
    pub score_threshold: f64,
    pub max_top1_pct: f64,
    pub max_top10_pct: f64,
    pub dominant_cluster_supply: f64,
    pub max_dev_hold_pct: f64,
    pub exclude_creator_holdings: bool,
    pub max_insider_supply_pct: f64,
    pub max_bundle_holder_share: f64,
    pub young_bundle_max_age_hours: f64,
    pub young_bundle_top10_max: f64,
    pub young_bundle_min_holders: i64,
    pub identical_min_holders: usize,
    pub identical_rel_tol: f64,
    pub funder_cluster_min: usize,
    pub funder_cluster_max_supply: f64,
    pub funding_burst_window_s: f64,
    pub funding_burst_min: usize,
    pub balance_cluster_min: usize,
    pub balance_rel_tol: f64,
    pub balance_max_sol: f64,
    pub launch_window_s: f64,
    pub launch_bundle_min: usize,
    pub launch_bundle_max_supply: f64,
    pub fresh_min_pct: f64,
    pub fresh_min_count: usize,
    pub fresh_max_supply: f64,
    pub union_cluster_window: usize,
    pub union_cluster_max_supply: f64,
    pub aged_token_hours: f64,
    pub aged_top1_pct: f64,
    pub aged_top10_pct: f64,
    pub aged_dominant_cluster_supply: f64,
    pub aged_fresh_min_count: usize,
    pub aged_fresh_max_supply: f64,
    pub aged_union_cluster_max_supply: f64,
    pub require_holder_data: bool,
    pub reject_memory_hours: f64,
    pub max_fetches_per_tick: usize,
    pub fetch_timeout_s: f64,
    /// Legacy compat (Python default True; fallback unreachable since the
    /// GMGN retirement — AutoFeed passes no runner).
    #[serde(default = "default_true")]
    pub allow_gmgn_fallback: bool,
}

fn default_true() -> bool {
    true
}

impl Default for ScreenConfig {
    fn default() -> Self {
        ScreenConfig {
            enabled: true,
            enforce_hard: true,
            enforce_score: false,
            score_threshold: 70.0,
            max_top1_pct: 0.10,
            max_top10_pct: 0.50,
            dominant_cluster_supply: 0.22,
            max_dev_hold_pct: 0.12,
            exclude_creator_holdings: false,
            max_insider_supply_pct: 0.10,
            max_bundle_holder_share: 0.80,
            young_bundle_max_age_hours: 2.0,
            young_bundle_top10_max: 0.05,
            young_bundle_min_holders: 1000,
            identical_min_holders: 3,
            identical_rel_tol: 0.02,
            funder_cluster_min: 3,
            funder_cluster_max_supply: 0.22,
            funding_burst_window_s: 600.0,
            funding_burst_min: 3,
            balance_cluster_min: 3,
            balance_rel_tol: 0.01,
            balance_max_sol: 5.0,
            launch_window_s: 60.0,
            launch_bundle_min: 4,
            launch_bundle_max_supply: 0.22,
            fresh_min_pct: 0.015,
            fresh_min_count: 4,
            fresh_max_supply: 0.22,
            union_cluster_window: 20,
            union_cluster_max_supply: 0.35,
            aged_token_hours: 24.0,
            aged_top1_pct: 0.10,
            aged_top10_pct: 0.65,
            aged_dominant_cluster_supply: 0.25,
            aged_fresh_min_count: 6,
            aged_fresh_max_supply: 0.25,
            aged_union_cluster_max_supply: 0.40,
            require_holder_data: false,
            reject_memory_hours: 24.0,
            max_fetches_per_tick: 3,
            fetch_timeout_s: 50.0,
            allow_gmgn_fallback: true,
        }
    }
}

/// One canonical holder row (pool/vault rows already removed).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Holder {
    pub owner: String,
    pub token_account: String,
    /// Share of supply, 0–1.
    pub pct: f64,
    /// Wallet SOL balance.
    pub sol: f64,
    pub is_new: bool,
    pub tags: Vec<String>,
    pub funder: String,
    pub funder_name: String,
    pub funded_at: f64,
    pub start_holding_at: f64,
    pub buy_count: i64,
    pub is_creator: bool,
}

impl Holder {
    fn fresh(&self, cfg: &ScreenConfig) -> bool {
        (self.is_new || self.tags.iter().any(|t| t == "fresh_wallet")) && self.pct >= cfg.fresh_min_pct
    }

    fn cex_funded(&self) -> bool {
        let name = self.funder_name.to_lowercase();
        EXCHANGE_FUNDER_TOKENS.iter().any(|t| name.contains(t))
    }
}

/// Group indices whose values are within `rel_tol` of their cluster's
/// smallest member.
fn cluster_by(values: &[f64], rel_tol: f64) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|a, b| values[*a].total_cmp(&values[*b]));
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    for i in order {
        let v = values[i];
        if let Some(last) = clusters.last_mut() {
            let anchor = values[last[0]];
            if (anchor > 0.0 && (v - anchor).abs() / anchor <= rel_tol) || (anchor == 0.0 && v == 0.0) {
                last.push(i);
                continue;
            }
        }
        clusters.push(vec![i]);
    }
    clusters
}

fn supply(rows: &[&Holder], idx: &[usize]) -> f64 {
    py_sum(idx.iter().map(|&i| rows[i].pct))
}

/// Non-CEX funder groups in first-seen order.
fn funder_groups<'a>(rows: &[&'a Holder]) -> Vec<Vec<&'a Holder>> {
    let mut order: Vec<&str> = Vec::new();
    let mut by: HashMap<&str, Vec<&Holder>> = HashMap::new();
    for h in rows.iter().copied().filter(|h| !h.funder.is_empty() && !h.cex_funded()) {
        by.entry(h.funder.as_str())
            .or_insert_with(|| {
                order.push(h.funder.as_str());
                Vec::new()
            })
            .push(h);
    }
    order.iter().filter_map(|f| by.remove(f)).collect()
}

/// Holders whose first buy is within the launch window of the earliest.
fn launch_window<'a>(rows: &[&'a Holder], window_s: f64) -> Vec<&'a Holder> {
    let t0 = rows.iter().map(|h| h.start_holding_at).filter(|t| *t > 0.0).fold(f64::INFINITY, f64::min);
    if !t0.is_finite() {
        return Vec::new();
    }
    rows.iter().copied().filter(|h| h.start_holding_at > 0.0 && h.start_holding_at - t0 <= window_s).collect()
}

/// Outcome of [`evaluate_holders`].
#[derive(Debug, Clone, PartialEq)]
pub struct Evaluation {
    /// pass | reject | unavailable
    pub verdict: &'static str,
    pub reasons: Vec<String>,
    pub metrics: Map<String, Value>,
    pub score: f64,
}

/// Verdict, reasons, metrics and a 0–100 risk score from canonical rows.
pub fn evaluate_holders(
    holders: &[Holder],
    creator: &str,
    cfg: &ScreenConfig,
    token_age_minutes: Option<f64>,
    total_holders: i64,
) -> Evaluation {
    let aged = token_age_minutes.is_some_and(|a| a > cfg.aged_token_hours * 60.0);
    let all: Vec<&Holder> = holders.iter().filter(|h| h.pct > 0.0).collect();
    let creator_rows: Vec<&Holder> = all.iter().copied().filter(|h| h.is_creator).collect();
    let mut hs: Vec<&Holder> =
        all.iter().copied().filter(|h| !(cfg.exclude_creator_holdings && h.is_creator)).collect();
    hs.sort_by(|a, b| b.pct.total_cmp(&a.pct));
    let top: Vec<&Holder> = hs.iter().copied().take(10).collect();
    let mut reasons: Vec<String> = Vec::new();
    let mut m = Map::new();
    m.insert("holders".into(), json!(hs.len()));
    m.insert("top10".into(), json!(top.len()));
    m.insert("aged".into(), json!(aged));
    m.insert("total_holders".into(), json!(total_holders));
    m.insert("creator_pct".into(), json!(py_round(py_sum(creator_rows.iter().map(|h| h.pct)), 6)));
    if all.is_empty() {
        return Evaluation { verdict: "unavailable", reasons: vec!["no_holders".into()], metrics: m, score: 0.0 };
    }
    if hs.is_empty() {
        return Evaluation { verdict: "reject", reasons: vec!["creator_only_float".into()], metrics: m, score: 100.0 };
    }
    let pick = |aged_v: f64, v: f64| if aged { aged_v } else { v };
    let max_top1 = pick(cfg.aged_top1_pct, cfg.max_top1_pct);
    let max_top10 = pick(cfg.aged_top10_pct, cfg.max_top10_pct);
    let fresh_min = if aged { cfg.aged_fresh_min_count } else { cfg.fresh_min_count };
    let fresh_cap = pick(cfg.aged_fresh_max_supply, cfg.fresh_max_supply);
    let cluster_cap = pick(cfg.aged_dominant_cluster_supply, cfg.dominant_cluster_supply);

    let top1 = top[0].pct;
    let top10_sum = py_sum(top.iter().map(|h| h.pct));
    m.insert("top1_pct".into(), json!(py_round(top1, 6)));
    m.insert("top10_pct".into(), json!(py_round(top10_sum, 6)));
    if top1 > max_top1 {
        reasons.push(format!("top1_{:.1}pct", top1 * 100.0));
    }
    if top10_sum > max_top10 {
        reasons.push(format!("top10_{:.1}pct", top10_sum * 100.0));
    }
    if !aged
        && token_age_minutes
            .is_some_and(|a| cfg.young_bundle_max_age_hours > 0.0 && a <= cfg.young_bundle_max_age_hours * 60.0)
        && total_holders >= cfg.young_bundle_min_holders
        && top10_sum < cfg.young_bundle_top10_max
    {
        reasons.push(format!("dispersed_bundle_{total_holders}holders_top10_{:.1}pct", top10_sum * 100.0));
    }

    // identical holdings
    let pcts: Vec<f64> = top.iter().map(|h| h.pct).collect();
    let ident: Vec<Vec<usize>> =
        cluster_by(&pcts, cfg.identical_rel_tol).into_iter().filter(|c| c.len() >= cfg.identical_min_holders).collect();
    let identical_max = ident.iter().map(Vec::len).max().unwrap_or(0);
    let identical_supply = ident.iter().map(|c| supply(&top, c)).fold(0.0, f64::max);
    m.insert("identical_cluster".into(), json!(identical_max));
    m.insert("identical_supply".into(), json!(py_round(identical_supply, 6)));

    // similar SOL balances
    let with_sol: Vec<&Holder> = top.iter().copied().filter(|h| h.sol > 0.0).collect();
    let (mut bal_max, mut bal_supply) = (0usize, 0.0f64);
    if with_sol.len() >= cfg.balance_cluster_min {
        let sols: Vec<f64> = with_sol.iter().map(|h| h.sol).collect();
        for c in cluster_by(&sols, cfg.balance_rel_tol).into_iter().filter(|c| c.len() >= cfg.balance_cluster_min) {
            if c.iter().map(|&i| sols[i]).fold(f64::INFINITY, f64::min) <= cfg.balance_max_sol {
                bal_supply = bal_supply.max(supply(&with_sol, &c));
                bal_max = bal_max.max(c.len());
            }
        }
    }
    m.insert("similar_balance_cluster".into(), json!(bal_max));
    m.insert("similar_balance_supply".into(), json!(py_round(bal_supply, 6)));

    // shared funders
    let (mut funder_max, mut funder_supply) = (0usize, 0.0f64);
    for g in funder_groups(&top).iter().filter(|g| g.len() >= 2) {
        funder_max = funder_max.max(g.len());
        funder_supply = funder_supply.max(py_sum(g.iter().map(|h| h.pct)));
    }
    m.insert("funder_cluster_max".into(), json!(funder_max));
    m.insert("funder_cluster_supply".into(), json!(py_round(funder_supply, 6)));
    if funder_max >= cfg.funder_cluster_min && funder_supply > cfg.funder_cluster_max_supply {
        reasons.push(format!("shared_funder_x{funder_max}_{:.1}pct", funder_supply * 100.0));
    }

    // funding burst (evidence only)
    let mut ts: Vec<f64> = top.iter().map(|h| h.funded_at).filter(|t| *t > 0.0).collect();
    ts.sort_by(f64::total_cmp);
    let (mut burst_max, mut j) = (0usize, 0usize);
    for i in 0..ts.len() {
        while ts[i] - ts[j] > cfg.funding_burst_window_s {
            j += 1;
        }
        burst_max = burst_max.max(i - j + 1);
    }
    m.insert("funding_burst".into(), json!(burst_max));

    // launch-window co-buys
    let launch = launch_window(&top, cfg.launch_window_s);
    let launch_max = launch.len();
    let launch_supply = py_sum(launch.iter().map(|h| h.pct));
    m.insert("launch_window_holders".into(), json!(launch_max));
    m.insert("launch_window_supply".into(), json!(py_round(launch_supply, 6)));
    m.insert("insider_supply".into(), json!(py_round(launch_supply, 6)));
    if launch_max >= cfg.launch_bundle_min && launch_supply > cfg.launch_bundle_max_supply {
        reasons.push(format!("launch_bundle_x{launch_max}_{:.1}pct", launch_supply * 100.0));
    }
    if cfg.max_insider_supply_pct > 0.0 && launch_supply > cfg.max_insider_supply_pct {
        reasons.push(format!("insiders_{:.1}pct", launch_supply * 100.0));
    }

    // fresh wallets
    let fresh: Vec<&Holder> = top.iter().copied().filter(|h| h.fresh(cfg)).collect();
    let fresh_supply = py_sum(fresh.iter().map(|h| h.pct));
    m.insert("fresh_wallets".into(), json!(fresh.len()));
    m.insert("fresh_supply".into(), json!(py_round(fresh_supply, 6)));
    if fresh_supply > fresh_cap {
        reasons.push(format!("fresh_supply_{:.1}pct", fresh_supply * 100.0));
    }

    // dev holdings
    let mut dev_pct = py_sum(creator_rows.iter().map(|h| h.pct));
    if dev_pct == 0.0 && !creator.is_empty() && !cfg.exclude_creator_holdings {
        dev_pct = hs.iter().filter(|h| h.owner == creator).map(|h| h.pct).fold(0.0, f64::max);
    }
    m.insert("dev_pct".into(), json!(py_round(dev_pct, 6)));
    let dev_reason = (!cfg.exclude_creator_holdings && dev_pct > cfg.max_dev_hold_pct)
        .then(|| format!("dev_hold_{:.1}pct", dev_pct * 100.0));
    reasons.extend(dev_reason.clone());

    // dominant cluster
    let mut clusters: Vec<(&str, f64)> = Vec::new();
    if identical_max >= cfg.identical_min_holders {
        clusters.push(("identical", identical_supply));
    }
    if bal_max >= cfg.balance_cluster_min {
        clusters.push(("balances", bal_supply));
    }
    if funder_max >= cfg.funder_cluster_min {
        clusters.push(("funder", funder_supply));
    }
    if launch_max >= cfg.launch_bundle_min {
        clusters.push(("launch", launch_supply));
    }
    if fresh.len() >= fresh_min {
        clusters.push(("fresh", fresh_supply));
    }
    let (dom_kind, dom_supply) =
        clusters.iter().fold(("", 0.0), |best, c| if c.1 > best.1 || best.0.is_empty() { *c } else { best });
    m.insert("dominant_cluster".into(), json!(dom_kind));
    m.insert("dominant_cluster_supply".into(), json!(py_round(dom_supply, 6)));
    if dom_supply > cluster_cap {
        reasons.push(format!("bundle_cluster_{dom_kind}_{:.1}pct", dom_supply * 100.0));
    }

    // union of every fingerprint over the wider window
    let win: Vec<&Holder> = hs.iter().copied().take(cfg.union_cluster_window).collect();
    let mut union: HashSet<&str> = HashSet::new();
    if !win.is_empty() {
        let w_pcts: Vec<f64> = win.iter().map(|h| h.pct).collect();
        for c in cluster_by(&w_pcts, cfg.identical_rel_tol).iter().filter(|c| c.len() >= cfg.identical_min_holders) {
            union.extend(c.iter().map(|&i| win[i].owner.as_str()));
        }
        let w_sol: Vec<&Holder> = win.iter().copied().filter(|h| h.sol > 0.0).collect();
        if w_sol.len() >= cfg.balance_cluster_min {
            let sols: Vec<f64> = w_sol.iter().map(|h| h.sol).collect();
            for c in cluster_by(&sols, cfg.balance_rel_tol) {
                if c.len() >= cfg.balance_cluster_min
                    && c.iter().map(|&i| sols[i]).fold(f64::INFINITY, f64::min) <= cfg.balance_max_sol
                {
                    union.extend(c.iter().map(|&i| w_sol[i].owner.as_str()));
                }
            }
        }
        for g in funder_groups(&win).iter().filter(|g| g.len() >= cfg.funder_cluster_min) {
            union.extend(g.iter().map(|h| h.owner.as_str()));
        }
        let w_launch = launch_window(&win, cfg.launch_window_s);
        if w_launch.len() >= cfg.launch_bundle_min {
            union.extend(w_launch.iter().map(|h| h.owner.as_str()));
        }
        let w_fresh: Vec<&Holder> = win.iter().copied().filter(|h| h.fresh(cfg)).collect();
        if w_fresh.len() >= fresh_min {
            union.extend(w_fresh.iter().map(|h| h.owner.as_str()));
        }
    }
    let union_supply = py_sum(win.iter().filter(|h| union.contains(h.owner.as_str())).map(|h| h.pct));
    let union_cap = pick(cfg.aged_union_cluster_max_supply, cfg.union_cluster_max_supply);
    m.insert("union_cluster_members".into(), json!(union.len()));
    m.insert("union_cluster_supply".into(), json!(py_round(union_supply, 6)));
    m.insert("union_cluster_max_supply".into(), json!(union_cap));
    if union_supply > union_cap {
        reasons.push(format!("bundle_union_{}x_{:.1}pct", union.len(), union_supply * 100.0));
    }
    if cfg.max_bundle_holder_share > 0.0 {
        let inside = top.iter().filter(|h| union.contains(h.owner.as_str())).count();
        let share = inside as f64 / top.len() as f64;
        m.insert("bundle_holder_share".into(), json!(py_round(share, 4)));
        if top.len() >= 5 && share >= cfg.max_bundle_holder_share {
            reasons.push(format!("bundle_holders_{inside}/{}", top.len()));
        }
    }
    // The original appends the dev reason a second time here; stored
    // verdicts carry it twice, so parity keeps it.
    reasons.extend(dev_reason);

    let ratio = |v: f64, limit: f64| if limit > 0.0 { (v / limit).min(1.0) } else { 0.0 };
    let score_funder = if funder_max >= 2 { funder_supply } else { 0.0 };
    let score_launch = if launch_max >= 2 { launch_supply } else { 0.0 };
    let mut score = 100.0
        * (0.18 * ratio(top1, max_top1)
            + 0.12 * ratio(top10_sum, max_top10)
            + 0.20 * ratio(dom_supply.max(score_funder), cluster_cap)
            + 0.12 * ratio(fresh_supply, fresh_cap)
            + 0.13 * ratio(score_launch, cfg.launch_bundle_max_supply)
            + 0.10 * ratio(identical_supply, cluster_cap)
            + 0.15 * ratio(union_supply, union_cap));
    if bal_max >= cfg.balance_cluster_min {
        score = (score + 10.0).min(100.0);
    }
    if burst_max >= cfg.funding_burst_min {
        score = (score + 5.0).min(100.0);
    }
    m.insert("fresh_min".into(), json!(fresh_min));
    m.insert("fresh_supply_cap".into(), json!(fresh_cap));
    m.insert("cluster_cap".into(), json!(cluster_cap));
    m.insert("risk_score".into(), json!(py_round(score, 1)));
    let hard = !reasons.is_empty();
    let mut verdict = if hard && cfg.enforce_hard { "reject" } else { "pass" };
    if !hard && score >= cfg.score_threshold && cfg.enforce_score {
        verdict = "reject";
        reasons.push(format!("score_{score:.0}"));
    }
    Evaluation { verdict, reasons, metrics: m, score }
}
