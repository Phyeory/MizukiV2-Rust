//! One feed tick: parse ready rows into candidates, dedupe, drop the
//! blacklist, then for the queue (busiest first) run the trade-flow probe
//! and the organic screen and forward survivors within the budget.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use screen::QualityConfig;
use screen::QualityVerdict;
use serde_json::json;

use super::{AutoFeed, Host, bump, now};
use crate::candidate::{Candidate, Ready, to_candidate};
use crate::tune;

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// A tape judged only "too small a sample" is overridden for tokens this busy.
const SAMPLE_OVERRIDE_MIN_SWAPS: i64 = 1000;

fn short(m: &str) -> &str {
    &m[..m.len().min(8)]
}

impl AutoFeed {
    pub(super) async fn tick(&self, host: &dyn Host) {
        self.st().stats.last_poll_at = now();
        self.pulse_refresh().await;
        let rows = self.pulse_rows();
        if !rows.is_empty() {
            tracing::info!("[AutoFeed] Pulse tick: ready={} watch={}", rows.len(), self.st().watch.len());
        }
        if rows.is_empty() && self.st().pending.is_empty() {
            return;
        }
        self.process_rows(rows, host).await;
    }

    /// Parse rows, record the shape report, and register new candidates.
    fn ingest(&self, rows: &[Ready]) -> Vec<Candidate> {
        let cfg = self.config();
        let t = now();
        let eff = tune::effective_gates(self.st().conditions.as_ref(), &cfg, t);
        let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
        let mut parsed = 0usize;
        let mut fresh = Vec::new();
        let mut st = self.st();
        for row in rows {
            let mut cand = match to_candidate(row, &cfg, &eff, t) {
                Ok(c) => c,
                Err(r) => {
                    bump(&mut reasons, &r);
                    continue;
                }
            };
            parsed += 1;
            if let Some(existing) = st.seen.get(&cand.mint) {
                if existing.age_minutes(t) < cfg.cooldown_after_feed_minutes.max(1.0) {
                    continue;
                }
                cand.first_discovered = existing.first_discovered;
                if st.pending.contains(&cand.mint) {
                    st.pending.insert(cand.clone());
                }
                st.seen.insert(cand);
                continue;
            }
            st.seen.insert(cand.clone());
            st.stats.total_seen += 1;
            fresh.push(cand);
        }
        let missing = reasons.get("shape_missing").copied().unwrap_or(0);
        st.stats.shape_report = json!({
            "ts": t,
            "raw_rows": rows.len(),
            "rows_rejected": rows.len() - parsed,
            "rows_missing_required": missing,
            "field_missing_counts": {},
            "reject_reasons": reasons,
        });
        st.stats.shape_raw_rows += rows.len() as u64;
        st.stats.shape_rows_missing_required += missing;
        for (k, v) in &reasons {
            *st.stats.reject_tally_total.entry(k.clone()).or_default() += v;
        }
        tracing::info!(
            "[AutoFeed] Tick: raw={} parsed={parsed} new={} rejected={}",
            rows.len(),
            fresh.len(),
            rows.len() - parsed
        );
        if !rows.is_empty() && parsed == 0 {
            tracing::warn!("[AutoFeed] GATE STARVATION: 0/{} rows passed the gates — {reasons:?}", rows.len());
        }
        fresh
    }

    /// Remove rugged mints/creators (our own tripwire verdicts) and mints
    /// recorded in the last `dedupe_recent_hours`, from `cands` and the queue.
    fn drop_blacklisted(&self, cands: Vec<Candidate>) -> Vec<Candidate> {
        let hours = self.config().dedupe_recent_hours;
        let bl = self.feed.blacklist_all();
        let empty = Default::default();
        let (bad_mints, bad_creators) = (bl.get("mint").unwrap_or(&empty), bl.get("creator").unwrap_or(&empty));
        let recent: HashSet<String> = match (&self.recordings, hours > 0.0) {
            (Some(db), true) => db.mints_since(now() - hours * 3600.0).unwrap_or_default(),
            _ => HashSet::new(),
        };
        if bad_mints.is_empty() && bad_creators.is_empty() && recent.is_empty() {
            return cands;
        }
        let mut out = Vec::new();
        for c in cands {
            let reason = if bad_mints.contains(&c.mint) {
                Some("rug_blacklist_mint")
            } else if !c.creator.is_empty() && bad_creators.contains(&c.creator) {
                Some("rug_blacklist_creator")
            } else {
                None
            };
            if let Some(r) = reason {
                {
                    let mut st = self.st();
                    st.stats.total_dropped_blacklist += 1;
                    st.pending.remove(&c.mint);
                }
                self.event(&c.mint, "rejected", r, Some(&c), 0.0, json!({}));
                continue;
            }
            if recent.contains(&c.mint) {
                let mut st = self.st();
                st.stats.total_dropped_recorded += 1;
                st.pending.remove(&c.mint);
                continue;
            }
            out.push(c);
        }
        out
    }

