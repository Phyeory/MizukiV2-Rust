//! V6 knobs and their frozen defaults (old `strategy_engineV6.DEFAULT_CONFIG`).

domain::knobs! {
    #[allow(non_snake_case)]
    pub struct V6Config {
        v6_min_event_usd: f64 = 100.0,
        v6_absorb_window_s: f64 = 45.0,
        v6_absorb_dd: f64 = 0.08,
        v6_post_sell_mult: f64 = 10.0,
        v6_reclaim_pct: f64 = 1.0,
        v6_tp_pct: f64 = 25.0,
        v6_scratch_tol: f64 = 2.0,
        v6_scratch_grace_s: f64 = 20.0,
        v6_max_hold_s: f64 = 600.0,
        confidence_high: f64 = 0.79,
        confidence_low: f64 = 0.19,
        entry_confidence_high: f64 = 0.79,
        entry_confidence_low: f64 = 0.19,
        confidence_very_high: f64 = 0.86,
        warmup_bars: f64 = 60.0,
    }
}
