//! Raw holder rows: RugCheck's public report (raw data only — its insider
//! flags and risk score are discarded) plus our own chain augment (first
//! buy, wallet birth, funding parent) and SOL balances.

use std::collections::HashSet;
use std::time::Duration;

use chain::RpcClient;
use serde_json::{Value, json};

use super::Holder;

const SYSTEM_PROGRAM: &str = "11111111111111111111111111111111";
const FRESH_WALLET_S: f64 = 7.0 * 86_400.0;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// RugCheck `topHolders` → canonical rows, largest first.
pub fn normalise_rugcheck(report: &Value, creator: &str, exclude: &HashSet<String>, limit: usize) -> Vec<Holder> {
    let mut out: Vec<Holder> = report["topHolders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let owner = sources::s(&r["owner"]).trim().to_string();
            let pct = sources::f(&r["pct"]) / 100.0;
            if owner.is_empty() || exclude.contains(&owner) || pct <= 0.0 {
                return None;
            }
            Some(Holder {
                is_creator: !creator.is_empty() && owner == creator,
                token_account: sources::s(&r["address"]).trim().to_string(),
                pct: pct.min(1.0),
                owner,
                ..Holder::default()
            })
        })
        .collect();
    out.sort_by(|a, b| b.pct.total_cmp(&a.pct));
    out.truncate(limit.max(1));
    out
}

/// RugCheck rows + wallet SOL balances; LP/PDA vaults (non-system-owned
/// owners) are dropped when the balance read succeeds.
pub async fn rugcheck_holders(mint: &str, creator: &str, exclude: &HashSet<String>, limit: usize) -> Vec<Holder> {
    let Some(report) = sources::rugcheck::report(mint, false).await else { return Vec::new() };
    let mut rows = normalise_rugcheck(&report, creator, exclude, limit);
    if rows.is_empty() {
        return rows;
    }
    let mut owners: Vec<String> = Vec::new();
    for h in &rows {
        if !owners.contains(&h.owner) {
            owners.push(h.owner.clone());
        }
    }
    let rpc = RpcClient::public();
    let bals = tokio::time::timeout(
        Duration::from_secs(15),
        rpc.call("getMultipleAccounts", json!([owners, {"encoding": "jsonParsed"}])),
    )
    .await;
    if let Ok(Ok(res)) = bals {
        let vals = res["value"].as_array().cloned().unwrap_or_default();
        let mut system: HashSet<&str> = HashSet::new();
        let mut got_any = false;
        for (ow, a) in owners.iter().zip(&vals) {
            if a.is_null() {
                continue;
            }
            got_any = true;
            if a["owner"] == SYSTEM_PROGRAM {
                system.insert(ow);
            }
            let sol = sources::f(&a["lamports"]) / 1e9;
            rows.iter_mut().filter(|h| &h.owner == ow).for_each(|h| h.sol = sol);
        }
        if got_any && !system.is_empty() {
            rows.retain(|h| system.contains(h.owner.as_str()));
        }
    }
    rows.sort_by(|a, b| b.pct.total_cmp(&a.pct));
    rows.truncate(limit.max(1));
    rows
}

/// Largest lamport decrease in a wallet's first transaction (other than the
/// wallet itself) = its funding parent.
pub fn first_funder(tx: &Value, owner: &str) -> String {
    let keys: Vec<&str> = tx["transaction"]["message"]["accountKeys"]
        .as_array()
        .map(|ks| ks.iter().map(|k| k["pubkey"].as_str().or(k.as_str()).unwrap_or("")).collect())
        .unwrap_or_default();
    let (Some(pre), Some(post)) = (tx["meta"]["preBalances"].as_array(), tx["meta"]["postBalances"].as_array()) else {
        return String::new();
    };
    if pre.len() != post.len() || pre.len() != keys.len() {
        return String::new();
    }
    let mut best: Option<(usize, f64)> = None;
    for (i, (a, b)) in pre.iter().zip(post).enumerate() {
        if keys[i] == owner {
            continue;
        }
        let d = sources::f(a) - sources::f(b);
        if d > best.map_or(0.0, |x| x.1) {
            best = Some((i, d));
        }
    }
    best.map_or_else(String::new, |(i, _)| keys[i].to_string())
}

fn oldest(sigs: &Value) -> Option<&Value> {
    sigs.as_array().and_then(|a| a.last())
}

/// Recompute the forensic inputs from chain signatures for the top rows:
/// first buy (token account's oldest signature), fresh wallet (birth < 7 d
/// with a complete history), and the funding parent of fresh wallets.
/// Failures degrade silently.
pub async fn augment_from_chain(mut rows: Vec<Holder>, top_n: usize) -> Vec<Holder> {
    let n = rows.len().min(top_n);
    for r in &mut rows[..n] {
        r.tags.clear();
        r.is_new = false;
        r.funder.clear();
        r.funder_name.clear();
        r.funded_at = 0.0;
        r.start_holding_at = 0.0;
    }
    let rpc = RpcClient::public();
    let sem = tokio::sync::Semaphore::new(4);
    let t_now = now();
    let jobs = rows[..n].iter().map(|r| {
        let (rpc, sem) = (&rpc, &sem);
        let (owner, ta) = (r.owner.clone(), r.token_account.clone());
        async move {
            let _permit = sem.acquire().await.ok();
            // (first buy, fresh, funded_at, funder); partial results survive
            // failed calls and the per-holder timeout.
            let mut out = (0.0, false, 0.0, String::new());
            let work = async {
                if !ta.is_empty()
                    && let Some(o) = rpc
                        .call("getSignaturesForAddress", json!([ta, {"limit": 1000}]))
                        .await
                        .ok()
                        .as_ref()
                        .and_then(oldest)
                {
                    out.0 = sources::f(&o["blockTime"]);
                }
                let Ok(wh) = rpc.call("getSignaturesForAddress", json!([owner, {"limit": 1000}])).await else { return };
                let len = wh.as_array().map_or(0, Vec::len);
                let Some(first) = oldest(&wh).filter(|_| len < 1000) else { return };
                let birth = sources::f(&first["blockTime"]);
                if birth == 0.0 || t_now - birth >= FRESH_WALLET_S {
                    return;
                }
                out.1 = true;
                let p = json!([first["signature"], {"encoding": "jsonParsed", "maxSupportedTransactionVersion": 0}]);
                if let Ok(tx) = rpc.call("getTransaction", p).await.as_ref()
                    && !tx.is_null()
                {
                    out.2 = sources::f(&tx["blockTime"]);
                    out.3 = first_funder(tx, &owner);
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(15), work).await;
            out
        }
    });
    let results = futures_util::future::join_all(jobs).await;
    for (r, (start, is_new, funded_at, funder)) in rows.iter_mut().zip(results) {
        r.start_holding_at = start;
        r.is_new = is_new;
        r.funded_at = funded_at;
        r.funder = funder;
    }
    rows
}
