//! The statistics the paired-diff gate needs, matching the reference
//! (scipy 1.18 `wilcoxon` / `ttest_1samp`, the binomial McNemar fallback,
//! and a bootstrap driven by CPython's `random.Random(seed)`).

use domain::numeric::{py_sum, sum as np_sum};

/// CPython's Mersenne Twister (`random.Random(int)`).
pub struct PyRandom {
    mt: [u32; 624],
    idx: usize,
}

impl PyRandom {
    pub fn new(seed: u32) -> Self {
        let mut r = PyRandom { mt: [0; 624], idx: 624 };
        r.init_genrand(19_650_218);
        // init_by_array with the one-word key [seed]
        let key = [seed];
        let (mut i, mut j) = (1usize, 0usize);
        for _ in 0..624 {
            let prev = r.mt[i - 1] ^ (r.mt[i - 1] >> 30);
            r.mt[i] = (r.mt[i] ^ prev.wrapping_mul(1_664_525)).wrapping_add(key[j]).wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= 624 {
                r.mt[0] = r.mt[623];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
        }
        for _ in 0..623 {
            let prev = r.mt[i - 1] ^ (r.mt[i - 1] >> 30);
            r.mt[i] = (r.mt[i] ^ prev.wrapping_mul(1_566_083_941)).wrapping_sub(i as u32);
            i += 1;
            if i >= 624 {
                r.mt[0] = r.mt[623];
                i = 1;
            }
        }
        r.mt[0] = 0x8000_0000;
        r
    }

    fn init_genrand(&mut self, s: u32) {
        self.mt[0] = s;
        for i in 1..624 {
            let prev = self.mt[i - 1] ^ (self.mt[i - 1] >> 30);
            self.mt[i] = 1_812_433_253u32.wrapping_mul(prev).wrapping_add(i as u32);
        }
        self.idx = 624;
    }

    fn next_u32(&mut self) -> u32 {
        if self.idx >= 624 {
            for k in 0..624 {
                let y = (self.mt[k] & 0x8000_0000) | (self.mt[(k + 1) % 624] & 0x7fff_ffff);
                let mag = if y & 1 == 1 { 0x9908_b0df } else { 0 };
                self.mt[k] = self.mt[(k + 397) % 624] ^ (y >> 1) ^ mag;
            }
            self.idx = 0;
        }
        let mut y = self.mt[self.idx];
        self.idx += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^ (y >> 18)
    }

    /// `randrange(n)` for `1 <= n < 2**32`.
    pub fn randrange(&mut self, n: u32) -> u32 {
        let k = 32 - n.leading_zeros();
        loop {
            let r = self.next_u32() >> (32 - k);
            if r < n {
                return r;
            }
        }
    }
}

/// Bootstrapped `(ci_low, ci_high, mean_of_means)` of the mean.
pub fn bootstrap_ci(diffs: &[f64], n_boot: usize, alpha: f64, seed: u32) -> Option<(f64, f64, f64)> {
    let n = diffs.len();
    if n < 5 {
        return None;
    }
    let mut rng = PyRandom::new(seed);
    let mut means: Vec<f64> = (0..n_boot)
        .map(|_| {
            let mut s = 0.0;
            for _ in 0..n {
                s += diffs[rng.randrange(n as u32) as usize];
            }
            s / n as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    let lo = (alpha / 2.0 * n_boot as f64) as usize;
    let hi = ((1.0 - alpha / 2.0) * n_boot as f64) as usize - 1;
    Some((means[lo], means[hi], py_sum(means.iter().copied()) / n_boot as f64))
}

fn normal_sf(z: f64) -> f64 {
    0.5 * libm::erfc(z / std::f64::consts::SQRT_2)
}

/// Average ranks (1-based) and whether any tie exists.
fn rank_average(v: &[f64]) -> (Vec<f64>, Vec<usize>) {
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by(|&a, &b| v[a].total_cmp(&v[b]));
    let mut ranks = vec![0.0; v.len()];
    let mut ties = Vec::new();
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && v[idx[j + 1]] == v[idx[i]] {
            j += 1;
        }
        let r = (i + j + 2) as f64 / 2.0;
        idx[i..=j].iter().for_each(|&k| ranks[k] = r);
        ties.push(j - i + 1);
        i = j + 1;
    }
    (ranks, ties)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alternative {
    TwoSided,
    Greater,
}

/// The Wilcoxon signed-rank null pmf of `r_plus` (scipy's float DP).
fn wilcoxon_pmf(n: usize) -> Vec<f64> {
    let mut c = vec![1.0];
    for k in 1..=n {
        let mut next = vec![0.0; k * (k + 1) / 2 + 1];
        let m = c.len();
        let off = next.len() - m;
        for (i, p) in c.iter().enumerate() {
            next[i] = p * 0.5;
        }
        for (i, p) in c.iter().enumerate() {
            next[off + i] += p * 0.5;
        }
        c = next;
    }
    c
}

/// Wilcoxon signed-rank test on nonzero differences: `(statistic, p)`.
/// The statistic is `min(r+, r-)` two-sided and `r+` one-sided.
pub fn wilcoxon(d: &[f64], alt: Alternative) -> (f64, f64) {
    let n = d.len();
    let abs: Vec<f64> = d.iter().map(|x| x.abs()).collect();
    let (ranks, ties) = rank_average(&abs);
    let r_plus: f64 = np_sum(&d.iter().zip(&ranks).map(|(x, r)| if *x > 0.0 { *r } else { 0.0 }).collect::<Vec<_>>());
    let r_minus: f64 = np_sum(&d.iter().zip(&ranks).map(|(x, r)| if *x < 0.0 { *r } else { 0.0 }).collect::<Vec<_>>());
    let has_ties = ties.iter().any(|&t| t > 1);
    let stat = if alt == Alternative::TwoSided { r_plus.min(r_minus) } else { r_plus };
    let p = if !has_ties {
        let pmf = wilcoxon_pmf(n);
        let mean = n as f64 * (n as f64 + 1.0) / 4.0;
        let tail = |a: usize, b: usize| np_sum(&pmf[a.min(pmf.len())..b.min(pmf.len())]);
        let sf = |k: f64| {
            let k = k as usize;
            if (k as f64) <= mean { tail(k, pmf.len()) } else { 1.0 - tail(0, k) }
        };
        let cdf = |k: f64| {
            let k = k as usize;
            if (k as f64) <= mean { tail(0, k + 1) } else { 1.0 - tail(k + 1, pmf.len()) }
        };
        match alt {
            Alternative::Greater => sf(r_plus.floor()),
            Alternative::TwoSided => (2.0 * sf(r_plus.floor()).min(cdf(r_plus.ceil()))).clamp(0.0, 1.0),
        }
    } else if n <= 13 {
        // Exact sign-flip permutation test (2^n outcomes).
        let total = 1usize << n;
        let gamma = (f64::EPSILON * 100.0 * r_plus).abs();
        let (mut ge, mut le) = (0usize, 0usize);
        for mask in 0..total {
            let s: f64 = (0..n).filter(|i| mask >> i & 1 == 1).map(|i| ranks[i]).sum();
            ge += usize::from(s >= r_plus - gamma);
            le += usize::from(s <= r_plus + gamma);
        }
        let (pg, pl) = (ge as f64 / total as f64, le as f64 / total as f64);
        match alt {
            Alternative::Greater => pg.clamp(0.0, 1.0),
            Alternative::TwoSided => (2.0 * pg.min(pl)).clamp(0.0, 1.0),
        }
    } else {
        let nf = n as f64;
        let tie: f64 = ties.iter().map(|&t| (t as f64).powi(3) - t as f64).sum();
        let se = ((nf * (nf + 1.0) * (2.0 * nf + 1.0) - tie / 2.0) / 24.0).sqrt();
        let z = (r_plus - nf * (nf + 1.0) * 0.25) / se;
        match alt {
            Alternative::Greater => normal_sf(z),
            Alternative::TwoSided => (2.0 * normal_sf(z.abs())).min(1.0),
        }
    };
    (stat, p)
}

/// Regularized incomplete beta `I_x(a, b)` (Lentz continued fraction).
fn betainc(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let ln_front = libm::lgamma(a + b) - libm::lgamma(a) - libm::lgamma(b) + a * x.ln() + b * (1.0 - x).ln();
    let cf = |a: f64, b: f64, x: f64| {
        let tiny = 1e-300;
        let (mut c, mut d) = (1.0, 1.0 - (a + b) * x / (a + 1.0));
        if d.abs() < tiny {
            d = tiny;
        }
        d = 1.0 / d;
        let mut h = d;
        for m in 1..500 {
            let m = m as f64;
            for num in [
                m * (b - m) * x / ((a + 2.0 * m - 1.0) * (a + 2.0 * m)),
                -(a + m) * (a + b + m) * x / ((a + 2.0 * m) * (a + 2.0 * m + 1.0)),
            ] {
                d = 1.0 + num * d;
                if d.abs() < tiny {
                    d = tiny;
                }
                c = 1.0 + num / c;
                if c.abs() < tiny {
                    c = tiny;
                }
                d = 1.0 / d;
                h *= d * c;
            }
            if (d * c - 1.0).abs() < 1e-16 {
                break;
            }
        }
        h
    };
    if x < (a + 1.0) / (a + b + 2.0) {
        ln_front.exp() * cf(a, b, x) / a
    } else {
        1.0 - ln_front.exp() * cf(b, a, 1.0 - x) / b
    }
}

/// One-sample t-test against 0: `(t, two-sided p)`.
pub fn ttest_1samp(d: &[f64]) -> (f64, f64) {
    let n = d.len() as f64;
    let mean = np_sum(d) / n;
    let var = np_sum(&d.iter().map(|x| (x - mean) * (x - mean)).collect::<Vec<_>>()) / (n - 1.0);
    let t = mean / (var / n).sqrt();
    let df = n - 1.0;
    let p = if t.is_nan() { f64::NAN } else { betainc(df / 2.0, 0.5, df / (df + t * t)) };
    (t, p)
}

/// Two-sided exact binomial test of `k` successes in `n` at p = 0.5.
pub fn binom_two_sided_half(k: u64, n: u64) -> f64 {
    let k = k.min(n - k);
    if 2 * k == n {
        return 1.0;
    }
    let ln_half_n = n as f64 * std::f64::consts::LN_2;
    let ln_c =
        |i: u64| libm::lgamma(n as f64 + 1.0) - libm::lgamma(i as f64 + 1.0) - libm::lgamma((n - i) as f64 + 1.0);
    let cdf: f64 = (0..=k).map(|i| (ln_c(i) - ln_half_n).exp()).sum();
    (2.0 * cdf).min(1.0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-12 * b.abs().max(1e-300)
    }

    #[test]
    fn mersenne_twister_matches_cpython() {
        // random.Random(123); [r.randrange(n) for n in (10, 7, 1000, 3, 65536)]
        let mut r = PyRandom::new(123);
        let got: Vec<u32> = [10, 7, 1000, 3, 65536].iter().map(|&n| r.randrange(n)).collect();
        assert_eq!(got, vec![0, 2, 89, 1, 34_937]);
    }

    #[test]
    fn bootstrap_matches_cpython() {
        let d = [0.01, -0.02, 0.035, 0.05, -0.001, 0.07];
        let (lo, hi, mean) = bootstrap_ci(&d, 2000, 0.05, 123).unwrap();
        assert_eq!((lo, hi, mean), (-0.00016666666666666682, 0.04816666666666667, 0.02442));
    }

    #[test]
    fn wilcoxon_matches_scipy() {
        let exact =
            [0.01, -0.02, 0.035, 0.05, -0.001, 0.07, 0.002, 0.011, -0.004, 0.09, 0.12, -0.031, 0.015, 0.016, 0.2];
        assert_eq!(wilcoxon(&exact, Alternative::Greater), (99.0, 0.012786865234375));
        assert_eq!(wilcoxon(&exact, Alternative::TwoSided), (21.0, 0.02557373046875));
        let perm = [0.01, 0.01, 0.03, -0.03, 0.05, 0.07, 0.002, 0.011, -0.004];
        assert_eq!(wilcoxon(&perm, Alternative::Greater), (36.5, 0.052734375));
        assert_eq!(wilcoxon(&perm, Alternative::TwoSided), (8.5, 0.10546875));
        let asym = [0.01, -0.02, 0.03, 0.05, -0.001, 0.07, 0.002, 0.011, -0.004, 0.09, 0.12, -0.03, 0.015, 0.016, 0.2];
        let (s, p) = wilcoxon(&asym, Alternative::Greater);
        assert!(s == 98.5 && close(p, 0.014367829359210752), "{p}");
        let (s, p) = wilcoxon(&asym, Alternative::TwoSided);
        assert!(s == 21.5 && close(p, 0.028735658718421504), "{p}");
    }

    #[test]
    fn ttest_and_binomial_match_scipy() {
        let a = [0.01, -0.02, 0.03, 0.05, -0.001, 0.07, 0.002, 0.011, -0.004, 0.09, 0.12, -0.03, 0.015, 0.016, 0.2];
        let (t, p) = ttest_1samp(&a);
        assert!(close(t, 2.3684618256216368) && (p - 0.03278803688252556).abs() < 1e-13, "{t} {p}");
        assert!((binom_two_sided_half(3, 17) - 0.012725830078125).abs() < 1e-14);
        assert_eq!(binom_two_sided_half(4, 8), 1.0);
    }
}
