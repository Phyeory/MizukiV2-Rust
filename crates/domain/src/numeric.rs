//! NumPy-compatible reductions.
//!
//! The Python engine and calibration estimators were written against NumPy,
//! whose float64 `sum` uses pairwise summation (not a left fold), and whose
//! `var`/`std`/`median`/`percentile` have specific evaluation orders.  Every
//! estimator in this workspace goes through these functions so replay parity
//! with the old system is bit-exact where NumPy itself is deterministic.

/// `np.add.reduce` on a contiguous float64 slice (pairwise summation, block 128).
pub fn sum(a: &[f64]) -> f64 {
    pairwise(a)
}

fn pairwise(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        let mut res = 0.0;
        for &v in a {
            res += v;
        }
        res
    } else if n <= 128 {
        let mut r = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]];
        let mut i = 8;
        while i < n - (n % 8) {
            for (j, acc) in r.iter_mut().enumerate() {
                *acc += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        res
    } else {
        let mut n2 = n / 2;
        n2 -= n2 % 8;
        pairwise(&a[..n2]) + pairwise(&a[n2..])
    }
}

/// `np.mean`.
pub fn mean(a: &[f64]) -> f64 {
    sum(a) / a.len() as f64
}

/// `np.var` (ddof = 0).
pub fn var(a: &[f64]) -> f64 {
    let m = mean(a);
    let sq: Vec<f64> = a
        .iter()
        .map(|&x| {
            let d = x - m;
            d * d
        })
        .collect();
    sum(&sq) / a.len() as f64
}

/// `np.std` (ddof = 0).
pub fn std(a: &[f64]) -> f64 {
    var(a).sqrt()
}

/// `np.diff` (first order).
pub fn diff(a: &[f64]) -> Vec<f64> {
    a.windows(2).map(|w| w[1] - w[0]).collect()
}

fn sorted(a: &[f64]) -> Vec<f64> {
    let mut s = a.to_vec();
    s.sort_by(f64::total_cmp);
    s
}

