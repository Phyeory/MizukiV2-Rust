//! Process-wide coordination between sessions sharing one wallet: per-mint
//! token claims (so sibling engines on the same mint sell only their share),
//! a per-mint sell mutex, and SOL reserved by in-flight buys.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

type Key = (String, String);

#[derive(Default)]
struct Registry {
    claims: HashMap<Key, HashMap<u64, u64>>,
    sell_inflight: HashMap<Key, Instant>,
    reserved: HashMap<String, f64>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn reg() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One trader's identity in the registry.
#[derive(Debug, Clone)]
pub struct Member {
    id: u64,
    wallet: String,
    mint: String,
}

impl Member {
    pub fn new(wallet: &str, mint: &str) -> Self {
        Member { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), wallet: wallet.into(), mint: mint.into() }
    }

    fn key(&self) -> Key {
        (self.wallet.clone(), self.mint.clone())
    }

    pub fn register_claim(&self, tokens: u64) {
        reg().claims.entry(self.key()).or_default().insert(self.id, tokens);
    }

    pub fn release_claim(&self) {
        let mut r = reg();
        let key = self.key();
        if let Some(m) = r.claims.get_mut(&key) {
            m.remove(&self.id);
            if m.is_empty() {
                r.claims.remove(&key);
            }
        }
    }

    /// This trader's share of `wallet_balance` (all of it when alone).
    pub fn sell_cap(&self, wallet_balance: u64) -> u64 {
        let claims = reg().claims.get(&self.key()).cloned().unwrap_or_default();
        let mine = claims.get(&self.id).copied().unwrap_or(0);
        let others: u64 = claims.iter().filter(|(id, _)| **id != self.id).map(|(_, v)| *v).sum();
        if others == 0 {
            return wallet_balance;
        }
        if mine == 0 || wallet_balance == 0 {
            return 0;
        }
        let share = wallet_balance as f64 * (mine as f64 / (mine + others) as f64);
        (share as u64).min(wallet_balance)
    }

    /// Engines holding a positive claim on this wallet+mint.
    pub fn trader_count(&self) -> usize {
        reg().claims.get(&self.key()).map_or(0, |m| m.values().filter(|v| **v > 0).count())
    }

    /// Take the per-mint sell slot, polling for up to `timeout`.
    pub async fn acquire_sell(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        loop {
            {
                let mut r = reg();
                if let std::collections::hash_map::Entry::Vacant(e) = r.sell_inflight.entry(self.key()) {
                    e.insert(Instant::now());
                    return true;
                }
            }
            if start.elapsed() >= timeout {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub fn release_sell(&self) {
        reg().sell_inflight.remove(&self.key());
    }

    pub fn wallet_reserved(&self) -> f64 {
        reg().reserved.get(&self.wallet).copied().unwrap_or(0.0)
    }

    pub fn add_reserve(&self, sol: f64) {
        if sol > 0.0 {
            *reg().reserved.entry(self.wallet.clone()).or_insert(0.0) += sol;
        }
    }

    pub fn release_reserve(&self, sol: f64) {
        if sol > 0.0 {
            let mut r = reg();
            let e = r.reserved.entry(self.wallet.clone()).or_insert(0.0);
            *e = (*e - sol).max(0.0);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn siblings_split_the_wallet_by_claim() {
        let a = Member::new("W-fleet-test", "M1");
        let b = Member::new("W-fleet-test", "M1");
        assert_eq!(a.sell_cap(1000), 1000);
        a.register_claim(300);
        b.register_claim(100);
        assert_eq!(a.trader_count(), 2);
        assert_eq!(a.sell_cap(1000), 750);
        assert_eq!(b.sell_cap(1000), 250);
        b.release_claim();
        assert_eq!(a.sell_cap(1000), 1000);
        a.release_claim();
        a.add_reserve(0.5);
        b.add_reserve(0.25);
        assert!((a.wallet_reserved() - 0.75).abs() < 1e-12);
        a.release_reserve(1.0);
        assert_eq!(b.wallet_reserved(), 0.0);
    }
}
