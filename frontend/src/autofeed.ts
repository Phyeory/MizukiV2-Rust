// AutoFeed panel: on/off, status, candidate verdicts and the config form.
//
// The form is generated from the backend's config struct
// (`GET /api/autofeed/config` → current + defaults); a field differing from
// its default is highlighted.  `enabled` is only changed by start/stop.

import { api, post } from "./api";
import { $, esc, fmtUsd, toast } from "./format";
import { isWalletConnected, refreshSessions, startTrader } from "./live/page";
import { Socket } from "./socket";
import type { AutofeedStatus, Candidate, Knob } from "./types";

type Config = Record<string, Knob>;
let defaults: Config = {};
let current: Config = {};
let running = false;
const MAX_ROWS = 30;

function setStatus(state: "running" | "off" | "error", text: string): void {
  $("af-status-dot").className = `dot ${state === "running" ? "connected" : "error"}`;
  $("af-status-text").textContent = text;
}

function verdictLabel(v: string): string {
  if (v === "fed") return `<span class="af-flag-ok" title="Session spawned">✅ FED</span>`;
  if (v.startsWith("rejected")) return `<span class="af-flag-bad" title="Filtered before a session">⛔ ${esc(v.split(":")[1] ?? "rejected")}</span>`;
  if (v === "dropped_stale") return `<span class="af-sub">⏳ dropped</span>`;
  return `<span class="af-sub">${esc(v || "queued")}</span>`;
}

function flag(good: boolean): string {
  return `<span class="${good ? "af-flag-ok" : "af-flag-bad"}">${good ? "✓" : "✗"}</span>`;
}

function row(c: Candidate): string {
  const src = (c.discovery_source || c.reason || "pulse").replace(/^pulse_/, "").replace(/_/g, " ");
  const ch = c.price_change_1h ? `${c.price_change_1h >= 0 ? "+" : ""}${Number(c.price_change_1h).toFixed(1)}%` : "—";
  return `
    <div class="af-candidate" data-mint="${esc(c.mint)}">
      <div><span class="af-name">${esc(c.symbol || c.mint.slice(0, 8))}</span><span class="af-sub"> / ${esc(c.name || "—")}</span>
        <div class="af-sub">${verdictLabel(String(c.verdict ?? ""))}</div><div class="af-sub">${esc(c.mint)}</div></div>
      <div><div class="af-sub">MCap</div><div class="af-metric">${fmtUsd(c.market_cap)}</div><div class="af-sub">Liq: ${fmtUsd(c.liquidity)}</div></div>
      <div><div class="af-sub">Holders</div><div class="af-metric">${c.holders || 0}</div><div class="af-sub">Creator: ${esc((c.creator || "—").slice(0, 6))}…</div></div>
      <div><div class="af-sub">Source</div><div class="af-metric">${esc(src)}</div></div>
      <div><div class="af-sub">Motion (vol / swaps)</div><div class="af-metric" style="color:var(--green)">${fmtUsd(c.volume)} / ${c.swaps || 0}</div><div class="af-sub">1h: ${ch}</div></div>
      <div><div class="af-sub">Authorities</div><div class="af-metric">Mint ${flag(c.renounced_mint)} · Freeze ${flag(c.renounced_freeze)}</div>
        <button class="btn btn-xs btn-primary" style="margin-top:4px" data-start="${esc(c.mint)}">⚡ Start</button></div>
    </div>`;
}

function renderCandidates(list: Candidate[]): void {
  $("af-candidates").innerHTML = list.length
    ? [...list].reverse().slice(0, MAX_ROWS).map(row).join("")
    : `<div class="empty-state">No candidates yet. Toggle AutoFeed on (requires wallet key).</div>`;
}

function addCandidate(c: Candidate): void {
  const box = $("af-candidates");
  box.querySelector(".empty-state")?.remove();
  box.querySelector(`[data-mint="${CSS.escape(c.mint)}"]`)?.remove();
  box.insertAdjacentHTML("afterbegin", row(c));
  const rows = box.querySelectorAll(".af-candidate");
  if (rows.length > MAX_ROWS) rows[rows.length - 1]?.remove();
}

function onStatus(s: AutofeedStatus): void {
  running = s.is_running;
  $<HTMLInputElement>("af-toggle").checked = running;
  $("af-stat-seen").textContent = String(s.total_seen ?? 0);
  $("af-stat-fed").textContent = String(s.total_fed ?? 0);
  $("af-stat-tracked").textContent = String(s.active_tracked ?? 0);
  $("af-stat-pending").textContent = `${s.pending_spawns ?? 0}/${s.spawn_queue_limit ?? 0}`;
  $("af-stat-screen-rejects").textContent = String(s.total_rejected_screen ?? 0);
  $("af-stat-lastpoll").textContent = s.last_poll_at ? new Date(s.last_poll_at * 1000).toLocaleTimeString() : "—";
  const vt = s.organic_screen?.verdict_tally ?? {};
  const top = Object.entries(s.organic_screen?.reason_tally ?? {})
    .sort((a, b) => b[1] - a[1])
    .slice(0, 4)
    .map(([k, v]) => `${k}:${v}`)
    .join("  ");
  $("af-screen-summary").textContent =
    `Screen pass=${vt.pass ?? 0} reject=${vt.reject ?? 0} unavailable=${vt.unavailable ?? 0}` +
    ` · watch=${s.pulse_watch ?? 0} · tape-rejected=${s.total_rejected_tape ?? 0}` +
    ` · fed-not-started=${s.total_fed_not_started ?? 0} · stale-dropped=${(s.total_dropped_stale ?? 0) + (s.spawn_dropped_stale ?? 0)}` +
    ` · spawn-failed=${s.spawn_failed ?? 0}` +
    (s.grad_mcap_usd ? ` · grad-mcap=$${Math.round(s.grad_mcap_usd / 1000)}k` : "") +
    (top ? ` · ${top}` : "");
  $("af-tune-conds").textContent = s.market_conditions ? JSON.stringify(s.market_conditions) : "— no conditions yet —";
  $("af-tune-gates").textContent = s.effective_gates ? JSON.stringify(s.effective_gates) : "—";
  $("af-cli-status").textContent = s.pulse_discovery_enabled === false ? "pulse: discovery off" : "pulse: geckoterminal + pumpportal";
  renderCandidates(s.recent_candidates ?? []);
  if (running) setStatus("running", "Running");
  else setStatus("off", "Idle");
}

