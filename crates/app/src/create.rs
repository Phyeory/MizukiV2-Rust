//! Live-session creation, shared by the live socket and autofeed spawns.
//!
//! A session needs the backend wallet key (set via
//! `POST /api/live/private_key`) and a dashboard-pushed buy size; it is
//! refused at the session cap, and V2 sessions must calibrate on the mint's
//! own pre-session history (one calibration at a time).

use std::sync::Arc;
use std::time::Duration;

use domain::ParamMap;
use live::{BookConfig, Trader};
use serde_json::{Value, json};
use sources::pumpfun::LiveSource;

use crate::session::{LiveSession, NewSession, now, tape_tripwire};
use crate::state::{AppState, lock};

#[derive(Debug, Clone)]
pub struct CreateReq {
    pub mint: String,
    pub buy_size: Option<f64>,
    pub sell_slippage_bps: Option<u32>,
    pub buy_slippage_bps: Option<u32>,
    pub priority_fee: Option<u64>,
    pub skip_sim: bool,
    pub params: ParamMap,
    pub engine_version: u8,
    /// Extra fleet engines (deduplicated, primary excluded).
    pub engine_versions: Vec<u8>,
    pub timeframe: String,
    pub token_name: String,
    pub token_symbol: String,
    pub resolved: Option<(Option<Value>, LiveSource)>,
    /// Autofeed spawn already holding a pending-spawn slot.
    pub reserved_spawn: bool,
    pub creator: String,
}

impl CreateReq {
    pub fn new(mint: &str) -> Self {
        CreateReq {
            mint: mint.to_string(),
            buy_size: None,
            sell_slippage_bps: None,
            buy_slippage_bps: None,
            priority_fee: None,
            skip_sim: true,
            params: ParamMap::new(),
            engine_version: 2,
            engine_versions: Vec::new(),
            timeframe: "1s".into(),
            token_name: String::new(),
            token_symbol: String::new(),
            resolved: None,
            reserved_spawn: false,
            creator: String::new(),
        }
    }
}

#[derive(Debug)]
pub enum Refused {
    NoKey,
    NoBuySize,
    AtCapacity(usize),
    /// Polled-price tokens have no trade tape to trade on.
    NoTape,
    Failed(String),
}

pub enum Outcome {
    Existing(Arc<LiveSession>),
    Created(Arc<LiveSession>),
    Refused(Refused),
}

/// Resolve user input to `(mint, info, source)` under the resolve gate.
pub async fn resolve(app: &AppState, input: &str) -> (String, Option<Value>, LiveSource) {
    let _permit = app.resolve_gate.acquire().await;
    match tokio::time::timeout(Duration::from_secs(20), sources::pumpfun::resolve_input(input)).await {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!("resolve_input timed out for {input} — using raw mint");
            (input.to_string(), None, LiveSource::Pumpportal)
        }
    }
}

