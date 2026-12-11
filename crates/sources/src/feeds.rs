//! Live price feeds, one task per consumer, all yielding [`Trade`]s:
//!
//! * PumpPortal — bonding-curve trades (shared hub).
//! * PumpSwap vault diffs — the pool's base/quote vault balances over the
//!   shared account-subscription websocket, priced on `(quote + V) / base`;
//!   a 1 s heartbeat repeats the last state while the pool is quiet.
//! * DexScreener poll — synthetic price observations (fallback).
//!
//! A feed task ends when its receiver is dropped.

use std::sync::OnceLock;
use std::time::Duration;

use chain::accounts::{self, PoolAccount};
use chain::hub::AccountHub;
use chain::{RpcClient, WSOL_MINT};
use domain::{Trade, TxType};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::{dexscreener, f, pumpportal, s};

/// Where a session's prints come from.
#[derive(Debug, Clone, PartialEq)]
pub enum PriceFeed {
    PumpPortal { mint: String },
    PumpSwap { pair: String },
    DexScreener { query: String, poll: Duration },
}

impl PriceFeed {
    /// Start the feed; prints arrive on the returned channel.
    pub fn start(self) -> mpsc::Receiver<Trade> {
        match self {
            PriceFeed::PumpPortal { mint } => {
                let (tx, rx) = mpsc::channel(512);
                tokio::spawn(async move {
                    let mut stream = pumpportal::TradeHub::shared().subscribe(&mint);
                    while let Some(t) = stream.rx.recv().await {
                        if tx.send(t).await.is_err() {
                            return;
                        }
                    }
                });
                rx
            }
            PriceFeed::PumpSwap { pair } => {
                let (tx, rx) = mpsc::channel(512);
                tokio::spawn(pumpswap(pair, tx));
                rx
            }
            PriceFeed::DexScreener { query, poll } => {
                let (tx, rx) = mpsc::channel(64);
                tokio::spawn(dex_poll(query, poll, tx));
                rx
            }
        }
    }
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

async fn dex_poll(query: String, poll: Duration, tx: mpsc::Sender<Trade>) {
    while !tx.is_closed() {
        if let Some(pair) = dexscreener::search(&query).await {
            let price = f(&pair["priceNative"]);
            let mcap_usd = dexscreener::market_cap(&pair);
            let price_usd = f(&pair["priceUsd"]);
            let sol_usd = if price > 0.0 && price_usd > 0.0 { price_usd / price } else { 0.0 };
            if price > 0.0 {
                let t = Trade {
                    mint: s(&pair["baseToken"]["address"]),
                    tx_type: TxType::Update,
                    price,
                    timestamp: now(),
                    market_cap_sol: if mcap_usd > 0.0 && sol_usd > 0.0 { mcap_usd / sol_usd } else { 0.0 },
                    market_cap_usd: mcap_usd,
                    synthetic: true,
                    ..Trade::default()
                };
                if tx.send(t).await.is_err() {
                    return;
                }
            }
        }
        tokio::time::sleep(poll).await;
    }
}

/// Paced single-endpoint reads for pool loads (gentle on public RPC).
fn gated_rpc() -> &'static RpcClient {
    static RPC: OnceLock<RpcClient> = OnceLock::new();
    RPC.get_or_init(|| {
        RpcClient::new(&chain::READ_RPCS, Duration::from_millis(400)).with_timeout(Duration::from_secs(10))
    })
}

/// Live state of one PumpSwap pool.
struct Pool {
    acct: PoolAccount,
    base_decimals: i32,
    quote_decimals: i32,
    base_raw: u64,
    quote_raw: u64,
    quote_usd: f64,
    sol_usd: f64,
    mcap_usd: f64,
    mcap_sol: f64,
    implied_supply: f64,
    last_emitted: Option<(u64, u64)>,
}

#[derive(Debug)]
enum LoadError {
    NotPumpSwap,
    Transient,
}