function input(key: string, def: Knob, cur: Knob): string {
  const mod = cur !== def ? " modified" : "";
  const title = `title="Default: ${esc(def)}"`;
  if (typeof def === "boolean") {
    return `<label class="param-group${mod}" ${title}><span class="form-label">${esc(key)}</span><input type="checkbox" data-key="${esc(key)}"${cur ? " checked" : ""}></label>`;
  }
  const type = typeof def === "string" ? "text" : "number";
  return `<label class="param-group${mod}" ${title}><span class="form-label">${esc(key)}</span><input class="form-input param-input" type="${type}" step="any" data-key="${esc(key)}" value="${esc(cur ?? "")}" placeholder="${def === null ? "off" : esc(def)}"></label>`;
}

async function loadConfig(): Promise<void> {
  const r = await api<{ config: Config; defaults: Config }>("/api/autofeed/config");
  defaults = r.defaults;
  current = r.config;
  $("af-form").innerHTML = Object.keys(defaults)
    .filter((k) => k !== "enabled")
    .map((k) => input(k, defaults[k], current[k]))
    .join("");
}

function readConfig(): Config {
  const out: Config = {};
  $("af-form")
    .querySelectorAll<HTMLInputElement>("[data-key]")
    .forEach((el) => {
      const k = el.dataset.key ?? "";
      const def = defaults[k];
      let v: Knob;
      if (el.type === "checkbox") v = el.checked;
      else if (typeof def === "string") v = el.value;
      else if (el.value.trim() === "") v = def === null ? null : (current[k] ?? def);
      else v = Number(el.value);
      if (typeof v === "number" && !Number.isFinite(v)) return;
      if (v !== current[k]) out[k] = v;
    });
  return out;
}

async function saveConfig(): Promise<void> {
  const patch = readConfig();
  if (!Object.keys(patch).length) return toast("No changes");
  try {
    const r = await post<{ changed: string[] }>("/api/autofeed/config", patch);
    toast(`Saved: ${r.changed.join(", ") || "no change"}`);
    await loadConfig();
  } catch (e) {
    toast(String(e), true);
  }
}

async function toggle(on: boolean): Promise<void> {
  try {
    if (on) {
      if (!isWalletConnected()) throw new Error("Set the backend wallet key first");
      await post("/api/autofeed/start", readConfig());
    } else {
      await post("/api/autofeed/stop");
    }
  } catch (e) {
    $<HTMLInputElement>("af-toggle").checked = running;
    toast(String(e), true);
  }
}

export async function initAutofeed(): Promise<void> {
  $("af-toggle").addEventListener("change", (e) => void toggle((e.target as HTMLInputElement).checked));
  $("af-save-config").addEventListener("click", () => void saveConfig());
  $("af-tune-now").addEventListener("click", async () => {
    await post("/api/autofeed/tune_now");
    toast("Market conditions refreshed");
  });
  $("af-settings-toggle").addEventListener("click", () => $("af-settings").classList.toggle("hidden"));
  $("af-candidates").addEventListener("click", (e) => {
    const mint = (e.target as HTMLElement).closest<HTMLElement>("[data-start]")?.dataset.start;
    if (mint) startTrader(mint);
  });
  document.addEventListener("wallet-changed", (e) => {
    $<HTMLInputElement>("af-toggle").disabled = !(e as CustomEvent<boolean>).detail;
  });
  await loadConfig();
  new Socket("/ws/autofeed", {
    open: () => setStatus(running ? "running" : "off", running ? "Running" : "Idle"),
    message: (m) => {
      if (m.type === "autofeed_status") onStatus(m.data as AutofeedStatus);
      if (m.type === "autofeed_candidate") addCandidate(m.candidate as Candidate);
      if (m.type === "session_started") void refreshSessions();
    },
    closed: () => {
      setStatus("error", "Disconnected — reconnecting…");
      return true;
    },
  });
  // Counters move between socket messages; poll the status lightly.
  window.setInterval(() => {
    if (document.visibilityState === "visible") {
      void api<AutofeedStatus>("/api/autofeed/status").then(onStatus).catch(() => undefined);
    }
  }, 10_000);
}