    pub(super) async fn process_rows(&self, rows: Vec<Ready>, host: &dyn Host) {
        let cfg = self.config();
        let fresh = self.ingest(&rows);
        let fresh = self.drop_blacklisted(fresh);
        let queued = self.st().pending.ordered();
        if !queued.is_empty() {
            self.drop_blacklisted(queued);
        }
        if fresh.is_empty() && self.st().pending.is_empty() {
            return;
        }
        let mut active = host.active_sessions().await as i64;
        if active >= cfg.max_concurrent_feed {
            let mut st = self.st();
            fresh.into_iter().for_each(|c| st.pending.insert(c));
            return;
        }
        let budget = cfg.max_feeds_per_tick.min(cfg.max_concurrent_feed - active).max(1) as usize;

        // queue upkeep and ordering
        let ordered = {
            let t = now();
            let mut st = self.st();
            let st = &mut *st;
            let ttl = cfg.feed_candidate_ttl_seconds;
            if ttl > 0.0 {
                let stale: Vec<String> =
                    st.pending.ordered().into_iter().filter(|c| t - c.first_discovered > ttl).map(|c| c.mint).collect();
                for m in stale {
                    st.pending.remove(&m);
                    st.seen.remove(&m);
                    st.tape_retry_after.remove(&m);
                    st.tape_ok_until.remove(&m);
                    st.stats.total_dropped_stale += 1;
                }
            }
            fresh.into_iter().for_each(|c| st.pending.insert(c));
            let mut ordered = st.pending.ordered();
            ordered.sort_by(|a, b| b.volume.total_cmp(&a.volume).then(b.open_timestamp.total_cmp(&a.open_timestamp)));
            let pending = &st.pending;
            st.tape_retry_after.retain(|m, until| *until > t && pending.contains(m));
            st.tape_ok_until.retain(|m, until| *until > t && pending.contains(m));
            if cfg.tape_quality_enabled {
                let ok = |c: &Candidate| st.tape_ok_until.get(&c.mint).is_some_and(|u| *u > t);
                let deferred = |c: &Candidate| st.tape_retry_after.get(&c.mint).is_some_and(|u| *u > t);
                let (verified, rest): (Vec<Candidate>, Vec<Candidate>) = ordered.into_iter().partition(|c| ok(c));
                let (later, ready): (Vec<Candidate>, Vec<Candidate>) = rest.into_iter().partition(|c| deferred(c));
                ordered = verified.into_iter().chain(ready).chain(later).collect();
            }
            ordered
        };

        let probes = if cfg.tape_quality_enabled { self.probe_batch(&ordered, &cfg).await } else { HashMap::new() };
        let (screened, rejected) = self.screen_queue(ordered, &probes, &cfg).await;
        let mut screened = screened;
        screened.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then(b.0.open_timestamp.total_cmp(&a.0.open_timestamp))
                .then(b.0.volume.total_cmp(&a.0.volume))
        });

        // forward within the budget
        let cooldown_ok = {
            let last = self.st().last_fed_at;
            last <= 0.0 || (now() - last) / 60.0 >= cfg.cooldown_after_feed_minutes
        };
        let mut fed: HashSet<String> = HashSet::new();
        for (cand, score) in &screened {
            if !cooldown_ok || active >= cfg.max_concurrent_feed || fed.len() >= budget {
                break;
            }
            let last_fed = self.st().fed_mints.get(&cand.mint).copied().unwrap_or(0.0);
            if cfg.dedupe_recent_hours > 0.0 && now() - last_fed < cfg.dedupe_recent_hours * 3600.0 {
                continue;
            }
            let waited = now() - cand.first_discovered;
            if cfg.feed_candidate_ttl_seconds > 0.0 && waited > cfg.feed_candidate_ttl_seconds {
                let mut c = cand.clone();
                c.verdict = "dropped_stale".into();
                {
                    let mut st = self.st();
                    st.stats.total_dropped_stale += 1;
                    st.seen.remove(&c.mint);
                }
                self.event(
                    &c.mint,
                    "dropped_stale",
                    &format!("waited_{waited:.0}s"),
                    Some(&c),
                    *score,
                    json!({"candidate": c}),
                );
                continue;
            }
            let mut c = cand.clone();
            c.verdict = "fed".into();
            if !host.forward(c.clone()).await {
                c.verdict.clear();
                {
                    let mut st = self.st();
                    st.stats.total_fed_not_started += 1;
                    bump(&mut st.stats.fed_not_started_tally, "not_started");
                    st.seen.remove(&c.mint);
                    st.feed_retry_after.insert(c.mint.clone(), now() + cfg.feed_retry_seconds.max(30.0));
                }
                self.event(&c.mint, "fed_not_started", "not_started", Some(&c), *score, json!({"candidate": c}));
                continue;
            }
            {
                let mut st = self.st();
                st.fed_mints.insert(c.mint.clone(), now());
                st.stats.total_fed += 1;
                st.last_fed_at = now();
            }
            let reason = if !c.discovery_source.is_empty() {
                c.discovery_source.clone()
            } else if cfg.organic_screen_enabled {
                "organic_screen".into()
            } else {
                "gate_only".into()
            };
            self.event(&c.mint, "fed", &reason, Some(&c), *score, json!({"candidate": c}));
            tracing::info!(
                "[AutoFeed] FED  ${}  mint={}… src={} mcap=${:.0} liq=${:.0} holders={} vol1h=${:.0} swaps1h={} risk={score:.0}",
                c.symbol,
                short(&c.mint),
                c.discovery_source,
                c.market_cap,
                c.liquidity,
                c.holders,
                c.volume,
                c.swaps
            );
            fed.insert(c.mint);
            active += 1;
        }

        let t = now();
        let mut st = self.st();
        for (cand, _) in screened {
            if !fed.contains(&cand.mint) && !rejected.contains(&cand.mint) {
                st.pending.insert(cand);
            }
        }
        if st.seen.len() > 200 {
            st.seen.retain(|c| c.age_minutes(t) < 60.0);
        }
    }

    /// Probe the trade flow of the next unverified, non-deferred candidates.
    async fn probe_batch(
        &self,
        ordered: &[Candidate],
        cfg: &crate::config::AutofeedConfig,
    ) -> HashMap<String, Option<QualityVerdict>> {
        let limit = cfg.tape_quality_max_probes_per_tick.max(1) as usize;
        let batch: Vec<String> = {
            let t = now();
            let st = self.st();
            ordered
                .iter()
                .filter(|c| {
                    st.tape_retry_after.get(&c.mint).is_none_or(|u| *u <= t)
                        && st.tape_ok_until.get(&c.mint).is_none_or(|u| *u <= t)
                })
                .take(limit)
                .map(|c| c.mint.clone())
                .collect()
        };
        let recordings = self.recordings.clone();
        let probes = batch.iter().map(|m| {
            let recordings = recordings.clone();
            let qcfg = QualityConfig::default();
            async move {
                let db = recordings.as_ref();
                let v = tokio::time::timeout(PROBE_TIMEOUT, screen::quality::probe_with_db(m, &qcfg, db)).await.ok();
                (m.clone(), v)
            }
        });
        futures_util::future::join_all(probes).await.into_iter().collect()
    }

    /// Tape verdicts then the organic screen, in queue order.  Returns the
    /// screened candidates (with risk score) and the rejected mints.
    async fn screen_queue(
        &self,
        ordered: Vec<Candidate>,
        probes: &HashMap<String, Option<QualityVerdict>>,
        cfg: &crate::config::AutofeedConfig,
    ) -> (Vec<(Candidate, f64)>, HashSet<String>) {
        let mut screened = Vec::new();
        let mut rejected = HashSet::new();
        let mut fetches = 0usize;
        let pass_cache = cfg.tape_quality_pass_cache_seconds.max(0.0);
        for mut cand in ordered {
            if cfg.tape_quality_enabled {
                let (retry, ok_until) = {
                    let st = self.st();
                    (
                        st.tape_retry_after.get(&cand.mint).copied().unwrap_or(0.0),
                        st.tape_ok_until.get(&cand.mint).copied().unwrap_or(0.0),
                    )
                };
                if retry > now() {
                    continue;
                }
                if ok_until <= now() {
                    // the probe budget is spent: keep queue order, stop here
                    let Some(q) = probes.get(&cand.mint) else { break };
                    match q {
                        None => {
                            self.tape_unavailable(&cand, "probe_error", cfg);
                            continue;
                        }
                        Some(q) if q.verdict == "unavailable" => {
                            let key =
                                if q.reasons.is_empty() { "unavailable".to_string() } else { q.reasons.join(",") };
                            self.tape_unavailable(&cand, &key, cfg);
                            continue;
                        }
                        Some(q) if q.verdict == "reject" => {
                            // 2026-12-13: no_motion_* joins the sample-artifact
                            // family — a truncated burst sample has no span to
                            // judge continuity on.
                            let sample_only = q.reasons.iter().all(|r| {
                                r.starts_with("thin_tape")
                                    || r.starts_with("single_actor_tape")
                                    || r.starts_with("no_motion_")
                            }) && !q.reasons.is_empty();
                            if sample_only && cand.swaps >= SAMPLE_OVERRIDE_MIN_SWAPS {
                                tracing::info!(
                                    "[AutoFeed] TAPE SAMPLE OVERRIDE ${} mint={}… reasons={:?} (1h swaps={} vol=${:.0})",
                                    cand.symbol,
                                    short(&cand.mint),
                                    q.reasons,
                                    cand.swaps,
                                    cand.volume
                                );
                            } else {
                                cand.verdict = "rejected:tape".into();
                                rejected.insert(cand.mint.clone());
                                {
                                    let mut st = self.st();
                                    st.stats.total_rejected_tape += 1;
                                    for r in if q.reasons.is_empty() {
                                        vec!["unknown".to_string()]
                                    } else {
                                        q.reasons.clone()
                                    } {
                                        bump(&mut st.stats.tape_reject_tally, &r);
                                    }
                                    st.pending.remove(&cand.mint);
                                    st.tape_ok_until.remove(&cand.mint);
                                    st.tape_retry_after.remove(&cand.mint);
                                }
                                tracing::info!(
                                    "[AutoFeed] TAPE REJECT ${} mint={}… reasons={:?}",
                                    cand.symbol,
                                    short(&cand.mint),
                                    q.reasons
                                );
                                let reason = format!("tape:{}", q.reasons.join(","));
                                self.event(
                                    &cand.mint,
                                    "rejected",
                                    &reason,
                                    Some(&cand),
                                    0.0,
                                    json!({"candidate": cand, "tape_quality": q.metrics}),
                                );
                                continue;
                            }
                        }
                        Some(_) => {}
                    }
                    self.st().tape_ok_until.insert(cand.mint.clone(), now() + pass_cache);
                }
            }
            if !cfg.organic_screen_enabled {
                self.st().pending.remove(&cand.mint);
                screened.push((cand, 0.0));
                continue;
            }
            if fetches >= cfg.organic_screen_max_fetches_per_tick.max(1) as usize {
                break;
            }
            fetches += 1;
            let age_min = (cand.open_timestamp > 0.0).then(|| ((now() - cand.open_timestamp) / 60.0).max(0.0));
            let owners: HashSet<String> = cand.pool_owners.iter().cloned().collect();
            let timeout = Duration::from_secs_f64((cfg.organic_screen_max_fetches_per_tick as f64 * 40.0).max(90.0));
            let v =
                tokio::time::timeout(timeout, self.screen.screen(&cand.mint, &cand.creator, false, age_min, &owners))
                    .await
                    .ok();
            match v {
                Some(v) if v.verdict == "reject" => {
                    cand.verdict = "rejected:screen".into();
                    rejected.insert(cand.mint.clone());
                    {
                        let mut st = self.st();
                        st.stats.total_rejected_screen += 1;
                        for r in if v.reasons.is_empty() { vec!["unknown".to_string()] } else { v.reasons.clone() } {
                            bump(&mut st.stats.screen_reject_tally, r.split("_x").next().unwrap_or(&r));
                        }
                        st.pending.remove(&cand.mint);
                    }
                    tracing::info!(
                        "[AutoFeed] SCREEN REJECT ${} mint={}… score={:.0} reasons={:?}",
                        cand.symbol,
                        short(&cand.mint),
                        v.risk_score,
                        v.reasons
                    );
                    let vector =
                        json!({"candidate": cand, "screen": v.metrics, "source": v.source, "screen_params": v.params});
                    self.event(&cand.mint, "rejected", &v.reasons.join(","), Some(&cand), v.risk_score, vector);
                }
                Some(v) if v.verdict != "unavailable" => {
                    self.st().pending.remove(&cand.mint);
                    screened.push((cand, v.risk_score));
                }
                _ => {
                    // fail-closed: kept queued, never fed unscreened
                    let mut st = self.st();
                    st.stats.total_screen_unavailable += 1;
                    bump(&mut st.stats.screen_unavailable_tally, &cand.mint);
                    tracing::debug!(
                        "[AutoFeed] SCREEN UNAVAILABLE ${} mint={}… — kept queued",
                        cand.symbol,
                        short(&cand.mint)
                    );
                }
            }
        }
        (screened, rejected)
    }

    fn tape_unavailable(&self, cand: &Candidate, key: &str, cfg: &crate::config::AutofeedConfig) {
        let mut st = self.st();
        bump(&mut st.stats.tape_unavailable_tally, key);
        st.tape_retry_after.insert(cand.mint.clone(), now() + cfg.tape_quality_retry_seconds.max(0.0));
        tracing::info!("[AutoFeed] TAPE UNAVAILABLE ${} mint={}… reason={key}", cand.symbol, short(&cand.mint));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Mutex;

    use futures_util::future::BoxFuture;
    use serde_json::{Value, json};
    use store::FeedDb;

    use super::*;
    use crate::candidate::RugFacts;
    use crate::config::AutofeedConfig;

    struct FakeHost {
        accept: bool,
        fed: Mutex<Vec<String>>,
    }

    impl Host for FakeHost {
        fn active_sessions(&self) -> BoxFuture<'_, usize> {
            Box::pin(async { 0 })
        }
        fn forward(&self, c: Candidate) -> BoxFuture<'_, bool> {
            self.fed.lock().unwrap().push(c.mint);
            let ok = self.accept;
            Box::pin(async move { ok })
        }
    }

    fn row(i: usize, vol: f64) -> Ready {
        let t = (now() / 1000.0).floor() * 1000.0;
        let mint = format!("Mint{i:02}{}", "x".repeat(34));
        let pair = json!({"baseToken": {"address": mint, "symbol": format!("T{i}")}, "dexId": "pumpswap",
            "marketCap": 50_000.0, "liquidity": {"usd": 20_000.0}, "volume": {"h1": vol, "m5": 5_000.0},
            "txns": {"h1": {"buys": 400, "sells": 300}, "m5": {"buys": 50, "sells": 40}},
            "priceChange": {"h1": 10.0, "m5": 1.0}, "pairCreatedAt": (t - 3600.0) * 1000.0});
        let rug = RugFacts {
            total_holders: 800,
            creator: format!("dev{i}"),
            mint_authority: Value::Null,
            freeze_authority: Value::Null,
            authorities_present: true,
        };
        Ready { mint, pair, rug, gecko: json!({}), pool_owners: vec![], pumpfun_origin: Some(true) }
    }

    fn feed(dir: &tempfile::TempDir) -> std::sync::Arc<AutoFeed> {
        let db = FeedDb::new(dir.path().join("feed.db"));
        db.init().unwrap();
        let cfg = AutofeedConfig {
            tape_quality_enabled: false,
            organic_screen_enabled: false,
            auto_tune_enabled: false,
            max_feeds_per_tick: 2,
            ..Default::default()
        };
        AutoFeed::new(cfg, db, None)
    }

    #[tokio::test]
    async fn feeds_busiest_within_budget_then_cools_down() {
        let dir = tempfile::tempdir().unwrap();
        let af = feed(&dir);
        let host = FakeHost { accept: true, fed: Mutex::default() };
        let rows = vec![row(1, 30_000.0), row(2, 90_000.0), row(3, 60_000.0)];
        af.process_rows(rows.clone(), &host).await;
        let fed = host.fed.lock().unwrap().clone();
        assert_eq!(fed, vec![rows[1].mint.clone(), rows[2].mint.clone()]);
        // the third waits in the queue; the feed cooldown holds it this tick
        assert_eq!(af.st().pending.len(), 1);
        af.process_rows(Vec::new(), &host).await;
        assert_eq!(host.fed.lock().unwrap().len(), 2);
        let snap = af.snapshot();
        assert_eq!((snap["total_fed"].as_u64(), snap["pending_screen"].as_u64()), (Some(2), Some(1)));
    }

    #[tokio::test]
    async fn refused_spawn_is_released_with_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let af = feed(&dir);
        let host = FakeHost { accept: false, fed: Mutex::default() };
        af.process_rows(vec![row(1, 30_000.0)], &host).await;
        let st = af.st();
        assert_eq!(st.stats.total_fed_not_started, 1);
        assert!(st.feed_retry_after.values().all(|t| *t > now() + 100.0));
        assert!(st.seen.is_empty() && st.fed_mints.is_empty());
    }
}
