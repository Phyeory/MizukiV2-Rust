//! Autofeed settings (hot-swappable through the API).  Frozen policy values
//! are the defaults.  Settings of the retired third-party trending discovery are gone;
//! an old settings payload carrying them still loads (unknown keys are
//! ignored).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use screen::ScreenConfig;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutofeedConfig {
    pub enabled: bool,
    pub poll_seconds: f64,
    pub min_mcap_usd: f64,
    pub max_mcap_usd: f64,
    pub min_liquidity_usd: f64,
    pub min_holders: i64,
    /// 1 h active-flow floors (2026-12-17 tradeability restore): the
    /// fresh-only pulse requires $25k / 300 swaps again; the 12-13
    /// existence floors let mature low-flow tokens dominate the feed. The
    /// tape probe's continuity test stays on as an additional quality check.
    pub min_volume_usd: f64,
    pub min_swaps: i64,
    /// Current-activity (5 m) floors; 0 derives them from the 1 h floors.
    /// Defaults are absolute motion floors (150/8), not the derived pace.
    pub min_live_volume_5m_usd: f64,
    pub min_live_swaps_5m: i64,
    pub min_migrated_age_minutes: f64,
    /// 2-hour freshness cap (2026-12-17): the V2 engine trades the volatile
    /// post-migration phase; older tapes are finished movers.  0 = no cap.
    pub max_migrated_age_minutes: f64,
    pub max_price_change_1h_pct: Option<f64>,
    pub max_price_change_5m_pct: Option<f64>,
    pub require_renounced_mint: bool,
    pub require_renounced_freeze: bool,
    pub max_concurrent_feed: i64,
    pub max_feeds_per_tick: i64,
    pub feed_candidate_ttl_seconds: f64,
    pub cooldown_after_feed_minutes: f64,
    /// Comma-separated manual exclusions.
    pub exclude_mints: String,
    pub auto_tune_enabled: bool,
    pub auto_tune_refresh_seconds: f64,
    pub auto_tune_mcap_grad_discount: f64,
    pub organic_screen_enabled: bool,
    pub organic_screen_enforce_hard: bool,
    pub organic_screen_enforce_score: bool,
    pub organic_screen_score_threshold: f64,
    pub organic_screen_require_data: bool,
    pub organic_screen_max_fetches_per_tick: i64,
    pub organic_screen_max_dev_hold_pct: f64,
    pub organic_screen_exclude_creator: bool,
    pub organic_screen_max_insider_supply_pct: f64,
    pub organic_screen_max_bundle_holder_share: f64,
    pub organic_screen_reject_memory_hours: f64,
    pub dedupe_recent_hours: f64,
    /// Live sessions stop below max(absolute floor, entry mcap × this).
    pub mcap_floor_frac: f64,
    pub tape_quality_enabled: bool,
    pub tape_quality_max_probes_per_tick: i64,
    pub tape_quality_retry_seconds: f64,
    pub tape_quality_pass_cache_seconds: f64,
    pub pulse_discovery_enabled: bool,
    pub pulse_poll_seconds: f64,
    pub pulse_refresh_seconds: f64,
    pub pulse_watch_hours: f64,
    pub pulse_max_watch: i64,
    /// Persist the watch buffer to `data/pulse_watch.json` (throttled) and
    /// restore it on start, so a restart loses no queued candidates.
    pub pulse_watch_persist: bool,
    pub pulse_watch_persist_seconds: f64,
    pub pulse_new_pool_pages: i64,
    pub pulse_backfill_enabled: bool,
    pub pulse_backfill_poll_seconds: f64,
    pub pulse_backfill_max_age_hours: f64,
    pub pulse_max_token_age_hours: f64,
    pub pulse_min_unique_traders_1h: i64,
    pub pulse_direct_pool_min_age_hours: f64,
    pub feed_retry_seconds: f64,
    pub migration_discovery_enabled: bool,
    // ── Legacy GMGN-era fields: kept for snapshot schema compatibility
    // (inert; the pulse discovery replaced them).  Python still reports
    // them in `snapshot()` and accepts them in config merges.
    #[serde(default = "default_interval")]
    pub interval: String,
    #[serde(default = "default_platforms")]
    pub platforms: String,
    #[serde(default = "default_true")]
    pub require_migration_exchange: bool,
    #[serde(default = "default_migration_exchanges")]
    pub migration_exchanges: String,
    #[serde(default)]
    pub spike_ratio_max: f64,
    #[serde(default = "default_order_by")]
    pub order_by: String,
    #[serde(default)]
    pub live_min_volume_usd: f64,
    #[serde(default)]
    pub live_min_swaps: i64,
    pub max_top10_holder_rate: Option<f64>,
    pub max_rug_ratio: Option<f64>,
    pub max_bundler_rate: Option<f64>,
    pub max_insider_rate: Option<f64>,
    pub max_rat_trader_rate: Option<f64>,
    pub max_entrapment_ratio: Option<f64>,
    pub max_bot_degen_rate: Option<f64>,
    pub max_dev_team_hold_rate: Option<f64>,
    pub max_top70_sniper_hold_rate: Option<f64>,
    pub max_twitter_create_token_count: Option<i64>,
    #[serde(default)]
    pub reject_cto_flag: bool,
    pub max_buy_sell_tax_pct: Option<f64>,
    #[serde(default)]
    pub reject_wash_trading: bool,
    #[serde(default)]
    pub reject_honeypot: bool,
    #[serde(default)]
    pub require_has_social: bool,
    #[serde(default)]
    pub max_created_age: String,
    #[serde(default)]
    pub min_smart_degen_count: i64,
}

