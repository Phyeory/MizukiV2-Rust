// Wire types for the REST and WebSocket contracts served by the Rust app.

export type Knob = number | boolean | string | null;
export type ParamMap = Record<string, Knob>;

export interface Candle {
  time: number;
  open: number;
  high: number;
  low: number;
  close: number;
  volume?: number;
  buy_volume?: number;
  sell_volume?: number;
  pool_sol?: number;
  market_cap_usd?: number;
  /** Backtest-persisted candles carry the executed action. */
  trade_action?: "buy" | "exit" | null;
  trade_label?: string;
}

export interface Recording {
  id: number;
  mint: string;
  token_name: string;
  token_symbol: string;
  timeframe: string;
  started_at: number;
  stopped_at: number | null;
  candle_count: number;
  status: string;
}

export interface Trade {
  entry_time: number;
  entry_price: number;
  exit_time?: number | null;
  exit_price?: number | null;
  size_sol?: number;
  pnl_sol?: number;
  pnl_pct?: number;
  cash_pnl_sol?: number;
  entry_reason?: string;
  exit_reason?: string;
}

export interface BacktestRow {
  id: number;
  recording_id: number;
  mint: string;
  token_name: string;
  token_symbol: string;
  timeframe: string;
  created_at: number;
  total_trades: number;
  win_rate: number;
  total_pnl: number;
  max_drawdown: number;
  final_balance: number;
  summary_json: Record<string, number>;
  batch_id: string | null;
  recordings_db: string | null;
}

export interface BacktestDetail extends BacktestRow {
  candles: Candle[];
  trades: Trade[];
}

export interface Stats {
  total_trades?: number;
  winning_trades?: number;
  losing_trades?: number;
  win_rate?: number;
  total_pnl_sol?: number;
  total_cash_pnl_sol?: number;
  total_fees_sol?: number;
  total_rent_sol?: number;
  wallet_delta_sol?: number;
  wallet_delta_ex_rent_sol?: number;
}

export interface LiveTrade {
  entry_price: number;
  entry_time: number;
  size_sol: number;
  size_tokens?: number;
  entry_reason?: string;
  exit_price?: number;
  pnl_sol?: number;
  pnl_pct?: number;
  cash_pnl_sol?: number;
}

/** One engine frame (chart/live candle messages). */
export interface Strategy {
  regime?: string;
  direction?: string;
  signal?: string;
  s?: number;
  live_trade?: {
    stats?: Stats;
    current_trade?: LiveTrade | null;
    unrealized_pnl?: number;
    unrealized_pnl_pct?: number;
  };
  fleet?: { engine_version: number; live_trade: unknown }[];
}

export interface LiveTraderStatus {
  mint: string;
  token_name: string;
  token_symbol: string;
  timeframe: string;
  engine_version: number;
  status: string;
  recording_id: number;
  stats: Stats;
  current_trade: LiveTrade | null;
}

export interface SessionSummary {
  total_pnl_sol: number;
  unrealized_pnl_sol: number;
  win_rate: number;
  total_trades: number;
  tokens_traded: number;
  wallet_delta_ex_rent_sol: number;
}

export interface LiveStatus {
  traders: LiveTraderStatus[];
  count: number;
  session_summary: SessionSummary;
}

export interface TradeSettings {
  buy_size?: number;
  buy_slippage_bps?: number;
  sell_slippage_bps?: number;
  priority_fee_microlamports?: number;
}

export interface Candidate {
  mint: string;
  name: string;
  symbol: string;
  market_cap: number;
  liquidity: number;
  holders: number;
  swaps: number;
  volume: number;
  price_change_1h: number;
  renounced_mint: boolean;
  renounced_freeze: boolean;
  creator: string;
  reason: string;
  discovery_source: string;
  verdict: string;
}

export interface AutofeedStatus {
  is_running: boolean;
  pulse_discovery_enabled?: boolean;
  total_seen?: number;
  total_fed?: number;
  active_tracked?: number;
  pending_spawns?: number;
  spawn_queue_limit?: number;
  total_rejected_screen?: number;
  total_rejected_tape?: number;
  total_fed_not_started?: number;
  total_screen_unavailable?: number;
  total_dropped_stale?: number;
  spawn_dropped_stale?: number;
  spawn_failed?: number;
  pulse_watch?: number;
  grad_mcap_usd?: number | null;
  last_poll_at?: number;
  wallet_connected?: boolean;
  organic_screen?: { verdict_tally?: Record<string, number>; reason_tally?: Record<string, number> };
  market_conditions?: Record<string, unknown> | null;
  effective_gates?: Record<string, unknown>;
  recent_candidates?: Candidate[];
}

export interface Portfolio {
  wallet: { pubkey: string; connected: boolean; sol_balance: number | null };
  positions: (LiveTrade & {
    mint: string;
    token_symbol: string;
    token_name: string;
    last_price: number;
    unrealized_pnl_sol: number;
    unrealized_pnl_pct: number;
  })[];
  trades: {
    mint: string;
    token_symbol: string;
    ts: number;
    entry_price?: number;
    exit_price?: number;
    pnl_sol: number;
    pnl_pct: number;
    cash_pnl_sol?: number;
    exit_reason?: string;
    tx_hash: string;
  }[];
  summary: Record<string, number>;
  equity_curve: { time: number; value: number }[];
}
