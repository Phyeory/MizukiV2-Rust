// Backtest page: single runs, batches, saved results with chart + trades.

import type { SeriesMarker, Time } from "lightweight-charts";
import { api, del, post } from "./api";
import { BarBuilder, McapChart, McapScale, buyMarker, exitMarker } from "./chart";
import { $, esc, fmtMcap, fmtPrice, fmtTs, posNeg, signed, toast } from "./format";
import { costs, engineVersion, openSettings, overrides } from "./params";
import type { BacktestDetail, BacktestRow, Candle, Recording } from "./types";

const DB_KEY = "bt_recordings_db";
const corpus = () => (localStorage.getItem(DB_KEY) === "original" ? "original" : "unseen");

function requestBody(extra: Record<string, unknown>): Record<string, unknown> {
  const v = engineVersion();
  return { engine_version: v, engine_params: overrides(v), recordings_db: corpus(), ...costs(), ...extra };
}

async function loadRecordings(): Promise<void> {
  const list = await api<Recording[]>(`/api/recordings?recordings_db=${corpus()}`);
  const done = list.filter((r) => r.status === "completed");
  $("bt-db-hint").textContent = `${done.length} completed recording(s)`;
  $("bt-recording-select").innerHTML =
    `<option value="">— Choose a recording —</option>` +
    done.map((r) => `<option value="${r.id}">${esc(r.token_name || r.mint.slice(0, 8))} ${r.token_symbol ? "$" + esc(r.token_symbol) : ""} · ${r.timeframe} · ${r.candle_count} candles</option>`).join("");
}

function card(bt: BacktestRow): string {
  const ds = bt.recordings_db === "original" ? "paper" : bt.recordings_db === "unseen" ? "unseen" : "";
  return `
    <div class="backtest-card" data-open="${bt.id}">
      <div class="bt-card-header">
        <div><span class="bt-card-name">${esc(bt.token_name || bt.mint.slice(0, 8))}</span> <span class="rec-card-symbol">${bt.token_symbol ? "$" + esc(bt.token_symbol) : ""}</span></div>
        <div class="rec-card-badges">${ds ? `<span class="rec-card-badge">${ds}</span>` : ""}<span class="rec-card-badge">${esc(bt.timeframe)}</span></div>
      </div>
      <div class="bt-card-stats">
        <div class="bt-stat"><span class="bt-stat-label">Trades</span><span class="bt-stat-value">${bt.total_trades}</span></div>
        <div class="bt-stat"><span class="bt-stat-label">Win Rate</span><span class="bt-stat-value">${(bt.win_rate || 0).toFixed(1)}%</span></div>
        <div class="bt-stat"><span class="bt-stat-label">PnL</span><span class="bt-stat-value ${posNeg(bt.total_pnl)}">${signed(bt.total_pnl || 0)}</span></div>
      </div>
      <div class="rec-card-details" style="margin-top:8px"><span>🕐 ${fmtTs(bt.created_at)}</span></div>
      <div class="bt-card-actions"><button class="btn btn-danger btn-xs" data-delete="${bt.id}">🗑</button></div>
    </div>`;
}

function batchCard(id: string, items: BacktestRow[]): string {
  const trades = items.reduce((a, b) => a + (b.total_trades || 0), 0);
  const wins = items.reduce((a, b) => a + Math.round(((b.total_trades || 0) * (b.win_rate || 0)) / 100), 0);
  const pnl = items.reduce((a, b) => a + (b.total_pnl || 0), 0);
  return `
    <div class="backtest-card batch-folder" data-batch="${esc(id)}" style="border-left:4px solid #5865f2;cursor:pointer">
      <div class="bt-card-header">
        <div><span class="bt-card-name">📁 Batch Run</span> <span class="rec-card-symbol">${items.length} coins</span></div>
        <div class="rec-card-badges"><span class="rec-card-badge">Batch</span></div>
      </div>
      <div class="bt-card-stats">
        <div class="bt-stat"><span class="bt-stat-label">Total Trades</span><span class="bt-stat-value">${trades}</span></div>
        <div class="bt-stat"><span class="bt-stat-label">Win Rate</span><span class="bt-stat-value">${(trades ? (wins / trades) * 100 : 0).toFixed(1)}%</span></div>
        <div class="bt-stat"><span class="bt-stat-label">Total PnL</span><span class="bt-stat-value ${posNeg(pnl)}">${signed(pnl)} SOL</span></div>
      </div>
      <div class="rec-card-details" style="margin-top:8px"><span>🕐 ${fmtTs(items[0]?.created_at)}</span></div>
      <div class="bt-card-actions"><button class="btn btn-danger btn-xs" data-delete-batch="${esc(id)}">🗑 Delete Batch</button></div>
    </div>
    <div id="batch-items-${esc(id)}" class="batch-items-container hidden" style="margin-left:20px;border-left:2px dashed #30363d;padding-left:10px">
      ${items.map(card).join("")}
    </div>`;
}

