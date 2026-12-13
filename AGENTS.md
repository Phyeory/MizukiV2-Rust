# AGENTS.md

Notes for anyone (human or agent) changing this repo. Read
[README.md](README.md) for running it and
[docs/MIGRATION.md](docs/MIGRATION.md) for history and known divergences.

## Invariants (do not break)

- **One pipeline.** Backtest (`simulate::ForwardTester`), paper chart
  (`/ws/{mint}`) and live (`live::Book`) feed the engine the same 4-state
  expansion (`Candle::states()`, the only expander), execute at the signal
  instant, and force-close at tape end with `recording_ended`. Delay knobs
  live on the engine config (`ExecutionPolicy`), never in the drivers.
- **One engine path.** `engines::create(version, params)` returns a
  `Box<dyn domain::Engine>`. V2 is the production default; V1 is kept.
  Knob structs (`domain::knobs!`) are the single source of defaults; the
  dashboard fetches them from `GET /api/engine/defaults` and sends only
  overrides. Never hand-copy a default into the frontend.
- **Determinism.** V2 uses a seeded PCG64 (seed 42). Same tape and params
  give the same trades.
- **Pricing basis.** PumpSwap prices use the effective basis with protocol
  virtual credit V = 17.5845 SOL (`store::basis`); `PUMPCHART_DISABLE_VR_FIX=1`
  turns it off.
- **Schemas.** SQLite files and tables stay read/write compatible with the
  original databases: add columns or tables, never drop or rename.
- **Frozen policy values** (gates, floors, slippage, caps) are ported
  defaults. Change them only with a backtest (`paired-diff`) to justify it.
- **Secrets.** The wallet key enters only via `POST /api/live/private_key`
  and is stored in `data/live_key.json`. It never goes in a URL, a log,
  browser storage or git.
- **Tests stay offline.** No network, no wallet, no real data dir; use
  temp dirs and the fixtures in `tests/fixtures/`.

## Crate map

| Crate | Role |
|---|---|
| `domain` | Pure types: candles, ticks, trades, `Engine` trait, knob macro, CPython/NumPy-exact numerics |
| `engine-v1`, `engine-v2` | The two strategy engines |
| `engines` | Factory + defaults (`create`, `defaults`); V2 update bench |
| `simulate` | Forward tester, intrabar pricing, tape replay |
| `store` | SQLite: recordings, backtests, feed DB, pool-basis sidecar |
| `calibration` | V2 tick-0 calibration ladder (cache → same-mint history → chain → population → defaults) |
| `backtest` | Per-recording driver, rayon batches, results files; bins `backtest`, `aggregate`, `paired-diff` |
| `chain` | Solana keys/PDAs, account decoding, failover RPC, account-subscription hub, tx parse/sign |
| `sources` | DexScreener, pump.fun, PumpPortal, GeckoTerminal pulse, RugCheck, SOL/USD, live price feeds, dev-flow |
| `screen` | Holder forensics, trade-flow quality, tape integrity |
| `feed` | Autofeed: discovery, gates, auto-tune, screens, candidate queue (`Host` trait to spawn sessions) |
| `live` | Live book (sync state machine emitting `Effect`s) and the async Jupiter/RPC executor, journal, fleet registry |
| `app` | axum server: REST + WebSocket routes, live sessions, recorder, autofeed host, static frontend |
| `frontend/` | Original dashboard served verbatim (`index.html`, `js/app.js`, `css/style.css` — byte-identical to the Python app). `src/` (old TypeScript rewrite) and `dist/` legacy build unused |

## Conventions

- Errors: `thiserror` in library crates; `anyhow` only in bins and `app`.
  No `unwrap`/`expect` outside tests (clippy enforces this).
- Files stay under 800 lines. No `utils`/`common`/`helpers` modules.
- Never hold a `std::sync::Mutex` guard across `.await`. Run blocking
  SQLite and calibration work under `spawn_blocking`.
- Parity fixtures: regenerate them with `tools/golden/*.py` against a
  scratch copy of the DBs, never the live data dir.

## Commands

```sh
cargo test --workspace && cargo clippy --workspace --all-targets && cargo fmt --check
cargo run --release -p app                     # server on :8000
cargo bench -p engines                         # V2 update throughput
```
