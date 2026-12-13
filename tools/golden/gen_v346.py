#!/usr/bin/env python3
"""Generate V3/V4/V6 golden fixtures from the ORIGINAL Python engines.

Same contract as gen_v2.py (reference-only; reads a COPY of the recordings
DB): replays each recording through the old ForwardTester with the given
engine_version (signal-instant fills; V3/V4/V6 have no delay knobs) and
writes OUT_DIR/v<ver>_rec<ID>.json.gz with candles, holder flow, trades,
stats and a per-state trace (m_hat, trend_confidence, signal_strength,
atr, s_effective, regime, exit_reason; V6 also the event-driven fields).

Usage:
    python3 tools/golden/gen_v346.py OLD_BACKEND_DIR DB_COPY OUT_DIR VERSION REC_ID...

VERSION is 3, 4 or 6.  Writes one fixture per recording.
"""

import gzip
import json
import os
import sys


def main() -> None:
    backend, db_copy, out_dir, version, *rec_ids = sys.argv[1:]
    version = int(version)
    os.environ["PUMPCHART_PRICE_DB"] = db_copy
    os.environ["PUMPCHART_ORIGINAL_DB"] = db_copy
    sys.path.insert(0, backend)
    from data_store import get_recording, get_recording_candles, get_holder_flow  # noqa: E402
    from forward_tester import ForwardTester  # noqa: E402

    os.makedirs(out_dir, exist_ok=True)
    for rid in map(int, rec_ids):
        rec = get_recording(rid)
        candles = get_recording_candles(rid)
        flow = get_holder_flow(rid)
        ft = ForwardTester(starting_balance=1.0, buy_size_sol=0.1, priority_fee=0.0001,
                           bribe_fee=0.0, slippage_pct=1.0, engine_kwargs={},
                           engine_version=version, holder_flow_events=flow)
        eng = ft.engine
        keys = ("exit_reason", "m_hat", "trend_confidence", "signal_strength", "atr",
                "s_effective", "regime")
        trace = {k: [] for k in keys}
        last = None
        for cd in candles:
            t, o, h, l, c = int(cd["time"]), cd["open"], cd["high"], cd["low"], cd["close"]
            first, second = (h, l) if c >= o else (l, h)
            for st in (
                dict(o=o, h=o, l=o, c=o, volume=0.0),
                dict(o=o, h=max(o, first), l=min(o, first), c=first, volume=0.0),
                dict(o=o, h=h, l=l, c=second, volume=0.0),
                dict(o=o, h=h, l=l, c=c, volume=cd.get("volume", 0),
                     buy_volume=cd.get("buy_volume", 0.0), sell_volume=cd.get("sell_volume", 0.0),
                     pool_sol=cd.get("pool_sol", 0.0), market_cap_usd=cd.get("market_cap_usd", 0.0)),
            ):
                ft.update(time=t, _build_full_result=False, **st)
                trace["exit_reason"].append(eng.exit_signal_reason or "")
                trace["m_hat"].append(float(getattr(eng, "m_hat", 0.0) or 0.0))
                trace["trend_confidence"].append(float(getattr(eng, "trend_confidence", 0.0) or 0.0))
                trace["signal_strength"].append(float(getattr(eng, "signal_strength", 0.0) or 0.0))
                trace["atr"].append(float(getattr(eng, "atr_val", 0.0) or 0.0))
                trace["s_effective"].append(float(getattr(eng, "s_effective", 0.0) or 0.0))
                trace["regime"].append(eng.regime.value)
            last = (t, o, h, l, c)
        if ft.current_trade is not None and last is not None:
            t, o, h, l, c = last
            ft._close_long(o, h, l, c, t, reason="recording_ended")
        trades = []
        for tr in ft.trade_history:
            d = tr.to_dict()
            d.pop("entry_params", {})
            d.pop("exit_params", None)
            trades.append(d)
        out = {
            "recording": {k: rec.get(k) for k in ("id", "mint", "token_symbol", "timeframe", "started_at")},
            "params": {},
            "candles": [[cd["time"], cd["open"], cd["high"], cd["low"], cd["close"],
                         cd.get("volume", 0.0), cd.get("buy_volume", 0.0), cd.get("sell_volume", 0.0),
                         cd.get("pool_sol", 0.0), cd.get("market_cap_usd", 0.0)] for cd in candles],
            "holder_flow": flow,
            "trades": trades,
            "stats": ft.stats.to_dict(),
            "trace": trace,
        }
        path = os.path.join(out_dir, f"v{version}_rec{rid}.json.gz")
        with gzip.open(path, "wt") as fh:
            json.dump(out, fh, separators=(",", ":"))
        print(path, out["stats"]["total_trades"], "trades",
              round(out["stats"]["total_pnl_sol"], 6), "SOL")


if __name__ == "__main__":
    main()
