//! Pulse discovery: GeckoTerminal new pools + hot-board backfill, the
//! PumpPortal migration stream, and the DexScreener/RugCheck refresh that
//! turns watched pools into ready rows.

use std::sync::Arc;
use std::time::Duration;

use sources::pulse::{self, PulsePool};
use sources::{dexscreener, s};
use tokio::sync::watch as signal;

use super::{AutoFeed, bump, now};
use crate::candidate::{Ready, RugFacts, best_pumpswap, gate_reasons};
use crate::tune;

/// Backfill rotation: (kind, argument, page).  FRESH boards only
/// (2026-12-17): the 6h / 24h / top-h24-volume boards were dominated by
/// pools older than the 2 h freshness cap, so only the 5m and 1h trending
/// pages rotate.
const BACKFILL: [(&str, &str, u32); 5] =
    [("trending", "5m", 1), ("trending", "1h", 1), ("trending", "5m", 2), ("trending", "1h", 2), ("trending", "1h", 3)];
const REFRESH_BATCH: usize = 90;
const RUG_FRESH_S: f64 = 300.0;

impl AutoFeed {
    fn prune_watch(&self, t: f64) {
        let cfg = self.config();
        {
            let mut st = self.st();
            let before = st.watch.len();
            let fed = st.fed_mints.clone();
            st.watch.prune(t, cfg.pulse_watch_hours, cfg.pulse_max_watch.max(1) as usize, &fed);
            if st.watch.len() != before {
                st.pulse.watch_dirty = true;
            }
        }
        // Throttled persist: catches up adds and prunes at most once per
        // persist interval per prune call (Python `_pulse_prune`).
        self.watch_persist(false);
    }

    /// Add pools; returns how many were new.
    fn add_pools(&self, pools: &[PulsePool]) -> usize {
        let t = now();
        let mut st = self.st();
        let mut new = 0;
        for p in pools {
            if st.watch.add(p, t) {
                new += 1;
                st.pulse.watch_dirty = true;
                bump(&mut st.pulse.source_tally, &p.source);
            }
        }
        new
    }

    pub(super) async fn pulse_loop(self: Arc<Self>, mut stop: signal::Receiver<bool>) {
        tracing::info!("[AutoFeed] Pulse discovery loop entered");
        loop {
            let t0 = std::time::Instant::now();
            self.pulse_poll().await;
            let wait = (self.config().pulse_poll_seconds - t0.elapsed().as_secs_f64()).max(1.0);
            if Self::sleep_or_stop(&mut stop, Duration::from_secs_f64(wait)).await {
                break;
            }
        }
        tracing::info!("[AutoFeed] Pulse discovery loop exited");
    }

    async fn pulse_poll(&self) {
        let t = now();
        let cfg = self.config();
        {
            let mut st = self.st();
            if t < st.pulse.geo_backoff_until {
                return;
            }
            st.pulse.last_poll_at = t;
        }
        // Alternate the new_pools page poll-to-poll (2026-12-13): pages
        // 1+2 AND a backfill board every 30 s tripped GeckoTerminal's
        // burst quota; alternating keeps 2 calls/30 s (the pre-existing
        // budget) while covering page 2 every minute.
        let np_pages = cfg.pulse_new_pool_pages.max(1) as u32;
        let page = if np_pages >= 2 {
            let mut st = self.st();
            let p = 1 + (st.pulse.new_pool_page_idx % np_pages as u64) as u32;
            st.pulse.new_pool_page_idx += 1;
            p
        } else {
            1
        };
        let pools = pulse::new_pools(page).await;
        if pulse::last_status() == 429 {
            let mut st = self.st();
            st.pulse.geo_backoff_until = t + 90.0;
            st.pulse.last_error = "geckoterminal 429 — backing off 90s".into();
            tracing::info!("[AutoFeed] Pulse: geckoterminal 429 — backoff 90s");
            return;
        }
        let new = self.add_pools(&pools);
        {
            let mut st = self.st();
            st.pulse.total_pools += new as u64;
            if new > 0 {
                tracing::info!("[AutoFeed] PULSE new_pools: +{new} pumpswap watch={}", st.watch.len());
            }
        }
        let due = {
            let mut st = self.st();
            let due = cfg.pulse_backfill_enabled && t - st.pulse.last_backfill_at >= cfg.pulse_backfill_poll_seconds;
            if due {
                st.pulse.last_backfill_at = t;
                st.pulse.backfill_idx += 1;
                Some(BACKFILL[(st.pulse.backfill_idx - 1) % BACKFILL.len()])
            } else {
                None
            }
        };
        if let Some((kind, arg, page)) = due {
            let max_age = cfg.pulse_backfill_max_age_hours * 3600.0;
            let hot = if kind == "trending" {
                pulse::trending_pools(arg, max_age, page).await
            } else {
                pulse::top_pools(arg, max_age, page).await
            };
            if pulse::last_status() == 429 {
                // A backfill-board 429 must back off too — previously only
                // new_pools 429s did, so a quota squeeze silently starved
                // the backfill every poll (2026-12-13 audit).
                let mut st = self.st();
                st.pulse.geo_backoff_until = t + 90.0;
                st.pulse.last_error = "geckoterminal 429 (backfill) — backing off 90s".into();
                drop(st);
                tracing::info!("[AutoFeed] Pulse: geckoterminal 429 (backfill) — backoff 90s");
                self.prune_watch(t);
                return;
            }
            let added = self.add_pools(&hot);
            let mut st = self.st();
            st.pulse.total_backfill += added as u64;
            if added > 0 {
                tracing::info!(
                    "[AutoFeed] PULSE backfill {kind}:{arg} p{page} +{added} pumpswap watch={}",
                    st.watch.len()
                );
            }
        }
        self.prune_watch(t);
    }

