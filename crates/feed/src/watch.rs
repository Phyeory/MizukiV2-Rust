//! The pulse watch buffer: pools discovered by GeckoTerminal / PumpPortal
//! migrations, refreshed against DexScreener + RugCheck until they pass the
//! market gates (or expire).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sources::pulse::PulsePool;

use crate::candidate::{Ready, RugFacts, WatchFacts};

#[derive(Debug, Clone)]
pub struct WatchEntry {
    pub mint: String,
    pub pool: String,
    pub quote_mint: String,
    pub created_at: f64,
    /// When we started watching (expiry is measured from here, not from
    /// pool creation: a hot-board backfill may nominate an older pool).
    pub first_seen: f64,
    pub source: String,
    pub gecko: PulsePool,
    pub pair: Option<Value>,
    pub rug: Option<RugFacts>,
    pub rug_at: f64,
    pub pumpfun_origin: Option<bool>,
    pub pool_owners: Vec<String>,
    pub next_refresh: f64,
    pub attempts: u32,
}

impl WatchEntry {
    pub fn facts(&self) -> WatchFacts {
        WatchFacts {
            created_at: self.created_at,
            pumpfun_origin: self.pumpfun_origin,
            unique_traders_1h: self.gecko.unique_traders_1h,
        }
    }

    pub fn ready(&self) -> Option<Ready> {
        Some(Ready {
            mint: self.mint.clone(),
            pair: self.pair.clone()?,
            rug: self.rug.clone()?,
            gecko: serde_json::to_value(&self.gecko).unwrap_or_default(),
            pool_owners: self.pool_owners.clone(),
            pumpfun_origin: self.pumpfun_origin,
        })
    }
}

/// Persisted form of a watch entry (`data/pulse_watch.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchSnapshot {
    pub mint: String,
    #[serde(default)]
    pub pool: String,
    #[serde(default)]
    pub quote_mint: String,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub first_seen: f64,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub gecko: PulsePool,
    /// Pair/rug snapshots are persisted but RESET on restore (see
    /// [`Watch::restore`]); they ride along only so an operator can
    /// inspect what the buffer held at persist time.
    #[serde(default)]
    pub pair: Option<Value>,
    #[serde(default)]
    pub rug: Option<RugFacts>,
    #[serde(default)]
    pub rug_at: f64,
    #[serde(default)]
    pub pumpfun_origin: Option<bool>,
    #[serde(default)]
    pub pool_owners: Vec<String>,
    #[serde(default)]
    pub next_refresh: f64,
    #[serde(default)]
    pub attempts: u32,
}

impl WatchSnapshot {
    fn from_entry(e: &WatchEntry) -> Self {
        WatchSnapshot {
            mint: e.mint.clone(),
            pool: e.pool.clone(),
            quote_mint: e.quote_mint.clone(),
            created_at: e.created_at,
            first_seen: e.first_seen,
            source: e.source.clone(),
            gecko: e.gecko.clone(),
            pair: e.pair.clone(),
            rug: e.rug.clone(),
            rug_at: e.rug_at,
            pumpfun_origin: e.pumpfun_origin,
            pool_owners: e.pool_owners.clone(),
            next_refresh: e.next_refresh,
            attempts: e.attempts,
        }
    }
}

/// Default watch-persistence path: `$PUMPCHART_PULSE_WATCH` or
/// `data/pulse_watch.json` beside the executable's would-be data dir
/// (mirrors Python `Path(__file__).parent / "data" / "pulse_watch.json"` —
/// in Rust the data dir is the working `data/` directory).
pub fn watch_path() -> PathBuf {
    std::env::var_os("PUMPCHART_PULSE_WATCH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data").join("pulse_watch.json"))
}

/// Insertion-ordered watch buffer, deduplicated by mint.
#[derive(Debug, Default)]
pub struct Watch {
    entries: Vec<WatchEntry>,
}

impl Watch {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &WatchEntry> {
        self.entries.iter()
    }

    pub fn get_mut(&mut self, mint: &str) -> Option<&mut WatchEntry> {
        self.entries.iter_mut().find(|e| e.mint == mint)
    }

    /// Snapshot entries for persistence (pair/rug state included; restore
    /// resets them so a stale snapshot never emits without a live refresh).
    pub fn snapshot(&self) -> Vec<WatchSnapshot> {
        self.entries.iter().map(WatchSnapshot::from_entry).collect()
    }

