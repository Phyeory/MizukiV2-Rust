// One live session's card: chart, engine badges, Model PnL next to
// Wallet Δ, event log and manual controls, fed by `/ws/live/{mint}`.
//
// The socket URL never carries a private key: the backend signs with the
// key stored through `POST /api/live/private_key`.

import { api } from "../api";
import { BarBuilder, DOWN, McapChart, McapScale, UP } from "../chart";
import { $, esc, posNeg, signed, tfSeconds } from "../format";
import { Socket } from "../socket";
import type { Candle, LiveStatus, LiveTrade, Stats, Strategy } from "../types";

const REGIME_COLORS: Record<string, string> = { trend: "#26a69a", reversal: "#ef5350", chop: "#c1874f", exhaustion: "#8e6fd8" };

export interface CardHooks {
  tradeRow(row: { mint: string; symbol: string; action: "BUY" | "SELL"; price: number; pnlSol: number; pnlPct: number; sig: string }): void;
  changed(): void;
  removed(mint: string): void;
}

export interface StartOptions {
  /** Only join a running session (reconnects / page reloads). */
  attach: boolean;
  timeframe: string;
  query: URLSearchParams;
}

export class TraderCard {
  readonly el: HTMLElement;
  stats: Stats = {};
  current: LiveTrade | null = null;
  unrealized = 0;
  unrealizedPct = 0;
  private name = "";
  private symbol = "";
  private regime = "idle";
  private direction = "none";
  private sVal = 0;
  private engines: number[] = [];
  private events: { ts: string; type: string; msg: string }[] = [];
  private chart: McapChart;
  private bars: BarBuilder | null = null;
  private socket: Socket | null = null;
  private ended = false;
  private attachFails = 0;

  constructor(
    readonly mint: string,
    private readonly opts: StartOptions,
    private readonly hooks: CardHooks,
  ) {
    this.el = document.createElement("div");
    this.el.className = "lt-trader-card";
    this.el.dataset.mint = mint;
    this.el.innerHTML = `
      <div class="lt-card-header">
        <div><span class="lt-card-name" data-f="name"></span><span class="lt-card-symbol" data-f="sym"></span></div>
        <div style="display:flex;gap:6px;align-items:center">
          <span class="engine-badge" data-f="engine"></span>
          <div class="direction-badge" data-f="trend" style="font-size:10px;padding:2px 6px;display:none"></div>
          <div class="regime-badge" data-f="regime" style="font-size:10px;padding:2px 6px;display:none"></div>
          <div data-f="status"></div>
        </div>
      </div>
      <div class="lt-card-stats" data-f="stats"></div>
      <div data-f="upnl"></div>
      <div class="lt-card-chart-container" data-f="chart" style="height:250px;margin:10px 0;border:1px solid var(--border);border-radius:6px;background:#0d1117"></div>
      <div class="lt-event-log" data-f="events"></div>
      <div class="lt-card-actions" style="display:flex;gap:8px">
        <button class="btn btn-primary btn-xs" style="background:${UP};border-color:${UP}" data-act="buy">Buy</button>
        <button class="btn btn-primary btn-xs" style="background:${DOWN};border-color:${DOWN}" data-act="sell">Sell</button>
        <button class="btn btn-danger btn-xs" style="margin-left:auto" data-act="stop">⏹ Stop</button>
      </div>`;
    this.chart = new McapChart(this.f("chart"), true);
    this.el.addEventListener("click", (e) => this.onAction(e));
    this.event("info", opts.attach ? "Re-attaching to running session…" : "Connecting…");
    this.connect(opts.attach);
  }

  private f(name: string): HTMLElement {
    const el = this.el.querySelector<HTMLElement>(`[data-f="${name}"]`);
    if (!el) throw new Error(`card field ${name}`);
    return el;
  }

  private connect(attach: boolean): void {
    const q = new URLSearchParams(this.opts.query);
    if (attach) q.set("attach", "1");
    this.socket = new Socket(`/ws/live/${encodeURIComponent(this.mint)}?${q}`, {
      open: () => this.event("info", "Connected — warming up…"),
      message: (m) => this.onMessage(m),
      closed: (code, reason) => {
        this.onClosed(code, reason);
        return false;
      },
    });
  }

  /** Re-attach only while the server still reports the session running. */
  private onClosed(code: number, reason: string): void {
    if (this.ended) return;
    if (code === 1013 || code === 4001 || code === 1011 || code === 4000) {
      this.event("error", `Refused: ${reason || code}`);
      this.ended = true;
      return void window.setTimeout(() => this.remove(), 10_000);
    }
    this.event("info", "Disconnected");
    window.setTimeout(async () => {
      if (this.ended) return;
      try {
        const st = await api<LiveStatus>("/api/live/status");
        const running = st.traders.some((t) => t.mint === this.mint && t.status === "running");
        if (running && ++this.attachFails <= 3) return this.connect(true);
      } catch {
        if (++this.attachFails <= 3) return this.onClosed(code, reason);
      }
      this.remove();
    }, 3000);
  }

