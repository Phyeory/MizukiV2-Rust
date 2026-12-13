//! Organic screen — on-chain holder/cluster forensics for autofeed
//! candidates: holder distribution, funding source, SOL-balance similarity,
//! wallet clustering / fresh wallets, launch-window co-buys.
//!
//! Raw holder rows come from RugCheck's public report (raw data only); every
//! fingerprint is computed here from those rows plus our own chain reads.
//! The feed treats `unavailable` as fail-closed: such a candidate stays
//! queued and is never fed unscreened.

mod data;
mod eval;

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value, json};
use store::{FeedDb, PROFILE_TTL_S, Profile};

pub use data::{augment_from_chain, first_funder, normalise_rugcheck, rugcheck_holders};
pub use eval::{EXCHANGE_FUNDER_TOKENS, Evaluation, Holder, ScreenConfig, evaluate_holders};

const RUGCHECK_HOLDER_LIMIT: usize = 20;
const AUGMENT_TOP_N: usize = 10;
const AUGMENT_TIMEOUT: Duration = Duration::from_secs(45);
const FAIL_STREAK_PAUSE_S: f64 = 60.0;

/// `verdict`: pass | reject | unavailable.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ScreenVerdict {
    pub mint: String,
    pub verdict: String,
    pub risk_score: f64,
    pub reasons: Vec<String>,
    pub metrics: Map<String, Value>,
    /// rugcheck | cache | reject_memory | disabled | none
    pub source: String,
    pub payload: Value,
    pub hard_reject: bool,
    pub params: Value,
}

#[derive(Default)]
struct Counters {
    last_error: String,
    fetches: u64,
    cache_hits: u64,
    verdicts: BTreeMap<String, u64>,
    reasons: BTreeMap<String, u64>,
    sources: BTreeMap<String, u64>,
    fail_streak: u32,
    skip_until: f64,
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// The holder-forensics screen with its verdict cache (`organic_profiles`)
/// and durable reject memory (`feed_events`).
pub struct OrganicScreen {
    cfg: Mutex<ScreenConfig>,
    feed: FeedDb,
    counters: Mutex<Counters>,
}

impl OrganicScreen {
    pub fn new(cfg: ScreenConfig, feed: FeedDb) -> Self {
        OrganicScreen { cfg: Mutex::new(cfg), feed, counters: Mutex::default() }
    }

    pub fn config(&self) -> ScreenConfig {
        self.cfg.lock().map(|c| c.clone()).unwrap_or_default()
    }

    /// Hot-swap the thresholds.
    pub fn set_config(&self, cfg: ScreenConfig) {
        if let Ok(mut c) = self.cfg.lock() {
            *c = cfg;
        }
    }

    fn count<R>(&self, f: impl FnOnce(&mut Counters) -> R) -> Option<R> {
        self.counters.lock().ok().map(|mut c| f(&mut c))
    }

    /// The thresholds that decide a verdict (cache and reject-memory key).
    pub fn cache_params(cfg: &ScreenConfig, token_age_minutes: Option<f64>) -> Value {
        json!({
            "max_top1_pct": cfg.max_top1_pct,
            "max_top10_pct": cfg.max_top10_pct,
            "dominant_cluster_supply": cfg.dominant_cluster_supply,
            "aged_dominant_cluster_supply": cfg.aged_dominant_cluster_supply,
            "max_dev_hold_pct": cfg.max_dev_hold_pct,
            "exclude_creator_holdings": cfg.exclude_creator_holdings,
            "max_insider_supply_pct": cfg.max_insider_supply_pct,
            "max_bundle_holder_share": cfg.max_bundle_holder_share,
            "young_bundle_max_age_hours": cfg.young_bundle_max_age_hours,
            "young_bundle_top10_max": cfg.young_bundle_top10_max,
            "young_bundle_min_holders": cfg.young_bundle_min_holders,
            "identical_min_holders": cfg.identical_min_holders,
            "identical_rel_tol": cfg.identical_rel_tol,
            "funder_cluster_min": cfg.funder_cluster_min,
            "funder_cluster_max_supply": cfg.funder_cluster_max_supply,
            "funding_burst_window_s": cfg.funding_burst_window_s,
            "funding_burst_min": cfg.funding_burst_min,
            "balance_cluster_min": cfg.balance_cluster_min,
            "balance_rel_tol": cfg.balance_rel_tol,
            "balance_max_sol": cfg.balance_max_sol,
            "launch_window_s": cfg.launch_window_s,
            "launch_bundle_min": cfg.launch_bundle_min,
            "launch_bundle_max_supply": cfg.launch_bundle_max_supply,
            "fresh_min_pct": cfg.fresh_min_pct,
            "fresh_min_count": cfg.fresh_min_count,
            "fresh_max_supply": cfg.fresh_max_supply,
            "aged_fresh_max_supply": cfg.aged_fresh_max_supply,
            "aged_fresh_min_count": cfg.aged_fresh_min_count,
            "union_cluster_window": cfg.union_cluster_window,
            "union_cluster_max_supply": cfg.union_cluster_max_supply,
            "aged_union_cluster_max_supply": cfg.aged_union_cluster_max_supply,
            "enforce_hard": cfg.enforce_hard,
            "enforce_score": cfg.enforce_score,
            "score_threshold": cfg.score_threshold,
            "aged": token_age_minutes.is_some_and(|a| a > cfg.aged_token_hours * 60.0),
        })
    }

