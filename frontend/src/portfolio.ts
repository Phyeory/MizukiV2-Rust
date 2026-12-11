// Portfolio page: wallet, summary, realized-PnL curve, positions, history.

import { type IChartApi, type UTCTimestamp, createChart } from "lightweight-charts";
import { api, post } from "./api";
import { $, esc, fmtPrice, fmtTs, posNeg, signed, toast } from "./format";
import type { Portfolio } from "./types";

let curve: IChartApi | null = null;

function initCurve(): IChartApi {
  const el = $("pf-pnl-chart");
  const c = createChart(el, {
    layout: { background: { color: "transparent" }, textColor: "#8b949e" },
    grid: { vertLines: { color: "#1e2330" }, horzLines: { color: "#1e2330" } },
    timeScale: { timeVisible: true },
    width: el.clientWidth,
    height: el.clientHeight || 220,
  });
  new ResizeObserver(() => c.applyOptions({ width: el.clientWidth })).observe(el);
  return c;
}

let series: ReturnType<IChartApi["addAreaSeries"]> | null = null;

export async function refreshPortfolio(): Promise<void> {
  let p: Portfolio;
  try {
    p = await api<Portfolio>("/api/portfolio");
  } catch (e) {
    return toast(String(e), true);
  }
  const w = p.wallet;
  $("pf-wallet-addr").textContent = w.pubkey ? `${w.pubkey.slice(0, 4)}…${w.pubkey.slice(-4)}` : "No wallet";
  $("pf-wallet-bal").textContent = w.sol_balance != null ? `${w.sol_balance.toFixed(4)} SOL` : "";

  const s = p.summary;
  const cards: [string, string, string?][] = [
    ["Realized (model)", `${signed(s.realized_pnl_sol ?? 0)} SOL`, posNeg(s.realized_pnl_sol ?? 0)],
    ["Realized (cash)", `${signed(s.realized_cash_pnl_sol ?? 0)} SOL`, posNeg(s.realized_cash_pnl_sol ?? 0)],
    ["Unrealized", `${signed(s.unrealized_pnl_sol ?? 0)} SOL`, posNeg(s.unrealized_pnl_sol ?? 0)],
    ["Win Rate", `${(s.win_rate ?? 0).toFixed(1)}%`],
    ["Trades", String(s.total_trades ?? 0)],
    ["Tokens", String(s.tokens_traded ?? 0)],
  ];
  $("pf-stats-grid").innerHTML = cards
    .map(([l, v, c]) => `<div class="bt-stats-card"><div class="bt-stats-card-label">${l}</div><div class="bt-stats-card-value ${c ?? ""}">${v}</div></div>`)
    .join("");

  curve ??= initCurve();
  series ??= curve.addAreaSeries({ lineColor: "#c1874f", topColor: "#c1874f44", bottomColor: "#c1874f05" });
  const pts = new Map<number, number>();
  for (const pt of p.equity_curve) pts.set(pt.time, pt.value);
  series.setData([...pts.entries()].sort((a, b) => a[0] - b[0]).map(([t, v]) => ({ time: t as UTCTimestamp, value: v })));
  curve.timeScale().fitContent();

  $("pf-stop-all-btn").style.display = p.positions.length ? "" : "none";
  $("pf-positions-tbody").innerHTML = p.positions.length
    ? p.positions
        .map(
          (x) => `<tr><td>${esc(x.token_symbol || x.mint.slice(0, 8))}</td><td>${x.size_sol.toFixed(4)}</td><td>${(x.size_tokens ?? 0).toFixed(0)}</td>
          <td>${fmtPrice(x.entry_price)}</td><td>${fmtPrice(x.last_price)}</td>
          <td class="${posNeg(x.unrealized_pnl_sol)}">${signed(x.unrealized_pnl_sol)} (${signed(x.unrealized_pnl_pct, 2)}%)</td>
          <td>${fmtTs(x.entry_time)}</td><td>${esc(x.entry_reason ?? "")}</td>
          <td><button class="btn btn-danger btn-xs" data-stop="${esc(x.mint)}">Stop</button></td></tr>`,
        )
        .join("")
    : `<tr><td colspan="9" class="cell-empty">No open positions.</td></tr>`;

  $("pf-trades-tbody").innerHTML = p.trades.length
    ? p.trades
        .slice(0, 200)
        .map((t) => {
          const cash = t.cash_pnl_sol ?? t.pnl_sol;
          const tx = t.tx_hash ? `<a href="https://solscan.io/tx/${esc(t.tx_hash)}" target="_blank" rel="noopener">${esc(t.tx_hash.slice(0, 8))}…</a>` : "—";
          return `<tr><td>${esc(t.token_symbol || t.mint.slice(0, 8))}</td><td>${fmtTs(t.ts)}</td><td>${fmtPrice(t.entry_price)}</td><td>${fmtPrice(t.exit_price)}</td>
            <td class="${posNeg(t.pnl_sol)}">${signed(t.pnl_sol, 6)}</td><td class="${posNeg(t.pnl_pct)}">${signed(t.pnl_pct, 2)}%</td>
            <td class="${posNeg(cash)}">${signed(cash, 6)}</td><td>${esc(t.exit_reason ?? "")}</td><td>${tx}</td></tr>`;
        })
        .join("")
    : `<tr><td colspan="9" class="cell-empty">No closed trades yet.</td></tr>`;
}

export function initPortfolio(): void {
  $("pf-positions-tbody").addEventListener("click", async (e) => {
    const mint = (e.target as HTMLElement).closest<HTMLElement>("[data-stop]")?.dataset.stop;
    if (!mint || !confirm("Stop this session (sells the position)?")) return;
    await post("/api/live/stop", { mint }).catch((err) => toast(String(err), true));
    window.setTimeout(() => void refreshPortfolio(), 2000);
  });
  $("pf-stop-all-btn").addEventListener("click", async () => {
    if (!confirm("Stop ALL live sessions?")) return;
    await post("/api/live/stop_all");
    window.setTimeout(() => void refreshPortfolio(), 2000);
  });
}
