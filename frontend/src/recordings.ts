// Recorder and Viewer pages.

import { api, del, post } from "./api";
import { BarBuilder, McapChart, McapScale } from "./chart";
import { $, esc, fmtDuration, fmtTs, toast } from "./format";
import type { Candle, Recording } from "./types";

export function recordingCard(rec: Recording, viewer: boolean): string {
  const status = rec.status === "recording" ? "status-recording" : "status-completed";
  const stop = rec.status === "recording" ? `<button class="btn btn-danger btn-xs" data-act="stop" data-id="${rec.id}">⏹ Stop</button>` : "";
  const view = viewer ? `<button class="btn btn-primary btn-sm" data-act="view" data-id="${rec.id}">View Chart</button>` : "";
  return `
    <div class="recording-card" data-id="${rec.id}">
      <div class="rec-card-header">
        <div><span class="rec-card-name">${esc(rec.token_name || "Unknown")}</span> <span class="rec-card-symbol">${rec.token_symbol ? "$" + esc(rec.token_symbol) : ""}</span></div>
        <div class="rec-card-badges"><span class="rec-card-badge">${esc(rec.timeframe)}</span><span class="rec-card-badge ${status}">${esc(rec.status)}</span></div>
      </div>
      <div class="rec-card-details">
        <span>🕐 ${fmtTs(rec.started_at)}</span>
        <span>📊 ${rec.candle_count} candles</span>
        ${rec.stopped_at ? `<span>⏱ ${fmtDuration(rec.started_at, rec.stopped_at)}</span>` : ""}
      </div>
      <div class="rec-card-mint">${esc(rec.mint)}</div>
      <div class="rec-card-actions">${stop}${view}<button class="btn btn-danger btn-xs" data-act="delete" data-id="${rec.id}">🗑</button></div>
    </div>`;
}

async function loadList(containerId: string, viewer: boolean): Promise<void> {
  const list = await api<Recording[]>("/api/recordings");
  $(containerId).innerHTML = list.length
    ? list.map((r) => recordingCard(r, viewer)).join("")
    : `<div class="empty-state">No recordings yet. Start recording to capture price data.</div>`;
}

async function onCardAction(e: Event, refresh: () => Promise<void>): Promise<void> {
  const btn = (e.target as HTMLElement).closest<HTMLElement>("[data-act]");
  if (!btn) return;
  const id = Number(btn.dataset.id);
  try {
    if (btn.dataset.act === "stop") await post("/api/recorder/stop", { recording_id: id });
    if (btn.dataset.act === "delete") {
      if (!confirm("Delete this recording?")) return;
      await del(`/api/recordings/${id}`);
    }
    if (btn.dataset.act === "view") return void (await openViewer(id));
    await refresh();
  } catch (err) {
    toast(String(err), true);
  }
}

interface RecorderStatus {
  active: boolean;
  recordings?: { recording_id: number; mint: string; timeframe: string; candle_count: number }[];
}

async function recorderStatus(): Promise<void> {
  const st = await api<RecorderStatus>("/api/recorder/status");
  const strip = $("rec-status");
  const first = st.recordings?.[0];
  strip.classList.toggle("hidden", !first);
  if (!first) return;
  $("rec-status-mint").textContent = first.mint;
  $("rec-status-tf").textContent = first.timeframe;
  $("rec-status-candles").textContent = `${first.candle_count} candles` + (st.recordings && st.recordings.length > 1 ? ` · +${st.recordings.length - 1} more` : "");
}

export const refreshRecorder = async () => {
  await Promise.all([loadList("recordings-list", false), recorderStatus()]);
};
export const refreshViewer = () => loadList("viewer-recordings-list", true);

let viewerChart: McapChart | null = null;

async function openViewer(id: number): Promise<void> {
  const [rec, candles] = await Promise.all([api<Recording>(`/api/recordings/${id}`), api<Candle[]>(`/api/recordings/${id}/candles`)]);
  if (!candles.length) return toast("No candles in this recording", true);
  $("viewer-select-area").classList.add("hidden");
  $("viewer-chart-area").classList.remove("hidden");
  $("viewer-token-name").textContent = rec.token_name || "Unknown";
  $("viewer-token-symbol").textContent = rec.token_symbol ? `$${rec.token_symbol}` : "";
  $("viewer-meta-tf").textContent = rec.timeframe;
  $("viewer-meta-candles").textContent = `${candles.length} candles`;
  viewerChart?.dispose();
  const scale = McapScale.fromCandles(candles);
  if (!scale) return;
  viewerChart = new McapChart($("viewer-chart"));
  viewerChart.setBars(BarBuilder.build(candles, rec.timeframe, scale), scale.currency);
  viewerChart.fit();
}

export function initRecordings(): void {
  $("rec-start-btn").addEventListener("click", async () => {
    const mint = $<HTMLInputElement>("rec-mint-input").value.trim();
    if (!mint) return toast("Enter a token address", true);
    try {
      await post("/api/recorder/start", { mint, timeframe: $<HTMLSelectElement>("rec-tf-select").value });
      $<HTMLInputElement>("rec-mint-input").value = "";
      await refreshRecorder();
    } catch (err) {
      toast(String(err), true);
    }
  });
  $("recordings-list").addEventListener("click", (e) => void onCardAction(e, refreshRecorder));
  $("viewer-recordings-list").addEventListener("click", (e) => void onCardAction(e, refreshViewer));
  $("viewer-back-btn").addEventListener("click", () => {
    $("viewer-select-area").classList.remove("hidden");
    $("viewer-chart-area").classList.add("hidden");
    viewerChart?.dispose();
    viewerChart = null;
  });
  $("viewer-cleanup-btn").addEventListener("click", async () => {
    if (!confirm("Delete recordings with fewer than 100 candles?")) return;
    const r = await post<{ deleted_count: number }>("/api/recordings/cleanup?min_candles=100");
    toast(`Deleted ${r.deleted_count} recording(s)`);
    await refreshViewer();
  });
  $("viewer-fix-stale-btn").addEventListener("click", async () => {
    const r = await post<{ fixed: number[] }>("/api/recordings/finish_stale?stale_seconds=60");
    toast(`Closed ${r.fixed.length} stale recording(s)`);
    await refreshViewer();
  });
}