impl Pool {
    async fn load(pair: &str) -> Result<Pool, LoadError> {
        let rpc = gated_rpc();
        let data = rpc.account(pair).await.map_err(|_| LoadError::Transient)?.ok_or(LoadError::NotPumpSwap)?;
        let acct = accounts::decode_pool(&data).ok_or(LoadError::NotPumpSwap)?;
        let keys = [acct.base_mint, acct.quote_mint, acct.pool_base_token_account, acct.pool_quote_token_account]
            .map(|k| k.to_string());
        let vals = rpc.accounts(&keys).await.map_err(|_| LoadError::Transient)?;
        let [Some(bm), Some(qm), Some(bv), Some(qv)] =
            <[Option<Vec<u8>>; 4]>::try_from(vals).map_err(|_| LoadError::NotPumpSwap)?
        else {
            return Err(LoadError::NotPumpSwap);
        };
        let num = |o: Option<u64>| o.ok_or(LoadError::NotPumpSwap);
        Ok(Pool {
            base_decimals: i32::from(accounts::mint_decimals(&bm).ok_or(LoadError::NotPumpSwap)?),
            quote_decimals: i32::from(accounts::mint_decimals(&qm).ok_or(LoadError::NotPumpSwap)?),
            base_raw: num(accounts::token_amount(&bv))?,
            quote_raw: num(accounts::token_amount(&qv))?,
            acct,
            quote_usd: 0.0,
            sol_usd: 0.0,
            mcap_usd: 0.0,
            mcap_sol: 0.0,
            implied_supply: 0.0,
            last_emitted: None,
        })
    }

    fn quote_is_sol(&self) -> bool {
        self.acct.quote_mint.to_string() == WSOL_MINT
    }

    fn base_is_sol(&self) -> bool {
        self.acct.base_mint.to_string() == WSOL_MINT
    }

    async fn refresh_market_caps(&mut self, pair_addr: &str) {
        let mut pair = dexscreener::pair(pair_addr).await;
        if pair.is_none() {
            pair = dexscreener::search(pair_addr).await;
        }
        if pair.is_none() {
            pair = dexscreener::search(&self.acct.base_mint.to_string()).await;
        }
        let Some(pair) = pair else { return };
        let mcap_usd = dexscreener::market_cap(&pair);
        let (pq, pu) = (f(&pair["priceNative"]), f(&pair["priceUsd"]));
        let quote_usd = if pu > 0.0 && pq > 0.0 { pu / pq } else { 0.0 };
        let sol_usd = if self.quote_is_sol() {
            if quote_usd > 0.0 { quote_usd } else { 0.0 }
        } else {
            let spot = crate::solusd::spot().await;
            if spot > 0.0 { spot } else { self.sol_usd }
        };
        self.mcap_usd = mcap_usd;
        self.mcap_sol = if mcap_usd > 0.0 && sol_usd > 0.0 { mcap_usd / sol_usd } else { 0.0 };
        self.quote_usd = if self.quote_is_sol() { 0.0 } else { quote_usd };
        if sol_usd > 0.0 {
            self.sol_usd = sol_usd;
        }
        if mcap_usd > 0.0 && pu > 0.0 {
            self.implied_supply = mcap_usd / pu;
        }
    }