    /// Insert a restored entry (skips mints already watched and entries
    /// whose watch window expired while offline).
    pub fn restore(&mut self, rows: Vec<WatchSnapshot>, now: f64, watch_hours: f64) -> usize {
        let ttl = watch_hours.max(0.1) * 3600.0;
        let mut restored = 0;
        for row in rows {
            if row.mint.is_empty() || self.get_mut(&row.mint).is_some() {
                continue;
            }
            let first_seen = if row.first_seen > 0.0 { row.first_seen } else { now };
            if now - first_seen > ttl {
                continue;
            }
            self.entries.push(WatchEntry {
                mint: row.mint,
                pool: row.pool,
                quote_mint: row.quote_mint,
                created_at: row.created_at,
                first_seen,
                source: row.source,
                gecko: row.gecko,
                pair: None,
                rug: None,
                rug_at: 0.0,
                pumpfun_origin: row.pumpfun_origin,
                pool_owners: row.pool_owners,
                next_refresh: 0.0,
                attempts: 0,
            });
            restored += 1;
        }
        restored
    }

    /// Add a discovered pool; returns false (after filling blanks) when the
    /// mint is already watched.
    pub fn add(&mut self, p: &PulsePool, now: f64) -> bool {
        let created = if p.created_at > 1e12 { p.created_at / 1000.0 } else { p.created_at };
        if let Some(e) = self.get_mut(&p.mint) {
            if !p.pool.is_empty() && e.pool.is_empty() {
                e.pool = p.pool.clone();
            }
            if created != 0.0 && e.created_at == 0.0 {
                e.created_at = created;
            }
            if !p.quote_mint.is_empty() && e.quote_mint.is_empty() {
                e.quote_mint = p.quote_mint.clone();
            }
            return false;
        }
        self.entries.push(WatchEntry {
            mint: p.mint.clone(),
            pool: p.pool.clone(),
            quote_mint: p.quote_mint.clone(),
            created_at: if created != 0.0 { created } else { p.first_seen },
            first_seen: now,
            source: p.source.clone(),
            gecko: p.clone(),
            pair: None,
            rug: None,
            rug_at: 0.0,
            pumpfun_origin: (p.source == "pumpportal_migration").then_some(true),
            pool_owners: Vec::new(),
            next_refresh: 0.0,
            attempts: 0,
        });
        true
    }

    /// Drop expired and fed entries, then keep the `cap` busiest.
    pub fn prune(&mut self, now: f64, watch_hours: f64, cap: usize, fed: &HashMap<String, f64>) {
        let ttl = watch_hours.max(0.1) * 3600.0;
        self.entries.retain(|e| now - e.first_seen <= ttl && !fed.contains_key(&e.mint));
        let cap = cap.max(1);
        if self.entries.len() > cap {
            let mut ranked: Vec<(f64, usize)> =
                self.entries.iter().enumerate().map(|(i, e)| (e.gecko.volume_1h, i)).collect();
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
            let keep: std::collections::HashSet<usize> = ranked.iter().take(cap).map(|x| x.1).collect();
            let mut i = 0;
            self.entries.retain(|_| {
                i += 1;
                keep.contains(&(i - 1))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(mint: &str, vol: f64) -> PulsePool {
        PulsePool { mint: mint.into(), volume_1h: vol, created_at: 1_000_000.0, ..Default::default() }
    }

    #[test]
    fn snapshot_restore_resets_emission_state_and_drops_expired() {
        let mut w = Watch::default();
        w.add(&pool("a", 1.0), 100.0);
        w.add(&pool("b", 2.0), 100.0);
        {
            let e = w.get_mut("a").unwrap();
            e.pair = Some(serde_json::json!({"dexId": "pumpswap"}));
            e.rug_at = 150.0;
            e.next_refresh = 999.0;
            e.attempts = 3;
        }
        let mut snaps = w.snapshot();
        let mut w2 = Watch::default();
        // b's watch window expired offline (ttl 0.1h = 360s from first_seen 100
        // → at t=500 it is 400s old); a stays live.
        snaps[1].first_seen = 100.0;
        snaps[0].first_seen = 400.0;
        assert_eq!(w2.restore(snaps, 500.0, 0.1), 1);
        let e = w2.get_mut("a").unwrap();
        assert!(e.pair.is_none() && e.rug_at == 0.0 && e.next_refresh == 0.0 && e.attempts == 0);
        assert_eq!(e.first_seen, 400.0);
    }

    #[test]
    fn dedupes_expires_and_caps() {
        let mut w = Watch::default();
        assert!(w.add(&pool("a", 1.0), 100.0));
        assert!(!w.add(&pool("a", 5.0), 100.0));
        w.add(&pool("b", 3.0), 100.0);
        w.add(&pool("c", 2.0), 5000.0);
        w.prune(5000.0, 0.1, 10, &HashMap::new());
        assert_eq!(w.iter().map(|e| e.mint.as_str()).collect::<Vec<_>>(), vec!["c"]);
        w.add(&pool("d", 9.0), 5000.0);
        w.add(&pool("e", 1.0), 5000.0);
        w.prune(5000.0, 2.0, 2, &HashMap::new());
        assert_eq!(w.iter().map(|e| e.mint.as_str()).collect::<Vec<_>>(), vec!["c", "d"]);
    }
}