    /// Screen one candidate.  `pool_owners` are LP/vault owners to exclude
    /// from the holder table.
    pub async fn screen(
        &self,
        mint: &str,
        creator: &str,
        force_refresh: bool,
        token_age_minutes: Option<f64>,
        pool_owners: &HashSet<String>,
    ) -> ScreenVerdict {
        let cfg = self.config();
        let base = ScreenVerdict {
            mint: mint.into(),
            verdict: "unavailable".into(),
            payload: json!({}),
            params: json!({}),
            ..Default::default()
        };
        if !cfg.enabled {
            return ScreenVerdict { verdict: "pass".into(), source: "disabled".into(), ..base };
        }
        let params = Self::cache_params(&cfg, token_age_minutes);
        if !force_refresh
            && cfg.enforce_hard
            && cfg.reject_memory_hours > 0.0
            && let Some(prior) =
                self.feed.recent_screen_reject(mint, now() - cfg.reject_memory_hours * 3600.0, Some(&params))
        {
            let age_h = ((now() - prior.ts) / 3600.0).max(0.0);
            let listed = if prior.reasons.is_empty() { "unknown".to_string() } else { prior.reasons.join(",") };
            let mut metrics = Map::new();
            metrics.insert("prior_reject_ts".into(), json!(prior.ts));
            metrics.insert("prior_reasons".into(), json!(prior.reasons));
            let v = ScreenVerdict {
                verdict: "reject".into(),
                risk_score: prior.risk_score,
                reasons: vec![format!("prior_screen_reject_{age_h:.0}h:{listed}")],
                metrics,
                source: "reject_memory".into(),
                hard_reject: true,
                params: params.clone(),
                ..base
            };
            return self.record(v);
        }
        if !force_refresh && let Some(p) = self.feed.load_profile(mint, PROFILE_TTL_S, Some(&params)) {
            self.count(|c| c.cache_hits += 1);
            return from_profile(p);
        }

        let mut holders = Vec::new();
        if self.count(|c| now() >= c.skip_until).unwrap_or(true) {
            let read = tokio::time::timeout(
                Duration::from_secs_f64(cfg.fetch_timeout_s + 10.0),
                rugcheck_holders(mint, creator, pool_owners, RUGCHECK_HOLDER_LIMIT),
            )
            .await;
            match read {
                Ok(rows) => holders = rows,
                Err(_) => {
                    self.count(|c| c.last_error = "holder index: TimeoutError".into());
                }
            }
            let got = !holders.is_empty();
            self.count(|c| {
                if got {
                    c.fetches += 1;
                    c.fail_streak = 0;
                } else {
                    c.fail_streak += 1;
                    if c.fail_streak >= 3 {
                        c.skip_until = now() + FAIL_STREAK_PAUSE_S;
                        tracing::info!(
                            "[OrganicScreen] holder index reads failing (streak {}) - skipping for 60 s",
                            c.fail_streak
                        );
                    }
                }
            });
        }
        if holders.is_empty() {
            self.count(|c| {
                if c.last_error.is_empty() {
                    c.last_error = "no holder rows".into();
                }
            });
            let reject = cfg.require_holder_data;
            let v = ScreenVerdict {
                verdict: (if reject { "reject" } else { "unavailable" }).into(),
                reasons: if reject { vec!["holder_data_unavailable".into()] } else { Vec::new() },
                source: "none".into(),
                params: params.clone(),
                ..base
            };
            return self.record(v);
        }
        let holders =
            match tokio::time::timeout(AUGMENT_TIMEOUT, augment_from_chain(holders.clone(), AUGMENT_TOP_N)).await {
                Ok(h) => h,
                Err(_) => holders,
            };
        let report = sources::rugcheck::report(mint, false).await;
        let total_holders = report.as_ref().map_or(0, |r| sources::f(&r["totalHolders"]) as i64);
        let mut ev = evaluate_holders(&holders, creator, &cfg, token_age_minutes, total_holders);
        if let Some(r) = &report {
            ev.metrics.insert("total_holders".into(), json!(total_holders));
            ev.metrics.insert("mint_authority".into(), r["mintAuthority"].clone());
            ev.metrics.insert("freeze_authority".into(), r["freezeAuthority"].clone());
            let c = sources::s(&r["creator"]);
            ev.metrics.insert("creator".into(), json!(if c.is_empty() { creator.to_string() } else { c }));
        }
        let shown: Vec<&Holder> = holders.iter().take(20).collect();
        let v = ScreenVerdict {
            verdict: ev.verdict.into(),
            risk_score: ev.score,
            hard_reject: !ev.reasons.is_empty(),
            reasons: ev.reasons,
            metrics: ev.metrics,
            source: "rugcheck".into(),
            payload: json!({ "holders": shown }),
            params,
            ..base
        };
        self.record(v)
    }

