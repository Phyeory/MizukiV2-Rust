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
    if n % 2 == 1 { s[n / 2] } else { (0.0 + s[n / 2 - 1] + s[n / 2]) / 2.0 }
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
    if gamma >= 0.5 { hi - d * (1.0 - gamma) } else { lo + d * gamma }
}

/// Sample covariance `np.cov(x, y)[0, 1]` (ddof = 1).
///
/// NumPy's `cov` centres the 2×N matrix and evaluates `dot(X, X.T) * (1/fact)`
/// through BLAS `dgemm` (Accelerate on this platform).  The dgemm K-reduction
/// order is an undocumented microkernel schedule that no closed-form
/// summation (sequential, FMA-sequential, pairwise, blocked lanes, split-K,
/// correctly-rounded) reproduces bit-for-bit across sizes — verified
/// empirically over dozens of schemes.  What CAN be matched is the error
/// envelope: the pairwise `sum` of products is the closest simple reduction
/// to dgemm's result (mean ~3 ulp vs ~11 ulp for a left fold, max 27 vs 108
/// over a 60-case sweep), so `kappa_mu` agrees to ~1e-15 relative and only
/// knife-edge downstream decisions can flip (observed: 9/3567 recordings on
/// the original corpus, all through per-coin recalibration timing).
///
/// This is the one numerics point where bit-exact parity with the Python
/// oracle is not achievable in portable Rust: reproducing it would require
/// linking the same Accelerate dgemm (or reverse-engineering Apple's
/// kernel schedule).  Trade-off accepted and documented in MIGRATION.md.
pub fn cov(x: &[f64], y: &[f64]) -> f64 {
    let n = x.len().min(y.len());
    if n < 2 {
        return f64::NAN;
    }
    let mx = mean(&x[..n]);
    let my = mean(&y[..n]);
    let prod: Vec<f64> = (0..n).map(|i| (x[i] - mx) * (y[i] - my)).collect();
    sum(&prod) * (1.0 / (n as f64 - 1.0))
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
    if (v - v.trunc()).abs() == 0.5 { 2.0 * (v / 2.0).round() } else { r }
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

#[cfg(test)]
mod cov_tests {
    use super::cov;

    /// Deterministic pseudo-data (sin/cos mixes).
    fn series(n: usize, seed: f64) -> (Vec<f64>, Vec<f64>) {
        let x: Vec<f64> = (0..n).map(|i| (i as f64 * 0.013 + seed).sin() * 0.01 + (i as f64 * 0.11).cos() * 0.003).collect();
        let y: Vec<f64> = (0..n).map(|i| (i as f64 * 0.007 + seed * 2.0).sin() * 0.3 + (i as f64 * 0.05).cos() * 0.07).collect();
        (x, y)
    }

    fn ulp_diff(a: f64, b: f64) -> u64 {
        let (ia, ib) = (a.to_bits() as i64, b.to_bits() as i64);
        let na = if ia < 0 { i64::MIN - ia } else { ia };
        let nb = if ib < 0 { i64::MIN - ib } else { ib };
        (na - nb).unsigned_abs()
    }

    /// `cov` tracks NumPy's dgemm-backed `np.cov` to a few ulp (bit-exact is
    /// not achievable portably — see the `cov` doc).  Recorded NumPy 2.4.3
    /// values; tolerance is generous vs the observed envelope.
    #[test]
    fn cov_close_to_numpy() {
        let cases: &[(usize, f64, f64)] = &[
            (2, 0.3, 8.684570445470067e-08),
            (7, 1.1, 4.499096198409254e-07),
            (8, 0.7, 8.563978591516251e-08),
            (9, 2.2, 2.155685726035877e-06),
            (100, 0.9, -1.2396432238345066e-05),
            (119, 1.7, 0.00019155316326843394),
            (120, 0.4, 1.1453299910078192e-05),
            (121, 2.9, -0.00019094176620123706),
            (199, 1.3, 0.0006519627394423377),
            (200, 0.2, 7.190648889148933e-05),
            (233, 2.6, -0.00043712705858996355),
            (600, 1.9, 0.0009016325060745352),
            (1000, 0.6, -5.3112022413293265e-06),
            (4097, 2.4, 2.930976794923347e-05),
        ];
        for &(n, seed, want) in cases {
            let (x, y) = series(n, seed);
            let got = cov(&x, &y);
            assert!(ulp_diff(got, want) <= 256, "n={n} seed={seed}: got {got:?} want {want:?} ulps={}", ulp_diff(got, want));
        }
    }
}
