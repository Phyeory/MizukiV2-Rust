//! Batch headline aggregation (old `aggregate_results`).

use std::collections::BTreeMap;
use std::fmt::Write;

use domain::numeric::{py_round, py_sum};
use serde::Serialize;
use serde_json::Value;

fn num(v: Option<&Value>) -> f64 {
    v.and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

fn text<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ReasonRow {
    pub n: u32,
    pub w: u32,
    pub l: u32,
    pub pnl: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenRow {
    pub symbol: String,
    pub recording_id: i64,
    pub total_trades: Value,
    pub winning_trades: Value,
    pub losing_trades: Value,
    pub win_rate_pct: f64,
    pub total_pnl_sol: f64,
    pub max_drawdown_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompactTrade {
    pub sym: String,
    pub rec: i64,
    pub entry_price: Value,
    pub exit_price: Value,
    pub pnl_pct: f64,
    pub pnl_sol: f64,
    pub outcome: Value,
    pub exit_reason: Value,
    pub entry_reason: Value,
    pub regime_at_entry: Value,
    pub confidence_at_entry: Value,
    pub s_effective_at_entry: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Aggregate {
    pub total_trades: usize,
    pub winning_trades: usize,
    pub losing_trades: usize,
    pub win_rate_pct: f64,
    pub total_pnl_sol: f64,
    pub gross_win_sol: f64,
    pub gross_loss_sol: f64,
    /// `None` = infinite (no losing PnL).
    pub profit_factor: Option<f64>,
    pub expectancy_sol: f64,
    pub worst_trade_pct: f64,
    pub best_trade_pct: f64,
    pub worst_trade_sol: f64,
    pub best_trade_sol: f64,
    pub max_token_drawdown_pct: f64,
    pub tokens_traded: usize,
    pub tokens_total: usize,
    pub per_token: Vec<TokenRow>,
    pub exit_reasons: BTreeMap<String, ReasonRow>,
    pub entry_regimes: BTreeMap<String, ReasonRow>,
    pub all_trades_compact: Vec<CompactTrade>,
}

/// Aggregate parsed results files.
pub fn aggregate(records: &[Value]) -> Aggregate {
    let empty = Vec::new();
    let mut per_token = Vec::new();
    let mut all: Vec<(String, i64, &Value)> = Vec::new();
    for d in records {
        let trades = d.get("trades").and_then(Value::as_array).unwrap_or(&empty);
        let sym = [text(d, "token_symbol"), text(d, "token_name")]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let rec = d.get("recording_id").and_then(Value::as_i64).unwrap_or(0);
        let s = d.get("summary").cloned().unwrap_or(Value::Null);
        let count = |o: &str| trades.iter().filter(|t| text(t, "outcome") == Some(o)).count();
        per_token.push(TokenRow {
            symbol: sym.clone(),
            recording_id: rec,
            total_trades: s.get("total_trades").cloned().unwrap_or(trades.len().into()),
            winning_trades: s.get("winning_trades").cloned().unwrap_or(count("W").into()),
            losing_trades: s.get("losing_trades").cloned().unwrap_or(count("L").into()),
            win_rate_pct: num(s.get("win_rate_pct")),
            total_pnl_sol: num(s.get("total_pnl_sol")),
            max_drawdown_pct: num(s.get("max_drawdown_pct")),
        });
        all.extend(trades.iter().map(|t| (sym.clone(), rec, t)));
    }

    let pct = |t: &Value| num(t.get("pnl_pct"));
    let sol = |t: &Value| num(t.get("pnl_sol"));
    let is_win: Vec<bool> = all.iter().map(|(_, _, t)| text(t, "outcome") == Some("W") || pct(t) > 0.0).collect();
    let is_loss: Vec<bool> = all.iter().zip(&is_win).map(|((_, _, t), w)| !w && pct(t) < 0.0).collect();
    let sum_where = |mask: &[bool]| py_sum(all.iter().zip(mask).filter(|(_, m)| **m).map(|((_, _, t), _)| sol(t)));
    let gross_win = sum_where(&is_win);
    let gross_loss = sum_where(&is_loss).abs();
    let n = all.len();
    let total = py_sum(all.iter().map(|(_, _, t)| sol(t)));
    let mut pnl: Vec<f64> = all.iter().map(|(_, _, t)| sol(t)).collect();
    let mut pcts: Vec<f64> = all.iter().map(|(_, _, t)| pct(t)).collect();
    pnl.sort_by(f64::total_cmp);
    pcts.sort_by(f64::total_cmp);
    let max_dd =
        per_token.iter().map(|p| p.max_drawdown_pct).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));

    let mut exit_reasons: BTreeMap<String, ReasonRow> = BTreeMap::new();
    let mut entry_regimes: BTreeMap<String, ReasonRow> = BTreeMap::new();
    for (_, _, t) in &all {
        let reason = text(t, "exit_reason").unwrap_or("?").to_string();
        let row = exit_reasons.entry(reason).or_insert(ReasonRow { worst: Some(0.0), ..Default::default() });
        row.n += 1;
        if pct(t) > 0.0 {
            row.w += 1
        } else {
            row.l += 1
        }
        row.pnl += sol(t);
        row.worst = row.worst.map(|w| w.min(pct(t)));
        let regime = t.get("entry_params").and_then(|p| text(p, "regime")).unwrap_or("?").to_string();
        let row = entry_regimes.entry(regime).or_default();
        row.n += 1;
        if pct(t) > 0.0 {
            row.w += 1
        } else {
            row.l += 1
        }
        row.pnl += sol(t);
    }
    let pick = |t: &Value, k: &str| t.get("entry_params").and_then(|p| p.get(k)).cloned().unwrap_or(Value::Null);
    Aggregate {
        total_trades: n,
        winning_trades: is_win.iter().filter(|w| **w).count(),
        losing_trades: is_loss.iter().filter(|w| **w).count(),
        win_rate_pct: py_round(
            if n > 0 { is_win.iter().filter(|w| **w).count() as f64 / n as f64 * 100.0 } else { 0.0 },
            3,
        ),
        total_pnl_sol: py_round(total, 5),
        gross_win_sol: py_round(gross_win, 5),
        gross_loss_sol: py_round(gross_loss, 5),
        profit_factor: (gross_loss > 0.0).then(|| py_round(gross_win / gross_loss, 4)),
        expectancy_sol: py_round(if n > 0 { total / n as f64 } else { 0.0 }, 6),
        worst_trade_pct: pcts.first().copied().unwrap_or(0.0),
        best_trade_pct: pcts.last().copied().unwrap_or(0.0),
        worst_trade_sol: pnl.first().copied().unwrap_or(0.0),
        best_trade_sol: pnl.last().copied().unwrap_or(0.0),
        max_token_drawdown_pct: max_dd.unwrap_or(0.0),
        tokens_traded: per_token.len(),
        tokens_total: records.len(),
        per_token,
        exit_reasons,
        entry_regimes,
        all_trades_compact: all
            .iter()
            .map(|(sym, rec, t)| CompactTrade {
                sym: sym.clone(),
                rec: *rec,
                entry_price: t.get("entry_price").cloned().unwrap_or(Value::Null),
                exit_price: t.get("exit_price").cloned().unwrap_or(Value::Null),
                pnl_pct: pct(t),
                pnl_sol: sol(t),
                outcome: t.get("outcome").cloned().unwrap_or(Value::Null),
                exit_reason: t.get("exit_reason").cloned().unwrap_or(Value::Null),
                entry_reason: t.get("entry_reason").cloned().unwrap_or(Value::Null),
                regime_at_entry: pick(t, "regime"),
                confidence_at_entry: t
                    .get("entry_params")
                    .and_then(|p| p.get("trend_confidence"))
                    .cloned()
                    .unwrap_or(0.0.into()),
                s_effective_at_entry: pick(t, "s_effective"),
            })
            .collect(),
    }
}

fn sorted_by_n(m: &BTreeMap<String, ReasonRow>) -> Vec<(&String, &ReasonRow)> {
    let mut v: Vec<_> = m.iter().collect();
    v.sort_by_key(|(_, r)| std::cmp::Reverse(r.n));
    v
}

/// The human summary (old `print_summary`).
pub fn render(label: &str, a: &Aggregate) -> String {
    let mut o = String::new();
    let pf = a.profit_factor.map_or("inf".into(), |p| format!("{p:.4}"));
    let _ = writeln!(o, "\n========== {label} ==========");
    let _ = writeln!(o, "Tokens traded / total: {}/{}", a.tokens_traded, a.tokens_total);
    let _ = writeln!(o, "Total trades:          {}", a.total_trades);
    let _ = writeln!(o, "  Wins / Losses:       {} / {}", a.winning_trades, a.losing_trades);
    let _ = writeln!(o, "Winrate:               {:.2}%", a.win_rate_pct);
    let _ = writeln!(o, "Total PnL (SOL):       {:.5}", a.total_pnl_sol);
    let _ = writeln!(o, "Gross win / loss:      {:.5} / {:.5}", a.gross_win_sol, a.gross_loss_sol);
    let _ = writeln!(o, "Profit factor:         {pf}");
    let _ = writeln!(o, "Expectancy / trade:    {:.6} SOL", a.expectancy_sol);
    let _ = writeln!(o, "Best / Worst trade:    {:.2}% / {:.2}%", a.best_trade_pct, a.worst_trade_pct);
    let _ = writeln!(o, "Max token drawdown:    {:.2}%\n", a.max_token_drawdown_pct);
    let _ = writeln!(o, "--- Exit reasons ({}) ---", a.exit_reasons.len());
    let _ = writeln!(o, "{:25} {:>4} {:>4} {:>4} {:>7} {:>9} {:>8}", "reason", "n", "W", "L", "win%", "pnl", "worst%");
    for (r, s) in sorted_by_n(&a.exit_reasons) {
        let wr = if s.n > 0 { f64::from(s.w) / f64::from(s.n) * 100.0 } else { 0.0 };
        let _ = writeln!(
            o,
            "{r:25} {:>4} {:>4} {:>4} {wr:>6.1}% {:>9.4} {:>8.1}",
            s.n,
            s.w,
            s.l,
            s.pnl,
            s.worst.unwrap_or(0.0)
        );
    }
    let _ = writeln!(o, "\n--- Entry regimes ({}) ---", a.entry_regimes.len());
    let _ = writeln!(o, "{:18} {:>4} {:>4} {:>4} {:>7} {:>9}", "regime", "n", "W", "L", "win%", "pnl");
    for (r, s) in sorted_by_n(&a.entry_regimes) {
        let wr = if s.n > 0 { f64::from(s.w) / f64::from(s.n) * 100.0 } else { 0.0 };
        let _ = writeln!(o, "{r:18} {:>4} {:>4} {:>4} {wr:>6.1}% {:>9.4}", s.n, s.w, s.l, s.pnl);
    }
    let _ = writeln!(o, "\n--- Worst 10 trades ---");
    let mut worst: Vec<&CompactTrade> = a.all_trades_compact.iter().collect();
    worst.sort_by(|x, y| x.pnl_pct.total_cmp(&y.pnl_pct));
    for w in worst.iter().take(10) {
        let sym: String = w.sym.chars().take(14).collect();
        let s = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
        let _ = writeln!(
            o,
            "  {sym:14} rec{:>4} {:>7.1}% pnl={:.5} exit={:20} regime={:12} conf={:.2}",
            w.rec,
            w.pnl_pct,
            w.pnl_sol,
            s(&w.exit_reason),
            s(&w.regime_at_entry),
            w.confidence_at_entry.as_f64().unwrap_or(0.0)
        );
    }
    o
}

/// The one-line headline the backtest CLI prints and logs.
pub fn headline(label: &str, a: &Aggregate, errors: usize, elapsed_s: f64) -> String {
    format!(
        "HEADLINE | {label} | trades={} wr={:.1}% pnl={:.4} pf={} exp={:.5} errors={errors} elapsed={elapsed_s:.0}s",
        a.total_trades,
        a.win_rate_pct,
        a.total_pnl_sol,
        a.profit_factor.map_or("inf".into(), |p| format!("{p:.2}")),
        a.expectancy_sol
    )
}
