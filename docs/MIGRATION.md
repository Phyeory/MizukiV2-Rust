# Migration: Python/FastAPI → Rust

This repo replaces the Python backend (`backend/*.py`, FastAPI) and the
single-file dashboard (`frontend/js/app.js`) of the original pump-chart
repo. That repo is unchanged and served as the parity oracle: every
golden fixture in `tests/fixtures/` was generated from it by
`tools/golden/*.py`, run against scratch copies of the databases.

## Size

| | Before | After |
|---|---|---|
| Backend | 42,662 lines Python (incl. 3,854 in `analysis/`, 2,589 tests) | 22,625 lines Rust in 14 crates (plus 738 lines of integration tests and benches) |
| Frontend | 5,921 lines (4,274-line `app.js`, 1,032 HTML, 615 CSS) | 2,316 lines TS + HTML in 12 modules (largest 307), 603 CSS |
| Largest file | `live_trader.py` 5,766, `strategy_engineV2.py` 4,465, `main.py` 4,087 | under 800 everywhere (largest ~560) |

## Module map

| Python | Rust |
|---|---|
| `strategy_engine.py` (V1) | `engine-v1` |
| `strategy_engineV2.py` | `engine-v2` |
| `engine_factory.py` | `engines` |
| `forward_tester.py` | `simulate` |
| `backtester.py`, `analysis/aggregate_results.py`, paired-diff | `backtest` (+ bins `backtest`, `aggregate`, `paired-diff`) |
| `data_store.py`, `feed_store.py`, `pool_virtual_reserves.py` (DB side) | `store` |
| `calibration_startup.py`, `session_calibrator.py` | `calibration` |
| `mint_chain_history.py`, `pumpfun_client.py`, `pulse.py`, `pool_virtual_reserves.py` (network side) | `sources`, `chain` |
| `candle_aggregator.py` | `domain::aggregate` |
| `organic_screen.py`, `market_quality.py`, `tape_integrity.py` | `screen` |
| `autofeed.py` | `feed` |
| `holder_flow.py` (dev-sell exit) | `sources::devflow` (chain-derived, dev wallet only) |
| `live_trader.py`, `live_session_logger.py`, `signal_capture.py` | `live` (book, exec, journal, fleet, settings) |
| `main.py` | `app` |
| `frontend/js/app.js`, `index.html`, `css/style.css` | `frontend/` (Vite + TypeScript) |

## Dropped, and why

- **V3, V4 and V6 engines.** These were non-default research archetypes
  (newborn dump-bottom, etc.) that no production path used. V2 is the
  default and V1 is kept for comparison.
- **New Pairs** (`newpairs.py`, `newpairs_store.py`, every
  `/api/newpairs/*` and `/ws/newpairs/*` route, the dashboard tab). It was
  a discovery-only recorder of newborn tokens outside the trading
  pipeline. `/ws/newpairs` now accepts and then closes with 4004.
- **All GMGN code**: the holder-flow poller and shared monitor, GMGN
  trending discovery, the GMGN holder source and its config fields. The
  autofeed already used GeckoTerminal/PumpPortal pulse discovery. Holder
  forensics use RugCheck rows plus chain lookups, and the dev-sell exit
  reads the creator wallet from the chain (`sources::devflow`). Old
  settings payloads that still carry GMGN fields load; unknown keys are
  ignored.
- **`backend/analysis/`** (583 entries of one-off research scripts and
  outputs). Only aggregate and paired-diff were kept, now as bins.
- **`run_batch*` and `run_iter*` scripts**, collapsed into the single
  `backtest` bin.
- **`trade_report.py`, `audit_v1.py`** (one-off reports),
  `report_figs/`, `best_params.json`.
- **Process-pool plumbing** (`process_watchdog.py`, worker chunking).
  Batches use rayon threads.
- **Unused or broken clients** `PumpFunRPCClient` and `PumpFunPollClient`,
  and `NewPairsStream`.
- **`engine_ticks.jsonl`**, the per-tick debug journal. Nothing read it;
  heartbeats remain.
- **Browser-side trading leftovers**: Jupiter constants, Phantom
  detection, and the client-side swap path. All signing happens in the
  backend.
- **Duplicated store layers.** One repository type per database (`store`).

## Schema decision

Databases keep their file names, tables and columns, so the Rust server
reads and writes existing `data/` directories in place. New columns are
added with `CREATE … IF NOT EXISTS` / `ALTER TABLE … ADD COLUMN` (a no-op
when present). Nothing is dropped or renamed. The calibration cache key
is byte-identical to the Python one, so cached fits carry over. JSONL
journals under `data/live_logs/<session>/` keep their names and fields
where a consumer exists (`session_open` with `code_commit`/`code_dirty`,
`engine_heartbeat`, signals, trades). `live_key.json` and
`live_settings.json` keep their format; the bps and fee settings are
stored as integers, as Python wrote them.

## API changes

All REST paths and the `/ws/{mint}`, `/ws/live/{mint}` and `/ws/autofeed`
sockets are preserved, except for the following changes.

- **`/ws/live/{mint}` no longer accepts `private_key`.** The old
  `app.js` (~line 2183) put the key in the socket's query string, where
  it reached server logs and proxies. Sessions now always sign with the
  key set through `POST /api/live/private_key`. The old dashboard also
  kept the key in `localStorage`; the new one sends it once and keeps
  nothing.
- `GET /api/live/private_key` was reviewed in both stacks. It returns
  only `{connected, pubkey, autofeed_running}` and never the key.
