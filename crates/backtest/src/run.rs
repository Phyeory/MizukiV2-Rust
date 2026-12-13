//! The per-recording backtest driver and the rayon batch.

use std::path::PathBuf;

use calibration::{Corpora, Request};
use domain::{HolderFlowEvent, ParamMap};
use rayon::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};
use simulate::{Action, Costs, ExecMode, ForwardTester, RECORDING_ENDED, SimTrade};
use store::{BacktestDb, CandleResult, DataPaths, NewBacktest, Recording, RecordingsCorpus, RecordingsDb, StoredTrade};

use crate::results::TradeLog;
use crate::{BacktestError, Result};

/// Where recordings, saved runs and results files live.
#[derive(Debug, Clone)]
pub struct Context {
    pub recordings: RecordingsDb,
    pub backtests: BacktestDb,
    pub corpora: Corpora,
    /// Per-recording results files (`None`: do not write).
    pub results_dir: Option<PathBuf>,
}

impl Context {
    pub fn new(paths: &DataPaths, corpus: RecordingsCorpus, results_dir: Option<PathBuf>) -> Self {
        let db = match corpus {
            RecordingsCorpus::Unseen => &paths.unseen_db,
            RecordingsCorpus::Original => &paths.original_db,
        };
        Context {
            recordings: RecordingsDb::new(db, corpus, &paths.unseen_db),
            backtests: BacktestDb::new(&paths.backtest_db),
            corpora: Corpora { unseen: paths.unseen_db.clone(), original: paths.original_db.clone() },
            results_dir,
        }
    }
}

/// What to store in `backtest_data.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Persist {
    Nothing,
    /// Header row and trades (batch mode).
    Summary,
    /// Also the per-candle chart series (single-run UI mode).
    Full,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub version: u8,
    pub params: ParamMap,
    pub costs: Costs,
    /// Shift holder-flow events later by this many seconds.
    pub holder_flow_latency_seconds: f64,
    /// Research overlays (> 0 replaces the engine's delay knobs).
    pub entry_latency_seconds: f64,
    pub exit_latency_seconds: f64,
    /// Execution model: instant (default), latency, or legacy n+1.
    pub exec_mode: ExecMode,
    pub batch_id: Option<String>,
    pub persist: Persist,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            version: engines::DEFAULT_VERSION,
            params: ParamMap::new(),
            costs: Costs::default(),
            holder_flow_latency_seconds: 0.0,
            entry_latency_seconds: 0.0,
            exit_latency_seconds: 0.0,
            exec_mode: ExecMode::Instant,
            batch_id: None,
            persist: Persist::Summary,
        }
    }
}

/// One recording's outcome (the old `run_backtest` return shape).
#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub backtest_id: Option<i64>,
    pub recording_id: i64,
    pub mint: String,
    pub token_name: String,
    pub token_symbol: String,
    pub timeframe: String,
    pub candle_count: usize,
    pub stats: Value,
    pub trade_count: usize,
    pub recordings_db: &'static str,
    pub calibration: Value,
    pub calibration_updates: Vec<Value>,
    #[serde(skip)]
    pub trades: Vec<SimTrade>,
    #[serde(skip)]
    pub candles: Vec<CandleResult>,
}

fn stored(t: &SimTrade) -> StoredTrade {
    let snap =
        |s: &Option<domain::Snapshot>| s.as_ref().and_then(|s| serde_json::to_value(s).ok()).unwrap_or(json!({}));
    StoredTrade {
        entry_time: Some(t.entry_time),
        entry_price: Some(t.entry_price),
        exit_time: t.exit_time,
        exit_price: t.exit_price,
        size_sol: t.size_sol,
        pnl_sol: t.pnl_sol,
        pnl_pct: t.pnl_pct,
        entry_reason: t.entry_reason.clone(),
        exit_reason: t.exit_reason.clone(),
        fees_paid: t.fees_paid,
        slippage_cost: t.slippage_cost_sol,
        entry_params: snap(&t.entry_params),
        exit_params: snap(&t.exit_params),
    }
}

