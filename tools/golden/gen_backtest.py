#!/usr/bin/env python3
"""End-to-end backtest golden (reference-only): run the ORIGINAL
backtester.run_backtest (V2 default config incl. tick-0 calibration, and
V1) on the calibration subset DB and record trades + stats.

Instant execution is pinned (v2_exit_delay_seconds=0) because the old
latency-mode fills differ deliberately (docs/MIGRATION.md).

Usage: python3 tools/golden/gen_backtest.py OLD_BACKEND SUBSET_DB_GZ OUT_JSON
"""

import gzip
import json
import os
import shutil
import sys
import tempfile

CASES = [(2, {"v2_exit_delay_seconds": 0}), (2, {"v2_exit_delay_seconds": 0, "v2_mintcal_enable": 0}), (1, {})]


def main() -> None:
    backend, subset_gz, out = sys.argv[1:4]
    work = tempfile.mkdtemp()
    db = os.path.join(work, "subset.db")
    with gzip.open(subset_gz, "rb") as src, open(db, "wb") as dst:
        shutil.copyfileobj(src, dst)
    os.environ["PUMPCHART_PRICE_DB"] = db
    os.environ["PUMPCHART_ORIGINAL_DB"] = os.path.join(work, "absent.db")
    os.environ["BACKTEST_RESULTS_DIR"] = os.path.join(work, "results")
    sys.path.insert(0, backend)
    import sqlite3
    from backtester import run_backtest  # noqa: E402

    ids = [r[0] for r in sqlite3.connect(db).execute(
        "select id from recordings where status='completed' order by started_at").fetchall()][-10:]
    results = []
    for version, params in CASES:
        for rid in ids:
            r = run_backtest(rid, engine_params=dict(params), engine_version=version,
                             persist_results=False)
            from data_store import get_recording  # noqa: F401
            results.append({
                "version": version, "params": params, "recording_id": rid,
                "stats": r["stats"], "source": (r.get("calibration") or {}).get("source"),
                "trades": _trades(rid, version, params, backend),
            })
    with open(out, "w") as fh:
        json.dump(results, fh, indent=1)
    print(len(results), "runs;", sum(len(r["trades"]) for r in results), "trades")


_LAST = {}


def _trades(rid, version, params, backend):
    # run_backtest returns no trade list; re-read the trade log it wrote.
    import glob
    files = sorted(glob.glob(os.path.join(os.environ["BACKTEST_RESULTS_DIR"], f"*_rec{rid}_*.json")),
                   key=os.path.getmtime)
    key = (rid, version, json.dumps(params, sort_keys=True))
    seen = _LAST.setdefault("files", set())
    fresh = [f for f in files if f not in seen]
    seen.update(fresh)
    if not fresh:
        return []
    with open(fresh[-1]) as fh:
        log = json.load(fh)
    return [{k: t[k] for k in ("entry_time", "exit_time", "entry_price", "exit_price", "exit_reason",
                               "entry_reason", "pnl_sol", "pnl_pct")} for t in log["trades"]]


if __name__ == "__main__":
    main()
