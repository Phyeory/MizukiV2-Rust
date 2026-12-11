//! Position helpers shared by every engine's exit logic.

/// Interpolate `low_val → high_val` by trend confidence mapped from
/// `[conf_low, conf_high]` onto `[0, 1]`.  A zero endpoint takes the other
/// endpoint's value; equal endpoints short-circuit.
pub fn confidence_lerp(low_val: f64, high_val: f64, confidence: f64, conf_low: f64, conf_high: f64) -> f64 {
    let lo = if low_val != 0.0 { low_val } else { high_val };
    let hi = if high_val != 0.0 { high_val } else { low_val };
    if lo == hi {
        return lo;
    }
    let t = confidence.clamp(0.0, 1.0);
    let frac = if conf_high > conf_low { (t - conf_low) / (conf_high - conf_low) } else { 0.0 };
    low_val + (high_val - low_val) * frac.clamp(0.0, 1.0)
}

/// Confidence-scaled take-profit percent (static `takeprofit_pct` when the
/// low/high band is unset).
pub fn effective_takeprofit_pct(
    takeprofit_pct: f64,
    low: f64,
    high: f64,
    lerp: impl Fn(f64, f64) -> f64,
) -> f64 {
    if low > 0.0 || high > 0.0 {
        let lo = if low > 0.0 { low } else { takeprofit_pct };
        let hi = if high > 0.0 { high } else { 100.0 };
        lerp(lo, hi)
    } else {
        takeprofit_pct
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lerp_maps_confidence_band() {
        assert_eq!(confidence_lerp(30.0, 300.0, 0.19, 0.19, 0.79), 30.0);
        assert_eq!(confidence_lerp(30.0, 300.0, 0.79, 0.19, 0.79), 300.0);
        assert_eq!(confidence_lerp(30.0, 300.0, 0.95, 0.19, 0.79), 300.0);
    }
}
