//! Where the databases live.  Defaults mirror the original layout; the
//! same environment overrides are honoured.

use std::path::{Path, PathBuf};

use crate::{Result, StoreError};

/// The two recording corpora.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordingsCorpus {
    /// Active corpus (`unseen_database.db`), where new recordings go.
    Unseen,
    /// Archived corpus (`price_data.db`).
    Original,
}

impl RecordingsCorpus {
    /// Accepts the original aliases (`new`, `live`, `main`, `paper`, …).
    pub fn parse(name: Option<&str>) -> Result<Self> {
        let key = name.unwrap_or("unseen").trim().to_ascii_lowercase();
        match key.as_str() {
            "" | "default" | "unseen" | "new" | "live" | "active" => Ok(Self::Unseen),
            "original" | "main" | "paper" | "archive" | "price_data" => Ok(Self::Original),
            _ => Err(StoreError::UnknownCorpus(key)),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unseen => "unseen",
            Self::Original => "original",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DataPaths {
    pub dir: PathBuf,
    pub unseen_db: PathBuf,
    pub original_db: PathBuf,
    pub backtest_db: PathBuf,
    pub feed_db: PathBuf,
    pub newpairs_db: PathBuf,
}

impl DataPaths {
    /// All databases under `dir` with the original file names.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        DataPaths {
            unseen_db: dir.join("unseen_database.db"),
            original_db: dir.join("price_data.db"),
            backtest_db: dir.join("backtest_data.db"),
            feed_db: dir.join("feed_data.db"),
            newpairs_db: dir.join("newpairs_data.db"),
            dir,
        }
    }

    /// `PUMPCHART_DATA_DIR` (default `./data`), with the original
    /// `PUMPCHART_PRICE_DB` / `PUMPCHART_ORIGINAL_DB` overrides.
    pub fn from_env() -> Self {
        let dir = std::env::var_os("PUMPCHART_DATA_DIR").map_or_else(|| PathBuf::from("data"), PathBuf::from);
        let mut p = Self::in_dir(dir);
        if let Some(v) = std::env::var_os("PUMPCHART_PRICE_DB").filter(|v| !v.is_empty()) {
            p.unseen_db = v.into();
        }
        if let Some(v) = std::env::var_os("PUMPCHART_ORIGINAL_DB").filter(|v| !v.is_empty()) {
            p.original_db = v.into();
        }
        p
    }

    pub fn recordings(&self, corpus: RecordingsCorpus) -> &Path {
        match corpus {
            RecordingsCorpus::Unseen => &self.unseen_db,
            RecordingsCorpus::Original => &self.original_db,
        }
    }
}
