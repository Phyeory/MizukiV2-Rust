//! 32-byte public keys, base58, and program-derived addresses.

use std::fmt;
use std::str::FromStr;

use curve25519_dalek::edwards::CompressedEdwardsY;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Pubkey(pub [u8; 32]);

#[derive(Debug, thiserror::Error)]
#[error("invalid public key {0:?}")]
pub struct BadPubkey(pub String);

impl FromStr for Pubkey {
    type Err = BadPubkey;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let v = bs58::decode(s).into_vec().map_err(|_| BadPubkey(s.into()))?;
        let a: [u8; 32] = v.try_into().map_err(|_| BadPubkey(s.into()))?;
        Ok(Pubkey(a))
    }
}

impl fmt::Display for Pubkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&bs58::encode(self.0).into_string())
    }
}

impl fmt::Debug for Pubkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pubkey({self})")
    }
}

impl Pubkey {
    pub fn from_slice(b: &[u8]) -> Option<Self> {
        b.get(..32)?.try_into().ok().map(Pubkey)
    }

    pub fn is_on_curve(&self) -> bool {
        CompressedEdwardsY(self.0).decompress().is_some()
    }

    /// `Pubkey::find_program_address`: the highest bump whose hash is off
    /// the ed25519 curve.
    pub fn find_program_address(seeds: &[&[u8]], program: &Pubkey) -> Option<(Pubkey, u8)> {
        (0..=255u8).rev().find_map(|bump| {
            let mut h = Sha256::new();
            seeds.iter().for_each(|s| h.update(s));
            h.update([bump]);
            h.update(program.0);
            h.update(b"ProgramDerivedAddress");
            let k = Pubkey(h.finalize().into());
            (!k.is_on_curve()).then_some((k, bump))
        })
    }
}

pub const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const TOKEN_2022_PROGRAM: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
pub const ATA_PROGRAM: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";

fn key(s: &str) -> Pubkey {
    Pubkey::from_str(s).unwrap_or_default()
}

/// pump.fun bonding-curve PDA of a mint.
pub fn bonding_curve(mint: &str) -> Option<Pubkey> {
    let m = Pubkey::from_str(mint).ok()?;
    Pubkey::find_program_address(&[b"bonding-curve", &m.0], &key(crate::PUMP_PROGRAM)).map(|p| p.0)
}

/// Associated token account of `owner` for `mint` (classic token program).
pub fn associated_token_account(owner: &Pubkey, mint: &Pubkey) -> Option<Pubkey> {
    associated_token_account_for(owner, mint, TOKEN_PROGRAM)
}

/// Associated token account of `owner` for `mint` under `token_program`.
pub fn associated_token_account_for(owner: &Pubkey, mint: &Pubkey, token_program: &str) -> Option<Pubkey> {
    Pubkey::find_program_address(&[&owner.0, &key(token_program).0, &mint.0], &key(ATA_PROGRAM)).map(|p| p.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base58_round_trip() {
        let k = Pubkey::from_str(crate::WSOL_MINT).unwrap_or_default();
        assert_eq!(k.to_string(), crate::WSOL_MINT);
        assert!(Pubkey::from_str("not-a-key").is_err());
    }

    #[test]
    fn pda_matches_solders() {
        // solders: Pubkey.find_program_address([b"bonding-curve", bytes(WSOL)], PUMP)
        let pda = bonding_curve(crate::WSOL_MINT).map(|p| p.to_string());
        assert_eq!(pda.as_deref(), Some(EXPECTED_CURVE));
    }

    // Reference values from an independent Python implementation
    // (sha256 + ed25519 decompression check).
    const EXPECTED_CURVE: &str = "6PiyjiAPkp2KdZtqkyQYzVsD1Prv7t8v4TaYd8ip4YFd";

    #[test]
    fn ata_matches_reference() {
        let owner = Pubkey::from_str(crate::PUMP_PROGRAM).unwrap_or_default();
        let mint = Pubkey::from_str(crate::WSOL_MINT).unwrap_or_default();
        let ata = associated_token_account(&owner, &mint).map(|p| p.to_string());
        assert_eq!(ata.as_deref(), Some("39kquuPyNNW4j8eU3EznjknQgc47f8u2CY4QQAC7RXg6"));
    }
}