    /// The current state as a print (`None` when unchanged unless forced).
    fn trade(&mut self, force: bool, d_base: i128, d_quote: i128) -> Option<Trade> {
        if self.base_raw == 0 {
            return None;
        }
        let key = (self.base_raw, self.quote_raw);
        if Some(key) == self.last_emitted && !force {
            return None;
        }
        self.last_emitted = Some(key);
        let bscale = 10f64.powi(self.base_decimals);
        let qscale = 10f64.powi(self.quote_decimals);
        let base = self.base_raw as f64 / bscale;
        let quote = self.quote_raw as f64 / qscale;
        if base <= 0.0 || quote <= 0.0 {
            return None;
        }
        let (q_sol, b_sol) = (self.quote_is_sol(), self.base_is_sol());
        let q2s = if self.quote_usd > 0.0 && self.sol_usd > 0.0 { self.quote_usd / self.sol_usd } else { 0.0 };
        let vq_raw = self.acct.virtual_quote_reserves as f64;
        let price = if q_sol {
            (quote + vq_raw / 1e9) / base
        } else if b_sol {
            base / quote
        } else if q2s > 0.0 {
            (quote + vq_raw / qscale) * q2s / base
        } else {
            quote / base
        };
        let (mut mcap_usd, mut mcap_sol) = (self.mcap_usd, self.mcap_sol);
        if self.sol_usd > 0.0 && self.implied_supply > 0.0 {
            mcap_usd = price * self.sol_usd * self.implied_supply;
            mcap_sol = mcap_usd / self.sol_usd;
        }
        let swap = d_base != 0 && d_quote != 0 && ((d_base > 0) != (d_quote > 0));
        let mut token_amount = d_base.unsigned_abs() as f64 / bscale;
        let mut sol_amount = 0.0;
        let mut tx_type = TxType::Update;
        if swap && (q_sol || b_sol) {
            tx_type = if q_sol {
                if d_quote > 0 { TxType::Buy } else { TxType::Sell }
            } else if d_base > 0 {
                TxType::Sell
            } else {
                TxType::Buy
            };
            sol_amount = (if q_sol { d_quote } else { d_base }).unsigned_abs() as f64 / 1e9;
        } else if swap && q2s > 0.0 {
            tx_type = if d_quote > 0 { TxType::Buy } else { TxType::Sell };
            sol_amount = d_quote.unsigned_abs() as f64 / qscale * q2s;
        }
        if tx_type == TxType::Update {
            token_amount = 0.0;
        }
        let pool_sol = if q_sol {
            self.quote_raw as f64 / 1e9
        } else if b_sol {
            self.base_raw as f64 / 1e9
        } else if q2s > 0.0 {
            quote * q2s
        } else {
            0.0
        };
        Some(Trade {
            mint: self.acct.base_mint.to_string(),
            tx_type,
            sol_amount,
            token_amount,
            price,
            timestamp: now(),
            market_cap_sol: mcap_sol,
            market_cap_usd: mcap_usd,
            synthetic: tx_type == TxType::Update,
            pool_sol,
            ..Trade::default()
        })
    }
}

async fn pumpswap(pair: String, tx: mpsc::Sender<Trade>) {
    let mut backoff = 1.0f64;
    while !tx.is_closed() {
        let mut pool = match Pool::load(&pair).await {
            Ok(p) => p,
            Err(LoadError::NotPumpSwap) => {
                tracing::warn!("[PumpSwapRPC] {}… is not a PumpSwap pool — stopping", &pair[..pair.len().min(8)]);
                return;
            }
            Err(LoadError::Transient) => {
                tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
                backoff = (backoff * 2.0).min(30.0);
                continue;
            }
        };
        pool.refresh_market_caps(&pair).await;
        if let Some(t) = pool.trade(false, 0, 0)
            && tx.send(t).await.is_err()
        {
            return;
        }
        let hub = AccountHub::shared();
        let base_acct = pool.acct.pool_base_token_account.to_string();
        let mut base_sub = hub.subscribe(&base_acct);
        let mut quote_sub = hub.subscribe(&pool.acct.pool_quote_token_account.to_string());
        let mut next_mcap = Instant::now() + Duration::from_secs(5);
        let mut last_emit = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        let (mut d_base, mut d_quote, mut dirty) = (0i128, 0i128, false);
        loop {
            tokio::select! {
                Some(u) = base_sub.rx.recv() => {
                    if let Some(a) = accounts::token_amount(&u.data) {
                        d_base += i128::from(a) - i128::from(pool.base_raw);
                        pool.base_raw = a;
                        dirty = true;
                    }
                }
                Some(u) = quote_sub.rx.recv() => {
                    if let Some(a) = accounts::token_amount(&u.data) {
                        d_quote += i128::from(a) - i128::from(pool.quote_raw);
                        pool.quote_raw = a;
                        dirty = true;
                    }
                }
                _ = tick.tick() => {
                    if tx.is_closed() {
                        return;
                    }
                    if Instant::now() >= next_mcap {
                        pool.refresh_market_caps(&pair).await;
                        next_mcap = Instant::now() + Duration::from_secs(5);
                    }
                    let out = if dirty {
                        let t = pool.trade(false, d_base, d_quote);
                        (d_base, d_quote, dirty) = (0, 0, t.is_none());
                        t
                    } else if last_emit.elapsed() >= Duration::from_secs(1) {
                        pool.trade(true, 0, 0)
                    } else {
                        None
                    };
                    if let Some(t) = out {
                        last_emit = Instant::now();
                        if tx.send(t).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
}
