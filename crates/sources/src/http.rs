//! Shared HTTP client and a simple pacing gate.

use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

pub fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent("Mozilla/5.0")
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default()
    })
}

/// GET → JSON (None on any failure or non-200).
pub async fn get_json(url: &str, query: &[(&str, &str)], timeout: Duration) -> Option<Value> {
    let r = client().get(url).query(query).header("Accept", "application/json").timeout(timeout).send().await.ok()?;
    if !r.status().is_success() {
        tracing::debug!("GET {url} -> {}", r.status());
        return None;
    }
    let text = r.text().await.ok()?;
    serde_json::from_str(&text).ok()
}

/// Minimum spacing between calls to one service.
pub struct Pacer {
    min: Duration,
    last: Mutex<Option<Instant>>,
}

impl Pacer {
    pub const fn new(min: Duration) -> Self {
        Pacer { min, last: Mutex::const_new(None) }
    }

    pub async fn wait(&self) {
        let mut last = self.last.lock().await;
        if let Some(l) = *last {
            let at = l + self.min;
            if at > Instant::now() {
                tokio::time::sleep_until(at).await;
            }
        }
        *last = Some(Instant::now());
    }
}
