//! Runtime-only secrets and dashboard settings, persisted under the data
//! directory exactly as before: `live_key.json` (`{"private_key": …}`,
//! written owner-only) and `live_settings.json`.  Both are gitignored and
//! never part of the repository.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::trader::TradeSettings;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    Invalid(String),
}

/// The wallet key: in memory, mirrored to `live_key.json`.
pub struct KeyStore {
    path: PathBuf,
    key: Mutex<String>,
}

impl KeyStore {
    pub fn new(data_dir: &Path) -> Self {
        let path = data_dir.join("live_key.json");
        let key = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["private_key"].as_str().map(String::from))
            .unwrap_or_default();
        KeyStore { path, key: Mutex::new(key) }
    }

    pub fn get(&self) -> Option<String> {
        let k = self.key.lock().map(|k| k.clone()).unwrap_or_default();
        (!k.is_empty()).then_some(k)
    }

    /// Validate, keep and persist a base58 key; returns its public key.
    pub fn set(&self, key: &str) -> Result<String, chain::tx::TxError> {
        let kp = chain::tx::Keypair::from_base58(key)?;
        if let Ok(mut k) = self.key.lock() {
            *k = key.trim().to_string();
        }
        if let Err(e) = write_private(&self.path, &json!({"private_key": key.trim()}).to_string()) {
            tracing::warn!("[LIVE] Failed to persist private key to disk: {e}");
        }
        Ok(kp.pubkey().to_string())
    }

    pub fn clear(&self) {
        if let Ok(mut k) = self.key.lock() {
            k.clear();
        }
        let _ = std::fs::remove_file(&self.path);
    }

    pub fn keypair(&self) -> Option<chain::tx::Keypair> {
        chain::tx::Keypair::from_base58(&self.get()?).ok()
    }

    pub fn pubkey(&self) -> Option<String> {
        self.keypair().map(|k| k.pubkey().to_string())
    }
}

fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    std::io::Write::write_all(&mut opts.open(path)?, body.as_bytes())
}

pub const SETTINGS_KEYS: [&str; 4] =
    ["buy_size", "buy_slippage_bps", "sell_slippage_bps", "priority_fee_microlamports"];

/// Dashboard-pushed sizing and fees.  There is deliberately no buy-size
/// default: a session without a pushed size is refused.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "int_opt")]
    pub buy_slippage_bps: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "int_opt")]
    pub sell_slippage_bps: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "int_opt")]
    pub priority_fee_microlamports: Option<i64>,
}

/// Integer settings, tolerating `3000.0` in hand-edited files.
fn int_opt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let v: Option<f64> = Option::deserialize(d)?;
    Ok(v.map(|x| x.trunc() as i64))
}

