//! Per-session audit files under `<data>/live_logs/<YYYYmmdd_HHMMSS>_<mint12>/`:
//! `trades.jsonl` (structured ledger), `console.log` (this session's log
//! lines), `signals.jsonl` (engine state at each signal) and
//! `intake_audit.jsonl` (every completed candle fed to the engine).
//!
//! Writing never fails trading: I/O errors are swallowed after the journal
//! is open.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::{Local, Utc};
use serde_json::{Map, Value, json};

pub struct Journal {
    pub dir: PathBuf,
    pub session_id: String,
    trades: Mutex<File>,
    console: Mutex<File>,
}

fn safe(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect()
}

fn git(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Short commit of the running tree and whether it was dirty (cached).
fn code_version() -> &'static (String, bool) {
    static V: OnceLock<(String, bool)> = OnceLock::new();
    V.get_or_init(|| {
        let commit = std::env::var("PUMPCHART_CODE_COMMIT")
            .ok()
            .or_else(|| git(&["rev-parse", "--short", "HEAD"]))
            .filter(|s| !s.is_empty())
            .map_or_else(|| "unknown".to_string(), |s| s.chars().take(12).collect());
        let dirty = git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty());
        (commit, dirty)
    })
}

fn append(f: &Mutex<File>, line: &str) {
    if let Ok(mut f) = f.lock() {
        let _ = writeln!(f, "{line}");
        let _ = f.flush();
    }
}

fn open(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

impl Journal {
    /// Open a new session directory and write `session_open`.
    pub fn open(root: &Path, mint: &str, wallet: &str, meta: Value) -> std::io::Result<Self> {
        let session_id = Local::now().format("%Y%m%d_%H%M%S").to_string();
        let short: String = mint.chars().take(12).collect();
        let dir = root.join(format!("{session_id}_{}", safe(&short)));
        std::fs::create_dir_all(&dir)?;
        let j = Journal {
            trades: Mutex::new(open(&dir.join("trades.jsonl"))?),
            console: Mutex::new(open(&dir.join("console.log"))?),
            dir,
            session_id,
        };
        let (commit, dirty) = code_version();
        let mut data = json!({"token_mint": mint, "wallet": wallet, "code_commit": commit, "code_dirty": dirty});
        if let (Some(d), Value::Object(m)) = (data.as_object_mut(), meta) {
            d.extend(m);
        }
        j.event("session_open", data);
        Ok(j)
    }

    /// Append one ledger record `{ts, iso, event, ...data}`.
    pub fn event(&self, kind: &str, data: Value) {
        let now = Utc::now();
        let mut rec = Map::new();
        rec.insert("ts".into(), (now.timestamp_micros() as f64 / 1e6).into());
        rec.insert("iso".into(), now.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string().into());
        rec.insert("event".into(), kind.into());
        if let Value::Object(m) = data {
            rec.extend(m);
        }
        append(&self.trades, &Value::Object(rec).to_string());
    }

    /// Mirror one log line into `console.log` (and the process log).
    pub fn log(&self, level: tracing::Level, msg: &str) {
        match level {
            tracing::Level::ERROR => tracing::error!(session = %self.session_id, "{msg}"),
            tracing::Level::WARN => tracing::warn!(session = %self.session_id, "{msg}"),
            _ => tracing::info!(session = %self.session_id, "{msg}"),
        }
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        let name = match level {
            tracing::Level::ERROR => "ERROR",
            tracing::Level::WARN => "WARNING",
            _ => "INFO",
        };
        append(&self.console, &format!("{ts}  {name:<7}  {msg}"));
    }

    pub fn info(&self, msg: &str) {
        self.log(tracing::Level::INFO, msg);
    }

    pub fn warn(&self, msg: &str) {
        self.log(tracing::Level::WARN, msg);
    }

    pub fn error(&self, msg: &str) {
        self.log(tracing::Level::ERROR, msg);
    }

    /// Append a record to a side file in the session directory.
    pub fn side(&self, file: &str, rec: &Value) {
        if let Ok(mut f) = open(&self.dir.join(file)) {
            let _ = writeln!(f, "{rec}");
        }
    }

    /// Append a pre-serialized JSON line (e.g. an `engine_ticks.jsonl` row).
    pub fn side_raw(&self, file: &str, line: &str) {
        if let Ok(mut f) = open(&self.dir.join(file)) {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn close(&self, summary: Value) {
        self.event("session_close", summary);
    }
}

/// One session found on disk (`/api/portfolio`): its closed trades.
pub fn load_sessions(root: &Path, limit: usize) -> Vec<Value> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> =
        rd.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.join("trades.jsonl").is_file()).collect();
    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    dirs.truncate(limit);
    dirs.iter()
        .map(|d| {
            let name = d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let (mut mint, mut wallet, mut trades) = (String::new(), String::new(), Vec::new());
            let text = std::fs::read_to_string(d.join("trades.jsonl")).unwrap_or_default();
            for rec in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
                match rec.get("event").and_then(Value::as_str) {
                    Some("session_open") => {
                        mint = rec.get("token_mint").and_then(Value::as_str).unwrap_or(&mint).to_string();
                        wallet = rec.get("wallet").and_then(Value::as_str).unwrap_or(&wallet).to_string();
                    }
                    Some("trade_closed") => {
                        if let Some(t) = rec.get("trade").and_then(Value::as_object)
                            && t.get("status").and_then(Value::as_str) == Some("closed")
                        {
                            let mut row = Map::new();
                            row.insert("event_ts".into(), rec.get("ts").cloned().unwrap_or(Value::Null));
                            row.extend(t.clone());
                            trades.push(Value::Object(row));
                        }
                    }
                    _ => {}
                }
            }
            if mint.is_empty() {
                mint = name.splitn(3, '_').last().unwrap_or_default().to_string();
            }
            json!({"session_id": name, "token_mint": mint, "wallet": wallet, "trades": trades})
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn ledger_round_trips_through_portfolio_loader() {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path(), "MintAAAAAAAAAAAApump", "Wallet1", json!({"buy_size_sol": 0.1})).unwrap();
        j.event("trade_closed", json!({"trade": {"status": "closed", "pnl_sol": 0.01}}));
        j.event("trade_closed", json!({"trade": {"status": "failed"}}));
        j.info("hello");
        let s = load_sessions(tmp.path(), 10);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0]["token_mint"], "MintAAAAAAAAAAAApump");
        assert_eq!(s[0]["trades"].as_array().map(Vec::len), Some(1));
        assert_eq!(s[0]["trades"][0]["pnl_sol"], 0.01);
        let console = std::fs::read_to_string(j.dir.join("console.log")).unwrap();
        assert!(console.contains("INFO     hello"));
    }
}
