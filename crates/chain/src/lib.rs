//! Solana primitives shared by the recorder, the calibration fetch and the
//! live trader.  Nothing here knows about third-party market APIs (those
//! live in `sources`).

pub mod accounts;
pub mod hub;
pub mod pubkey;
pub mod rpc;
pub mod swaps;
pub mod tx;

pub use pubkey::Pubkey;
pub use rpc::{EndpointPool, RpcClient, RpcError};

/// Wrapped SOL mint.
pub const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";
/// pump.fun bonding-curve program.
pub const PUMP_PROGRAM: &str = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";

/// Free public endpoints, reads first (publicnode tolerates far more
/// per-IP load than mainnet-beta, which is kept for failover).
pub const READ_RPCS: [&str; 2] = ["https://solana-rpc.publicnode.com", "https://api.mainnet-beta.solana.com"];
/// Broadcast fan-out set (signed transactions go to all of them).
pub const BROADCAST_RPCS: [&str; 3] = [
    "https://solana-rpc.publicnode.com",
    "https://api.mainnet-beta.solana.com",
    "https://api.tatum.io/v3/blockchain/node/solana-mainnet",
];
/// Account-subscription websocket.
pub const RPC_WS: &str = "wss://api.mainnet-beta.solana.com";
