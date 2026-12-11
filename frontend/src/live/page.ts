// Execution page: wallet key, trading configuration, session summary,
// trader cards and the session trade table.
//
// The private key is posted once to the local backend and never stored
// in the browser.  Trading fields are seeded from the backend's stored
// settings and defaults (`GET /api/live/trade_settings`).

import { api, post } from "../api";
import { $, esc, fmtPrice, posNeg, signed, toast } from "../format";
import { defaultVersion, overrides, versions } from "../params";
import type { LiveStatus, SessionSummary, TradeSettings } from "../types";
import { TraderCard, cardsGrid, walletDelta } from "./card";

const cards = new Map<string, TraderCard>();
let walletConnected = false;
let summary: SessionSummary | null = null;
let primary = Number(localStorage.getItem("lt_engine_version")) || 2;
let fleet: number[] = JSON.parse(localStorage.getItem("lt_engine_fleet") ?? "[]");
let tradeRows = 0;

export const isWalletConnected = () => walletConnected;

function num(id: string): number {
  return parseFloat($<HTMLInputElement>(id).value);
}

interface Config {
  buySize: number;
  buyBps: number;
  sellBps: number;
  priority: number;
  timeframe: string;
}

function config(): Config {
  return {
    buySize: num("lt-buy-size"),
    buyBps: Math.round(num("lt-buy-slippage") * 100),
    sellBps: Math.round(num("lt-slippage") * 100),
    priority: Math.round(num("lt-priority-fee")),
    timeframe: $<HTMLSelectElement>("lt-timeframe").value,
  };
}

/** Push the fields to the backend (headless autofeed spawns use them). */
async function pushSettings(): Promise<void> {
  const c = config();
  if (!(c.buySize > 0)) return;
  try {
    await post("/api/live/trade_settings", {
      buy_size: c.buySize,
      buy_slippage_bps: c.buyBps,
      sell_slippage_bps: c.sellBps,
      priority_fee_microlamports: c.priority,
    });
  } catch (e) {
    toast(String(e), true);
  }
}

async function seedSettings(): Promise<void> {
  const r = await api<{ settings: TradeSettings; defaults: Required<Omit<TradeSettings, "buy_size">> }>("/api/live/trade_settings");
  const s = { ...r.defaults, ...r.settings };
  $<HTMLInputElement>("lt-buy-size").value = r.settings.buy_size ? String(r.settings.buy_size) : "";
  $<HTMLInputElement>("lt-buy-slippage").value = String(s.buy_slippage_bps / 100);
  $<HTMLInputElement>("lt-slippage").value = String(s.sell_slippage_bps / 100);
  $<HTMLInputElement>("lt-priority-fee").value = String(s.priority_fee_microlamports);
  priorityHint();
}

function priorityHint(): void {
  const micro = num("lt-priority-fee");
  const sol = Number.isFinite(micro) && micro >= 0 ? (micro * 200_000) / 1e6 / 1e9 : 0;
  $("lt-priority-fee-sol").textContent = `≈ ${sol.toFixed(6)} SOL @200k CU`;
}

function renderWallet(pubkey: string, balance?: number | null): void {
  $("lt-wallet-dot").className = `dot ${walletConnected ? "connected" : "error"}`;
  $("lt-wallet-label").textContent = walletConnected ? "Backend wallet set" : "Wallet not connected";
  $("lt-wallet-addr").textContent = pubkey ? `${pubkey.slice(0, 4)}…${pubkey.slice(-4)}` : "";
  $("lt-wallet-bal").textContent = balance != null ? `${balance.toFixed(4)} SOL` : "";
  $<HTMLButtonElement>("lt-add-btn").disabled = !walletConnected;
  $("lt-connect-btn").textContent = walletConnected ? "Clear Wallet" : "Set Wallet";
  document.dispatchEvent(new CustomEvent("wallet-changed", { detail: walletConnected }));
}