impl LiveSettings {
    /// Execution settings for a session trading `buy_size` SOL.
    pub fn trade_settings(&self, buy_size: f64) -> TradeSettings {
        let d = TradeSettings::default();
        TradeSettings {
            buy_size_sol: buy_size,
            slippage_bps: self.sell_slippage_bps.map_or(d.slippage_bps, |v| v.max(0) as u32),
            buy_slippage_bps: self.buy_slippage_bps.map_or(d.buy_slippage_bps, |v| v.max(0) as u32),
            priority_fee: self.priority_fee_microlamports.map_or(d.priority_fee, |v| v.max(0) as u64),
            skip_simulation: d.skip_simulation,
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    cur: Mutex<LiveSettings>,
}

impl SettingsStore {
    pub fn new(data_dir: &Path) -> Self {
        let path = data_dir.join("live_settings.json");
        let cur = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        SettingsStore { path, cur: Mutex::new(cur) }
    }

    pub fn get(&self) -> LiveSettings {
        self.cur.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn buy_size(&self) -> Option<f64> {
        self.get().buy_size.filter(|s| *s > 0.0)
    }

    /// Validate a wire patch (subset of [`SETTINGS_KEYS`]) into typed
    /// values, with the original bounds.
    pub fn validate(body: &Map<String, Value>) -> Result<LiveSettings, SettingsError> {
        if !SETTINGS_KEYS.iter().any(|k| body.contains_key(*k)) {
            return Err(SettingsError::Invalid(format!("one of {SETTINGS_KEYS:?} is required")));
        }
        let num = |k: &str| -> Result<Option<f64>, SettingsError> {
            match body.get(k) {
                None => Ok(None),
                Some(v) => v
                    .as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                    .map(Some)
                    .ok_or_else(|| SettingsError::Invalid("settings values must be numeric".into())),
            }
        };
        let mut out = LiveSettings { buy_size: num("buy_size")?, ..LiveSettings::default() };
        if out.buy_size.is_some_and(|s| s.is_nan() || s <= 0.0) {
            return Err(SettingsError::Invalid("buy_size must be > 0".into()));
        }
        for (key, hi) in
            [("buy_slippage_bps", 10_000.0), ("sell_slippage_bps", 9_000.0), ("priority_fee_microlamports", 1e9)]
        {
            if let Some(v) = num(key)? {
                let v = v.trunc();
                if !(0.0..=hi).contains(&v) {
                    return Err(SettingsError::Invalid(format!("{key} must be between 0 and {hi}")));
                }
                let v = v as i64;
                match key {
                    "buy_slippage_bps" => out.buy_slippage_bps = Some(v),
                    "sell_slippage_bps" => out.sell_slippage_bps = Some(v),
                    _ => out.priority_fee_microlamports = Some(v),
                }
            }
        }
        Ok(out)
    }

    /// Merge and persist a validated patch.
    pub fn update(&self, patch: &LiveSettings) -> LiveSettings {
        let merged = {
            let Ok(mut cur) = self.cur.lock() else { return LiveSettings::default() };
            cur.buy_size = patch.buy_size.or(cur.buy_size);
            cur.buy_slippage_bps = patch.buy_slippage_bps.or(cur.buy_slippage_bps);
            cur.sell_slippage_bps = patch.sell_slippage_bps.or(cur.sell_slippage_bps);
            cur.priority_fee_microlamports = patch.priority_fee_microlamports.or(cur.priority_fee_microlamports);
            cur.clone()
        };
        if let Err(e) = serde_json::to_string(&merged).map_err(std::io::Error::other).and_then(|s| {
            if let Some(d) = self.path.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&self.path, s)
        }) {
            tracing::warn!("[LIVE] Failed to persist trade settings: {e}");
        }
        merged
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn settings_validate_bounds_and_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(tmp.path());
        assert!(store.buy_size().is_none());
        let bad = json!({"buy_size": 0}).as_object().cloned().unwrap();
        assert!(SettingsStore::validate(&bad).is_err());
        let bad = json!({"sell_slippage_bps": 9500}).as_object().cloned().unwrap();
        assert!(SettingsStore::validate(&bad).is_err());
        let ok = json!({"buy_size": "0.25", "priority_fee_microlamports": 5000.7}).as_object().cloned().unwrap();
        let p = SettingsStore::validate(&ok).unwrap();
        store.update(&p);
        let again = SettingsStore::new(tmp.path());
        assert_eq!(again.buy_size(), Some(0.25));
        let ts = again.get().trade_settings(0.25);
        assert_eq!(ts.priority_fee, 5000);
        assert_eq!(ts.buy_slippage_bps, 3500);
    }

    #[test]
    fn key_store_rejects_garbage_and_never_needs_a_network() {
        let tmp = tempfile::tempdir().unwrap();
        let ks = KeyStore::new(tmp.path());
        assert!(ks.get().is_none());
        assert!(ks.set("not-a-key").is_err());
        // A throwaway key generated for this test only (32-byte seed of 7s).
        let seed = bs58::encode([7u8; 32]).into_string();
        let pubkey = ks.set(&seed).unwrap();
        assert_eq!(KeyStore::new(tmp.path()).pubkey(), Some(pubkey));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(tmp.path().join("live_key.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        ks.clear();
        assert!(KeyStore::new(tmp.path()).get().is_none());
    }
}
