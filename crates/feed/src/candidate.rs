//! Candidates and the market-shaped pulse gates (pure over a DexScreener
//! pair, the watch entry's facts and the config).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sources::{f, s};

use crate::config::AutofeedConfig;
use crate::tune::{Gates, live_flow_floor_5m};

pub const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";

/// One token that passed discovery, as forwarded to the session spawner.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Candidate {
    pub mint: String,
    pub name: String,
    pub symbol: String,
    pub market_cap: f64,
    pub liquidity: f64,
    /// Total holder count (RugCheck).
    pub holders: i64,
    /// 1 h swaps / USD volume.
    pub swaps: i64,
    pub volume: f64,
    pub volume_5m: f64,
    pub swaps_5m: i64,
    pub price_change_1h: f64,
    pub price_change_5m: f64,
    pub price_change_1m: f64,
    pub top10_pct: f64,
    pub rug_ratio: f64,
    pub bundler_rate: f64,
    pub insider_rate: f64,
    pub rat_trader_rate: f64,
    pub entrapment_ratio: f64,
    pub bot_degen_rate: f64,
    #[serde(default)]
    pub is_wash_trading: bool,
    #[serde(default)]
    pub is_honeypot: bool,
    pub sniper_count: i64,
    pub top70_sniper_hold_rate: f64,
    pub dev_team_hold_rate: f64,
    #[serde(default)]
    pub cto_flag: bool,
    pub twitter_create_token_count: i64,
    pub twitter_del_post_token_count: i64,
    pub twitter_rename_count: i64,
    pub dup_count: i64,
    pub buy_tax: f64,
    pub sell_tax: f64,
    #[serde(default)]
    pub is_open_source: Option<bool>,
    pub history_highest_market_cap: f64,
    pub renounced_mint: bool,
    pub renounced_freeze: bool,
    pub smart_degen_count: i64,
    pub renowned_count: i64,
    pub creator_token_status: String,
    pub launchpad_platform: String,
    pub exchange: String,
    pub creation_timestamp: f64,
    pub open_timestamp: f64,
    pub twitter: String,
    pub telegram: String,
    pub website: String,
    /// Dev wallet (holder forensics / blacklist).
    pub creator: String,
    /// The mint's pool addresses (kept out of the holder table).
    pub pool_owners: Vec<String>,
    pub reason: String,
    pub discovery_source: String,
    pub verdict: String,
    pub live_metrics: Value,
    pub first_seen: f64,
    pub first_discovered: f64,
}

impl Candidate {
    pub fn age_minutes(&self, now: f64) -> f64 {
        (now - self.first_seen) / 60.0
    }
}

/// Raw chain facts from the RugCheck report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RugFacts {
    pub total_holders: i64,
    pub creator: String,
    pub mint_authority: Value,
    pub freeze_authority: Value,
    /// Both authority keys were present in the RugCheck report.  Python
    /// treats a missing key as a shape failure (`shape_missing:authorities`)
    /// and never as "renounced"; serde's missing-key `Value::Null` would
    /// otherwise be indistinguishable from an explicit `null` (revoked).
    #[serde(default)]
    pub authorities_present: bool,
}

impl RugFacts {
    pub fn from_report(r: &Value) -> RugFacts {
        RugFacts {
            total_holders: f(&r["totalHolders"]) as i64,
            creator: s(&r["creator"]),
            mint_authority: r["mintAuthority"].clone(),
            freeze_authority: r["freezeAuthority"].clone(),
            authorities_present: r.get("mintAuthority").is_some() && r.get("freezeAuthority").is_some(),
        }
    }

    /// Facts built without a report (tests): authorities count as present
    /// only when explicitly set by the caller.
    pub fn manual(total_holders: i64, creator: &str, mint_authority: Value, freeze_authority: Value) -> RugFacts {
        RugFacts { total_holders, creator: creator.to_string(), mint_authority, freeze_authority, authorities_present: true }
    }
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// A required number: JSON number or numeric string.
fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn count(v: &Value) -> i64 {
    f(&v["buys"]) as i64 + f(&v["sells"]) as i64
}

/// The market numbers the gates read from a DexScreener pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PairStats {
    pub mcap: f64,
    pub liq: f64,
    pub vol_1h: f64,
    pub swaps_1h: i64,
    pub chg_1h: f64,
    pub chg_5m: f64,
    pub vol_5m: f64,
    pub swaps_5m: i64,
    /// Seconds (0 when absent).
    pub created_at: f64,
}

