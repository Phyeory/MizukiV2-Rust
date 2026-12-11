// A WebSocket that answers server pings and reconnects with backoff
// until closed by the caller (or by a server close code that means
// "do not retry").

import { wsUrl } from "./api";

export interface SocketHandlers {
  message(msg: Record<string, unknown> & { type?: string }): void;
  open?(): void;
  /** Return false to stop reconnecting (e.g. a refusal close code). */
  closed?(code: number, reason: string): boolean;
}

/** Close codes the server uses for refusals: never auto-retry these. */
export const REFUSAL_CODES = new Set([1011, 1013, 4000, 4001, 4004]);

export class Socket {
  private ws: WebSocket | null = null;
  private stopped = false;
  private retry = 0;
  private timer: number | undefined;

  constructor(
    private readonly path: string,
    private readonly h: SocketHandlers,
  ) {
    this.connect();
  }

  private connect(): void {
    if (this.stopped) return;
    const ws = new WebSocket(wsUrl(this.path));
    this.ws = ws;
    ws.onopen = () => {
      this.retry = 0;
      this.h.open?.();
    };
    ws.onmessage = (ev) => {
      let msg: Record<string, unknown>;
      try {
        msg = JSON.parse(String(ev.data));
      } catch {
        return;
      }
      if (msg.type === "ping") return this.send({ type: "pong" });
      this.h.message(msg);
    };
    ws.onclose = (ev) => {
      if (this.stopped) return;
      const again = (this.h.closed?.(ev.code, ev.reason) ?? true) && !REFUSAL_CODES.has(ev.code);
      if (!again) return void (this.stopped = true);
      const delay = Math.min(30_000, 1000 * 2 ** this.retry++);
      this.timer = window.setTimeout(() => this.connect(), delay);
    };
  }

  send(msg: unknown): void {
    if (this.ws?.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(msg));
  }

  close(): void {
    this.stopped = true;
    window.clearTimeout(this.timer);
    this.ws?.close();
  }
}