  private onMessage(m: Record<string, unknown>): void {
    switch (m.type) {
      case "session_info": {
        this.attachFails = 0;
        this.name ||= String(m.token_name ?? "");
        this.symbol ||= String(m.token_symbol ?? "");
        this.engines = (m.engine_versions as number[]) ?? [Number(m.engine_version)];
        break;
      }
      case "token_info": {
        const d = m.data as Record<string, string>;
        this.name = d.name || this.name;
        this.symbol = d.symbol || this.symbol;
        break;
      }
      case "historical": {
        const candles = (m.candles as Candle[]) ?? [];
        const scale = McapScale.fromCandles(candles);
        if (scale) {
          this.bars = new BarBuilder(scale, tfSeconds(this.opts.timeframe));
          this.chart.setBars(this.bars.pushAll(candles), scale.currency);
          this.chart.follow();
        }
        this.event("info", `Loaded ${candles.length} historical candles`);
        const strat = (m.strategy as Strategy[]) ?? [];
        if (strat.length) this.applyStrategy(strat[strat.length - 1]);
        break;
      }
      case "candle":
        this.onCandle(m.candle as Candle, Boolean(m.is_new), Number(m.market_cap_usd) || 0);
        this.applyStrategy(m.strategy as Strategy);
        break;
      case "trade_update":
        this.onTrade(m);
        break;
      case "session_ended":
        this.ended = true;
        this.event("error", `🛑 Session ended (${String(m.reason ?? "stopped")})`);
        this.el.style.opacity = "0.7";
        window.setTimeout(() => this.remove(), 8000);
        break;
    }
    this.render();
  }

  private onCandle(c: Candle, isNew: boolean, mcapUsd: number): void {
    if (!c) return;
    if (!this.bars) {
      const scale = McapScale.fromTick(c, mcapUsd);
      this.bars = new BarBuilder(scale, tfSeconds(this.opts.timeframe));
      this.chart.currency = scale.currency;
    }
    this.chart.update(this.bars.push(c, isNew));
    this.chart.follow();
  }

  private applyStrategy(s: Strategy | undefined): void {
    if (!s) return;
    this.regime = s.regime ?? "idle";
    this.direction = s.direction ?? "none";
    this.sVal = s.s ?? 0;
    const lt = s.live_trade;
    if (lt) {
      this.stats = lt.stats ?? this.stats;
      this.current = lt.current_trade ?? null;
      this.unrealized = lt.unrealized_pnl ?? 0;
      this.unrealizedPct = lt.unrealized_pnl_pct ?? 0;
    }
  }

  private onTrade(m: Record<string, unknown>): void {
    this.stats = (m.stats as Stats) ?? this.stats;
    this.current = (m.current_trade as LiveTrade) ?? null;
    const ev = String(m.event ?? "");
    const detail = String(m.detail ?? "");
    const short = detail.length > 10 ? detail.slice(0, 10) + "…" : detail;
    const row = (action: "BUY" | "SELL", t: LiveTrade | null) =>
      this.hooks.tradeRow({ mint: this.mint, symbol: this.symbol, action, price: (action === "BUY" ? t?.entry_price : t?.exit_price) ?? 0, pnlSol: t?.pnl_sol ?? 0, pnlPct: t?.pnl_pct ?? 0, sig: detail });
    switch (ev) {
      case "buy_confirmed":
        this.event("buy", `BUY CONFIRMED ✓ ${short}`);
        row("BUY", this.current);
        break;
      case "sell_confirmed":
        this.event("sell", `SELL CONFIRMED ✓ ${short}`);
        row("SELL", (m.closed_trade as LiveTrade) ?? this.current);
        if (typeof m.sol_received === "number") this.event("sell", `Received ${m.sol_received.toFixed(6)} SOL`);
        break;
      case "buy_pending":
        this.event("buy", `BUY BROADCAST ⏳ ${short}`);
        break;
      case "sell_pending":
        this.event("sell", `⏳ ${detail} — watchdog will retry`);
        break;
      case "buy_failed":
      case "sell_failed":
      case "tx_simulation_failed":
      case "mcap_stop":
      case "mcap_floor_hold":
      case "pool_drain_stop":
      case "no_motion_stop":
        this.event("error", `${ev.replace(/_/g, " ").toUpperCase()}: ${detail}`);
        break;
      default:
        if (ev) this.event("info", `${ev}: ${detail}`);
    }
  }