export async function refreshBacktests(): Promise<void> {
  void loadRecordings().catch((e) => toast(String(e), true));
  const list = await api<BacktestRow[]>("/api/backtests?market_type=spot");
  const batches = new Map<string, BacktestRow[]>();
  const singles: BacktestRow[] = [];
  for (const bt of list) {
    if (bt.batch_id) batches.set(bt.batch_id, [...(batches.get(bt.batch_id) ?? []), bt]);
    else singles.push(bt);
  }
  const html = [...batches.entries()].map(([id, items]) => batchCard(id, items)).join("") + singles.map(card).join("");
  $("backtests-list").innerHTML = html || `<div class="empty-state">No backtests yet. Select a recording and run a backtest.</div>`;
}

let chart: McapChart | null = null;

async function openResult(id: number): Promise<void> {
  const bt = await api<BacktestDetail>(`/api/backtests/${id}`);
  $("bt-controls").classList.add("hidden");
  $("backtests-section").classList.add("hidden");
  $("bt-result-area").classList.remove("hidden");
  $("bt-result-name").textContent = `${bt.token_name || bt.mint.slice(0, 8)} ${bt.token_symbol ? "$" + bt.token_symbol : ""}`;
  $("bt-result-tf").textContent = bt.timeframe;
  const s = bt.summary_json ?? {};
  const pnl = s.total_pnl_sol ?? 0;
  const rows: [string, string, string?][] = [
    ["Total Trades", String(s.total_trades ?? 0)],
    ["Win Rate", `${(s.win_rate ?? 0).toFixed(1)}%`],
    ["Total PnL", `${signed(pnl)} SOL`, posNeg(pnl)],
    ["Final Balance", `${(s.current_balance ?? 1).toFixed(4)} SOL`],
    ["Max Drawdown", `${(s.max_drawdown_pct ?? 0).toFixed(2)}%`, "neg"],
    ["Fees Paid", `${(s.total_fees_paid ?? 0).toFixed(4)} SOL`],
  ];
  $("bt-stats-grid").innerHTML = rows
    .map(([l, v, c]) => `<div class="bt-stats-card"><div class="bt-stats-card-label">${l}</div><div class="bt-stats-card-value ${c ?? ""}">${v}</div></div>`)
    .join("");

  // Batch runs persist no candle rows: chart the recording instead.
  let candles: Candle[] = bt.candles ?? [];
  if (!candles.length) candles = await api<Candle[]>(`/api/recordings/${bt.recording_id}/candles?recordings_db=${bt.recordings_db ?? "unseen"}`).catch(() => []);
  chart?.dispose();
  chart = null;
  const scale = McapScale.fromCandles(candles);
  if (scale) {
    chart = new McapChart($("bt-chart"));
    chart.setBars(BarBuilder.build(candles, bt.timeframe, scale), scale.currency);
    const m: SeriesMarker<Time>[] = [];
    for (const t of bt.trades) {
      m.push(buyMarker(t.entry_time, `BUY @ ${fmtMcap(scale.toMcap(t.entry_price), scale.currency)}`));
      if (t.exit_time && t.exit_price) m.push(exitMarker(t.exit_time, `EXIT @ ${fmtMcap(scale.toMcap(t.exit_price), scale.currency)}`));
    }
    chart.markers(m);
    chart.fit();
  }
  $("bt-trades-tbody").innerHTML = bt.trades
    .map((t, i) => {
      const cls = (t.pnl_sol ?? 0) >= 0 ? "trade-pnl-pos" : "trade-pnl-neg";
      return `<tr><td>${i + 1}</td><td>${fmtTs(t.entry_time)}</td><td>${fmtPrice(t.entry_price)}</td><td>${fmtTs(t.exit_time)}</td><td>${fmtPrice(t.exit_price)}</td>
        <td class="${cls}">${signed(t.pnl_sol ?? 0, 6)}</td><td class="${cls}">${signed(t.pnl_pct ?? 0, 2)}%</td><td>${esc(t.entry_reason ?? "—")}</td><td>${esc(t.exit_reason ?? "—")}</td></tr>`;
    })
    .join("");
}

