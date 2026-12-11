//! Golden-fixture loading shared by the parity tests.

// Shared by several test binaries; each uses a subset (dead_code).
#![allow(clippy::unwrap_used, dead_code)]

use std::path::PathBuf;

use domain::Candle;
use serde_json::Value;

pub fn fixtures(prefix: &str, suffix: &str) -> Vec<(String, Value)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/golden");
    let mut out: Vec<(String, Value)> = std::fs::read_dir(&dir)
        .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let name = name.strip_suffix(".json.gz").unwrap_or("");
            name.starts_with(prefix) && name.ends_with(suffix) && name.len() > prefix.len() + suffix.len() && {
                let rest = &name[prefix.len()..name.len() - suffix.len()];
                rest.chars().all(|c| c.is_ascii_digit())
            }
        })
        .map(|p| {
            let gz = flate2::read::GzDecoder::new(std::fs::File::open(&p).unwrap());
            let v: Value = serde_json::from_reader(std::io::BufReader::new(gz)).unwrap();
            (p.file_name().unwrap().to_string_lossy().into_owned(), v)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub fn candles(v: &Value) -> Vec<Candle> {
    v["candles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let f = |i: usize| r[i].as_f64().unwrap_or(0.0);
            Candle {
                time: r[0].as_i64().unwrap(),
                open: f(1),
                high: f(2),
                low: f(3),
                close: f(4),
                volume: f(5),
                buy_volume: f(6),
                sell_volume: f(7),
                pool_sol: f(8),
                market_cap_usd: f(9),
            }
        })
        .collect()
}

pub fn rel(a: f64, b: f64) -> f64 {
    if a == b { 0.0 } else { (a - b).abs() / a.abs().max(b.abs()).max(1e-300) }
}
