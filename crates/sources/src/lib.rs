//! Market data sources and the services that combine them with the chain.
//!
//! No API keys are used anywhere; every client paces itself.  JSON from
//! third parties is handled as `serde_json::Value` and read defensively.

pub mod devflow;
pub mod dexscreener;
pub mod feeds;
pub mod history;
pub mod http;
pub mod pulse;
pub mod pumpfun;
pub mod pumpportal;
pub mod rugcheck;
pub mod solusd;
pub mod vr;

/// Float from a JSON number or numeric string (0 otherwise).
pub fn f(v: &serde_json::Value) -> f64 {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).filter(|x| x.is_finite()).unwrap_or(0.0)
}

/// String field (empty otherwise).
pub fn s(v: &serde_json::Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}
