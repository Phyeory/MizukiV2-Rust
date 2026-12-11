#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Bit-exact agreement of `domain::numeric` with NumPy 2.x on recorded arrays.

use domain::numeric;
use serde_json::Value;

#[test]
fn reductions_match_numpy_bit_for_bit() {
    let raw = include_str!("fixtures/numpy_reductions.json");
    let cases: Vec<Value> = serde_json::from_str(raw).expect("fixture parses");
    for case in cases {
        let a: Vec<f64> = case["a"]
            .as_array()
            .expect("array")
            .iter()
            .map(|v| v.as_f64().expect("number"))
            .collect();
        let want = |k: &str| case[k].as_f64().expect("number");
        let n = a.len();
        assert_eq!(numeric::sum(&a), want("sum"), "sum n={n}");
        assert_eq!(numeric::mean(&a), want("mean"), "mean n={n}");
        assert_eq!(numeric::var(&a), want("var"), "var n={n}");
        assert_eq!(numeric::std(&a), want("std"), "std n={n}");
        assert_eq!(numeric::median(&a), want("median"), "median n={n}");
        assert_eq!(numeric::percentile(&a, 25.0), want("p25"), "p25 n={n}");
        assert_eq!(numeric::percentile(&a, 75.0), want("p75"), "p75 n={n}");
    }
}
