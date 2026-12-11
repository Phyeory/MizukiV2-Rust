#!/usr/bin/env python3
"""Screen golden fixture (reference-only).

Runs the ORIGINAL pure screen functions on generated inputs:
  * organic_screen.evaluate_holders on randomized holder tables that plant
    every fingerprint (identical sizes, shared funders, launch co-buys,
    fresh wallets, similar balances, dev holdings) under several configs;
  * market_quality.evaluate_trades on randomized swap sets;
  * tape_integrity.tape_features/classify/is_rug on every recording in the
    calibration subset DB (plus truncated prefixes).
Inputs and outputs go to OUT_DIR/screen_expected.json.gz.

Usage: python3 tools/golden/gen_screen.py OLD_BACKEND SUBSET_DB OUT_DIR
"""

import gzip
import json
import random
import sqlite3
import sys

backend, subset_db, out_dir = sys.argv[1:4]
sys.path.insert(0, backend)
import organic_screen as osc  # noqa: E402
import market_quality as mq  # noqa: E402
import tape_integrity as ti  # noqa: E402

rng = random.Random(7)
WALLETS = [f"W{i:03d}" for i in range(400)]
FUNDERS = ["F1", "F2", "F3", "F4"]
CEX = ["Binance Hot 3", "Coinbase 1", "", ""]


def holders_case():
    n = rng.randint(0, 25)
    rows = []
    base_t = 1_796_000_000.0
    planted = rng.choice(["none", "identical", "funder", "launch", "fresh", "balance", "dev", "whale", "mixed"])
    for i in range(n):
        pct = rng.choice([rng.uniform(0.001, 0.03), rng.uniform(0.01, 0.12), rng.uniform(0.0001, 0.002)])
        row = {"owner": rng.choice(WALLETS), "token_account": f"T{i}", "pct": pct,
               "sol": rng.choice([0.0, rng.uniform(0.01, 20.0)]), "is_new": rng.random() < 0.15,
               "tags": [], "funder": "", "funder_name": "", "funded_at": 0.0,
               "start_holding_at": rng.choice([0.0, base_t + rng.uniform(0, 3600)]),
               "buy_count": 0, "is_creator": False}
        if planted in ("identical", "mixed") and i < 5:
            row["pct"] = 0.025 * (1 + rng.uniform(-0.005, 0.005))
        if planted in ("funder", "mixed") and i % 3 == 0:
            row["funder"] = rng.choice(FUNDERS[:2])
            row["funder_name"] = rng.choice(CEX)
            row["funded_at"] = base_t + rng.uniform(0, 1200)
        if planted in ("launch", "mixed") and i < 7:
            row["start_holding_at"] = base_t + rng.uniform(0, 70)
        if planted == "fresh" and i < 8:
            row["is_new"] = True
            row["pct"] = rng.uniform(0.012, 0.05)
        if planted in ("balance", "mixed") and i < 4:
            row["sol"] = 1.5 * (1 + rng.uniform(-0.004, 0.004))
        if planted == "whale" and i == 0:
            row["pct"] = rng.uniform(0.08, 0.4)
        rows.append(row)
    creator = ""
    if rows and planted in ("dev", "mixed") or rng.random() < 0.2:
        creator = rng.choice(WALLETS)
        if rows:
            rows[0]["owner"] = creator
            rows[0]["is_creator"] = True
            rows[0]["pct"] = rng.uniform(0.02, 0.2)
    age = rng.choice([None, rng.uniform(1, 100), rng.uniform(100, 3000), rng.uniform(1441, 9000)])
    total = rng.choice([0, rng.randint(10, 3000)])
    cfg = {}
    if rng.random() < 0.3:
        cfg["exclude_creator_holdings"] = True
    if rng.random() < 0.3:
        cfg["enforce_score"] = True
        cfg["score_threshold"] = rng.choice([20.0, 40.0, 70.0])
    if rng.random() < 0.2:
        cfg["enforce_hard"] = False
    if rng.random() < 0.2:
        cfg["max_insider_supply_pct"] = 0.0
    if rng.random() < 0.15:
        cfg["union_cluster_window"] = rng.choice([0, 5, 30])
    return rows, creator, age, total, cfg


def jsonable(x):
    return json.loads(json.dumps(x))


holder_cases = []
for _ in range(400):
    rows, creator, age, total, cfg = holders_case()
    snapshot = json.loads(json.dumps(rows))
    verdict, reasons, metrics, score = osc.evaluate_holders(
        rows, creator=creator, cfg=osc.ScreenConfig(**cfg), token_age_minutes=age, total_holders=total)
    holder_cases.append({"holders": snapshot, "creator": creator, "age": age, "total": total, "cfg": cfg,
                         "verdict": verdict, "reasons": reasons, "metrics": jsonable(metrics), "score": score})

trade_cases = []
for _ in range(150):
    n = rng.choice([0, 5, 19, 20, 40, 120])
    wallets = WALLETS[: rng.choice([3, 10, 40, 200])]
    dusty = rng.random() < 0.3
    trades = []
    for k in range(n):
        sol = rng.uniform(0.0001, 0.004) if dusty and rng.random() < 0.8 else rng.uniform(0.001, 3.0)
        if rng.random() < 0.05:
            sol = 0.0
        trades.append({"time": 1_796_000_000 + rng.randint(0, 600), "price": rng.uniform(1e-8, 1e-6), "sol": sol,
                       "side": rng.choice(["buy", "sell"]),
                       "trader": rng.choice(wallets + [""]) if rng.random() < 0.95 else ""})
    if rng.random() < 0.2 and trades:
        whale = trades[0]["trader"] or "WHALE"
        for t in trades[: n // 2]:
            t["trader"] = whale
            t["sol"] = rng.uniform(1, 5)
    v = mq.evaluate_trades(trades, mint="M")
    trade_cases.append({"trades": trades, "verdict": v.verdict, "reasons": v.reasons, "metrics": jsonable(v.metrics)})

con = sqlite3.connect(f"file:{subset_db}?mode=ro", uri=True)
tape_cases = []
for (rid,) in con.execute("select id from recordings order by id"):
    rows = con.execute("select time, open, high, low, close, volume, buy_volume, sell_volume, pool_sol "
                       "from candles where id in (select max(id) from candles where recording_id=? group by time) "
                       "order by time", (rid,)).fetchall()
    for cut in (len(rows), min(len(rows), 4), min(len(rows), 150), len(rows) // 3):
        sub = [tuple(float(x or 0) for x in r) for r in rows[:cut]]
        f = ti.tape_features(sub)
        tape_cases.append({"recording_id": rid, "cut": cut, "features": jsonable(f),
                           "classify": ti.classify(f) if ("v_modal_share" in f or f.get("n", 0) < 100) else None,
                           "is_rug": ti.is_rug(f)})

out = {"holders": holder_cases, "trades": trade_cases, "tapes": tape_cases}
with gzip.open(f"{out_dir}/screen_expected.json.gz", "wt") as fh:
    json.dump(out, fh)
print(len(holder_cases), len(trade_cases), len(tape_cases))
