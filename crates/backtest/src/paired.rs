//! Paired per-recording comparison of two batches with the strict
//! accept/reject gate (old `analysis/paired_diff`).
//!
//! ACCEPT iff Wilcoxon (greater) p < 0.05, the bootstrapped 95% CI of the
//! mean Δ PnL excludes zero on the positive side, and ≥ 50% of common
//! tokens improve; ACCEPT_WITH_RESERVATION when only the majority test
//! fails; REJECT otherwise.

use std::collections::BTreeMap;
use std::fmt::Write;

use domain::numeric::{py_round, py_sum};
use serde::Serialize;
use serde_json::Value;

use crate::stats::{Alternative, binom_two_sided_half, bootstrap_ci, ttest_1samp, wilcoxon};

fn num(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).filter(|x| x.is_finite()).unwrap_or(0.0)
}

#[derive(Debug, Clone)]
struct Token {
    symbol: String,
    n_trades: i64,
    pnl_sol: f64,
    win_rate_pct: f64,
    winning_trades: i64,
}

fn token(d: &Value) -> Token {
    let empty = Vec::new();
    let trades = d.get("trades").and_then(Value::as_array).unwrap_or(&empty);
    let s = d.get("summary").cloned().unwrap_or(Value::Null);
    let symbol = ["token_symbol", "token_name"]
        .iter()
        .filter_map(|k| d.get(*k).and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let wins = trades.iter().filter(|t| t.get("outcome").and_then(Value::as_str) == Some("W")).count() as i64;
    Token {
        symbol,
        n_trades: if trades.is_empty() {
            s.get("total_trades").and_then(Value::as_i64).unwrap_or(0)
        } else {
            trades.len() as i64
        },
        pnl_sol: num(s.get("total_pnl_sol")),
        win_rate_pct: num(s.get("win_rate_pct")),
        winning_trades: s.get("winning_trades").and_then(Value::as_i64).unwrap_or(wins),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Headline {
    pub tokens_traded: usize,
    pub total_trades: i64,
    pub winning_trades: i64,
    pub win_rate_pct: f64,
    pub total_pnl_sol: f64,
    pub tokens_profitable: usize,
}

fn headline(t: &BTreeMap<i64, Token>) -> Headline {
    let trades: i64 = t.values().map(|v| v.n_trades).sum();
    let wins: i64 = t.values().map(|v| v.winning_trades).sum();
    Headline {
        tokens_traded: t.len(),
        total_trades: trades,
        winning_trades: wins,
        win_rate_pct: py_round(if trades > 0 { wins as f64 / trades as f64 * 100.0 } else { 0.0 }, 3),
        total_pnl_sol: py_round(py_sum(t.values().map(|v| v.pnl_sol)), 5),
        tokens_profitable: t.values().filter(|v| v.pnl_sol > 0.0).count(),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub recording_id: i64,
    pub symbol: String,
    pub base_pnl: f64,
    pub cand_pnl: f64,
    pub d_pnl: f64,
    pub base_n: i64,
    pub cand_n: i64,
    pub base_wr: f64,
    pub cand_wr: f64,
    pub d_wr: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Tests {
    pub wilcoxon_stat: Option<f64>,
    pub wilcoxon_p: Option<f64>,
    pub wilcoxon_p_greater: Option<f64>,
    pub paired_t_stat: Option<f64>,
    pub paired_t_p: Option<f64>,
    pub bootstrap_d_pnl_mean: Option<f64>,
    #[serde(rename = "bootstrap_d_pnl_ci95_low")]
    pub ci_low: Option<f64>,
    #[serde(rename = "bootstrap_d_pnl_ci95_high")]
    pub ci_high: Option<f64>,
    pub mcnemar_p: Option<f64>,
    pub n_diffs: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Labels {
    pub baseline: String,
    pub candidate: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub baseline: Headline,
    pub candidate: Headline,
    pub labels: Labels,
    pub common_tokens: usize,
    pub only_in_baseline: usize,
    pub only_in_candidate: usize,
    pub mean_d_pnl: f64,
    pub median_d_pnl: f64,
    pub n_tokens_improved: usize,
    pub n_tokens_regressed: usize,
    #[serde(rename = "n_tokens_flipped_L_to_W")]
    pub flipped_l_to_w: usize,
    #[serde(rename = "n_tokens_flipped_W_to_L")]
    pub flipped_w_to_l: usize,
    pub majority_improved_pct: f64,
    pub stats: Tests,
    pub verdict: &'static str,
    /// Worst regressions first.
    pub rows: Vec<Row>,
}

/// Compare two batches' results files (`{recording_id: parsed file}`).
pub fn compare(base: &BTreeMap<i64, Value>, cand: &BTreeMap<i64, Value>, label_a: &str, label_b: &str) -> Comparison {
    let b: BTreeMap<i64, Token> = base.iter().map(|(k, v)| (*k, token(v))).collect();
    let c: BTreeMap<i64, Token> = cand.iter().map(|(k, v)| (*k, token(v))).collect();
    let common: Vec<i64> = b.keys().filter(|k| c.contains_key(k)).copied().collect();
    let mut diffs = Vec::new();
    let (mut base_yes, mut cand_yes) = (Vec::new(), Vec::new());
    let mut rows = Vec::new();
    for rec in &common {
        let (bt, ct) = (&b[rec], &c[rec]);
        let d_pnl = ct.pnl_sol - bt.pnl_sol;
        diffs.push(d_pnl);
        base_yes.push(bt.pnl_sol > 0.0);
        cand_yes.push(ct.pnl_sol > 0.0);
        rows.push(Row {
            recording_id: *rec,
            symbol: ct.symbol.clone(),
            base_pnl: py_round(bt.pnl_sol, 5),
            cand_pnl: py_round(ct.pnl_sol, 5),
            d_pnl: py_round(d_pnl, 5),
            base_n: bt.n_trades,
            cand_n: ct.n_trades,
            base_wr: py_round(bt.win_rate_pct, 1),
            cand_wr: py_round(ct.win_rate_pct, 1),
            d_wr: py_round(ct.win_rate_pct - bt.win_rate_pct, 1),
        });
    }
    let improved = diffs.iter().filter(|d| **d > 1e-9).count();
    let mut sorted = diffs.clone();
    sorted.sort_by(f64::total_cmp);

    let nonzero: Vec<f64> = diffs.iter().copied().filter(|d| d.abs() > 1e-12).collect();
    let (w_stat, w_p, w_pg) = if nonzero.len() < 5 {
        (None, None, None)
    } else {
        let (s, p) = wilcoxon(&nonzero, Alternative::TwoSided);
        let (_, pg) = wilcoxon(&nonzero, Alternative::Greater);
        (Some(s), Some(p), Some(pg))
    };
    let (t_stat, t_p) = if diffs.len() < 5 {
        (None, None)
    } else {
        let (t, p) = ttest_1samp(&diffs);
        (Some(t).filter(|v| v.is_finite()), Some(p).filter(|v| v.is_finite()))
    };
    let ci = bootstrap_ci(&diffs, 10_000, 0.05, 123);
    let lw = base_yes.iter().zip(&cand_yes).filter(|(b, c)| **b && !**c).count() as u64;
    let wl = base_yes.iter().zip(&cand_yes).filter(|(b, c)| !**b && **c).count() as u64;
    let mcnemar_p = (lw + wl >= 5).then(|| binom_two_sided_half(lw.min(wl), lw + wl));

    let majority = if common.is_empty() { 0.0 } else { 100.0 * improved as f64 / common.len() as f64 };
    let significant = w_pg.is_some_and(|p| p < 0.05) && ci.is_some_and(|(lo, _, _)| lo > 0.0);
    let verdict = match (significant, majority >= 50.0) {
        (true, true) => "ACCEPT",
        (true, false) => "ACCEPT_WITH_RESERVATION",
        _ => "REJECT",
    };
    rows.sort_by(|x, y| x.d_pnl.total_cmp(&y.d_pnl));
    Comparison {
        baseline: headline(&b),
        candidate: headline(&c),
        labels: Labels { baseline: label_a.into(), candidate: label_b.into() },
        common_tokens: common.len(),
        only_in_baseline: b.keys().filter(|k| !c.contains_key(k)).count(),
        only_in_candidate: c.keys().filter(|k| !b.contains_key(k)).count(),
        mean_d_pnl: if diffs.is_empty() { 0.0 } else { py_sum(diffs.iter().copied()) / diffs.len() as f64 },
        median_d_pnl: sorted.get(sorted.len() / 2).copied().unwrap_or(0.0),
        n_tokens_improved: improved,
        n_tokens_regressed: diffs.iter().filter(|d| **d < -1e-9).count(),
        flipped_l_to_w: wl as usize,
        flipped_w_to_l: lw as usize,
        majority_improved_pct: majority,
        stats: Tests {
            wilcoxon_stat: w_stat,
            wilcoxon_p: w_p,
            wilcoxon_p_greater: w_pg,
            paired_t_stat: t_stat,
            paired_t_p: t_p,
            bootstrap_d_pnl_mean: ci.map(|c| c.2),
            ci_low: ci.map(|c| c.0),
            ci_high: ci.map(|c| c.1),
            mcnemar_p,
            n_diffs: diffs.len(),
        },
        verdict,
        rows,
    }
}

fn opt(v: Option<f64>) -> String {
    v.map_or("None".into(), |v| v.to_string())
}

/// The human report.
pub fn render(s: &Comparison) -> String {
    let (b, c, t) = (&s.baseline, &s.candidate, &s.stats);
    let mut o = String::new();
    let bar = "=".repeat(70);
    let _ =
        writeln!(o, "\n{bar}\n  PAIRED DIFF  baseline={}   candidate={}\n{bar}", s.labels.baseline, s.labels.candidate);
    let _ = writeln!(
        o,
        "Tokens traded   baseline={:>4}   candidate={:>4}   common={}",
        b.tokens_traded, c.tokens_traded, s.common_tokens
    );
    let _ = writeln!(o, "Total trades    baseline={:>4}   candidate={:>4}", b.total_trades, c.total_trades);
    let _ = writeln!(
        o,
        "Win rate        baseline={:>6.2}%   candidate={:>6.2}%   Δ={:+.2}",
        b.win_rate_pct,
        c.win_rate_pct,
        c.win_rate_pct - b.win_rate_pct
    );
    let _ = writeln!(
        o,
        "Total PnL SOL   baseline={:>+9.5}   candidate={:>+9.5}   Δ={:+.5}",
        b.total_pnl_sol,
        c.total_pnl_sol,
        c.total_pnl_sol - b.total_pnl_sol
    );
    let _ =
        writeln!(o, "Tokens profitable  baseline={:>4}   candidate={:>4}\n", b.tokens_profitable, c.tokens_profitable);
    let _ = writeln!(o, "Δ = candidate − baseline, per-recording paired");
    let _ = writeln!(o, "  Mean Δ PnL:    {:+.6} SOL", s.mean_d_pnl);
    let _ = writeln!(o, "  Median Δ PnL:  {:+.6} SOL", s.median_d_pnl);
    let _ = writeln!(
        o,
        "  Tokens improved / regressed:   {} / {}  ({:.1}% improved)",
        s.n_tokens_improved, s.n_tokens_regressed, s.majority_improved_pct
    );
    let _ = writeln!(o, "  Flips L→W / W→L:              {} / {}\n", s.flipped_l_to_w, s.flipped_w_to_l);
    let _ = writeln!(o, "Statistical tests (paired per-recording)");
    let _ =
        writeln!(o, "  Wilcoxon signed-rank (greater):  W={}  p={}", opt(t.wilcoxon_stat), opt(t.wilcoxon_p_greater));
    let _ = writeln!(o, "  Paired t-test:                    t={}  p={}", opt(t.paired_t_stat), opt(t.paired_t_p));
    let _ = writeln!(o, "  Bootstrap 95% CI of mean Δ PnL:   [{}, {}]", opt(t.ci_low), opt(t.ci_high));
    let _ = writeln!(o, "  McNemar (profitable flip):        p={}\n", opt(t.mcnemar_p));
    let _ = writeln!(o, "  *** VERDICT: {} ***\n", s.verdict);
    let line = |r: &Row| {
        let sym: String = r.symbol.chars().take(14).collect();
        format!(
            "{sym:14} {:>5} {:>+9.5} {:>+9.5} {:>+9.5} {:>5} {:>5}",
            r.recording_id, r.base_pnl, r.cand_pnl, r.d_pnl, r.base_n, r.cand_n
        )
    };
    let _ = writeln!(o, "--- Worst 10 regressions (Δ PnL most negative) ---");
    let _ = writeln!(
        o,
        "{:14} {:>5} {:>9} {:>9} {:>9} {:>5} {:>5}",
        "sym", "rec", "base_pnl", "cand_pnl", "d_pnl", "base_n", "cand_n"
    );
    s.rows.iter().take(10).for_each(|r| {
        let _ = writeln!(o, "{}", line(r));
    });
    let _ = writeln!(o, "\n--- Best 10 improvements (Δ PnL most positive) ---");
    s.rows.iter().rev().take(10).for_each(|r| {
        let _ = writeln!(o, "{}", line(r));
    });
    o
}
