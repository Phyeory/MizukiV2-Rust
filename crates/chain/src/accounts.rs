//! Account-data decoders (PumpSwap pool, SPL token/mint, pump.fun curve).

use base64::Engine as _;

use crate::Pubkey;

/// Decode a JSON-RPC `["<base64>", "base64"]` data field.
pub fn b64_data(v: &serde_json::Value) -> Option<Vec<u8>> {
    let s = v.get(0).and_then(serde_json::Value::as_str)?;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

fn u64_le(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes)
}

/// PumpSwap pool account (borsh, packed).
#[derive(Debug, Clone, PartialEq)]
pub struct PoolAccount {
    pub creator: Pubkey,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub lp_mint: Pubkey,
    pub pool_base_token_account: Pubkey,
    pub pool_quote_token_account: Pubkey,
    pub lp_supply: u64,
    pub coin_creator: Pubkey,
    /// Protocol virtual quote credit (0 on pre-rollout layouts).
    pub virtual_quote_reserves: u64,
}

pub fn decode_pool(data: &[u8]) -> Option<PoolAccount> {
    let k = |at: usize| Pubkey::from_slice(data.get(at..)?);
    Some(PoolAccount {
        creator: k(11)?,
        base_mint: k(43)?,
        quote_mint: k(75)?,
        lp_mint: k(107)?,
        pool_base_token_account: k(139)?,
        pool_quote_token_account: k(171)?,
        lp_supply: u64_le(data, 203)?,
        coin_creator: k(211)?,
        virtual_quote_reserves: store::basis::decode_virtual_quote_lamports(data),
    })
}

/// SPL token account balance (raw units).
pub fn token_amount(data: &[u8]) -> Option<u64> {
    u64_le(data, 64)
}

pub fn mint_decimals(data: &[u8]) -> Option<u8> {
    data.get(44).copied()
}

pub fn mint_supply(data: &[u8]) -> Option<u64> {
    u64_le(data, 36)
}

/// pump.fun bonding curve `(virtual_token_reserves, virtual_sol_reserves)`.
pub fn bonding_curve(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() < 41 {
        return None;
    }
    Some((u64_le(data, 8)?, u64_le(data, 16)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_layout_offsets() {
        let mut d = vec![0u8; 300];
        d[43..75].copy_from_slice(&[7u8; 32]);
        d[203..211].copy_from_slice(&42u64.to_le_bytes());
        d[211..243].copy_from_slice(&[9u8; 32]);
        let p = decode_pool(&d).unwrap_or_else(|| unreachable!());
        assert_eq!(p.base_mint, Pubkey([7; 32]));
        assert_eq!(p.lp_supply, 42);
        assert_eq!(p.coin_creator, Pubkey([9; 32]));
        assert_eq!(p.virtual_quote_reserves, 0);
    }
}