    /// Graduation events are leads for the watch, not candidates.
    pub(super) async fn migration_loop(self: Arc<Self>, mut stop: signal::Receiver<bool>) {
        tracing::info!("[AutoFeed] Migration discovery loop entered");
        let mut rx = sources::pumpportal::migrations();
        loop {
            let ev = tokio::select! {
                ev = rx.recv() => ev,
                _ = stop.changed() => None,
            };
            let Some(ev) = ev else { break };
            let t = now();
            let pool = PulsePool {
                mint: ev.mint.clone(),
                pool: ev.pool.clone(),
                created_at: ev.timestamp,
                source: "pumpportal_migration".into(),
                first_seen: t,
                ..Default::default()
            };
            self.add_pools(std::slice::from_ref(&pool));
            self.prune_watch(t);
            let mut st = self.st();
            st.pulse.total_migration_events += 1;
            st.pulse.last_migration_event_at = t;
            tracing::info!(
                "[AutoFeed] MIGRATION EVENT mint={}… pool={} watch={}",
                &ev.mint[..ev.mint.len().min(8)],
                if ev.pool.is_empty() { "?" } else { &ev.pool },
                st.watch.len()
            );
        }
        tracing::info!("[AutoFeed] Migration discovery loop exited");
    }

    /// Refresh DexScreener stats for due pools and prefetch RugCheck facts.
    /// A mint becomes a row only with both a fresh pair and a report.
    pub(super) async fn pulse_refresh(&self) {
        let t = now();
        self.prune_watch(t);
        let cfg = self.config();
        let batch: Vec<String> = {
            let st = self.st();
            let mut due: Vec<(f64, f64, String, bool)> = st
                .watch
                .iter()
                .filter(|e| {
                    e.next_refresh <= t
                        && !st.fed_mints.contains_key(&e.mint)
                        && st.feed_retry_after.get(&e.mint).copied().unwrap_or(0.0) <= t
                })
                .map(|e| (e.gecko.volume_1h, e.created_at, e.mint.clone(), e.pair.is_none()))
                .collect();
            // Never-refreshed entries first (restored snapshots have no
            // pair yet and stale/zero gecko volume — ranking them by that
            // volume starved them behind the whole buffer, 2026-12-13),
            // then by known volume, then newest.
            due.sort_by(|a, b| {
                let a_rank = if a.3 { 0 } else { 1 };
                let b_rank = if b.3 { 0 } else { 1 };
                a_rank.cmp(&b_rank).then(b.0.total_cmp(&a.0)).then(b.1.total_cmp(&a.1))
            });
            due.into_iter().take(REFRESH_BATCH).map(|x| x.2).collect()
        };
        if batch.is_empty() {
            return;
        }
        let Ok(pairs) = tokio::time::timeout(Duration::from_secs(25), dexscreener::pairs_by_mints(&batch)).await else {
            let mut st = self.st();
            st.pulse.last_error = "dexscreener: timeout".into();
            for m in &batch {
                if let Some(e) = st.watch.get_mut(m) {
                    e.next_refresh = t + 20.0;
                }
            }
            return;
        };
        let refresh = cfg.pulse_refresh_seconds;
        for mint in &batch {
            let need_rug = {
                let eff = tune::effective_gates(self.st().conditions.as_ref(), &cfg, t);
                let mut st = self.st();
                let st = &mut *st;
                let Some(entry) = st.watch.get_mut(mint) else { continue };
                let list = pairs.get(mint).map(Vec::as_slice).unwrap_or(&[]);
                let Some(pair) = best_pumpswap(list).cloned() else {
                    entry.attempts += 1;
                    entry.next_refresh = t + 30.0;
                    continue;
                };
                let created = sources::f(&pair["pairCreatedAt"]) / 1000.0;
                if created > 0.0 {
                    entry.created_at = created;
                }
                entry.quote_mint = s(&pair["quoteToken"]["address"]);
                entry.pool_owners = list.iter().map(|p| s(&p["pairAddress"])).filter(|a| !a.is_empty()).collect();
                entry.pumpfun_origin = Some(mint.ends_with("pump") || list.iter().any(|p| p["dexId"] == "pumpfun"));
                let reasons = gate_reasons(&pair, &entry.facts(), &cfg, &eff, t);
                entry.pair = Some(pair);
                if let Some(first) = reasons.first() {
                    let key = first.split_whitespace().next().unwrap_or(first).to_string();
                    entry.attempts += 1;
                    entry.next_refresh = t + refresh;
                    bump(&mut st.pulse.gate_tally, &key);
                    continue;
                }
                if entry.rug.is_some() && t - entry.rug_at <= RUG_FRESH_S {
                    entry.next_refresh = t + refresh;
                    false
                } else {
                    true
                }
            };
            if !need_rug {
                continue;
            }
            let rug = tokio::time::timeout(Duration::from_secs(20), sources::rugcheck::report(mint, false))
                .await
                .ok()
                .flatten();
            let mut st = self.st();
            let Some(entry) = st.watch.get_mut(mint) else { continue };
            match rug {
                None => {
                    entry.attempts += 1;
                    entry.next_refresh = t + 60.0;
                }
                Some(r) => {
                    let facts = RugFacts::from_report(&r);
                    entry.rug_at = if facts.total_holders > 0 { t } else { 0.0 };
                    entry.rug = Some(facts);
                    entry.next_refresh = t + refresh;
                    entry.attempts = 0;
                }
            }
        }
    }

