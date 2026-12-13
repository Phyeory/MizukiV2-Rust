//! The single engine construction path (old `engine_factory`).
//!
//! Unknown parameter keys are ignored by every engine, so one mixed
//! parameter bag can be handed to any version.

use domain::{Engine, ParamMap};
use engine_v1::{V1Config, V1Engine};
use engine_v2::{ResolvedV2, V2Config, V2Engine};
use engine_v3::{V3Config, V3Engine};
use engine_v4::{V4Config, V4Engine};
use engine_v6::{V6Config, V6Engine};
use serde_json::Value;

/// Production default.
pub const DEFAULT_VERSION: u8 = 2;
/// Versions this build can construct.
pub const VERSIONS: [u8; 5] = [1, 2, 3, 4, 6];

#[derive(Debug, thiserror::Error)]
pub enum FactoryError {
    #[error("unknown engine_version={0} (expected 1, 2, 3, 4 or 6)")]
    UnknownVersion(i64),
    #[error("invalid engine config: {0}")]
    InvalidConfig(String),
}

/// Build a fresh engine.
pub fn create(version: u8, params: &ParamMap) -> Result<Box<dyn Engine>, FactoryError> {
    match version {
        1 => Ok(Box::new(V1Engine::new(V1Config::from_params(params)))),
        2 => Ok(Box::new(V2Engine::new(ResolvedV2::from_params(params)))),
        3 => Ok(Box::new(V3Engine::new(params))),
        4 => {
            let cfg = V4Config::from_params(params);
            cfg.validate().map_err(FactoryError::InvalidConfig)?;
            Ok(Box::new(V4Engine::new(cfg)))
        }
        6 => Ok(Box::new(V6Engine::new(V6Config::from_params(params)))),
        v => Err(FactoryError::UnknownVersion(i64::from(v))),
    }
}

/// Parse a wire `engine_version` (absent → V1, as the old API did).
pub fn parse_version(v: Option<&Value>) -> Result<u8, FactoryError> {
    let n = match v {
        None | Some(Value::Null) => 1,
        Some(v) => v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(-1),
    };
    match u8::try_from(n) {
        Ok(v) if VERSIONS.contains(&v) => Ok(v),
        _ => Err(FactoryError::UnknownVersion(n)),
    }
}

/// Every knob of `version` with its default — the source the frontend's
/// parameter forms are generated from.
pub fn defaults(version: u8) -> Result<Value, FactoryError> {
    match version {
        1 => Ok(V1Config::default().to_json()),
        2 => Ok(V2Config::default().to_json()),
        3 => Ok(V3Config::default().to_json()),
        4 => Ok(V4Config::default().to_json()),
        6 => Ok(V6Config::default().to_json()),
        v => Err(FactoryError::UnknownVersion(i64::from(v))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_each_version() {
        let p = ParamMap::new();
        assert_eq!(create(1, &p).map(|e| e.version()).ok(), Some(1));
        assert_eq!(create(2, &p).map(|e| e.version()).ok(), Some(2));
        assert_eq!(create(3, &p).map(|e| e.version()).ok(), Some(3));
        assert_eq!(create(4, &p).map(|e| e.version()).ok(), Some(4));
        assert_eq!(create(6, &p).map(|e| e.version()).ok(), Some(6));
        assert!(create(5, &p).is_err());
        assert_eq!(parse_version(None).ok(), Some(1));
        assert_eq!(parse_version(Some(&Value::from("2"))).ok(), Some(2));
        assert_eq!(parse_version(Some(&Value::from(6))).ok(), Some(6));
        assert!(parse_version(Some(&Value::from(99))).is_err());
    }

    #[test]
    fn defaults_cover_production_knobs() {
        let d = defaults(2).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
        assert_eq!(d.get("v2_exit_delay_seconds").and_then(Value::as_f64), Some(20.0));
        assert_eq!(d.get("n_particles").and_then(Value::as_f64), Some(200.0));
        let d6 = defaults(6).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
        assert_eq!(d6.get("v6_tp_pct").and_then(Value::as_f64), Some(25.0));
    }

    #[test]
    fn v4_bad_mode_rejected() {
        let p: ParamMap = json!({"v4_mode": "nope"}).as_object().cloned().unwrap_or_default();
        assert!(matches!(create(4, &p), Err(FactoryError::InvalidConfig(_))));
    }
}