function closeResult(): void {
  $("bt-controls").classList.remove("hidden");
  $("backtests-section").classList.remove("hidden");
  $("bt-result-area").classList.add("hidden");
  chart?.dispose();
  chart = null;
}

async function run(path: string, body: Record<string, unknown>, label: string): Promise<void> {
  const prog = $("bt-progress");
  prog.classList.remove("hidden");
  $("bt-progress-label").textContent = label;
  document.querySelectorAll<HTMLButtonElement>("#bt-controls button").forEach((b) => (b.disabled = true));
  try {
    const r = await post<{ backtest_id?: number; total?: number; succeeded?: number; failed?: number }>(path, requestBody(body));
    if (r.backtest_id) await openResult(r.backtest_id);
    else toast(`Batch: ${r.succeeded ?? 0}/${r.total ?? 0} succeeded, ${r.failed ?? 0} failed`);
    await refreshBacktests();
  } catch (err) {
    toast(String(err), true);
  } finally {
    prog.classList.add("hidden");
    document.querySelectorAll<HTMLButtonElement>("#bt-controls button").forEach((b) => (b.disabled = false));
  }
}

export function initBacktest(): void {
  const db = $<HTMLSelectElement>("bt-recordings-db");
  db.value = corpus();
  db.addEventListener("change", () => {
    localStorage.setItem(DB_KEY, db.value);
    void loadRecordings();
  });
  $("bt-params-btn").addEventListener("click", openSettings);
  $("bt-run-btn").addEventListener("click", () => {
    const id = Number($<HTMLSelectElement>("bt-recording-select").value);
    if (!id) return toast("Select a recording first", true);
    void run("/api/backtest", { recording_id: id }, "Running…");
  });
  $("bt-run-all-btn").addEventListener("click", () => void run("/api/backtest/batch", {}, "Running all recordings…"));
  $("bt-run-last-night-btn").addEventListener("click", () => void run("/api/backtest/batch", { last_night: true }, "Running last night…"));
  $("bt-run-last-12h-btn").addEventListener("click", () => void run("/api/backtest/batch", { last_12h: true }, "Running last 12h…"));
  $("bt-run-last-7d-btn").addEventListener("click", () => void run("/api/backtest/batch", { last_days: 7 }, "Running last 7 days…"));
  $("bt-result-back-btn").addEventListener("click", closeResult);
  $("bt-delete-all-btn").addEventListener("click", async () => {
    if (!confirm("Delete ALL saved backtests?")) return;
    await del("/api/backtests");
    await refreshBacktests();
  });
  $("backtests-list").addEventListener("click", async (e) => {
    const el = e.target as HTMLElement;
    const delId = el.closest<HTMLElement>("[data-delete]")?.dataset.delete;
    const delBatch = el.closest<HTMLElement>("[data-delete-batch]")?.dataset.deleteBatch;
    if (delId || delBatch) {
      e.stopPropagation();
      if (!confirm(delBatch ? "Delete this batch?" : "Delete this backtest?")) return;
      await del(delBatch ? `/api/backtests/batch/${delBatch}` : `/api/backtests/${delId}`);
      return void (await refreshBacktests());
    }
    const batch = el.closest<HTMLElement>("[data-batch]")?.dataset.batch;
    if (batch) return void document.getElementById(`batch-items-${batch}`)?.classList.toggle("hidden");
    const open = el.closest<HTMLElement>("[data-open]")?.dataset.open;
    if (open) await openResult(Number(open));
  });
}