async function loadWallet(): Promise<void> {
  const r = await api<{ connected: boolean; pubkey: string }>("/api/live/private_key");
  walletConnected = r.connected;
  renderWallet(r.pubkey);
}

async function toggleWallet(): Promise<void> {
  const input = $<HTMLInputElement>("lt-private-key");
  try {
    if (walletConnected && !input.value.trim()) {
      if (!confirm("Clear the backend wallet key? This also stops the autofeed.")) return;
      await post("/api/live/private_key", { connected: false });
      walletConnected = false;
      return renderWallet("");
    }
    const key = input.value.trim();
    if (!key) return toast("Enter a base58 private key", true);
    const r = await post<{ connected: boolean; pubkey: string }>("/api/live/private_key", { connected: true, private_key: key });
    input.value = "";
    walletConnected = r.connected;
    renderWallet(r.pubkey);
    await pushSettings();
  } catch (e) {
    toast(String(e), true);
  }
}

function renderEngineToggle(): void {
  const el = $("lt-engine-toggle");
  el.innerHTML = versions()
    .map((v) => {
      const active = v === primary || fleet.includes(v);
      const title = v === primary ? "Primary engine (drives the chart)" : active ? "Fleet engine" : "";
      return `<button class="engine-ver-btn${active ? " active" : ""}${v === primary ? " primary" : ""}" data-ver="${v}" title="${title}">V${v}</button>`;
    })
    .join("");
}

function onEngineClick(e: MouseEvent): void {
  const v = Number((e.target as HTMLElement).dataset.ver);
  if (!v) return;
  if (e.ctrlKey || e.metaKey) {
    if (v !== primary) fleet = fleet.includes(v) ? fleet.filter((x) => x !== v) : [...fleet, v];
  } else {
    primary = v;
    fleet = fleet.filter((x) => x !== v);
  }
  localStorage.setItem("lt_engine_version", String(primary));
  localStorage.setItem("lt_engine_fleet", JSON.stringify(fleet));
  renderEngineToggle();
}

function sessionQuery(timeframe: string, engine: number): URLSearchParams {
  const c = config();
  const q = new URLSearchParams({ timeframe, engine_version: String(engine), params: JSON.stringify(overrides(engine)) });
  if (c.buySize > 0) q.set("buy_size", String(c.buySize));
  if (Number.isFinite(c.sellBps)) q.set("sell_slippage_bps", String(c.sellBps));
  if (Number.isFinite(c.buyBps)) q.set("buy_slippage_bps", String(c.buyBps));
  if (Number.isFinite(c.priority)) q.set("priority_fee_microlamports", String(c.priority));
  if (fleet.length) q.set("engine_versions", fleet.join(","));
  return q;
}

function addCard(mint: string, attach: boolean, timeframe: string, engine: number): void {
  if (cards.has(mint)) return;
  const card = new TraderCard(mint, { attach, timeframe, query: sessionQuery(timeframe, engine) }, {
    tradeRow: addTradeRow,
    changed: renderSummary,
    removed: (m) => {
      cards.delete(m);
      renderSummary();
    },
  });
  cardsGrid().querySelector(".empty-state")?.remove();
  cardsGrid().appendChild(card.el);
  cards.set(mint, card);
}

/** Start (or attach to) a live session for `mint`. */
export function startTrader(mint: string): void {
  if (!walletConnected) return toast("Set the backend wallet key first", true);
  if (!/^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(mint)) return toast("Invalid Solana address", true);
  if (!(config().buySize > 0)) return toast("Enter a Buy Size (SOL) > 0 first", true);
  if (cards.has(mint)) return toast("Already trading this token");
  addCard(mint, false, config().timeframe, primary);
}

/** Attach cards for every running server-side session. */
export async function refreshSessions(): Promise<void> {
  const st = await api<LiveStatus>("/api/live/status");
  summary = st.session_summary;
  for (const t of st.traders) {
    if (t.status === "running" && !cards.has(t.mint)) addCard(t.mint, true, t.timeframe, t.engine_version);
  }
  renderSummary();
}

