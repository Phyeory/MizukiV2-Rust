//! PumpSwap effective-basis pricing (iter94).
//!
//! Post-graduation PumpSwap pools price swaps on `quote_vault + V`, with a
//! protocol virtual credit `V` (measured 17.5845 SOL on current pools).
//! Live feeds are priced on this basis.  Recordings started before
//! [`VR_FIX_EPOCH`] stored the raw vault ratio; at load time their
//! pool-era candles are lifted by `(pool_sol + V) / pool_sol`, using the
//! per-mint resolution cached in the `pool_virtual_resolves` sidecar of the
//! active corpus.  Resolving uncached mints (DexScreener → pool account) is
//! a network step owned by the `chain` crate; this loader never fetches.
//!
//! Kill switch: `PUMPCHART_DISABLE_VR_FIX=1` disables every correction.

use std::path::Path;

use domain::Candle;
use rusqlite::{OptionalExtension, params};

use crate::conn::{now, ro, rw};

/// Deploy moment of the effective-basis feed; later recordings are
/// already on the executable basis.
pub const VR_FIX_EPOCH: f64 = 1_790_395_000.0;
/// Measured protocol constant for current pools (decode sanity band).
pub const EXPECTED_V_SOL: f64 = 17.584_505_637;

const SIDECAR_DDL: &str = "CREATE TABLE IF NOT EXISTS pool_virtual_resolves (
    mint             TEXT PRIMARY KEY,
    v_sol            REAL NOT NULL,
    pool_address     TEXT DEFAULT '',
    pair_created_at   REAL,
    resolved_at       REAL NOT NULL
)";

/// A mint's resolved PumpSwap pool (`v_sol == 0` = no correction).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PoolResolution {
    pub pool_address: String,
    pub v_sol: f64,
    /// Pool creation (= migration) time, Unix seconds.
    pub pair_created_at: Option<f64>,
}

pub fn enabled() -> bool {
    !matches!(
        std::env::var("PUMPCHART_DISABLE_VR_FIX").ok().as_deref(),
        Some(v) if !v.is_empty() && v != "0" && v != "false" && v != "False"
    )
}

/// Cached resolution from the sidecar, if any.
pub fn load_resolution(sidecar: &Path, mint: &str) -> Option<PoolResolution> {
    let c = ro(sidecar).ok()?;
    c.query_row("SELECT v_sol, pool_address, pair_created_at FROM pool_virtual_resolves WHERE mint = ?", [mint], |r| {
        Ok(PoolResolution {
            v_sol: r.get::<_, Option<f64>>(0)?.unwrap_or(0.0),
            pool_address: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            pair_created_at: r.get::<_, Option<f64>>(2)?.filter(|t| *t != 0.0),
        })
    })
    .optional()
    .ok()
    .flatten()
}

/// Persist a resolution (positive or negative) to the sidecar.
pub fn store_resolution(sidecar: &Path, mint: &str, res: &PoolResolution) -> crate::Result<()> {
    let c = rw(sidecar)?;
    c.execute(SIDECAR_DDL, [])?;
    c.execute(
        "INSERT OR REPLACE INTO pool_virtual_resolves (mint, v_sol, pool_address, pair_created_at, resolved_at)
         VALUES (?, ?, ?, ?, ?)",
        params![mint, res.v_sol, res.pool_address, res.pair_created_at, now()],
    )?;
    Ok(())
}

/// Multiplicative tape → executable correction for one vault depth.
pub fn wedge_factor(vault_sol: f64, v_sol: f64) -> f64 {
    if vault_sol <= 0.0 || v_sol <= 0.0 { 1.0 } else { (vault_sol + v_sol) / vault_sol }
}

/// Lift a pre-epoch recording's pool-era candles (O/H/L/C and market cap)
/// to the executable basis; the curve-era prefix and volumes are untouched.
/// Without a known graduation time nothing is corrected.  Returns the
/// number of corrected candles.
pub fn correct_candles(candles: &mut [Candle], started_at: f64, pool: Option<&PoolResolution>) -> usize {
    if !enabled() || candles.is_empty() || (started_at != 0.0 && started_at >= VR_FIX_EPOCH) {
        return 0;
    }
    let Some(pool) = pool.filter(|p| p.v_sol != 0.0) else { return 0 };
    let Some(boundary) = pool.pair_created_at.map(|t| t - 1.0) else { return 0 };
    let mut n = 0;
    for c in candles.iter_mut().filter(|c| (c.time as f64) >= boundary) {
        let k = wedge_factor(c.pool_sol, pool.v_sol);
        if k == 1.0 {
            continue;
        }
        c.open *= k;
        c.high *= k;
        c.low *= k;
        c.close *= k;
        if c.market_cap_usd != 0.0 {
            c.market_cap_usd *= k;
        }
        n += 1;
    }
    n
}

/// `virtual_quote_reserves` (lamports) from a PumpSwap pool account; 0 when
/// the layout predates the virtual-liquidity rollout or fails sanity.
pub fn decode_virtual_quote_lamports(pool_data: &[u8]) -> u64 {
    const DISC: [u8; 8] = [0xf1, 0x9a, 0x6d, 0x04, 0x11, 0xb1, 0x6d, 0xbc];
    const OFFSET: usize = 8 + 1 + 2 + 32 * 6 + 8 + 32 + 2;
    if pool_data.len() < OFFSET + 16 || pool_data[..8] != DISC {
        return 0;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&pool_data[OFFSET..OFFSET + 8]);
    let vq = i64::from_le_bytes(b);
    if vq <= 0 || vq as f64 > 10_000.0 * 1e9 { 0 } else { vq as u64 }
}

/// Base mint bytes of a PumpSwap pool account (layout validation).
pub fn pool_base_mint(pool_data: &[u8]) -> Option<[u8; 32]> {
    const OFFSET: usize = 8 + 1 + 2 + 32;
    pool_data.get(OFFSET..OFFSET + 32).and_then(|s| s.try_into().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candle(time: i64, price: f64, pool: f64) -> Candle {
        Candle {
            time,
            open: price,
            high: price,
            low: price,
            close: price,
            pool_sol: pool,
            market_cap_usd: 1000.0,
            ..Candle::default()
        }
    }

    #[test]
    fn lifts_only_pool_era_of_pre_epoch_tapes() {
        let pool = PoolResolution { pool_address: "p".into(), v_sol: 17.5845, pair_created_at: Some(100.0) };
        let mut c = vec![candle(50, 1.0, 80.0), candle(100, 1.0, 50.0)];
        assert_eq!(correct_candles(&mut c, 10.0, Some(&pool)), 1);
        assert_eq!(c[0].close, 1.0);
        assert!((c[1].close - (50.0 + 17.5845) / 50.0).abs() < 1e-15);
        let mut post = vec![candle(100, 1.0, 50.0)];
        assert_eq!(correct_candles(&mut post, VR_FIX_EPOCH + 1.0, Some(&pool)), 0);
    }
}
