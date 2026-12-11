//! SOL/USD spot (CoinGecko simple-price, 60 s cache, last-known fallback).

use std::sync::Mutex;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(60);
/// Used only before any quote was ever fetched.
pub const FALLBACK: f64 = 200.0;

static CACHE: Mutex<Option<(Instant, f64)>> = Mutex::new(None);

fn cached() -> Option<(Instant, f64)> {
    CACHE.lock().ok().and_then(|c| *c)
}

/// Fresh-or-fetched spot; never fails (last value, then [`FALLBACK`]).
pub async fn spot() -> f64 {
    if let Some((at, px)) = cached().filter(|(at, _)| at.elapsed() < TTL) {
        let _ = at;
        return px;
    }
    let q = [("ids", "solana"), ("vs_currencies", "usd")];
    let fetched = crate::http::get_json("https://api.coingecko.com/api/v3/simple/price", &q, Duration::from_secs(6))
        .await
        .map(|v| crate::f(&v["solana"]["usd"]))
        .filter(|p| *p > 0.0);
    if let Some(px) = fetched {
        if let Ok(mut c) = CACHE.lock() {
            *c = Some((Instant::now(), px));
        }
        return px;
    }
    last()
}

/// The cached value without any network call.
pub fn last() -> f64 {
    cached().map_or(FALLBACK, |(_, px)| px)
}