function addTradeRow(r: { mint: string; symbol: string; action: string; price: number; pnlSol: number; pnlPct: number; sig: string }): void {
  tradeRows += 1;
  const sell = r.action === "SELL";
  const cls = r.pnlSol >= 0 ? "trade-pnl-pos" : "trade-pnl-neg";
  const sig = r.sig ? `<a href="https://solscan.io/tx/${esc(r.sig)}" target="_blank" rel="noopener">${esc(r.sig.slice(0, 10))}…</a>` : "—";
  $("lt-trades-tbody").insertAdjacentHTML(
    "afterbegin",
    `<tr><td>${tradeRows}</td><td>${esc(r.symbol || r.mint.slice(0, 8))}</td><td>${r.action}</td><td>${new Date().toLocaleTimeString()}</td><td>${fmtPrice(r.price)}</td>
     <td class="${sell ? cls : ""}">${sell ? signed(r.pnlSol, 6) : "—"}</td><td class="${sell ? cls : ""}">${sell ? signed(r.pnlPct, 2) + "%" : "—"}</td><td>${sig}</td><td>confirmed</td></tr>`,
  );
  window.setTimeout(() => void refreshSummary(), 1200);
}

async function refreshSummary(): Promise<void> {
  try {
    summary = (await api<LiveStatus>("/api/live/status")).session_summary;
    renderSummary();
  } catch {
    // keep the last summary
  }
}

function renderSummary(): void {
  const el = $("lt-session-card");
  $("lt-stop-all-btn").style.display = cards.size ? "inline-flex" : "none";
  if (!cards.size) cardsGrid().innerHTML ||= `<div class="empty-state">No active traders.</div>`;
  const s = summary;
  if (!s && !cards.size) return void (el.style.display = "none");
  el.style.display = "";
  const all = [...cards.values()];
  const pnl = s?.total_pnl_sol ?? all.reduce((a, c) => a + (c.stats.total_pnl_sol ?? 0), 0);
  const wallet = s?.wallet_delta_ex_rent_sol ?? all.reduce((a, c) => a + walletDelta(c.stats), 0);
  const upnl = all.reduce((a, c) => a + (c.current ? c.unrealized : 0), 0);
  const set = (id: string, v: number) => {
    const e = $(id);
    e.textContent = `${signed(v)} SOL`;
    e.className = `bt-stat-value ${posNeg(v)}`;
  };
  set("lts-pnl", pnl);
  set("lts-wallet", wallet);
  set("lts-upnl", s?.unrealized_pnl_sol ?? upnl);
  $("lts-wr").textContent = `${(s?.win_rate ?? 0).toFixed(1)}%`;
  $("lts-trades").textContent = String(s?.total_trades ?? 0);
  $("lts-tokens").textContent = String(s?.tokens_traded ?? cards.size);
}

export async function initLive(): Promise<void> {
  if (!versions().includes(primary)) primary = defaultVersion();
  fleet = fleet.filter((v) => versions().includes(v) && v !== primary);
  renderEngineToggle();
  $("lt-engine-toggle").addEventListener("click", onEngineClick);
  $("lt-connect-btn").addEventListener("click", () => void toggleWallet());
  for (const id of ["lt-buy-size", "lt-buy-slippage", "lt-slippage", "lt-priority-fee"]) {
    $(id).addEventListener("change", () => void pushSettings());
  }
  $("lt-priority-fee").addEventListener("input", priorityHint);
  $("lt-add-btn").addEventListener("click", () => {
    const input = $<HTMLInputElement>("lt-token-input");
    startTrader(input.value.trim());
    input.value = "";
  });
  $("lt-stop-all-btn").addEventListener("click", async () => {
    if (!confirm("Stop ALL live sessions (open positions are sold)?")) return;
    await post("/api/live/stop_all");
  });
  await Promise.all([seedSettings(), loadWallet()]);
  await refreshSessions();
}
