#!/usr/bin/env python3
"""Calibration-ladder golden fixture (reference-only).

Builds a small recordings DB from a COPY of the active corpus (the first
N completed recordings by start time, their candles, and chain history for
their mints), then runs the ORIGINAL initialize_calibration_sync (replay
mode: cache read, no chain fetch) for several anchors/param variants with
both corpora pointed at the subset.  Writes OUT_DIR/calib_subset.db.gz and
OUT_DIR/calibration_expected.json.

Usage: python3 tools/golden/gen_calibration.py OLD_BACKEND DB_COPY OUT_DIR
"""

import gzip
import json
import os
import shutil
import sqlite3
import sys
import tempfile

N_RECS = 30
VARIANTS = [
    {},
    {"v2_popcal_source": "selected"},
    {"v2_tau_vr_enable": 0},
    {"use_session_calibration": 0},
    {"sigma_mu": 0.2},
    {"sigma_mu": 0.10},
    {"v2_mintcal_enable": 0},
]


def build_subset(src: str, dst: str) -> list:
    s = sqlite3.connect(f"file:{src}?mode=ro", uri=True)
    d = sqlite3.connect(dst)
    for (sql,) in s.execute("select sql from sqlite_master where sql is not null and name not like 'sqlite_%'"):
        d.execute(sql)
    recs = s.execute("select * from recordings where status='completed' order by started_at limit ?",
                     (N_RECS,)).fetchall()
    ids = [r[0] for r in recs]
    mints = sorted({r[1] for r in recs})
    d.executemany(f"insert into recordings values ({','.join('?' * len(recs[0]))})", recs)
    ph = ",".join("?" * len(ids))
    rows = s.execute(f"select * from candles where recording_id in ({ph}) order by id", ids).fetchall()
    d.executemany(f"insert into candles values ({','.join('?' * len(rows[0]))})", rows)
    ph = ",".join("?" * len(mints))
    hist = s.execute(f"select * from mint_history_candles where mint in ({ph})", mints).fetchall()
    if hist:
        d.executemany(f"insert into mint_history_candles values ({','.join('?' * len(hist[0]))})", hist)
    d.commit()
    d.close()
    return recs


def main() -> None:
    backend, db_copy, out_dir = sys.argv[1:4]
    os.makedirs(out_dir, exist_ok=True)
    work = tempfile.mkdtemp()
    subset = os.path.join(work, "calib_subset.db")
    recs = build_subset(db_copy, subset)
    pristine = os.path.join(work, "pristine.db")
    shutil.copy(subset, pristine)
    os.environ["PUMPCHART_PRICE_DB"] = subset
    os.environ["PUMPCHART_ORIGINAL_DB"] = subset
    sys.path.insert(0, backend)
    from calibration_startup import initialize_calibration_sync  # noqa: E402

    cases = []
    for rec in recs[-8:]:
        mint, started = rec[1], float(rec[5])
        for params in VARIANTS:
            merged, audit = initialize_calibration_sync(mint, started, dict(params), db_path=subset)
            cases.append({"mint": mint, "started_at": started, "params": params,
                          "merged": merged, "source": audit.get("source"),
                          "cache_key": audit.get("cache_key")})
    with open(pristine, "rb") as fh, gzip.open(os.path.join(out_dir, "calib_subset.db.gz"), "wb") as gz:
        shutil.copyfileobj(fh, gz)
    with open(os.path.join(out_dir, "calibration_expected.json"), "w") as fh:
        json.dump(cases, fh, indent=1)
    print(len(cases), "cases;", sorted({c["source"] for c in cases}))


if __name__ == "__main__":
    main()
