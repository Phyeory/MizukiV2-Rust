// LightweightCharts wrapper: candles plotted as market cap.
//
// The axis is anchored on the first candle that recorded a USD market cap
// (`market_cap_usd`) and scaled by price from there.  Tapes without one
// are plotted on the SOL basis (price x 1e9 supply) and labelled SOL, never
// with a "$" prefix.

import {
  createChart,
  type IChartApi,
  type ISeriesApi,
  type SeriesMarker,
  type Time,
  type UTCTimestamp,
} from "lightweight-charts";
import { type Currency, fmtMcap, tfSeconds } from "./format";
import type { Candle } from "./types";

export const UP = "#26a69a";
export const DOWN = "#ef5350";
const FLAT = "#5a6071";
/** Gaps longer than this many bars are left open. */
const MAX_FILL = 15;

export class McapScale {
  constructor(
    readonly basePrice: number,
    readonly baseMcap: number,
    readonly currency: Currency,
  ) {}

  static fromCandles(candles: Candle[]): McapScale | null {
    const anchor = candles.find((c) => Number(c.market_cap_usd) > 0 && Number(c.close) > 0);
    if (anchor) return new McapScale(anchor.close, Number(anchor.market_cap_usd), "USD");
    const first = candles.find((c) => c.close > 0);
    return first ? new McapScale(first.close, first.close * 1e9, "SOL") : null;
  }

  /** Scale for a live tick (its own recorded mcap when present). */
  static fromTick(c: Candle, tickMcapUsd: number): McapScale {
    const mcap = Number(c.market_cap_usd) || tickMcapUsd;
    return mcap > 0 ? new McapScale(c.close, mcap, "USD") : new McapScale(c.close, c.close * 1e9, "SOL");
  }

  toMcap(p: number): number {
    if (!(p > 0) || !(this.basePrice > 0)) return 0;
    const v = this.baseMcap * (p / this.basePrice);
    return Number.isFinite(v) ? v : 0;
  }
}

export interface Bar {
  time: UTCTimestamp;
  open: number;
  high: number;
  low: number;
  close: number;
  volume: number;
  color: string;
  borderColor: string;
  wickColor: string;
  source?: Candle;
}

function colored(time: number, open: number, high: number, low: number, close: number, prev: number | null, volume = 0): Bar {
  let color = FLAT;
  if (close > open) color = UP;
  else if (close < open) color = DOWN;
  else if (prev !== null) color = close > prev ? UP : close < prev ? DOWN : FLAT;
  return {
    time: time as UTCTimestamp,
    open,
    high: Math.max(open, high, close),
    low: Math.min(open, low, close),
    close,
    volume,
    color,
    borderColor: color,
    wickColor: color,
  };
}

/** Incremental bar builder: each bar opens at the previous close, and
 *  short gaps are filled with flat bars. */
export class BarBuilder {
  private lastTime: number | null = null;
  private lastClose: number | null = null;
  private openOfCurrent: number | null = null;

  constructor(
    readonly scale: McapScale,
    private readonly tf: number,
  ) {}

  /** Flat bars between the last bar and `time`. */
  private fill(time: number): Bar[] {
    const out: Bar[] = [];
    if (this.lastTime === null || this.lastClose === null || time <= this.lastTime + this.tf) return out;
    if (Math.floor((time - this.lastTime) / this.tf) - 1 > MAX_FILL) return out;
    for (let t = this.lastTime + this.tf; t < time; t += this.tf) {
      out.push(colored(t, this.lastClose, this.lastClose, this.lastClose, this.lastClose, this.lastClose));
    }
    return out;
  }