fn default_interval() -> String {
    "1h".into()
}
fn default_platforms() -> String {
    "Pump.fun".into()
}
fn default_true() -> bool {
    true
}
fn default_migration_exchanges() -> String {
    "pump_amm".into()
}
fn default_order_by() -> String {
    "volume".into()
}

impl Default for AutofeedConfig {
    fn default() -> Self {
        AutofeedConfig {
            enabled: false,
            poll_seconds: 30.0,
            min_mcap_usd: 20_000.0,
            max_mcap_usd: 10_000_000.0,
            min_liquidity_usd: 5_000.0,
            min_holders: 150,
            min_volume_usd: 25_000.0,
            min_swaps: 300,
            min_live_volume_5m_usd: 150.0,
            min_live_swaps_5m: 8,
            min_migrated_age_minutes: 2.0,
            max_migrated_age_minutes: 120.0,
            max_price_change_1h_pct: Some(300.0),
            max_price_change_5m_pct: Some(25.0),
            require_renounced_mint: true,
            require_renounced_freeze: true,
            max_concurrent_feed: 20,
            max_feeds_per_tick: 4,
            feed_candidate_ttl_seconds: 900.0,
            cooldown_after_feed_minutes: 1.0,
            exclude_mints: String::new(),
            auto_tune_enabled: true,
            auto_tune_refresh_seconds: 300.0,
            auto_tune_mcap_grad_discount: 0.0,
            organic_screen_enabled: true,
            organic_screen_enforce_hard: true,
            organic_screen_enforce_score: false,
            organic_screen_score_threshold: 70.0,
            organic_screen_require_data: false,
            organic_screen_max_fetches_per_tick: 3,
            organic_screen_max_dev_hold_pct: 0.12,
            organic_screen_exclude_creator: true,
            organic_screen_max_insider_supply_pct: 0.10,
            organic_screen_max_bundle_holder_share: 0.80,
            organic_screen_reject_memory_hours: 24.0,
            dedupe_recent_hours: 6.0,
            mcap_floor_frac: 0.15,
            tape_quality_enabled: true,
            tape_quality_max_probes_per_tick: 6,
            tape_quality_retry_seconds: 90.0,
            tape_quality_pass_cache_seconds: 300.0,
            pulse_discovery_enabled: true,
            pulse_poll_seconds: 30.0,
            pulse_refresh_seconds: 60.0,
            pulse_watch_hours: 2.0,
            pulse_max_watch: 300,
            pulse_watch_persist: true,
            pulse_watch_persist_seconds: 30.0,
            pulse_new_pool_pages: 2,
            pulse_backfill_enabled: true,
            pulse_backfill_poll_seconds: 30.0,
            pulse_backfill_max_age_hours: 2.0,
            pulse_max_token_age_hours: 2.0,
            pulse_min_unique_traders_1h: 12,
            pulse_direct_pool_min_age_hours: 6.0,
            feed_retry_seconds: 180.0,
            migration_discovery_enabled: true,
            interval: default_interval(),
            platforms: default_platforms(),
            require_migration_exchange: true,
            migration_exchanges: default_migration_exchanges(),
            spike_ratio_max: 3.0,
            order_by: default_order_by(),
            live_min_volume_usd: 1_000.0,
            live_min_swaps: 75,
            max_top10_holder_rate: None,
            max_rug_ratio: None,
            max_bundler_rate: None,
            max_insider_rate: None,
            max_rat_trader_rate: None,
            max_entrapment_ratio: None,
            max_bot_degen_rate: None,
            max_dev_team_hold_rate: None,
            max_top70_sniper_hold_rate: None,
            max_twitter_create_token_count: None,
            reject_cto_flag: false,
            max_buy_sell_tax_pct: None,
            reject_wash_trading: true,
            reject_honeypot: true,
            require_has_social: false,
            max_created_age: String::new(),
            min_smart_degen_count: 0,
        }
    }
}

impl AutofeedConfig {
    /// The organic-screen settings this config implies.
    pub fn screen(&self) -> ScreenConfig {
        ScreenConfig {
            enabled: self.organic_screen_enabled,
            enforce_hard: self.organic_screen_enforce_hard,
            enforce_score: self.organic_screen_enforce_score,
            score_threshold: self.organic_screen_score_threshold,
            require_holder_data: self.organic_screen_require_data,
            max_fetches_per_tick: self.organic_screen_max_fetches_per_tick.max(0) as usize,
            max_dev_hold_pct: self.organic_screen_max_dev_hold_pct,
            exclude_creator_holdings: self.organic_screen_exclude_creator,
            max_insider_supply_pct: self.organic_screen_max_insider_supply_pct,
            max_bundle_holder_share: self.organic_screen_max_bundle_holder_share,
            reject_memory_hours: self.organic_screen_reject_memory_hours,
            ..ScreenConfig::default()
        }
    }

    /// Lower-cased manual exclusions.
    pub fn excluded(&self) -> std::collections::HashSet<String> {
        self.exclude_mints.split(',').map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()).collect()
    }

    /// Apply a partial update (null values and unknown keys are ignored);
    /// returns the keys that changed, or an error if a value has the wrong
    /// type.
    pub fn merge(&mut self, partial: &Map<String, Value>) -> Result<Vec<String>, serde_json::Error> {
        let mut cur = match serde_json::to_value(&*self)? {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let mut changed = Vec::new();
        for (k, v) in partial {
            if v.is_null() {
                continue;
            }
            if let Some(old) = cur.get_mut(k)
                && old != v
            {
                *old = v.clone();
                changed.push(k.clone());
            }
        }
        if !changed.is_empty() {
            *self = serde_json::from_value(Value::Object(cur))?;
        }
        Ok(changed)
    }
}