impl PairStats {
    /// `None` when a required field is missing or malformed.
    pub fn parse(pair: &Value) -> Option<PairStats> {
        let t5 = &pair["txns"]["m5"];
        if pair["volume"]["m5"].is_null() || !t5.is_object() {
            return None;
        }
        Some(PairStats {
            mcap: f(&pair["marketCap"]),
            liq: f(&pair["liquidity"]["usd"]),
            vol_1h: f(&pair["volume"]["h1"]),
            swaps_1h: count(&pair["txns"]["h1"]),
            chg_1h: num(&pair["priceChange"]["h1"])?,
            chg_5m: num(&pair["priceChange"]["m5"])?,
            vol_5m: num(&pair["volume"]["m5"])?,
            swaps_5m: count(t5),
            created_at: f(&pair["pairCreatedAt"]) / 1000.0,
        })
    }
}

/// What the gates know about a watched pool besides its pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WatchFacts {
    pub created_at: f64,
    pub pumpfun_origin: Option<bool>,
    pub unique_traders_1h: i64,
}

fn over(limit: Option<f64>, v: f64) -> bool {
    limit.is_some_and(|l| l > 0.0 && v > l)
}

/// Why a watched pool cannot be fed yet (empty: ready).
pub fn gate_reasons(pair: &Value, w: &WatchFacts, cf: &AutofeedConfig, eff: &Gates, now: f64) -> Vec<String> {
    let Some(p) = PairStats::parse(pair) else { return vec!["pair_shape".into()] };
    let mut r = Vec::new();
    if p.mcap < eff.min_mcap_usd {
        r.push(format!("mcap {:.0}", p.mcap));
    }
    if p.mcap > cf.max_mcap_usd {
        r.push(format!("mcap_high {:.0}", p.mcap));
    }
    if p.liq < eff.min_liquidity_usd {
        r.push(format!("liq {:.0}", p.liq));
    }
    if p.vol_1h < eff.min_volume_usd {
        r.push(format!("vol {:.0}", p.vol_1h));
    }
    if p.swaps_1h < eff.min_swaps {
        r.push(format!("swaps {}", p.swaps_1h));
    }
    let (min_vol5, min_swaps5) = live_flow_floor_5m(eff, cf);
    if p.vol_5m < min_vol5 {
        r.push(format!("vol5m {:.0}", p.vol_5m));
    }
    if p.swaps_5m < min_swaps5 {
        r.push(format!("swaps5m {}", p.swaps_5m));
    }
    let age_min = if w.created_at > 0.0 { (now - w.created_at) / 60.0 } else { -1.0 };
    if age_min >= 0.0 {
        if cf.min_migrated_age_minutes > 0.0 && age_min < cf.min_migrated_age_minutes {
            r.push(format!("age {age_min:.1}m"));
        }
        if cf.max_migrated_age_minutes > 0.0 && age_min > cf.max_migrated_age_minutes {
            r.push(format!("age_old {:.1}h", age_min / 60.0));
        }
        if cf.pulse_max_token_age_hours > 0.0 && age_min > cf.pulse_max_token_age_hours * 60.0 {
            r.push(format!("age_cap {:.0}h", age_min / 60.0));
        }
    }
    if over(cf.max_price_change_1h_pct, p.chg_1h) {
        r.push(format!("chg1h {:.0}%", p.chg_1h));
    }
    if over(cf.max_price_change_5m_pct, p.chg_5m) {
        r.push(format!("chg5m {:.0}%", p.chg_5m));
    }
    let ut = w.unique_traders_1h;
    if cf.pulse_min_unique_traders_1h > 0 && ut > 0 && ut < cf.pulse_min_unique_traders_1h {
        r.push(format!("viewers {ut}"));
    }
    if w.pumpfun_origin == Some(false)
        && cf.pulse_direct_pool_min_age_hours > 0.0
        && age_min < cf.pulse_direct_pool_min_age_hours * 60.0
    {
        r.push(format!("direct_young {:.1}h", age_min / 60.0));
    }
    r
}

