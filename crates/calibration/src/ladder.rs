//! The tick-0 calibration ladder and its cache.

use domain::ParamMap;
use domain::numeric::py_repr;
use engine_v2::V2Config;
use engine_v2::estimate::{CLIP, Overrides};
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};
use store::{CalibrationCacheEntry, RecordingsDb};

use crate::CalibrationError;
use crate::population::{Corpora, PopulationSource, calibrate_from_mint_history, calibrate_from_population};

/// Live-only chain fetch of a mint's pre-session trades into
/// `mint_history_candles` (implemented by the `chain` crate).
pub trait ChainHistory {
    /// Returns the number of candles inserted.
    fn fetch_and_persist(
        &self,
        mint: &str,
        before_unix: f64,
        lookback_s: f64,
        db: &RecordingsDb,
    ) -> Result<usize, String>;
}

pub struct Request<'a> {
    pub mint: &'a str,
    /// Session start (live) or recording anchor (replay), Unix seconds.
    pub started_at: f64,
    pub params: &'a ParamMap,
    /// The recording's corpus: cache, same-mint history, `selected` source.
    pub db: &'a RecordingsDb,
    pub corpora: &'a Corpora,
    /// Live launches write the cache and may fetch chain history.
    pub persist: bool,
    pub chain: Option<&'a dyn ChainHistory>,
}

fn is_close(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= (1e-6 * a.abs().max(b.abs())).max(1e-9)
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).or_else(|| v.as_bool().map(f64::from))
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Remove SDE keys that merely restate their default.
fn strip_default_sde(explicit: &mut ParamMap, defaults: &V2Config) {
    for (key, _, _) in CLIP {
        let (Some(v), Some(d)) = (explicit.get(key).and_then(num), defaults.get_f64(key)) else { continue };
        if is_close(v, d) {
            explicit.remove(key);
        }
    }
}

/// Pop SDE keys that deviate from their default — stale calibration echoes
/// a live client sends back.  Returns the removed keys.
pub fn strip_stale_sde_echo(params: &mut ParamMap) -> ParamMap {
    let d = V2Config::default();
    let mut out = ParamMap::new();
    for (key, _, _) in CLIP {
        let (Some(v), Some(dv)) = (params.get(key).and_then(num), d.get_f64(key)) else { continue };
        if !is_close(v, dv)
            && let Some(v) = params.remove(key)
        {
            out.insert(key.to_string(), v);
        }
    }
    out
}

/// sha1 of the reference's pipe-joined key (byte-identical, so caches
/// written by either implementation are shared).
#[allow(clippy::too_many_arguments)]
fn cache_key(
    mint: &str,
    cutoff: f64,
    lookback: f64,
    tau_vr: bool,
    tau_scale: f64,
    source: &str,
    mint_on: bool,
    min_mint: i64,
) -> String {
    // v3 (2026-12-13): deep-history fetch + screen-phase watch tails join the
    // calibration union; shallow pre-fix snapshots must never replay.
    let raw = [
        "v3".to_string(),
        mint.to_string(),
        format!("{cutoff:.0}"),
        py_repr(lookback),
        (if tau_vr { "1" } else { "0" }).to_string(),
        py_repr(tau_scale),
        source.to_string(),
        (if mint_on { "1" } else { "0" }).to_string(),
        min_mint.to_string(),
    ]
    .join("|");
    hex::encode(Sha1::digest(raw.as_bytes()))
}

fn overrides_json(o: &Overrides) -> ParamMap {
    o.iter().map(|(k, v)| (k.to_string(), json!(v))).collect()
}