    /// Tally and persist the verdict as the mint's profile.
    fn record(&self, v: ScreenVerdict) -> ScreenVerdict {
        self.count(|c| {
            *c.verdicts.entry(v.verdict.clone()).or_default() += 1;
            let src = if v.source.is_empty() { "none" } else { &v.source };
            *c.sources.entry(src.to_string()).or_default() += 1;
            for r in &v.reasons {
                let key = r.split("_x").next().unwrap_or(r);
                *c.reasons.entry(key.to_string()).or_default() += 1;
            }
        });
        // Python parity (organic_screen._record): the persisted profile
        // params are `_cache_params()` with NO token age, so `aged` is
        // always false on disk — aged (>24 h) tokens therefore never hit
        // the cache (lookup uses the real age).  This is a Python bug
        // replicated deliberately for strict functional parity; the
        // verdict's own `params` (real age) still ride the returned value
        // and the feed_events reject-memory fingerprint.  Always
        // recompute from the live config, as Python's `_record` does.
        let profile = Profile {
            mint: v.mint.clone(),
            fetched_at: now(),
            source: v.source.clone(),
            verdict: v.verdict.clone(),
            risk_score: v.risk_score,
            reasons: json!(v.reasons),
            metrics: Value::Object(v.metrics.clone()),
            payload: v.payload.clone(),
            params: Self::cache_params(&self.config(), None),
        };
        if let Err(e) = self.feed.record_profile(&profile) {
            tracing::debug!("[OrganicScreen] profile write failed: {e}");
        }
        v
    }

    pub fn snapshot(&self) -> Value {
        let cfg = self.config();
        let c = self.counters.lock();
        let (fetches, hits, err, verdicts, reasons, sources) = match &c {
            Ok(c) => {
                (c.fetches, c.cache_hits, c.last_error.clone(), json!(c.verdicts), json!(c.reasons), json!(c.sources))
            }
            Err(_) => (0, 0, String::new(), json!({}), json!({}), json!({})),
        };
        json!({
            "enabled": cfg.enabled,
            "enforce_hard": cfg.enforce_hard,
            "enforce_score": cfg.enforce_score,
            "score_threshold": cfg.score_threshold,
            "require_holder_data": cfg.require_holder_data,
            "max_fetches_per_tick": cfg.max_fetches_per_tick,
            "max_top1_pct": cfg.max_top1_pct,
            "max_top10_pct": cfg.max_top10_pct,
            "dominant_cluster_supply": cfg.dominant_cluster_supply,
            "fresh_max_supply": cfg.fresh_max_supply,
            "launch_bundle_max_supply": cfg.launch_bundle_max_supply,
            "funder_cluster_max_supply": cfg.funder_cluster_max_supply,
            "union_cluster_window": cfg.union_cluster_window,
            "union_cluster_max_supply": cfg.union_cluster_max_supply,
            "aged_union_cluster_max_supply": cfg.aged_union_cluster_max_supply,
            "fetches": fetches,
            "cache_hits": hits,
            "last_error": err,
            "verdict_tally": verdicts,
            "reason_tally": reasons,
            "source_tally": sources,
            "allow_gmgn_fallback": cfg.allow_gmgn_fallback,
            "feed_store": self.feed.stats(),
        })
    }
}

fn from_profile(p: Profile) -> ScreenVerdict {
    let reasons: Vec<String> = serde_json::from_value(p.reasons).unwrap_or_default();
    let verdict = if p.verdict.is_empty() { "unavailable".to_string() } else { p.verdict };
    ScreenVerdict {
        hard_reject: !reasons.is_empty() && verdict == "reject",
        mint: p.mint,
        verdict,
        risk_score: p.risk_score,
        reasons,
        metrics: p.metrics.as_object().cloned().unwrap_or_default(),
        source: "cache".into(),
        payload: json!({}),
        params: p.params,
    }
}