/// `np.median` (NaN-free input).
pub fn median(a: &[f64]) -> f64 {
    let n = a.len();
    if n == 0 {
        return f64::NAN;
    }
    let s = sorted(a);
    if n % 2 == 1 {
        s[n / 2]
    } else {
        (0.0 + s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

/// `np.percentile(a, q)` with the default `linear` method.
pub fn percentile(a: &[f64], q: f64) -> f64 {
    let n = a.len();
    if n == 0 {
        return f64::NAN;
    }
    let s = sorted(a);
    let quantile = q / 100.0;
    let vi = (n as f64 - 1.0) * quantile;
    let (prev, next) = if vi >= n as f64 - 1.0 {
        (n - 1, n - 1)
    } else if vi < 0.0 {
        (0, 0)
    } else {
        let p = vi.floor() as usize;
        (p, p + 1)
    };
    // At the bounds both neighbours are the same element, so gamma is moot.
    let gamma = vi - vi.floor();
    let (lo, hi) = (s[prev], s[next]);
    let d = hi - lo;
    if gamma >= 0.5 {
        hi - d * (1.0 - gamma)
    } else {
        lo + d * gamma
    }
}

/// Sample covariance `np.cov(x, y)[0, 1]` (ddof = 1).
///
/// NumPy evaluates the cross product through BLAS; this left fold can differ
/// from it in the last bits.  Its only consumer (`kappa_mu`) is clipped to a
/// narrow band, so the difference does not reach a decision in practice.
pub fn cov(x: &[f64], y: &[f64]) -> f64 {
    let n = x.len().min(y.len());
    if n < 2 {
        return f64::NAN;
    }
    let mx = mean(&x[..n]);
    let my = mean(&y[..n]);
    let mut acc = 0.0;
    for i in 0..n {
        acc += (x[i] - mx) * (y[i] - my);
    }
    acc * (1.0 / (n as f64 - 1.0))
}

/// `np.clip` for a scalar (NaN propagates, unlike `f64::clamp` on bounds).
pub fn clip(v: f64, lo: f64, hi: f64) -> f64 {
    if v.is_nan() {
        return v;
    }
    let v = if v < lo { lo } else { v };
    if v > hi { hi } else { v }
}

/// `np.maximum(a, floor)` elementwise.
pub fn floor_at(a: &[f64], floor: f64) -> Vec<f64> {
    a.iter().map(|&v| if v.is_nan() || v >= floor { v } else { floor }).collect()
}

/// Python's `round()` for floats (round half to even).
pub fn round_half_even(v: f64) -> f64 {
    let r = v.round();
    if (v - v.trunc()).abs() == 0.5 {
        2.0 * (v / 2.0).round()
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_sums_are_left_folds() {
        assert_eq!(sum(&[1.0, 2.0, 3.0]), 6.0);
        assert_eq!(sum(&[]), 0.0);
    }

    #[test]
    fn percentile_matches_numpy_linear() {
        let a = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&a, 25.0), 1.75);
        assert_eq!(percentile(&a, 75.0), 3.25);
        assert_eq!(median(&a), 2.5);
    }

    #[test]
    fn python_round_is_banker() {
        assert_eq!(round_half_even(2.5), 2.0);
        assert_eq!(round_half_even(3.5), 4.0);
        assert_eq!(round_half_even(-2.5), -2.0);
        assert_eq!(round_half_even(2.6), 3.0);
    }
}

/// CPython (≥ 3.12) builtin `sum()` over floats: Neumaier-compensated.
pub fn py_sum(a: impl IntoIterator<Item = f64>) -> f64 {
    let mut s = 0.0_f64;
    let mut c = 0.0_f64;
    for x in a {
        let t = s + x;
        if s.abs() >= x.abs() {
            c += (s - t) + x;
        } else {
            c += (x - t) + s;
        }
        s = t;
    }
    if c != 0.0 && c.is_finite() { s + c } else { s }
}

#[cfg(test)]
mod py_sum_tests {
    #[test]
    fn compensates_like_cpython() {
        assert_eq!(super::py_sum([0.1; 10]), 1.0);
        assert_eq!(super::py_sum([1e100, 1.0, -1e100]), 1.0);
    }
}

/// CPython `repr(float)`: shortest round-trip digits; scientific notation
/// when the decimal exponent is < -4 or >= 16; integral values keep `.0`.
pub fn py_repr(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    // `{:e}` yields the shortest round-trip mantissa, e.g. "8.64e4".
    let sci = format!("{v:e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    let sign = if neg { "-" } else { "" };
    if !(-4..16).contains(&exp) {
        let (head, tail) = digits.split_at(1);
        let frac = if tail.is_empty() { String::new() } else { format!(".{tail}") };
        let esign = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{head}{frac}e{esign}{:02}", exp.abs());
    }
    let n = digits.len() as i32;
    if exp < 0 {
        let zeros = "0".repeat((-exp - 1) as usize);
        format!("{sign}0.{zeros}{digits}")
    } else if exp + 1 >= n {
        let zeros = "0".repeat((exp + 1 - n) as usize);
        format!("{sign}{digits}{zeros}.0")
    } else {
        let (a, b) = digits.split_at((exp + 1) as usize);
        format!("{sign}{a}.{b}")
    }
}

#[cfg(test)]
mod py_repr_tests {
    use super::py_repr;

    #[test]
    fn matches_cpython() {
        for (v, s) in [
            (86400.0, "86400.0"),
            (0.25, "0.25"),
            (1.0, "1.0"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-2.5e-7, "-2.5e-07"),
            (123.456, "123.456"),
            (1.0 / 3.0, "0.3333333333333333"),
        ] {
            assert_eq!(py_repr(v), s);
        }
    }
}

/// CPython `round(v, ndigits)`: rounds the exact binary value half-to-even
/// at the decimal digit, then returns the nearest double.
pub fn py_round(v: f64, ndigits: usize) -> f64 {
    if !v.is_finite() {
        return v;
    }
    format!("{v:.ndigits$}").parse().unwrap_or(v)
}

#[cfg(test)]
mod py_round_tests {
    use super::py_round;

    #[test]
    fn matches_cpython() {
        for (v, r2, r5) in [
            (0.125, 0.12, 0.125),
            (0.375, 0.38, 0.375),
            (2.675, 2.67, 2.675),
            (1.005, 1.0, 1.005),
            (-0.125, -0.12, -0.125),
            (0.285, 0.28, 0.285),
            (1234.56785, 1234.57, 1234.56785),
            (1e-7, 0.0, 0.0),
            (0.1 + 0.2, 0.3, 0.3),
        ] {
            assert_eq!(py_round(v, 2), r2, "{v}");
            assert_eq!(py_round(v, 5), r5, "{v}");
        }
        assert!(py_round(-2.5e-6, 2).is_sign_negative());
    }
}
