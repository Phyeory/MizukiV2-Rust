//! RugCheck token reports (cached 90 s, paced 0.25 s).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::http::{Pacer, get_json};

const TTL: Duration = Duration::from_secs(90);
const CACHE_MAX: usize = 64;
static PACER: Pacer = Pacer::new(Duration::from_millis(250));
static CACHE: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);

/// Raw report; `None` on any failure.
pub async fn report(mint: &str, force: bool) -> Option<Value> {
    if !force {
        let hit = CACHE
            .lock()
            .ok()
            .and_then(|c| c.as_ref()?.get(mint).filter(|(t, _)| t.elapsed() <= TTL).map(|(_, v)| v.clone()));
        if hit.is_some() {
            return hit;
        }
    }
    PACER.wait().await;
    let url = format!("https://api.rugcheck.xyz/v1/tokens/{mint}/report");
    let data = get_json(&url, &[], Duration::from_secs(20)).await?;
    if data["mint"].as_str().is_none_or(str::is_empty) {
        return None;
    }
    if let Ok(mut c) = CACHE.lock() {
        let map = c.get_or_insert_with(HashMap::new);
        if map.len() >= CACHE_MAX {
            let mut by_age: Vec<(String, Instant)> = map.iter().map(|(k, v)| (k.clone(), v.0)).collect();
            by_age.sort_by_key(|x| x.1);
            for (k, _) in by_age.into_iter().take(map.len() + 1 - CACHE_MAX) {
                map.remove(&k);
            }
        }
        map.insert(mint.to_string(), (Instant::now(), data.clone()));
    }
    Some(data)
}
