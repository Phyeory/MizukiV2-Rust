// Number, time and DOM formatting for the dashboard.

export const $ = <T extends HTMLElement = HTMLElement>(id: string): T => {
  const el = document.getElementById(id);
  if (!el) throw new Error(`missing #${id}`);
  return el as T;
};

export function esc(s: unknown): string {
  return String(s ?? "").replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
}

export function fmtLarge(n: number): string {
  if (n >= 1e9) return (n / 1e9).toFixed(2) + "B";
  if (n >= 1e6) return (n / 1e6).toFixed(2) + "M";
  if (n >= 1e3) return (n / 1e3).toFixed(1) + "K";
  return n.toLocaleString(undefined, { maximumFractionDigits: 0 });
}

export type Currency = "USD" | "SOL";

export function fmtMcap(v: number, ccy: Currency): string {
  if (!v || v <= 0) return "—";
  return (ccy === "USD" ? "$" : "") + fmtLarge(v) + (ccy === "SOL" ? " SOL" : "");
}

export function fmtUsd(n: number | null | undefined): string {
  if (!n || n <= 0) return "—";
  if (n > 1e6) return `$${(n / 1e6).toFixed(2)}M`;
  if (n > 1e3) return `$${(n / 1e3).toFixed(1)}k`;
  return `$${n.toFixed(0)}`;
}

export const signed = (v: number, digits = 4) => `${v >= 0 ? "+" : ""}${v.toFixed(digits)}`;
export const posNeg = (v: number) => (v >= 0 ? "pos" : "neg");

export function fmtTs(ts: number | null | undefined): string {
  if (!ts) return "—";
  return new Date(ts * 1000).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}

export function fmtDuration(start: number, end: number): string {
  const s = Math.max(0, Math.round(end - start));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  return h > 0 ? `${h}h ${m}m` : m > 0 ? `${m}m ${s % 60}s` : `${s}s`;
}

export function fmtPrice(p: number | null | undefined): string {
  return p ? p.toExponential(4) : "—";
}

export const TIMEFRAMES: Record<string, number> = { "1s": 1, "5s": 5, "15s": 15, "1m": 60, "5m": 300, "15m": 900, "1h": 3600 };

export function tfSeconds(tf: string): number {
  return TIMEFRAMES[tf] ?? 60;
}

let toastTimer: number | undefined;

/** Non-blocking notice (replaces alert()). */
export function toast(msg: string, error = false): void {
  let el = document.getElementById("toast");
  if (!el) {
    el = document.createElement("div");
    el.id = "toast";
    document.body.appendChild(el);
  }
  el.className = "toast" + (error ? " error" : "");
  el.textContent = msg;
  el.hidden = false;
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    if (el) el.hidden = true;
  }, 5000);
}
