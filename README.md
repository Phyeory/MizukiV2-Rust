# pump-chart (Rust)

Solana token charting, recording, backtesting and live trading. It runs the
same strategy pipeline (V2 Bayesian engine by default, V1 also available) in
three modes: backtest, paper chart and live execution. A Rust server
(axum) serves the REST/WebSocket API and a small TypeScript dashboard
(Vite + LightweightCharts).

This is the Rust rewrite of the original Python/FastAPI app. For what
changed, what was dropped and why, see [docs/MIGRATION.md](docs/MIGRATION.md).

## Run

Requires Rust (stable). The server serves the original dashboard
(`frontend/index.html`, `frontend/js/app.js`, `frontend/css/style.css` —
byte-identical to the Python app) directly; there is no frontend build
step. The TypeScript sources under `frontend/src/` are legacy and unused
by the served UI.

```sh
cargo build --release -p app
PUMPCHART_DATA_DIR=/path/to/pump-chart/backend/data \
  ./target/release/pump-chart --port 8001 --frontend frontend
```

Then open http://127.0.0.1:8001. Server flags: `--host`, `--port` (default
8000) and `--frontend` (default `frontend`). Set log verbosity with
`RUST_LOG` (for example `RUST_LOG=info,live=debug`).

## Data directory

Everything at runtime lives under `PUMPCHART_DATA_DIR` (default `./data`).
The layout is the same as the old `backend/data/`, so you can point the
variable at an existing data dir and keep working with the same files:

| Path | What |
|---|---|
| `unseen_database.db` | Active recordings corpus (live sessions and the recorder write here) |
| `price_data.db` | Original frozen paper corpus (`recordings_db=original`) |
| `backtest_data.db` | Saved backtests |
| `feed_data.db` | Autofeed events, outcomes, screen profiles, blacklist |
| `live_logs/<YYYYmmdd_HHMMSS>_<mint>/` | Per-session journals (`session_open`, heartbeats, signals, trades) |
| `live_key.json` | Backend wallet key (mode 0600, written by `POST /api/live/private_key`) |
| `live_settings.json` | Dashboard trade settings (buy size, slippage, priority fee) |

`PUMPCHART_PRICE_DB` and `PUMPCHART_ORIGINAL_DB` override the two
recordings DB paths. None of these files belongs in git, and `.gitignore`
excludes them.

**Wallet key.** The key is set from the Execution page. The dashboard posts
it once to the local backend, which stores it in `live_key.json`. It is
never put in a URL or in browser storage, and `GET /api/live/private_key`
returns only `{connected, pubkey}`.

## Backtest

From the dashboard: open the Backtest page, pick a recording and click
**Run**, or run a batch over a time window. From the CLI:

```sh
cargo run --release -p backtest --bin backtest -- --label iter01_baseline            # all completed recordings
cargo run --release -p backtest --bin backtest -- --label probe --last-days 7 --params overrides.json
cargo run --release -p backtest --bin aggregate -- --label iter01_baseline           # re-aggregate a batch
cargo run --release -p backtest --bin paired-diff -- --baseline <batch_id> --candidate <batch_id>
```

Per-recording results files go to `BACKTEST_RESULTS_DIR` (default
`./backtest_results`). Batches use every core through rayon; `--workers N`
caps that. Batch headlines are written to `analysis/<label>.json`.

## Test

```sh
cargo test --workspace            # unit, golden-parity, contract and router tests (offline)
cargo clippy --workspace --all-targets
cargo fmt --check
cargo bench -p engines            # V2 engine update throughput (Criterion)
(cd frontend && npm run check)    # TypeScript type-check
```

No test touches the network, a wallet or the real data dir. Golden fixtures
in `tests/fixtures/` were frozen from the Python implementation using
`tools/golden/*.py`. Those scripts run against a scratch copy of the
databases only.

## Layout

See [AGENTS.md](AGENTS.md) for the crate map and the invariants.