  /** Bars to draw for one candle state (`isNew` starts a bar). */
  push(c: Candle, isNew: boolean): Bar[] {
    const s = this.scale;
    const close = s.toMcap(c.close);
    if (close <= 0) return [];
    const out = isNew || this.lastTime === null ? this.fill(c.time) : [];
    if (isNew || this.openOfCurrent === null || c.time !== this.lastTime) {
      this.openOfCurrent = this.lastClose ?? (s.toMcap(c.open) || close);
    }
    const bar = colored(c.time, this.openOfCurrent, s.toMcap(c.high) || close, s.toMcap(c.low) || close, close, this.lastClose, c.volume ?? 0);
    bar.source = c;
    out.push(bar);
    this.lastTime = c.time;
    this.lastClose = close;
    return out;
  }

  /** Bars for a run of completed candles (one per timestamp, ascending). */
  pushAll(candles: Candle[]): Bar[] {
    const out: Bar[] = [];
    for (const c of candles) {
      if (this.lastTime !== null && c.time <= this.lastTime) continue;
      for (const bar of this.push(c, true)) out.push(bar);
    }
    return out;
  }

  /** A whole tape. */
  static build(candles: Candle[], tf: string, scale: McapScale): Bar[] {
    return new BarBuilder(scale, tfSeconds(tf)).pushAll(candles);
  }
}

export class McapChart {
  readonly chart: IChartApi;
  readonly candles: ISeriesApi<"Candlestick">;
  readonly volume: ISeriesApi<"Histogram">;
  currency: Currency = "USD";
  private resize: ResizeObserver;

  constructor(private readonly el: HTMLElement, compact = false) {
    this.chart = createChart(el, {
      layout: { background: { color: compact ? "transparent" : "#0d0f12" }, textColor: "#8b949e", fontSize: compact ? 11 : 12 },
      grid: { vertLines: { color: "#1e2330" }, horzLines: { color: "#1e2330" } },
      timeScale: { borderColor: "#1e2330", timeVisible: true, secondsVisible: true, rightOffset: compact ? 5 : 0 },
      rightPriceScale: { borderColor: "#1e2330" },
      width: el.clientWidth,
      height: el.clientHeight,
    });
    this.candles = this.chart.addCandlestickSeries({
      upColor: UP,
      downColor: DOWN,
      borderUpColor: UP,
      borderDownColor: DOWN,
      wickUpColor: UP,
      wickDownColor: DOWN,
      priceFormat: { type: "custom", minMove: 1, formatter: (p: number) => fmtMcap(p, this.currency) },
    });
    this.volume = this.chart.addHistogramSeries({ color: "#5865f222", priceFormat: { type: "volume" }, priceScaleId: "vol" });
    this.chart.priceScale("vol").applyOptions({ scaleMargins: { top: 0.85, bottom: 0 } });
    this.resize = new ResizeObserver(() => this.chart.applyOptions({ width: el.clientWidth, height: el.clientHeight }));
    this.resize.observe(el);
  }

  setBars(bars: Bar[], currency: Currency): void {
    this.currency = currency;
    this.candles.setData(bars);
    this.volume.setData(bars.map((b) => ({ time: b.time, value: b.volume, color: b.color + "55" })));
  }

  update(bars: Bar[]): void {
    for (const b of bars) {
      this.candles.update(b);
      this.volume.update({ time: b.time, value: b.volume, color: b.color + "55" });
    }
  }

  markers(m: SeriesMarker<Time>[]): void {
    this.candles.setMarkers([...m].sort((a, b) => Number(a.time) - Number(b.time)));
  }

  fit(): void {
    this.chart.timeScale().fitContent();
  }

  follow(): void {
    this.chart.timeScale().scrollToRealTime();
  }

  dispose(): void {
    this.resize.disconnect();
    this.chart.remove();
    this.el.innerHTML = "";
  }
}

export function buyMarker(time: number, text: string): SeriesMarker<Time> {
  return { time: time as UTCTimestamp, position: "belowBar", color: UP, shape: "arrowUp", text };
}

export function exitMarker(time: number, text: string): SeriesMarker<Time> {
  return { time: time as UTCTimestamp, position: "aboveBar", color: DOWN, shape: "circle", text };
}
