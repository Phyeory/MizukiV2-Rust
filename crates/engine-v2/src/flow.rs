//! Taker-flow history (EVR) and the holder-flow event index.

use std::collections::{BTreeMap, VecDeque};

use domain::{HolderFlowEvent, Tick};

use crate::config::V2Config;

#[derive(Debug, Clone, Copy)]
struct Second {
    time: i64,
    buy: f64,
    sell: f64,
}

/// The last 300 seconds that carried taker volume.
#[derive(Debug, Clone, Default)]
pub struct FlowHistory {
    rows: VecDeque<Second>,
}

impl FlowHistory {
    pub fn record(&mut self, t: &Tick) {
        if t.buy_volume + t.sell_volume <= 0.0 {
            return;
        }
        match self.rows.back_mut() {
            Some(last) if last.time == t.time => {
                last.buy = t.buy_volume;
                last.sell = t.sell_volume;
            }
            _ => {
                self.rows.push_back(Second { time: t.time, buy: t.buy_volume, sell: t.sell_volume });
                if self.rows.len() > 300 {
                    self.rows.pop_front();
                }
            }
        }
    }

    fn window(&self, now: i64, seconds: i64) -> impl Iterator<Item = &Second> {
        let cutoff = now - seconds;
        self.rows.iter().rev().take_while(move |r| r.time >= cutoff)
    }

    /// Trailing taker buy share, `None` below `min_volume` SOL.
    pub fn buy_ratio(&self, now: i64, seconds: i64, min_volume: f64) -> Option<f64> {
        let (mut b, mut s) = (0.0, 0.0);
        for r in self.window(now, seconds) {
            b += r.buy;
            s += r.sell;
        }
        let tot = b + s;
        (!self.rows.is_empty() && tot >= min_volume).then(|| b / (tot + 1e-9))
    }

    /// Largest single-second sell share of trailing sell flow.
    pub fn max_second_sell_share(&self, now: i64, seconds: i64, min_volume: f64) -> Option<f64> {
        let (mut max_sec, mut tot) = (0.0_f64, 0.0);
        for r in self.window(now, seconds) {
            if r.sell > max_sec {
                max_sec = r.sell;
            }
            tot += r.sell;
        }
        (!self.rows.is_empty() && tot >= min_volume).then(|| max_sec / (tot + 1e-9))
    }
}

/// Holder-flow events indexed by second.
#[derive(Debug, Clone, Default)]
pub struct HolderFlowIndex {
    by_time: BTreeMap<i64, Vec<HolderFlowEvent>>,
}

/// Verified insider provenance tags (the anonymous "whale" tag excluded).
const DEV_TAGS: [&str; 4] = ["dev", "sniper", "bundler", "rat_trader"];

impl HolderFlowIndex {
    pub fn extend(&mut self, events: &[HolderFlowEvent]) {
        for e in events {
            self.by_time.entry(e.time).or_default().push(e.clone());
        }
    }

    fn qualifies(e: &HolderFlowEvent, cfg: &V2Config) -> bool {
        e.side == "sell"
            && e.amount_usd >= cfg.v2_holder_flow_min_usd
            && (cfg.v2_holder_flow_require_tag <= 0.0 || DEV_TAGS.contains(&e.tag.as_str()))
    }

    /// Most recent qualifying dev/insider sell in `[now - window, now]`.
    pub fn recent_dev_sell(&self, now: i64, window: i64, cfg: &V2Config) -> Option<&HolderFlowEvent> {
        if window < 0 {
            return None;
        }
        self.by_time
            .range(now - window..=now)
            .rev()
            .find_map(|(_, evs)| evs.iter().find(|e| Self::qualifies(e, cfg)))
    }
}
