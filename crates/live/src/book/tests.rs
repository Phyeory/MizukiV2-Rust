#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use domain::{Candle, ParamMap};
use serde_json::Value;
use simulate::{Costs, RECORDING_ENDED};

use super::*;

fn golden(name: &str) -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/golden").join(name);
    let gz = flate2::read::GzDecoder::new(std::fs::File::open(p).unwrap());
    serde_json::from_reader(std::io::BufReader::new(gz)).unwrap()
}

fn candles(v: &Value) -> Vec<Candle> {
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

/// Drive a book over `tape`, settling every launch at once, the way a
/// zero-latency executor would.
fn run_book(version: u8, params: &ParamMap, tape: &[Candle]) -> Book {
    let engine = engines::create(version, params).unwrap();
    let mut book = Book::new(engine, BookConfig::new("MINT", 0.1), 0.0);
    let mut n = 0u32;
    let mut settle = |book: &mut Book, now: f64| {
        for e in book.drain() {
            if let Effect::Launch(cmd) = e {
                n += 1;
                let sig = format!("sig{n}");
                match cmd {
                    Command::Buy { .. } => {
                        book.buy_broadcast(&sig, 1.0);
                        book.confirm_open(&sig, 1.0);
                    }
                    Command::Sell { .. } => {
                        book.confirm_sell(&sig, 0.1, book.last_price, now);
                        book.drain_pending(now);
                    }
                }
            }
        }
    };
    for c in tape {
        let now = c.time as f64;
        book.update(c, true, now);
        settle(&mut book, now);
    }
    book
}

#[test]
fn instant_entries_match_the_forward_tester() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/golden");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
        .filter(|n| n.starts_with("v1_") || n.ends_with("_instant.json.gz") || n.ends_with("_percoin.json.gz"))
        .collect();
    names.sort();
    let mut checked = 0;
    for name in &names {
        let v = golden(name);
        let version = if name.starts_with("v1_") { 1 } else { 2 };
        let params: ParamMap = v["params"].as_object().cloned().unwrap_or_default();
        let tape = candles(&v);
        let ft = simulate::replay(engines::create(version, &params).unwrap(), Costs::default(), &tape);
        let book = run_book(version, &params, &tape);
        // Live re-enters only after the previous sell settles, so a backtest
        // re-entry on the exit's own candle lands a candle later live (as in
        // the original trader).  Compare up to the first such re-entry.
        let closed: Vec<_> = ft.history.iter().filter(|t| t.exit_reason != RECORDING_ENDED).collect();
        let cut =
            closed.windows(2).position(|w| w[0].exit_time == Some(w[1].entry_time)).map_or(closed.len(), |i| i + 1);
        let want = &closed[..cut];
        // The book completes a candle when the next one opens, so the last
        // candle's signals are still pending at tape end.
        let got: Vec<_> = book.history.iter().take(want.len()).collect();
        eprintln!("{name}: {} closed trades compared", want.len());
        assert_eq!(got.len(), want.len(), "{name}: trade count");
        if std::env::var("BOOK_DEBUG").is_ok() {
            for (g, w) in got.iter().zip(want) {
                eprintln!(
                    "book {} {} -> {:?} {} | ft {} {} -> {:?} {}",
                    g.entry_time,
                    g.entry_reason,
                    g.exit_time,
                    g.exit_reason,
                    w.entry_time,
                    w.entry_reason,
                    w.exit_time,
                    w.exit_reason
                );
            }
        }
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g.entry_time as i64, w.entry_time, "{name}: entry time");
            assert_eq!(g.entry_reason, w.entry_reason, "{name}: entry reason");
            assert_eq!(g.exit_reason, w.exit_reason, "{name}: exit reason");
            // Exit times here are the harness's settle clock (next candle).
            assert!(g.exit_time.unwrap_or(0.0) as i64 >= w.exit_time.unwrap_or(0), "{name}: exit before backtest");
            assert!((g.entry_price - w.entry_price).abs() <= 1e-12 * w.entry_price, "{name}: entry price");
            checked += 1;
        }
    }
    eprintln!("{checked} trades over {} tapes", names.len());
    assert!(checked >= 10, "fixtures produced too few trades ({checked})");
}