    /// One ready row per watched pool that passes the market gates now.
    pub(super) fn pulse_rows(&self) -> Vec<Ready> {
        let t = now();
        let cfg = self.config();
        let eff = tune::effective_gates(self.st().conditions.as_ref(), &cfg, t);
        let mut st = self.st();
        let rows: Vec<Ready> = st
            .watch
            .iter()
            .filter(|e| {
                !st.fed_mints.contains_key(&e.mint) && st.feed_retry_after.get(&e.mint).copied().unwrap_or(0.0) <= t
            })
            .filter_map(|e| e.ready().filter(|r| gate_reasons(&r.pair, &e.facts(), &cfg, &eff, t).is_empty()))
            .collect();
        st.pulse.total_emitted += rows.len() as u64;
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::BACKFILL;

    #[test]
    fn backfill_boards_are_fresh_only() {
        assert!(BACKFILL.contains(&("trending", "1h", 1)));
        assert!(BACKFILL.contains(&("trending", "1h", 2)));
        assert!(BACKFILL.contains(&("trending", "5m", 1)));
        assert!(BACKFILL.len() >= 4);
        // 2026-12-17: fresh boards only — the 6h/24h/top-volume boards
        // carried mature pools that the 2 h freshness cap rejects anyway.
        assert!(!BACKFILL.iter().any(|(kind, _, _)| *kind == "top"));
        assert!(!BACKFILL.iter().any(|(_, arg, _)| *arg == "6h" || *arg == "24h"));
    }
}