/// Backtest one recording.
pub fn run_one(ctx: &Context, recording_id: i64, opts: &Options) -> Result<RunSummary> {
    let rec: Recording = ctx.recordings.get(recording_id)?.ok_or(BacktestError::NotFound(recording_id))?;
    let candles = ctx.recordings.candles(recording_id, store::basis::enabled())?;
    let Some(first) = candles.first() else { return Err(BacktestError::NoCandles(recording_id)) };
    let mut flow: Vec<HolderFlowEvent> = ctx.recordings.holder_flow(recording_id, None, None)?;
    if opts.holder_flow_latency_seconds > 0.0 {
        let shift = opts.holder_flow_latency_seconds as i64;
        flow.iter_mut().for_each(|e| e.time += shift);
    }

    let mut params = opts.params.clone();
    let mut calibration = json!({});
    if opts.version == 2 {
        let started = if rec.started_at != 0.0 { rec.started_at } else { first.time as f64 };
        let anchor = started.min(first.time as f64);
        let req = Request {
            mint: &rec.mint,
            started_at: anchor,
            params: &params,
            db: &ctx.recordings,
            corpora: &ctx.corpora,
            persist: false,
            chain: None,
        };
        let (merged, audit) = calibration::initialize(&req)?;
        tracing::debug!(rec = recording_id, source = %audit["source"], "calibration");
        params = merged;
        calibration = audit;
    }

    let mut engine = engines::create(opts.version, &params)?;
    if !flow.is_empty() {
        if opts.version == 1 {
            return Err(BacktestError::MissingHolderFlowMethod);
        }
        engine.set_holder_flow(&flow);
    }
    let mut ft = ForwardTester::with_mode(engine, opts.costs, opts.exec_mode);
    ft.override_latency(opts.entry_latency_seconds, opts.exit_latency_seconds);
    // Engine-keyed adoption (old backtester): with no explicit latency the
    // engine's own delay knobs switch the tester into latency mode.
    if opts.exec_mode != ExecMode::Legacy {
        if opts.entry_latency_seconds <= 0.0 {
            let d = ft.engine.execution().entry_delay_seconds;
            if d > 0.0 {
                ft.enable_entry_latency(d);
            }
        }
        if opts.exit_latency_seconds <= 0.0 {
            let p = ft.engine.execution();
            if p.exit_delay_seconds > 0.0 {
                ft.enable_exit_latency(p.exit_delay_seconds, p.exit_delay_armed_only);
            }
        }
        ft.adopt_engine_delays();
    }
    let keep_candles = opts.persist == Persist::Full;
    let mut series = Vec::with_capacity(if keep_candles { candles.len() } else { 0 });
    for c in &candles {
        let mut first_fill = None;
        for s in c.states() {
            if let Some(o) = ft.update(&s) {
                first_fill.get_or_insert(o);
            }
        }
        if keep_candles {
            let snap = ft.engine.snapshot();
            let signal = ft.last_step.as_ref().map_or("none", |s| s.signal.as_str());
            series.push(CandleResult {
                time: c.time,
                open: c.open,
                high: c.high,
                low: c.low,
                close: c.close,
                volume: c.volume,
                regime: snap.regime,
                direction: snap.direction,
                signal: signal.to_string(),
                signal_strength: snap.signal_strength,
                ema_fast: Some(snap.ema_fast),
                ema_slow: Some(snap.ema_slow),
                atr: Some(snap.atr),
                roc: Some(snap.m_hat),
                confidence: snap.trend_confidence,
                trade_action: first_fill.as_ref().map(|o| match o.action {
                    Action::Buy => "buy".to_string(),
                    Action::Exit => "exit".to_string(),
                }),
                trade_label: first_fill.map(|o| o.label),
                balance: Some(domain::numeric::py_round(ft.balance, 6)),
                unrealized_pnl: 0.0,
            });
        }
    }
    ft.finish(RECORDING_ENDED);

    let stats = serde_json::to_value(&ft.stats)?;
    let trades: Vec<StoredTrade> = ft.history.iter().map(stored).collect();
    let params_json = Value::Object(params.clone());
    let backtest_id = match opts.persist {
        Persist::Nothing => None,
        Persist::Summary | Persist::Full => Some(ctx.backtests.create(&NewBacktest {
            recording_id,
            mint: &rec.mint,
            token_name: &rec.token_name,
            token_symbol: &rec.token_symbol,
            timeframe: &rec.timeframe,
            engine_params: &params_json,
            stats: &stats,
            candles: &series,
            trades: &trades,
            batch_id: opts.batch_id.as_deref(),
            recordings_db: ctx.recordings.corpus().as_str(),
        })?),
    };
    if let Some(dir) = ctx.results_dir.as_ref().filter(|_| !ft.history.is_empty()) {
        TradeLog::new(&rec, opts.batch_id.as_deref(), &params_json, &ft.stats, &ft.history).write(dir)?;
    }
    Ok(RunSummary {
        backtest_id,
        recording_id,
        mint: rec.mint,
        token_name: rec.token_name,
        token_symbol: rec.token_symbol,
        timeframe: rec.timeframe,
        candle_count: candles.len(),
        stats,
        trade_count: ft.history.len(),
        recordings_db: ctx.recordings.corpus().as_str(),
        calibration,
        calibration_updates: ft.engine.calibration_log(),
        trades: ft.history,
        candles: series,
    })
}