- **New `attach=1` mode** on `/ws/live/{mint}`. It only joins a running
  session and closes with 4004 when none exists. Dashboard reconnects use
  it, so a reconnect after a session ended cannot open a new real-money
  session.
- **New `GET /api/engine/defaults[?version=]`** returns every engine knob
  and the tester costs from the backend structs. The dashboard builds its
  parameter forms from it and sends only the user's overrides. The old
  hand-mirrored `engineParamsV1/V2` objects in `app.js` were a known
  drift source (the "Luna 11-vs-8 trades" case).
- **New `GET /api/autofeed/config`** returns the current config and its
  defaults; the autofeed form is generated from it.
- Refusals keep the accept-first behaviour: the socket is accepted, then
  closed with 4000 (bad timeframe), 4001 (no key or buy size), 1013 (at
  the session cap, with an "At capacity" reason) or 1011 (creation
  failed). The cap check now runs before token resolution, so refusals
  are immediate.

## Parity results

Each test compares the Rust implementation against the frozen Python
output.

| Area | Fixture | Result |
|---|---|---|
| NumPy reductions (sum/mean/var/std/median/percentile) | recorded arrays | bit-exact |
| V2 engine + forward tester, signal-instant | 5 tapes | every state within 1e-9 relative (trace incl. regime, exit reason); identical trades, prices within 1e-12 |
| V2 deferred (5 s entry / 20 s armed exit) | 5 tapes | identical trades (see divergence 2) |
| V2 per-coin online recalibration | 5 tapes | identical trades |
| V1 engine | 5 tapes | every state within 1e-9; identical trades, prices within 1e-12 |
| Golden totals | 20 fixtures, 48,065 candles | 54 trades, all matching |
| Calibration ladder (cache → same-mint → population) | 56 cases | identical source and parameters |
| Backtest driver (load → calibration → engine → force-close) | 30 cases on 10 recordings, V1 and V2 | identical trades and calibration source |
| Screens | 400 holder tables, 150 trade sets, 120 tapes | identical verdicts, reasons and tape features |
| Live book vs backtester | 15 golden tapes | 32 trades with identical entries (see divergence 3) |

A full-corpus run in both stacks was **not** done. The old repo's
`backend/.venv` is a broken copied macOS venv, and the fixtures were made
with system `python3` on a subset. Parity is established per fixture.

## Known divergences

1. **Entry anchor with `entry_delay = 0` in latency mode.** Python filled
   at the candle open (the iter101 "phantom anchor"). Rust fills at the
   signal state's close, which is what the live trader does. The golden
   fixtures do not cover this configuration.
2. **Non-deferred exits in latency mode** (loss book,
   `recording_ended`). Python filled at the legacy mid-bar fraction (0.505
   of the bar for the default costs); Rust fills at the signal state's
   close, as live does. The deferred-fixture test recognises the legacy
   price and accepts it. Armed (deferred) exits match exactly.
3. **Live re-entry after a same-candle exit.** The backtester can exit
   and re-enter on the same candle. Live has to wait for the sell to
   settle, so the re-entry lands later; on `rec265_percoin` the entry
   comes 3 s later (1796893135 vs 1796893132). Python behaves the same
   way; this is inherent to live execution.
4. **Screen cache.** Python saved organic-screen profiles with `aged =
   false` but looked them up with the real age, so tokens older than 24 h
   never hit the cache. Rust saves under the lookup key. Verdicts are
   unchanged; only cache hits differ.
5. **Failed-buy adoption.** When a failed buy is found to have delivered
   tokens, Python adopted the position but left `buy_tx_in_flight` set,
   which stalled the sells. Rust clears it.
6. **BUY pending expiry.** It was documented in Python but never
   implemented, and it is not ported.
7. **`signals.jsonl`** stores the engine snapshot under `engine_state`
   instead of separate per-gate fields.
8. **Kept for parity:** the organic screen appends the dev-hold reason
   twice, as Python did, so stored verdicts compare equal.

## Re-baselining results

Old `v2_results/` and `backtest_results/` numbers come from the Python
stack. Per recording they agree with Rust on every fixture, except for
latency-mode configurations (divergences 1 and 2). Before comparing a
candidate, re-run the baseline in Rust and pair against that:

```sh
cargo run --release -p backtest --bin backtest -- --label rust_baseline
cargo run --release -p backtest --bin backtest -- --label candidate --params candidate.json
cargo run --release -p backtest --bin paired-diff -- --baseline <rust_baseline batch> --candidate <candidate batch>
```

Never pair a Python batch against a Rust batch. The Rust baseline is the
new reference.

## Frontend choice

Vite + TypeScript + LightweightCharts 4.2 (the same chart library). It
uses no framework and is split into modules: api, chart, params,
recordings, backtest, live page and card, autofeed, portfolio. Rust/WASM
was not used: the browser only renders, and the backend owns all logic.
The mcap axis is anchored on the first recorded candle's
`market_cap_usd`. Tapes without it are drawn on the SOL basis and
labelled SOL, never with a `$` sign.

## Security notes on the old repo

- The old repo tracks `backend/data/live_settings.json` and
  `backend/data/sniper.db` in git. The new repo ignores the whole data
  dir, `*_key.json`, `.env*`, `*.db`, `live_logs/` and results dirs.
- The old dashboard sent the private key in the WebSocket URL and stored
  it in `localStorage` (both removed; see API changes). Consider rotating
  any key that was used that way.