pub async fn get_or_create(app: &Arc<AppState>, mut req: CreateReq) -> Outcome {
    if let Some(s) = app.active_session(&req.mint) {
        return Outcome::Existing(s);
    }
    if app.keys.keypair().is_none() {
        return Outcome::Refused(Refused::NoKey);
    }
    let Some(buy_size) = req.buy_size.filter(|b| *b > 0.0) else {
        tracing::warn!(mint = %req.mint, "[LIVE] refusing session: no buy size from the dashboard");
        return Outcome::Refused(Refused::NoBuySize);
    };
    // Refuse at the cap before any network resolution.
    if !app.slot_available(req.reserved_spawn) {
        return Outcome::Refused(Refused::AtCapacity(app.session_cap()));
    }
    let (mut info, mut source) = match req.resolved.take() {
        Some(r) => r,
        None => {
            let (mint, info, src) = resolve(app, &req.mint).await;
            req.mint = mint;
            (info, src)
        }
    };
    if let Some(s) = app.active_session(&req.mint) {
        return Outcome::Existing(s);
    }
    if req.reserved_spawn && source == LiveSource::Dexscreener {
        let (_, i, s) = resolve(app, &req.mint).await;
        (info, source) = (i.or(info), s);
        if source == LiveSource::Dexscreener {
            tracing::warn!(mint = %req.mint, "[LIVE] autofeed spawn refused: DexScreener-only price, a zero-volume tape is not tradeable");
            return Outcome::Refused(Refused::NoTape);
        }
    }
    let field = |k: &str| info.as_ref().and_then(|i| i[k].as_str()).unwrap_or("").to_string();
    if req.token_name.is_empty() {
        req.token_name = field("name");
    }
    if req.token_symbol.is_empty() {
        req.token_symbol = field("symbol");
    }

    // One creator per mint (Python `asyncio.shield(inflight)`): concurrent
    // callers for the same mint await the SAME detached creation, however
    // long calibration takes — no poll-and-give-up deadline.  The creation
    // runs in a spawned task publishing its single result on a watch
    // channel, so a caller disconnecting mid-calibration never aborts it
    // for the other waiters (shield semantics).
    let mint_key = req.mint.clone();
    let shared_rx = {
        let map = lock(&app.creating);
        map.get(&mint_key).cloned()
    };
    if let Some(mut rx) = shared_rx {
        return match rx.wait_for(Option::is_some).await {
            Ok(slot) => match slot.clone().expect("waited for Some") {
                Ok(arc) => Outcome::Existing(arc),
                Err(e) => Outcome::Refused(Refused::Failed(e)),
            },
            Err(_) => Outcome::Refused(Refused::Failed("concurrent creation failed".into())),
        };
    }
    if !app.slot_available(req.reserved_spawn) {
        let cap = app.session_cap();
        tracing::warn!(%mint_key, "[LIVE] refusing new session — at capacity ({cap})");
        return Outcome::Refused(Refused::AtCapacity(cap));
    }
    let (tx, rx) = tokio::sync::watch::channel(None);
    lock(&app.creating).insert(mint_key.clone(), rx);
    let app2 = app.clone();
    let mint2 = mint_key.clone();
    tokio::spawn(async move {
        let result = match create(&app2, req, buy_size, info, source).await {
            Ok(Outcome::Created(s)) | Ok(Outcome::Existing(s)) => Ok(s),
            Ok(Outcome::Refused(r)) => Err(format!("{r:?}")),
            Err(e) => {
                tracing::error!(%mint2, "[LIVE] session creation failed: {e:#}");
                Err(e.to_string())
            }
        };
        let _ = tx.send(Some(result));
    });
    // The creator itself is a waiter on the shared result (shield).
    let mut mine = lock(&app.creating).get(&mint_key).cloned().expect("just inserted");
    let joined = mine.wait_for(Option::is_some).await;
    lock(&app.creating).remove(&mint_key);
    match joined {
        Ok(slot) => match slot.clone().expect("waited for Some") {
            Ok(s) => Outcome::Created(s),
            Err(e) => {
                // `create()` refusals surface as strings here; map the cap
                // refusal back to its typed outcome for callers.
                if e.starts_with("AtCapacity") {
                    Outcome::Refused(Refused::AtCapacity(app.session_cap()))
                } else {
                    Outcome::Refused(Refused::Failed(e))
                }
            }
        },
        Err(_) => Outcome::Refused(Refused::Failed("concurrent creation failed".into())),
    }
}

fn fleet(primary: u8, extra: &[u8]) -> Vec<u8> {
    let mut out = vec![primary];
    for v in extra {
        if engines::VERSIONS.contains(v) && !out.contains(v) {
            out.push(*v);
        }
    }
    out
}

