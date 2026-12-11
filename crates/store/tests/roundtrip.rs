//! Repositories against fresh temp databases (never the real data dir).

#![allow(clippy::unwrap_used)]

use domain::{Candle, HolderFlowEvent};
use serde_json::json;
use store::{
    BacktestDb, CandleResult, DataPaths, FeedDb, FeedEvent, NewBacktest, RecordingsCorpus, RecordingsDb, StoredTrade,
};

fn candle(time: i64, close: f64) -> Candle {
    Candle {
        time,
        open: 1.0,
        high: 2.0,
        low: 0.5,
        close,
        volume: 3.0,
        buy_volume: 2.0,
        sell_volume: 1.0,
        pool_sol: 30.0,
        market_cap_usd: 5000.0,
    }
}

#[test]
fn recordings_dedup_latest_row_per_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::in_dir(dir.path());
    let db = RecordingsDb::new(&paths.unseen_db, RecordingsCorpus::Unseen, &paths.unseen_db);
    db.init().unwrap();
    db.init().unwrap(); // idempotent
    let id = db.create("MintA", "1s", "Name", "SYM", Some(1.0e9)).unwrap();
    db.insert_candles(id, &[candle(10, 1.1), candle(10, 1.2), candle(11, 1.3)]).unwrap();
    let got = db.candles(id, true).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].close, 1.2);
    db.upsert_candle(id, &candle(11, 1.4)).unwrap();
    assert_eq!(db.candles(id, false).unwrap()[1].close, 1.4);

    let ev = HolderFlowEvent {
        time: 10,
        wallet: "W".into(),
        tag: "dev".into(),
        side: "sell".into(),
        amount_usd: 500.0,
        ..Default::default()
    };
    let eid = db.insert_holder_flow(id, &ev).unwrap();
    assert_eq!(db.holder_flow(id, Some(5), None).unwrap(), vec![ev.clone()]);
    assert_eq!(db.holder_flow_since(id, eid - 1, 10).unwrap()[0].0, eid);

    db.stop(id).unwrap();
    let rec = db.get(id).unwrap().unwrap();
    assert_eq!((rec.status.as_str(), rec.candle_count), ("completed", 3));
    assert_eq!(db.list().unwrap().len(), 1);
    assert_eq!(db.cleanup_small(100).unwrap(), 1);
    assert!(db.get(id).unwrap().is_none());
}

#[test]
fn backtest_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let db = BacktestDb::new(dir.path().join("bt.db"));
    db.init().unwrap();
    let stats = json!({"total_trades": 1, "win_rate": 100.0, "total_pnl_sol": 0.01, "max_drawdown_pct": 0.0, "current_balance": 1.01});
    let trades = [StoredTrade {
        entry_time: Some(5),
        exit_reason: "tp_v2".into(),
        entry_params: json!({"regime": "trend"}),
        ..Default::default()
    }];
    let candles = [CandleResult { time: 5, regime: "trend".into(), ..Default::default() }];
    let id = db
        .create(&NewBacktest {
            recording_id: 7,
            mint: "M",
            token_name: "",
            token_symbol: "S",
            timeframe: "1s",
            engine_params: &json!({"x": 1}),
            stats: &stats,
            candles: &candles,
            trades: &trades,
            batch_id: Some("b1"),
            recordings_db: "unseen",
        })
        .unwrap();
    let got = db.get(id).unwrap().unwrap();
    assert_eq!(got["total_trades"], json!(1));
    assert_eq!(got["trades"][0]["entry_params"]["regime"], json!("trend"));
    assert_eq!(got["candles"].as_array().unwrap().len(), 1);
    db.delete_batch("b1").unwrap();
    assert!(db.list().unwrap().is_empty());
}

#[test]
fn feed_events_and_screen_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let db = FeedDb::new(dir.path().join("feed.db"));
    db.init().unwrap();
    let reject = |reason: &str, vector| FeedEvent {
        mint: "M".into(),
        source: "autofeed".into(),
        decision: "rejected".into(),
        reason: reason.into(),
        vector,
        ..Default::default()
    };
    db.record_event(&reject("tape:gap", json!({"screen": {}})), Some(100.0)).unwrap();
    db.record_event(&reject("bundle,dev_hold", json!({"screen": {}, "screen_params": {"a": 1}})), Some(90.0)).unwrap();
    let r = db.recent_screen_reject("M", 0.0, Some(&json!({"a": 1}))).unwrap();
    assert_eq!((r.ts, r.reasons.len()), (90.0, 2));
    assert!(db.recent_screen_reject("M", 0.0, Some(&json!({"a": 2}))).is_none());
    db.blacklist_add("creator", "C1", "M", "rug").unwrap();
    assert!(db.blacklist_all()["creator"].contains("C1"));
}