/// Calibrate `req.params` for a V2 session.  Returns the merged params (the
/// calibrated base under the caller's explicit keys) and an audit record.
pub fn initialize(req: &Request) -> Result<(ParamMap, Value), CalibrationError> {
    let defaults = V2Config::default();
    let mut explicit = req.params.clone();
    strip_default_sde(&mut explicit, &defaults);
    let enabled = match explicit.remove("use_session_calibration") {
        Some(v) => truthy(&v),
        None => explicit.get("v2_popcal_enable").map_or(defaults.v2_popcal_enable != 0.0, truthy),
    };
    let f = |k: &str, d: f64| explicit.get(k).and_then(num).unwrap_or(d);
    let lag = f("v2_calibration_history_lag_seconds", 0.0);
    let lookback = f("v2_calibration_history_seconds", 86_400.0);
    if !req.started_at.is_finite() || req.started_at <= 0.0 {
        return Err(CalibrationError::BadStart);
    }
    if !lag.is_finite() || lag < 0.0 || !lookback.is_finite() || lookback <= 0.0 {
        return Err(CalibrationError::BadWindow);
    }
    let cutoff = (req.started_at - lag).floor();
    let mut audit = Map::new();
    audit.insert("started_at".into(), json!(req.started_at));
    audit.insert("cutoff".into(), json!(cutoff));
    audit.insert("window_start".into(), json!(cutoff - lookback));
    audit.insert("source".into(), json!("defaults"));
    audit.insert("chain_attempted".into(), json!(false));
    audit.insert("chain_inserted".into(), json!(0));
    audit.insert("persist_result".into(), json!(req.persist));
    if !enabled {
        explicit.entry("v2_percoin_cal_enable").or_insert(json!(0.0));
        return Ok((explicit, Value::Object(audit)));
    }

    let tau_vr = f("v2_tau_vr_enable", defaults.v2_tau_vr_enable) != 0.0;
    let tau_scale = f("v2_tau_vr_scale", defaults.v2_tau_vr_scale);
    let source_name = explicit
        .get("v2_popcal_source")
        .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
        .unwrap_or_else(|| defaults.v2_popcal_source.clone());
    let source = PopulationSource::parse(&source_name)?;
    audit.insert("popcal_source".into(), json!(source_name));
    let mint_on = f("v2_mintcal_enable", defaults.v2_mintcal_enable) != 0.0;
    let mint_min = (f("v2_mintcal_min_candles", defaults.v2_mintcal_min_candles) as i64).max(20);
    audit.insert("min_mint_candles".into(), json!(mint_min));
    let key = cache_key(req.mint, cutoff, lookback, tau_vr, tau_scale, &source_name, mint_on, mint_min);
    audit.insert("cache_key".into(), json!(key));

    let mut base = ParamMap::new();
    let mut source_used = "defaults".to_string();
    if !req.persist
        && let Some(hit) = req.db.load_calibration_cache(&key)
    {
        base = hit.overrides.as_object().cloned().unwrap_or_default();
        source_used = if hit.source.is_empty() { "defaults".into() } else { hit.source.clone() };
        audit.insert("cache_hit".into(), json!(1));
        audit.insert("cache_created_at".into(), json!(hit.created_at));
    }
    if base.is_empty() {
        let mint_layer = || {
            calibrate_from_mint_history(req.db.path(), req.mint, cutoff, lookback, tau_vr, tau_scale, mint_min as usize)
        };
        if mint_on && !req.mint.is_empty() {
            let mut fit = mint_layer();
            let chain_on = match explicit.get("v2_chain_fetch_enable") {
                Some(v) => truthy(v),
                None => req.persist && defaults.v2_chain_fetch_enable != 0.0,
            };
            if fit.is_empty()
                && chain_on
                && let Some(chain) = req.chain
            {
                audit.insert("chain_attempted".into(), json!(true));
                match chain.fetch_and_persist(req.mint, cutoff, lookback, req.db) {
                    Ok(n) => {
                        audit.insert("chain_inserted".into(), json!(n));
                        fit = mint_layer();
                    }
                    Err(e) => {
                        audit.insert("chain_error".into(), json!(e));
                    }
                }
            }
            if !fit.is_empty() {
                source_used = "mint_history".into();
                base = overrides_json(&fit);
            }
        }
        if base.is_empty() {
            let pop = calibrate_from_population(req.db.path(), req.corpora, cutoff, tau_vr, tau_scale, source);
            let sde = pop.keys().any(|k| CLIP.iter().any(|(c, _, _)| c == k));
            source_used = (if sde { "population" } else { "defaults" }).into();
            base = overrides_json(&pop);
        }
    }

    // Provenance: a calibrated base with no user-pinned SDE key may be
    // refined online by the per-coin layer.
    let user_pinned_sde = CLIP.iter().any(|(k, _, _)| explicit.contains_key(*k));
    if (source_used == "mint_history" || source_used == "population") && !user_pinned_sde {
        base.insert("_calibration_sourced".into(), json!(1));
    }
    // The geometry (harvest) layer was a rejected candidate: strip it.
    base.remove("gain_retrace_arm_pct");
    base.remove("_geometry_sourced");
    let initial: ParamMap =
        base.iter().filter(|(k, _)| CLIP.iter().any(|(c, _, _)| c == k)).map(|(k, v)| (k.clone(), v.clone())).collect();
    audit.insert("initial_coefficients".into(), Value::Object(initial));
    audit.insert("source".into(), json!(source_used));

    if req.persist && !audit.contains_key("cache_hit") {
        let snapshot: ParamMap = base
            .iter()
            .filter(|(k, _)| !k.starts_with("_calibration_sourced"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut snap_audit = audit.clone();
        snap_audit.remove("cache_key");
        let entry = CalibrationCacheEntry {
            mint: req.mint.to_string(),
            cutoff,
            source: source_used.clone(),
            overrides: Value::Object(snapshot),
            audit: Value::Object(snap_audit),
            created_at: 0.0,
        };
        match req.db.save_calibration_cache(&key, &entry) {
            Ok(()) => {
                audit.insert("cache_written".into(), json!(1));
            }
            Err(e) => {
                audit.insert("cache_error".into(), json!(e.to_string()));
            }
        }
    }
    let mut merged = base;
    merged.extend(explicit);
    Ok((merged, Value::Object(audit)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_matches_reference() {
        // python3: hashlib.sha1("v3|Mint|1796260000|86400.0|1|1.0|pool_all|1|20".encode()).hexdigest()
        let k = cache_key("Mint", 1_796_260_000.0, 86_400.0, true, 1.0, "pool_all", true, 20);
        assert_eq!(k, "823accb8c27c19f7416dde95f9962a0f10ccff65");
    }
}