  private event(type: string, msg: string): void {
    this.events.unshift({ ts: new Date().toLocaleTimeString(), type, msg });
    this.events.length = Math.min(this.events.length, 50);
    this.render();
  }

  private onAction(e: Event): void {
    const act = (e.target as HTMLElement).closest<HTMLElement>("[data-act]")?.dataset.act;
    if (act === "buy" || act === "sell") {
      this.socket?.send({ type: "manual_trade", action: act });
      this.event("info", `Manual ${act.toUpperCase()} requested…`);
    } else if (act === "stop") {
      void this.stop();
    }
  }

  async stop(): Promise<void> {
    await api("/api/live/stop", { body: { mint: this.mint } }).catch(() => undefined);
    this.event("info", "Stop requested — closing position if open…");
  }

  remove(): void {
    this.ended = true;
    this.socket?.close();
    this.chart.dispose();
    this.el.remove();
    this.hooks.removed(this.mint);
  }

  private render(): void {
    const st = this.stats;
    const hasPos = !!this.current;
    this.el.classList.toggle("has-position", hasPos);
    this.f("name").textContent = this.name || this.mint.slice(0, 8);
    this.f("sym").textContent = this.symbol ? ` $${this.symbol}` : "";
    const primary = this.engines[0] ?? 2;
    const badge = this.f("engine");
    badge.textContent = `V${primary}${this.engines.length > 1 ? `+${this.engines.length - 1}` : ""}`;
    badge.className = `engine-badge${primary >= 2 ? ` v${primary}` : ""}`;
    this.f("status").innerHTML = this.ended
      ? `<span class="lt-card-status">ENDED</span>`
      : hasPos
        ? `<span class="lt-card-status position-open">IN POSITION</span>`
        : `<span class="lt-card-status running"><span class="lt-live-dot"></span>MONITORING</span>`;
    const tb = this.f("trend");
    tb.style.display = this.direction !== "none" ? "block" : "none";
    tb.style.color = this.direction === "up" ? UP : DOWN;
    tb.textContent = `${this.direction === "up" ? "▲" : "▼"} ${this.direction.toUpperCase()} S:${this.sVal.toFixed(2)}`;
    const rb = this.f("regime");
    rb.style.display = this.regime !== "idle" ? "block" : "none";
    rb.textContent = this.regime.toUpperCase();
    rb.style.background = REGIME_COLORS[this.regime] ?? "#5a6071";
    const model = st.total_pnl_sol ?? 0;
    const wallet = walletDelta(st);
    const cash = st.total_cash_pnl_sol ?? 0;
    this.f("stats").innerHTML = `
      <div class="bt-stat"><span class="bt-stat-label">Trades</span><span class="bt-stat-value">${st.total_trades ?? 0}</span></div>
      <div class="bt-stat"><span class="bt-stat-label">Win Rate</span><span class="bt-stat-value">${(st.win_rate ?? 0).toFixed(1)}%</span></div>
      <div class="bt-stat"><span class="bt-stat-label" title="Model PnL — backtest-basis booking">Model</span><span class="bt-stat-value ${posNeg(model)}">${signed(model)}</span></div>
      <div class="bt-stat"><span class="bt-stat-label" title="Wallet Δ — swap cash minus chain fees (ATA rent excluded)">Wallet Δ</span><span class="bt-stat-value ${posNeg(wallet)}">${signed(wallet)}</span></div>
      <div class="bt-stat"><span class="bt-stat-label" title="Realized swap cash: SOL received minus SOL spent">Cash</span><span class="bt-stat-value ${posNeg(cash)}">${signed(cash)}</span></div>`;
    this.f("upnl").innerHTML = hasPos
      ? `<div class="lt-card-unrealized"><span>Unrealized PnL</span><span class="${posNeg(this.unrealized)}" style="font-weight:700">${signed(this.unrealized)} SOL (${signed(this.unrealizedPct, 2)}%)</span></div>`
      : "";
    this.f("events").innerHTML = this.events
      .slice(0, 5)
      .map((e) => `<div class="${esc(e.type)}">${esc(e.ts)} — ${esc(e.msg)}</div>`)
      .join("");
    this.hooks.changed();
  }
}

/** Wallet Δ: realized swap cash minus chain fees, ATA rent excluded (the
 *  user reclaims rent after each session). */
export function walletDelta(st: Stats): number {
  return st.wallet_delta_ex_rent_sol ?? (st.total_cash_pnl_sol ?? 0) - (st.total_fees_sol ?? 0);
}

export const cardsGrid = () => $("lt-traders-grid");