/// A watch entry that is ready to become a candidate.
#[derive(Debug, Clone)]
pub struct Ready {
    pub mint: String,
    pub pair: Value,
    pub rug: RugFacts,
    pub gecko: Value,
    pub pool_owners: Vec<String>,
    pub pumpfun_origin: Option<bool>,
}

/// Build a candidate (DexScreener + RugCheck facts only), or the reject
/// reason.
pub fn to_candidate(raw: &Ready, cf: &AutofeedConfig, eff: &Gates, now: f64) -> Result<Candidate, String> {
    let base = &raw.pair["baseToken"];
    let mint = {
        let m = s(&base["address"]).trim().to_string();
        if m.is_empty() { raw.mint.trim().to_string() } else { m }
    };
    if mint.len() < 32 || mint.len() > 44 {
        return Err("bad_mint".into());
    }
    if cf.excluded().contains(&mint.to_lowercase()) {
        return Err("excluded".into());
    }
    let p = PairStats::parse(&raw.pair).ok_or_else(|| {
        let pc = &raw.pair["priceChange"];
        let chg_ok = num(&pc["h1"]).is_some() && num(&pc["m5"]).is_some();
        let m5_present = !raw.pair["volume"]["m5"].is_null() && raw.pair["txns"]["m5"].is_object();
        (if chg_ok && !m5_present { "shape_missing:volume_5m" } else { "shape_missing" }).to_string()
    })?;
    if p.created_at <= 0.0 {
        return Err("shape_missing:pairCreatedAt".into());
    }
    let reject = |r: &str| Err(r.to_string());
    if p.mcap < eff.min_mcap_usd || p.mcap > cf.max_mcap_usd {
        return reject("mcap_window");
    }
    if p.liq < eff.min_liquidity_usd {
        return reject("min_liquidity_usd");
    }
    if p.vol_1h < eff.min_volume_usd {
        return reject("min_volume_usd");
    }
    if p.swaps_1h < eff.min_swaps {
        return reject("min_swaps");
    }
    let (min_vol5, min_swaps5) = live_flow_floor_5m(eff, cf);
    if p.vol_5m < min_vol5 {
        return reject("min_volume_5m");
    }
    if p.swaps_5m < min_swaps5 {
        return reject("min_swaps_5m");
    }
    let age_min = (now - p.created_at) / 60.0;
    if cf.min_migrated_age_minutes > 0.0 && age_min < cf.min_migrated_age_minutes {
        return reject("too_fresh");
    }
    if cf.max_migrated_age_minutes > 0.0 && age_min > cf.max_migrated_age_minutes {
        return reject("too_old");
    }
    if cf.pulse_max_token_age_hours > 0.0 && age_min > cf.pulse_max_token_age_hours * 60.0 {
        return reject("bad_created_at");
    }
    if raw.pumpfun_origin == Some(false)
        && cf.pulse_direct_pool_min_age_hours > 0.0
        && age_min < cf.pulse_direct_pool_min_age_hours * 60.0
    {
        return reject("direct_pool_too_young");
    }
    if over(cf.max_price_change_1h_pct, p.chg_1h) {
        return reject("already_pumped");
    }
    if over(cf.max_price_change_5m_pct, p.chg_5m) {
        return reject("already_pumping_5m");
    }
    let ut = f(&raw.gecko["unique_traders_1h"]) as i64;
    if cf.pulse_min_unique_traders_1h > 0 && ut > 0 && ut < cf.pulse_min_unique_traders_1h {
        return reject("min_viewers");
    }
    let holders = raw.rug.total_holders;
    if cf.min_holders > 0 && holders > 0 && holders < cf.min_holders {
        return reject("min_holders");
    }
    // Renounced authorities: RugCheck returns the chain truth (null =
    // revoked).  Missing keys = shape failure, never a silent pass.
    // (`authorities_present` is true for facts built from an actual
    // report; default-constructed test facts carry it as set.)
    if !raw.rug.authorities_present {
        return reject("shape_missing:authorities");
    }
    let (mint_auth, freeze_auth) = (truthy(&raw.rug.mint_authority), truthy(&raw.rug.freeze_authority));
    if cf.require_renounced_mint && mint_auth {
        return reject("not_renounced_mint");
    }
    if cf.require_renounced_freeze && freeze_auth {
        return reject("not_renounced_freeze");
    }
    let dex = s(&raw.pair["dexId"]);
    let gecko_src = s(&raw.gecko["source"]);
    Ok(Candidate {
        mint,
        name: s(&base["name"]).trim().to_string(),
        symbol: s(&base["symbol"]).trim().to_string(),
        market_cap: p.mcap,
        liquidity: p.liq,
        holders,
        swaps: p.swaps_1h,
        volume: p.vol_1h,
        volume_5m: p.vol_5m,
        swaps_5m: p.swaps_5m,
        price_change_1h: p.chg_1h,
        price_change_5m: p.chg_5m,
        price_change_1m: 0.0,
        top10_pct: 0.0,
        rug_ratio: 0.0,
        bundler_rate: 0.0,
        insider_rate: 0.0,
        rat_trader_rate: 0.0,
        entrapment_ratio: 0.0,
        bot_degen_rate: 0.0,
        is_wash_trading: false,
        is_honeypot: false,
        sniper_count: 0,
        top70_sniper_hold_rate: 0.0,
        dev_team_hold_rate: 0.0,
        cto_flag: false,
        twitter_create_token_count: 0,
        twitter_del_post_token_count: 0,
        twitter_rename_count: 0,
        dup_count: 0,
        buy_tax: 0.0,
        sell_tax: 0.0,
        is_open_source: None,
        history_highest_market_cap: 0.0,
        renounced_mint: !mint_auth,
        renounced_freeze: !freeze_auth,
        smart_degen_count: 0,
        renowned_count: 0,
        creator_token_status: String::new(),
        launchpad_platform: String::new(),
        exchange: "pump_amm".into(),
        creation_timestamp: p.created_at,
        open_timestamp: p.created_at,
        twitter: String::new(),
        telegram: String::new(),
        website: String::new(),
        creator: raw.rug.creator.clone(),
        pool_owners: raw.pool_owners.clone(),
        reason: format!("pulse_{}", if dex.is_empty() { "pumpswap" } else { &dex }),
        discovery_source: format!("pulse_{}", if gecko_src.is_empty() { "new_pool" } else { &gecko_src }),
        verdict: String::new(),
        live_metrics: raw.gecko.clone(),
        first_seen: now,
        first_discovered: now,
    })
}

