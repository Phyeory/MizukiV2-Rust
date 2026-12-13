//! Per-coin online SDE recalibration (iter85/86): re-estimate the 13 SDE
//! coefficients from the session's own completed candles on a candle-clock
//! schedule.  Lives inside the engine so every pipeline gets it identically.

use std::collections::VecDeque;

use domain::Tick;
use domain::numeric::clip;
use serde_json::{Map, Value, json};

use crate::config::{ResolvedV2, SDE_KEYS, V2Config};
use crate::core::Core;
use crate::estimate::{self, Tape, clip_bounds};

#[derive(Debug, Clone, Copy)]
struct Row {
    t: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    buy: f64,
    sell: f64,
    pool: f64,
}

#[derive(Debug, Clone)]
pub struct PerCoin {
    min_candles: usize,
    interval: f64,
    blend: f64,
    window: usize,
    tau_vr: bool,
    tau_scale: f64,
    /// Current gain-retrace arm threshold (geometry layer may refine it;
    /// the exit cascade reads it through `ExitContext::gain_arm_pct`).
    gain_arm_pct: f64,
    tape: VecDeque<Row>,
    last_t: i64,
    completed: usize,
    next_t: f64,
    log: Vec<Value>,
}

impl PerCoin {
    pub fn new(cfg: &V2Config) -> Self {
        let min_candles = cfg.v2_percoin_cal_min_candles.max(0.0) as usize;
        PerCoin {
            min_candles,
            interval: cfg.v2_percoin_cal_interval_seconds.max(0.0),
            blend: cfg.v2_percoin_cal_blend.clamp(0.0, 1.0),
            window: min_candles.max(cfg.v2_percoin_cal_window.max(0.0) as usize),
            tau_vr: cfg.v2_tau_vr_enable > 0.0,
            tau_scale: cfg.v2_tau_vr_scale,
            gain_arm_pct: cfg.gain_retrace_arm_pct,
            tape: VecDeque::new(),
            last_t: -1,
            completed: 0,
            next_t: f64::NEG_INFINITY,
            log: Vec::new(),
        }
    }

    pub fn log(&self) -> Vec<Value> {
        self.log.clone()
    }

    /// Current refined gain-retrace arm threshold.
    pub fn gain_arm_pct(&self) -> f64 {
        self.gain_arm_pct
    }

    /// Buffer the state; on a forward candle boundary past the schedule,
    /// recalibrate from completed rows strictly before the current candle.
    pub fn observe(&mut self, t: &Tick, resolved: &ResolvedV2, core: &mut Core) {
        let forward = t.time > self.last_t;
        if forward {
            if self.last_t >= 0 {
                self.completed += 1;
            }
            self.tape.push_back(Row {
                t: t.time,
                open: t.open,
                high: t.high,
                low: t.low,
                close: t.close,
                volume: t.volume,
                buy: t.buy_volume,
                sell: t.sell_volume,
                pool: t.pool_sol,
            });
            if self.tape.len() > self.window + 1 {
                self.tape.pop_front();
            }
            self.last_t = t.time;
        } else if let Some(row) = self.tape.back_mut().filter(|_| t.time == self.last_t) {
            row.high = row.high.max(t.high);
            row.low = row.low.min(t.low);
            row.close = t.close;
            row.volume = t.volume;
            row.buy = t.buy_volume;
            row.sell = t.sell_volume;
            if t.pool_sol > 0.0 {
                row.pool = t.pool_sol;
            }
        }
        if forward && self.completed >= self.min_candles && t.time as f64 >= self.next_t {
            self.recalibrate(resolved, core);
        }
    }

    fn recalibrate(&mut self, resolved: &ResolvedV2, core: &mut Core) {
        let cutoff = self.last_t;
        let rows: Vec<Row> = self.tape.iter().copied().filter(|r| r.t < cutoff).collect();
        let n = rows.len();
        let first_t = rows.first().map(|r| r.t);
        let last_t = rows.last().map(|r| r.t);
        let duration = match (first_t, last_t) {
            (Some(a), Some(b)) if b != a => (b - a) as f64,
            (Some(_), Some(_)) => n as f64,
            _ => 0.0,
        };
        let raw = if n >= self.min_candles.max(20) {
            let tape = Tape {
                close: rows.iter().map(|r| r.close).collect(),
                volume: rows.iter().map(|r| r.volume).collect(),
                buy_volume: rows.iter().map(|r| r.buy).collect(),
                sell_volume: rows.iter().map(|r| r.sell).collect(),
                pool_sol: rows.iter().map(|r| r.pool).collect(),
            };
            estimate::estimate_session(&tape, duration, self.tau_vr, self.tau_scale)
        } else {
            estimate::Overrides::new()
        };

        let blend = self.blend;
        let mut proposed = Map::new();
        for (&k, &est) in &raw {
            let Some((lo, hi)) = clip_bounds(k) else { continue };
            if resolved.sde_locked(k) || !est.is_finite() || blend == 0.0 {
                continue;
            }
            let current = core.coefficient(k).unwrap_or(est);
            proposed.insert(k.to_string(), json!(clip(blend * est + (1.0 - blend) * current, lo, hi)));
        }
        let mut changed = 0;
        for k in SDE_KEYS {
            let Some(v) = proposed.get(k).and_then(Value::as_f64) else { continue };
            if !resolved.sde_locked(k) && v.is_finite() && Some(v) != core.coefficient(k) {
                core.set_coefficient(k, v);
                changed += 1;
            }
        }
        // ── iter90 geometry refinement (same causal window) ─────────────
        let mut geom_raw = json!({});
        let mut geom_applied: Map<String, Value> = Map::new();
        let mut geom_changed = 0;
        if resolved.geometry_enabled() && n >= self.min_candles.max(20) {
            let closes: Vec<f64> = rows.iter().map(|r| r.close).collect();
            let highs: Vec<f64> = rows.iter().map(|r| r.high).collect();
            let cfg = &resolved.cfg;
            if let Some((arm, q50)) =
                estimate::estimate_geometry(&closes, &highs, cfg.v2_harvest_arm_scale, cfg.v2_harvest_arm_min, cfg.v2_harvest_arm_max)
            {
                geom_raw = json!({"gain_retrace_arm_pct": arm, "runup_q50_pct": q50});
                if !resolved.geometry_arm_protected() {
                    let current = self.gain_arm_pct;
                    let val = clip(blend * arm + (1.0 - blend) * current, cfg.v2_harvest_arm_min, cfg.v2_harvest_arm_max);
                    if val.is_finite() && (val - current).abs() > 1e-9 {
                        self.gain_arm_pct = val;
                        geom_changed = 1;
                    }
                }
                geom_applied.insert("gain_retrace_arm_pct".into(), json!(self.gain_arm_pct));
                geom_applied.insert("runup_q50_pct".into(), json!(q50));
            }
        }

        let applied: Map<String, Value> =
            SDE_KEYS.iter().map(|k| (k.to_string(), json!(core.coefficient(k)))).collect();
        self.log.push(json!({
            "time": cutoff,
            "t_cutoff": cutoff,
            "window_first_t": first_t,
            "window_last_t": last_t,
            "window_rows": n,
            "duration_s": duration,
            "completed_candles": self.completed,
            "blend": blend,
            "estimates": raw,
            "coeffs": proposed,
            "applied_coeffs": applied,
            "changed": changed,
            "geometry_estimates": geom_raw,
            "geometry_applied": Value::Object(geom_applied),
            "geometry_changed": geom_changed,
        }));
        self.next_t = cutoff as f64 + self.interval;
    }
}
