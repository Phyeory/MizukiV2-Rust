#!/usr/bin/env python3
"""Generate V2 golden fixtures from the ORIGINAL Python engine.

Reference-only tool: it imports the old backend (path given on the command
line) and replays recordings from a COPY of the recordings DB through the
old ForwardTester exactly as ``backtester.run_backtest`` drives it (4-state
expansion, engine-keyed exit latency, recording_ended force-close), with
tick-0 calibration bypassed so the fixture isolates engine + execution.

Usage:
    python3 tools/golden/gen_v2.py OLD_BACKEND_DIR DB_COPY OUT_DIR REC_ID...

Writes OUT_DIR/v2_rec<ID><variant>.json.gz with the corrected candles, the
engine params, the trades, the stats and (``_instant`` only) a per-state
trace.
"""

import gzip
import json
import os
import sys


# Exact-parity variants (tick-0 calibration bypassed in all):
#   _instant  — signal-instant fills, per-coin recalibration off
#   _deferred — 5 s entry delay + adopted 20 s armed-only exit delay, both
#               priced on the recorded path, recalibration off
#   _percoin  — signal-instant fills, per-coin recalibration ON (default)
# The default execution config (exit delay 20, entry delay 0) is NOT a
# parity variant: the old backtester filled those entries at the signal
# candle's OPEN (the "phantom candle-open anchor" the live trader removed in
# iter101); the port fills at the signal-state close.  See MIGRATION.md.
VARIANTS = (
    ("_instant", {"v2_percoin_cal_enable": 0, "v2_exit_delay_seconds": 0}),
    ("_deferred", {"v2_percoin_cal_enable": 0, "v2_entry_delay_seconds": 5}),
    ("_percoin", {"v2_exit_delay_seconds": 0}),
)


def main() -> None:
    backend, db_copy, out_dir, *rec_ids = sys.argv[1:]
    os.environ["PUMPCHART_PRICE_DB"] = db_copy
    os.environ["PUMPCHART_ORIGINAL_DB"] = db_copy
    sys.path.insert(0, backend)
    from data_store import get_recording, get_recording_candles  # noqa: E402
    from forward_tester import ForwardTester  # noqa: E402

    os.makedirs(out_dir, exist_ok=True)
    for rid in map(int, rec_ids):
        rec = get_recording(rid)
        candles = get_recording_candles(rid)
        for label, params in VARIANTS:
            out = run(ForwardTester, rec, candles, params)
            if label != "_instant":
                del out["trace"]  # the per-state trace is kept for one variant
            path = os.path.join(out_dir, f"v2_rec{rid}{label}.json.gz")
            with gzip.open(path, "wt") as fh:
                json.dump(out, fh, separators=(",", ":"))
            print(path, out["stats"]["total_trades"], "trades",
                  round(out["stats"]["total_pnl_sol"], 6), "SOL")


def run(ForwardTester, rec, candles, params):
    ft = ForwardTester(starting_balance=1.0, buy_size_sol=0.1, priority_fee=0.0001,
                       bribe_fee=0.0, slippage_pct=1.0, engine_kwargs=dict(params),
                       engine_version=2)
    eng = ft.engine
    if eng.v2_entry_delay_seconds > 0:
        ft.enable_entry_latency(eng.v2_entry_delay_seconds)
    if eng.v2_exit_delay_seconds > 0:
        ft.enable_exit_latency(eng.v2_exit_delay_seconds,
                               armed_only=eng.v2_exit_delay_armed_only > 0)

    trace = {k: [] for k in ("exit_reason", "mu", "h", "E_star", "P_up",
                             "P_down", "tau", "trend_confidence", "sigma_t")}
    last = None
    for cd in candles:
        t, o, h, l, c = int(cd["time"]), cd["open"], cd["high"], cd["low"], cd["close"]
        first, second = (h, l) if c >= o else (l, h)
        states = (
            dict(o=o, h=o, l=o, c=o, volume=0.0),
            dict(o=o, h=max(o, first), l=min(o, first), c=first, volume=0.0),
            dict(o=o, h=h, l=l, c=second, volume=0.0),
            dict(o=o, h=h, l=l, c=c, volume=cd.get("volume", 0),
                 buy_volume=cd.get("buy_volume", 0.0), sell_volume=cd.get("sell_volume", 0.0),
                 pool_sol=cd.get("pool_sol", 0.0), market_cap_usd=cd.get("market_cap_usd", 0.0)),
        )
        for st in states:
            ft.update(time=t, _build_full_result=False, **st)
            dec = eng._v2_last_decision or {}
            trace["exit_reason"].append(eng.exit_signal_reason or "")
            trace["mu"].append(float(eng.core._last_state["mu"]))
            trace["h"].append(float(eng.core._last_state["h"]))
            trace["E_star"].append(float(dec.get("E_star", 0.0)))
            trace["P_up"].append(float(dec.get("P_up", 0.0)))
            trace["P_down"].append(float(dec.get("P_down", 0.0)))
            trace["tau"].append(float(dec.get("tau", 0.0)))
            trace["trend_confidence"].append(float(eng.trend_confidence))
            trace["sigma_t"].append(float(eng.core._last_sigma_t))
        last = (t, o, h, l, c)
    if ft.current_trade is not None and last is not None:
        t, o, h, l, c = last
        ft._close_long(o, h, l, c, t, reason="recording_ended")

    trades = []
    for tr in ft.trade_history:
        d = tr.to_dict()
        ep = d.pop("entry_params", {}) or {}
        d.pop("exit_params", None)
        d["entry_regime"] = ep.get("regime")
        d["entry_trend_confidence"] = ep.get("trend_confidence")
        trades.append(d)
    return {
        "recording": {k: rec.get(k) for k in ("id", "mint", "token_symbol", "timeframe", "started_at")},
        "params": params,
        "candles": [[cd["time"], cd["open"], cd["high"], cd["low"], cd["close"],
                     cd.get("volume", 0.0), cd.get("buy_volume", 0.0), cd.get("sell_volume", 0.0),
                     cd.get("pool_sol", 0.0), cd.get("market_cap_usd", 0.0)] for cd in candles],
        "trades": trades,
        "stats": ft.stats.to_dict(),
        "calibration_updates": getattr(eng, "_percoin_log", []),
        "trace": trace,
    }


if __name__ == "__main__":
    main()