/// Best PumpSwap pair: WSOL-quoted first, then deepest USD liquidity.
pub fn best_pumpswap(pairs: &[Value]) -> Option<&Value> {
    let mut best: Option<(&Value, (bool, f64))> = None;
    for p in pairs.iter().filter(|p| s(&p["dexId"]).to_lowercase() == "pumpswap") {
        let key = (p["quoteToken"]["address"] == WSOL_MINT, f(&p["liquidity"]["usd"]));
        if best.as_ref().is_none_or(|(_, k)| key.0 & !k.0 || (key.0 == k.0 && key.1 > k.1)) {
            best = Some((p, key));
        }
    }
    best.map(|(p, _)| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pair(now: f64) -> Value {
        json!({"baseToken": {"address": "Tok1aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaapump", "name": "Tok", "symbol": "TOK"},
               "dexId": "pumpswap", "marketCap": 50_000.0, "liquidity": {"usd": 20_000.0},
               "volume": {"h1": 40_000.0, "m5": 4_000.0}, "txns": {"h1": {"buys": 300, "sells": 200}, "m5": {"buys": 40, "sells": 30}},
               "priceChange": {"h1": 20.0, "m5": 3.0}, "pairCreatedAt": (now - 3600.0) * 1000.0})
    }

    #[test]
    fn ready_pool_becomes_candidate() {
        let now = 1_796_000_000.0;
        let cf = AutofeedConfig::default();
        let eff = Gates::user(&cf);
        let w = WatchFacts { created_at: now - 3600.0, pumpfun_origin: Some(true), unique_traders_1h: 100 };
        assert!(gate_reasons(&pair(now), &w, &cf, &eff, now).is_empty());
        let rug = RugFacts {
            total_holders: 900,
            creator: "dev".into(),
            mint_authority: Value::Null,
            freeze_authority: Value::Null,
            authorities_present: true,
        };
        let ready = Ready {
            mint: String::new(),
            pair: pair(now),
            rug,
            gecko: json!({"source": "gecko_new_pool"}),
            pool_owners: vec![],
            pumpfun_origin: Some(true),
        };
        let c = to_candidate(&ready, &cf, &eff, now).unwrap_or_default();
        assert_eq!(
            (c.swaps, c.swaps_5m, c.holders, c.discovery_source.as_str()),
            (500, 70, 900, "pulse_gecko_new_pool")
        );
        let direct = WatchFacts { pumpfun_origin: Some(false), ..w };
        assert_eq!(gate_reasons(&pair(now), &direct, &cf, &eff, now), vec!["direct_young 1.0h".to_string()]);
        let minted = Ready { rug: RugFacts { mint_authority: json!("Auth"), ..ready.rug.clone() }, ..ready };
        assert_eq!(to_candidate(&minted, &cf, &eff, now), Err("not_renounced_mint".into()));
    }

    #[test]
    fn defaults_require_fresh_active_tokens() {
        // 2026-12-17 tradeability defaults: fresh pool + active flow.
        let cf = AutofeedConfig::default();
        assert!(cf.min_volume_usd >= 25_000.0);
        assert!(cf.min_swaps >= 300);
        assert!(cf.pulse_max_token_age_hours > 0.0 && cf.pulse_max_token_age_hours <= 2.0);
        assert!(cf.max_migrated_age_minutes > 0.0 && cf.max_migrated_age_minutes <= 120.0);
        assert!(cf.pulse_backfill_max_age_hours > 0.0 && cf.pulse_backfill_max_age_hours <= 2.0);
    }

    #[test]
    fn default_config_rejects_old_pool_age() {
        // A 3-hour-old pool is rejected by the default 2 h freshness cap.
        let now = 1_796_000_000.0;
        let cf = AutofeedConfig::default();
        let eff = Gates::user(&cf);
        let old = {
            let mut p = pair(now);
            p["pairCreatedAt"] = json!((now - 3.0 * 3600.0) * 1000.0);
            p
        };
        let w = WatchFacts { created_at: now - 3.0 * 3600.0, pumpfun_origin: Some(true), unique_traders_1h: 100 };
        let reasons = gate_reasons(&old, &w, &cf, &eff, now);
        assert!(
            reasons.iter().any(|r| r.starts_with("age_old")) || reasons.iter().any(|r| r.starts_with("age_cap")),
            "{reasons:?}"
        );
        let ready = Ready {
            mint: String::new(),
            pair: old,
            rug: RugFacts {
                total_holders: 900,
                creator: "dev".into(),
                mint_authority: Value::Null,
                freeze_authority: Value::Null,
                authorities_present: true,
            },
            gecko: json!({"source": "gecko_new_pool"}),
            pool_owners: vec![],
            pumpfun_origin: Some(true),
        };
        assert_eq!(to_candidate(&ready, &cf, &eff, now), Err("too_old".into()));
    }

    #[test]
    fn prefers_wsol_then_liquidity() {
        let pairs = vec![
            json!({"dexId": "pumpswap", "quoteToken": {"address": "X"}, "liquidity": {"usd": 9e6}, "id": 1}),
            json!({"dexId": "pumpswap", "quoteToken": {"address": WSOL_MINT}, "liquidity": {"usd": 1.0}, "id": 2}),
            json!({"dexId": "raydium", "quoteToken": {"address": WSOL_MINT}, "liquidity": {"usd": 9e9}, "id": 3}),
        ];
        assert_eq!(best_pumpswap(&pairs).map(|p| p["id"].clone()), Some(json!(2)));
    }
}
