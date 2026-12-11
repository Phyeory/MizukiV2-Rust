//! Signing for prebuilt (Jupiter) versioned transactions: swap in a fresh
//! blockhash and sign as the fee payer.  The key never leaves memory and is
//! loaded at runtime only.

use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};

use crate::Pubkey;

#[derive(Debug, thiserror::Error)]
pub enum TxError {
    #[error("malformed transaction")]
    Malformed,
    #[error("invalid private key")]
    BadKey,
    #[error("fee payer is not this wallet")]
    WrongPayer,
}

/// A wallet keypair (base58 64-byte keypair or 32-byte seed).
pub struct Keypair(SigningKey);

impl Keypair {
    pub fn from_base58(s: &str) -> Result<Self, TxError> {
        let raw = bs58::decode(s.trim()).into_vec().map_err(|_| TxError::BadKey)?;
        let seed: [u8; 32] = match raw.len() {
            64 | 32 => raw[..32].try_into().map_err(|_| TxError::BadKey)?,
            _ => return Err(TxError::BadKey),
        };
        let key = SigningKey::from_bytes(&seed);
        if raw.len() == 64 && key.verifying_key().as_bytes() != &raw[32..] {
            return Err(TxError::BadKey);
        }
        Ok(Keypair(key))
    }

    pub fn pubkey(&self) -> Pubkey {
        Pubkey(self.0.verifying_key().to_bytes())
    }
}

impl std::fmt::Debug for Keypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Keypair({})", self.pubkey())
    }
}

/// Solana compact-u16.
fn shortvec(b: &[u8], at: &mut usize) -> Option<usize> {
    let mut v = 0usize;
    for i in 0..3 {
        let byte = *b.get(*at)?;
        *at += 1;
        v |= usize::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Offsets inside a serialized transaction.
struct Layout {
    sig_count: usize,
    msg_start: usize,
    blockhash: usize,
    first_key: usize,
}

fn layout(tx: &[u8]) -> Option<Layout> {
    let mut at = 0;
    let sig_count = shortvec(tx, &mut at)?;
    let msg_start = at + 64 * sig_count;
    let mut m = msg_start;
    if *tx.get(m)? & 0x80 != 0 {
        m += 1; // versioned prefix
    }
    m += 3; // header
    let n_keys = shortvec(tx, &mut m)?;
    let first_key = m;
    let blockhash = m + 32 * n_keys;
    (tx.len() >= blockhash + 32 && n_keys > 0).then_some(Layout { sig_count, msg_start, blockhash, first_key })
}

/// Replace the recent blockhash (when given) and sign as the fee payer.
/// Returns the base64 wire transaction.
pub fn sign(tx_b64: &str, blockhash: Option<&str>, key: &Keypair) -> Result<String, TxError> {
    let mut tx = base64::engine::general_purpose::STANDARD.decode(tx_b64.trim()).map_err(|_| TxError::Malformed)?;
    let l = layout(&tx).ok_or(TxError::Malformed)?;
    if l.sig_count == 0 || tx[l.first_key..l.first_key + 32] != key.pubkey().0 {
        return Err(TxError::WrongPayer);
    }
    if let Some(h) = blockhash {
        let hash = bs58::decode(h).into_vec().map_err(|_| TxError::Malformed)?;
        if hash.len() != 32 {
            return Err(TxError::Malformed);
        }
        tx[l.blockhash..l.blockhash + 32].copy_from_slice(&hash);
    }
    let sig = key.0.sign(&tx[l.msg_start..]);
    let first_sig = l.msg_start - 64 * l.sig_count;
    tx[first_sig..first_sig + 64].copy_from_slice(&sig.to_bytes());
    Ok(base64::engine::general_purpose::STANDARD.encode(&tx))
}

/// The fee-payer signature (the transaction id), base58.
pub fn signature(tx_b64: &str) -> Option<String> {
    let tx = base64::engine::general_purpose::STANDARD.decode(tx_b64.trim()).ok()?;
    let mut at = 0;
    (shortvec(&tx, &mut at)? > 0).then(|| bs58::encode(&tx[at..at + 64]).into_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Verifier;

    #[test]
    fn signs_v0_message_with_fresh_blockhash() {
        let key = Keypair(SigningKey::from_bytes(&[7u8; 32]));
        // v0 message: prefix, header, 2 keys, blockhash, 0 instructions, 0 lookups
        let mut msg = vec![0x80, 1, 0, 1, 2];
        msg.extend(key.pubkey().0);
        msg.extend([5u8; 32]);
        msg.extend([0u8; 32]);
        msg.extend([0, 0]);
        let mut tx = vec![1];
        tx.extend([0u8; 64]);
        tx.extend(&msg);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&tx);
        let hash = bs58::encode([9u8; 32]).into_string();
        let signed = sign(&b64, Some(&hash), &key).unwrap_or_default();
        let raw = base64::engine::general_purpose::STANDARD.decode(signed).unwrap_or_default();
        let body = &raw[65..];
        assert_eq!(&body[5 + 64..5 + 96], &[9u8; 32]);
        let sig = ed25519_dalek::Signature::from_slice(&raw[1..65]).unwrap_or_else(|_| unreachable!());
        assert!(key.0.verifying_key().verify(body, &sig).is_ok());
        let other = Keypair(SigningKey::from_bytes(&[8u8; 32]));
        assert!(matches!(sign(&b64, None, &other), Err(TxError::WrongPayer)));
    }
}
