// Engine parameters and tester costs.
//
// Defaults come from the backend (`GET /api/engine/defaults`, generated
// from the engines' config structs); nothing is hand-copied here.  The
// browser stores only the user's overrides and sends only those, so a
// backend default change can never be masked by a stale UI copy.

import { api } from "./api";
import { $, esc, toast } from "./format";
import type { Knob, ParamMap } from "./types";

interface Defaults {
  default_version: number;
  engines: Record<string, ParamMap>;
  costs: Record<string, number>;
}

let defaults: Defaults | null = null;
let chartVersion = 2;

const overrideKey = (v: number) => `engine_overrides_v${v}`;
const COSTS_KEY = "tester_costs";

function load<T>(key: string, fallback: T): T {
  try {
    const raw = localStorage.getItem(key);
    return raw ? (JSON.parse(raw) as T) : fallback;
  } catch {
    return fallback;
  }
}

export async function loadDefaults(): Promise<void> {
  defaults = await api<Defaults>("/api/engine/defaults");
  chartVersion = Number(localStorage.getItem("chart_engine_version")) || defaults.default_version;
  if (!versions().includes(chartVersion)) chartVersion = defaults.default_version;
}

export const versions = (): number[] => Object.keys(defaults?.engines ?? {}).map(Number);
export const defaultVersion = (): number => defaults?.default_version ?? 2;
export const engineVersion = (): number => chartVersion;

/** The user's overrides for an engine (all the backend needs). */
export function overrides(version: number): ParamMap {
  const base = defaults?.engines[String(version)] ?? {};
  const o = load<ParamMap>(overrideKey(version), {});
  // Drop overrides for knobs the engine no longer has, and no-op ones.
  return Object.fromEntries(Object.entries(o).filter(([k, v]) => k in base && base[k] !== v));
}

/** Backtest/paper costs: backend defaults with the user's edits. */
export function costs(): Record<string, number> {
  return { ...(defaults?.costs ?? {}), ...load<Record<string, number>>(COSTS_KEY, {}) };
}

function parseKnob(raw: string, like: Knob): Knob | undefined {
  if (typeof like === "boolean") return raw === "true";
  if (typeof like === "number" || like === null) {
    if (raw.trim() === "" && like === null) return null;
    const n = Number(raw);
    return Number.isFinite(n) ? n : undefined;
  }
  return raw;
}

function knobInput(key: string, def: Knob, cur: Knob): string {
  const modified = cur !== def;
  const reset = modified ? `<button class="param-reset" data-reset="${esc(key)}" title="Default: ${esc(def)}">reset</button>` : "";
  const input =
    typeof def === "boolean"
      ? `<select class="param-input" data-key="${esc(key)}"><option value="true"${cur ? " selected" : ""}>true</option><option value="false"${cur ? "" : " selected"}>false</option></select>`
      : `<input class="param-input" data-key="${esc(key)}" type="${typeof def === "string" ? "text" : "number"}" step="any" value="${esc(cur ?? "")}" placeholder="${esc(def ?? "")}">`;
  return `<div class="param-group${modified ? " modified" : ""}"><label class="param-label">${esc(key)}${reset}</label>${input}</div>`;
}

function renderForm(): void {
  const v = chartVersion;
  const base = defaults?.engines[String(v)] ?? {};
  const o = overrides(v);
  $("settings-engine-badge").textContent = `V${v}`;
  document.querySelectorAll<HTMLButtonElement>("#settings-engine-toggle .engine-ver-btn").forEach((b) => {
    b.classList.toggle("active", Number(b.dataset.ver) === v);
  });
  $("settings-form").innerHTML = Object.keys(base)
    .sort()
    .map((k) => knobInput(k, base[k], k in o ? o[k] : base[k]))
    .join("");
  const c = costs();
  $("tester-form").innerHTML = Object.keys(defaults?.costs ?? {})
    .map((k) => knobInput(k, defaults?.costs[k] ?? 0, c[k] ?? 0))
    .join("");
}

function readForm(): void {
  const v = chartVersion;
  const base = defaults?.engines[String(v)] ?? {};
  const o: ParamMap = {};
  $("settings-form")
    .querySelectorAll<HTMLInputElement>(".param-input")
    .forEach((inp) => {
      const k = inp.dataset.key ?? "";
      const val = parseKnob(inp.value, base[k]);
      if (val !== undefined && val !== base[k]) o[k] = val;
    });
  localStorage.setItem(overrideKey(v), JSON.stringify(o));
  const c: Record<string, number> = {};
  $("tester-form")
    .querySelectorAll<HTMLInputElement>(".param-input")
    .forEach((inp) => {
      const k = inp.dataset.key ?? "";
      const n = Number(inp.value);
      if (Number.isFinite(n) && n >= 0 && n !== defaults?.costs[k]) c[k] = n;
    });
  localStorage.setItem(COSTS_KEY, JSON.stringify(c));
  toast(`V${v}: ${Object.keys(o).length} override(s) saved`);
}

export function openSettings(): void {
  renderForm();
  $("settings-modal").classList.remove("hidden");
}

export function initSettings(): void {
  const toggle = $("settings-engine-toggle");
  toggle.innerHTML = versions()
    .map((v) => `<button class="engine-ver-btn" data-ver="${v}">V${v}</button>`)
    .join("");
  toggle.addEventListener("click", (e) => {
    const v = Number((e.target as HTMLElement).dataset.ver);
    if (!v) return;
    chartVersion = v;
    localStorage.setItem("chart_engine_version", String(v));
    renderForm();
  });
  $("settings-modal").addEventListener("click", (e) => {
    const key = (e.target as HTMLElement).dataset.reset;
    if (!key) return;
    const o = overrides(chartVersion);
    delete o[key];
    localStorage.setItem(overrideKey(chartVersion), JSON.stringify(o));
    renderForm();
  });
  $("close-settings").addEventListener("click", () => $("settings-modal").classList.add("hidden"));
  $("apply-settings-btn").addEventListener("click", () => {
    readForm();
    $("settings-modal").classList.add("hidden");
  });
}