/// Which completed recordings a batch covers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Window {
    All,
    /// 22:50 local yesterday through 12:00 local today.
    LastNight,
    LastDays(f64),
}

impl Window {
    fn bounds(self) -> Option<(f64, f64)> {
        use chrono::{Duration, Local, NaiveTime};
        let now = Local::now();
        let ts = |d: chrono::DateTime<Local>| d.timestamp_micros() as f64 / 1e6;
        match self {
            Window::All => None,
            Window::LastDays(d) if d > 0.0 => {
                let hi = ts(now);
                Some((hi - d * 86_400.0, hi))
            }
            Window::LastDays(_) => None,
            Window::LastNight => {
                let at = |day: chrono::DateTime<Local>, h, m| {
                    let t = NaiveTime::from_hms_opt(h, m, 0).unwrap_or_default();
                    day.with_time(t).single().map_or(ts(day), ts)
                };
                Some((at(now - Duration::days(1), 22, 50), at(now, 12, 0)))
            }
        }
    }
}

/// Completed recordings in the window, optionally restricted to `ids`.
pub fn select(ctx: &Context, window: Window, ids: Option<&[i64]>) -> Result<Vec<Recording>> {
    let bounds = window.bounds();
    Ok(ctx
        .recordings
        .list()?
        .into_iter()
        .filter(|r| r.status == "completed")
        .filter(|r| bounds.is_none_or(|(lo, hi)| lo <= r.started_at && r.started_at <= hi))
        .filter(|r| ids.is_none_or(|ids| ids.contains(&r.id)))
        .collect())
}

/// One batch member's result: the summary or the error text.
pub type BatchItem = std::result::Result<RunSummary, (i64, String)>;

/// Backtest `recs` in parallel (largest first so the tail stays short).
/// `workers` = 0 uses rayon's default pool.  Results come back in input
/// order.
pub fn run_batch(ctx: &Context, recs: &[Recording], opts: &Options, workers: usize) -> Vec<BatchItem> {
    let mut order: Vec<usize> = (0..recs.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(recs[i].candle_count.max(1000)));
    let job = || -> Vec<(usize, BatchItem)> {
        order
            .par_iter()
            .map(|&i| {
                let id = recs[i].id;
                let mut r = run_one(ctx, id, opts).map_err(|e| (id, e.to_string()));
                if let Ok(s) = r.as_mut() {
                    // Batch callers never need the in-memory series.
                    s.candles = Vec::new();
                }
                (i, r)
            })
            .collect()
    };
    let mut out = if workers == 0 {
        job()
    } else {
        match rayon::ThreadPoolBuilder::new().num_threads(workers).build() {
            Ok(pool) => pool.install(job),
            Err(_) => job(),
        }
    };
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}