/// V2 sessions calibrate on the mint's own history before trading.
async fn calibrate(
    app: &Arc<AppState>,
    mint: &str,
    started_at: f64,
    params: ParamMap,
) -> anyhow::Result<(ParamMap, Value)> {
    let mut params = params;
    let stripped = calibration::strip_stale_sde_echo(&mut params);
    let _permit = app.calibration_gate.acquire().await?;
    let (db, corpora, mint_s) = (
        app.recordings.clone(),
        calibration::Corpora { unseen: app.paths.unseen_db.clone(), original: app.paths.original_db.clone() },
        mint.to_string(),
    );
    let (merged, mut audit) = tokio::task::spawn_blocking(move || {
        let chain = sources::history::ChainFetch;
        let req = calibration::Request {
            mint: &mint_s,
            started_at,
            params: &params,
            db: &db,
            corpora: &corpora,
            persist: true,
            chain: Some(&chain),
        };
        calibration::initialize(&req)
    })
    .await??;
    if audit["source"] != "mint_history" {
        anyhow::bail!("mint_history_required: no pre-session same-mint calibration (source={})", audit["source"]);
    }
    if !stripped.is_empty() {
        audit["stripped_stale_echo"] = Value::Object(stripped);
    }
    Ok((merged, audit))
}

async fn create(
    app: &Arc<AppState>,
    req: CreateReq,
    buy_size: f64,
    info: Option<Value>,
    source: LiveSource,
) -> anyhow::Result<Outcome> {
    let versions = fleet(req.engine_version, &req.engine_versions);
    let started_at = now();
    let (params, audit) = if versions.contains(&2) {
        calibrate(app, &req.mint, started_at, req.params.clone()).await?
    } else {
        (req.params.clone(), json!({}))
    };
    let stored = app.settings.get();
    let mut ts = stored.trade_settings(buy_size / versions.len() as f64);
    if let Some(v) = req.sell_slippage_bps {
        ts.slippage_bps = v;
    }
    if let Some(v) = req.buy_slippage_bps {
        ts.buy_slippage_bps = v;
    }
    if let Some(v) = req.priority_fee {
        ts.priority_fee = v;
    }
    ts.skip_simulation = req.skip_sim;
    let mut cfg = BookConfig::new(&req.mint, ts.buy_size_sol);
    cfg.min_market_cap_usd = 3_000.0;
    cfg.mcap_floor_frac = app.autofeed.config().mcap_floor_frac;

    let mut traders = Vec::with_capacity(versions.len());
    for v in &versions {
        let engine = engines::create(*v, &params)?;
        let Some(kp) = app.keys.keypair() else { anyhow::bail!("wallet key was removed during session creation") };
        let meta = json!({"engine_kwargs": params, "calibration_audit": audit});
        let t = Trader::new(engine, cfg.clone(), ts, kp, &app.log_root, meta)?;
        t.start_watchdog();
        traders.push(t);
    }
    let rec_id =
        app.recordings.create(&req.mint, &req.timeframe, &req.token_name, &req.token_symbol, Some(started_at))?;
    lock(&app.live_recording_ids).insert(rec_id);
    let session = LiveSession::new(NewSession {
        mint: req.mint.clone(),
        token_name: req.token_name,
        token_symbol: req.token_symbol,
        timeframe: req.timeframe,
        creator: req.creator,
        token_info: info,
        source,
        traders,
        engine_versions: versions,
        rec_id,
        calibration: audit,
    });
    {
        let mut sessions = lock(&app.sessions);
        if let Some(existing) = sessions.get(&req.mint).filter(|s| !s.is_cancelled()) {
            let existing = Arc::clone(existing);
            drop(sessions);
            for t in &session.traders {
                t.close();
            }
            let _ = app.recordings.stop(rec_id);
            return Ok(Outcome::Existing(existing));
        }
        sessions.insert(req.mint.clone(), Arc::clone(&session));
    }
    tracing::info!(mint = %req.mint, rec_id, "[LIVE] session created");
    tokio::spawn(Arc::clone(&session).run(Arc::clone(app)));
    tokio::spawn(tape_tripwire(Arc::clone(&session), Arc::clone(app)));
    Ok(Outcome::Created(session))
}