#[test]
fn deferred_exit_waits_for_the_boundary_and_anchors_on_the_path() {
    let engine = engines::create(2, &ParamMap::new()).unwrap();
    let mut book = Book::new(engine, BookConfig::new("MINT", 0.1), 0.0);
    book.policy = ExecutionPolicy { entry_delay_seconds: 0.0, exit_delay_seconds: 20.0, exit_delay_armed_only: true };
    book.completed = book.warmup_candles;
    book.current = Some(LiveTrade::new("MINT", 0.0, 1.0, 0.1, "buy_trend", Status::Open));
    let step = Step { time: 100, signal: Signal::Exit, exit_reason: "tp_v2".into(), ..Step::default() };
    book.path.insert(100, [1.0, 1.2, 0.9, 1.1]);
    book.queue_signal(&step, [1.0, 1.2, 0.9, 1.1], 100, 100.0);
    assert!(book.drain().iter().all(|e| !matches!(e, Effect::Launch(_))), "armed exit must defer");
    book.path.insert(120, [2.0, 2.0, 2.0, 2.0]);
    book.path.insert(121, [2.0, 2.0, 2.0, 2.0]);
    book.execute_pending(121, [2.0; 4], "state", 121.0);
    assert!(book.drain().iter().any(|e| matches!(e, Effect::Launch(Command::Sell { reason }) if reason == "tp_v2")));
    assert_eq!(book.exit_anchor, Some(2.0 * 0.99));
    assert!(book.exit_anchor_exact);

    // A loss-book exit fills at once.
    book.current = Some(LiveTrade::new("MINT", 0.0, 1.0, 0.1, "buy_trend", Status::Open));
    let step = Step { time: 200, signal: Signal::Exit, exit_reason: "kelly_flat".into(), ..Step::default() };
    book.queue_signal(&step, [1.0; 4], 200, 200.0);
    assert!(book.drain().iter().any(|e| matches!(e, Effect::Launch(Command::Sell { .. }))));
}

#[test]
fn failed_buy_blocks_reentry_and_clears_pending() {
    let engine = engines::create(2, &ParamMap::new()).unwrap();
    let mut book = Book::new(engine, BookConfig::new("MINT", 0.1), 0.0);
    book.completed = book.warmup_candles;
    let buy = Step { time: 10, signal: Signal::Buy, ..Step::default() };
    book.queue_signal(&buy, [1.0; 4], 10, 10.0);
    assert!(book.drain().iter().any(|e| matches!(e, Effect::Launch(Command::Buy { .. }))));
    book.buy_broadcast("s1", 5.0);
    assert!(book.is_buy_pending());
    book.fail_buy_flat("never landed", 20.0);
    assert!(book.current.is_none());
    assert_eq!(book.history.last().map(|t| t.status), Some(Status::Failed));
    book.queue_signal(&buy, [1.0; 4], 30, 30.0);
    assert!(book.pending_buy.is_none(), "re-entry is blocked for 120 s");
    book.queue_signal(&buy, [1.0; 4], 200, 141.0);
    assert!(book.drain().iter().any(|e| matches!(e, Effect::Launch(Command::Buy { .. }))));
}

#[test]
fn confirm_sell_books_cash_and_modeled_pnl() {
    let engine = engines::create(2, &ParamMap::new()).unwrap();
    let mut book = Book::new(engine, BookConfig::new("MINT", 0.1), 0.0);
    book.current = Some(LiveTrade::new("MINT", 0.0, 1.0, 0.1, "buy_trend", Status::Closing));
    book.exit_anchor = Some(1.5);
    let t = book.confirm_sell("sell1", 0.14, 1.4, 50.0).unwrap();
    assert!((t.cash_pnl_sol - 0.04).abs() < 1e-12);
    assert!((t.pnl_pct - 40.0).abs() < 1e-9);
    assert!((t.modeled_pnl_sol - (0.15 - 0.0001 - 0.1)).abs() < 1e-12);
    assert_eq!(book.stats.winning_trades, 1);
    book.reopen_partial(&t, 0.3, 60.0);
    assert_eq!(book.stats.total_trades, 0);
    assert_eq!(book.current.as_ref().map(|t| t.status), Some(Status::Open));
    assert!(book.history.is_empty());
}

#[test]
fn pool_drain_and_mcap_floor_stop_once() {
    let engine = engines::create(2, &ParamMap::new()).unwrap();
    let mut cfg = BookConfig::new("MINT", 0.1);
    cfg.mcap_floor_frac = 0.5;
    let mut book = Book::new(engine, cfg.clone(), 0.0);
    assert!(book.market_cap(50_000.0, 100.0, 0.0).is_none());
    assert!(book.market_cap(40_000.0, 90.0, 5.0).is_none());
    let stop = book.market_cap(40_000.0, 60.0, 12.0).unwrap();
    assert_eq!(stop.exit_reason, "pool_drain_stop");
    assert!(book.market_cap(1.0, 0.0, 13.0).is_none());

    let mut book = Book::new(engines::create(2, &ParamMap::new()).unwrap(), cfg, 0.0);
    assert!(book.market_cap(50_000.0, 0.0, 0.0).is_none());
    assert_eq!(book.market_cap(24_000.0, 0.0, 1.0).map(|s| s.event), Some("mcap_stop"));
}
