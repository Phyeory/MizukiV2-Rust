//! V2 engine update throughput: a recorded tape's 4-state ticks through a
//! default-config engine (the production hot path in backtest, paper and
//! live).  `cargo bench -p engines`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use domain::{Candle, ParamMap, Tick};
use serde_json::Value;

/// Ticks of one golden fixture tape.
fn ticks(name: &str) -> Vec<Tick> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/golden").join(name);
    let gz = flate2::read::GzDecoder::new(std::fs::File::open(&p).expect("fixture"));
    let v: Value = serde_json::from_reader(std::io::BufReader::new(gz)).expect("fixture json");
    let f = |r: &Value, i: usize| r[i].as_f64().unwrap_or(0.0);
    v["candles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| Candle {
            time: r[0].as_i64().unwrap(),
            open: f(r, 1),
            high: f(r, 2),
            low: f(r, 3),
            close: f(r, 4),
            volume: f(r, 5),
            buy_volume: f(r, 6),
            sell_volume: f(r, 7),
            pool_sol: f(r, 8),
            market_cap_usd: f(r, 9),
        })
        .flat_map(|c| c.states())
        .collect()
}

fn bench(c: &mut Criterion) {
    let ticks = ticks("v2_rec12_instant.json.gz");
    let params = ParamMap::new();
    let mut g = c.benchmark_group("v2_update");
    g.sample_size(10);
    g.throughput(Throughput::Elements(ticks.len() as u64));
    g.bench_function("tape_replay", |b| {
        b.iter_batched(
            || engines::create(2, &params).unwrap(),
            |mut e| {
                for t in &ticks {
                    std::hint::black_box(e.update(t));
                }
                e
            },
            BatchSize::LargeInput,
        );
    });
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
