#!/usr/bin/env python3
"""Side-by-side test: desk A (with the Binance/Bybit reference feed) vs desk B (without it).

Both desks paper-trade the same pairs, on the same live OKX data, at the same time, with the same
spreads. The only difference is whether the engine can see Binance/Bybit prices. If the reference
feed is what protects us from being picked off, desk A's "price move after our fills" is clearly
smaller than desk B's.

    sudo python3 /opt/mm_hft/app/deploy/compare.py              # whole run so far
    sudo python3 /opt/mm_hft/app/deploy/compare.py --hours 6    # last 6 hours only
    sudo python3 /opt/mm_hft/app/deploy/compare.py --test ew    # desk C (early warning) vs desk A

Read-only: it never writes to the journals.
"""
import argparse
import os
import sqlite3
import sys
import time

DESKS = [
    ("A  with Binance/Bybit", "/opt/mm_hft/data/journal.sqlite"),
    ("B  without", "/opt/mm_hft/data/noref/journal.sqlite"),
]
HORIZONS = ["0.1 s", "1 s", "5 s", "30 s", "60 s"]
MIN_FILLS = 200  # quote fills per desk before a verdict is given


def open_ro(path):
    if not os.path.exists(path):
        sys.exit(f"journal not found: {path} (is the side-by-side test installed and running?)")
    return sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=10)


def stats(path, since_ns, all_runs=False):
    c = open_ro(path)
    run = c.execute("select max(id) from runs").fetchone()[0]
    if run is None:
        return None
    first = c.execute("select min(id) from runs").fetchone()[0] if all_runs else run
    start = c.execute("select started_ns from runs where id=?", (first,)).fetchone()[0]
    last = c.execute("select max(last_ns) from runs where id>=?", (first,)).fetchone()[0]
    since = max(start, since_ns)
    runs = [r for (r,) in c.execute("select id from runs where id>=? order by id", (first,))]
    if not all_runs:
        runs = [run]
    run_sql = f"run_id in ({','.join(str(r) for r in runs)})"
    q = c.execute(
        f"""select count(*), coalesce(sum(notional),0), avg(edge_bps), avg(m0), avg(m1), avg(m2),
                  avg(m3), avg(m4), avg(m2 < 0), sum((edge_bps + m2) * notional) / 1e4
           from fills where {run_sql} and ts_ns>=? and reason='quote'""",
        (since,),
    ).fetchone()
    allf = c.execute(
        f"select count(*), coalesce(sum(notional),0), coalesce(sum(fee),0) from fills where {run_sql} and ts_ns>=?",
        (since,),
    ).fetchone()
    rt = c.execute(
        f"select count(*), avg(net > 0), coalesce(sum(net),0) from round_trips where {run_sql} and closed_ns>=?",
        (since,),
    ).fetchone()
    # Each run's P&L restarts at 0: chain the runs, each continuing from the previous total.
    net, peak, dd, carry = 0.0, 0.0, 0.0, 0.0
    for r in runs:
        pts = c.execute(
            "select net from pnl_points where run_id=? and ts_ns>=? order by ts_ns", (r, since)
        ).fetchall()
        base = c.execute(
            "select net from pnl_points where run_id=? and ts_ns<? order by ts_ns desc limit 1", (r, since)
        ).fetchone()
        b = base[0] if base else 0.0
        run_net = 0.0
        for (v,) in pts:
            run_net = v - b
            net = carry + run_net
            peak = max(peak, net)
            dd = min(dd, net - peak)
        carry += run_net
    net = carry
    drops = c.execute(
        f"select count(*) from risk_events where {run_sql} and ts_ns>=? and trigger='toxicity_auto_drop'",
        (since,),
    ).fetchone()[0]
    pairs = {
        r[0].replace("-USDT-SWAP", ""): r[1:]
        for r in c.execute(
            f"""select inst, count(*), avg(edge_bps), avg(m2) from fills
               where {run_sql} and ts_ns>=? and reason='quote' group by inst""",
            (since,),
        )
    }
    hours = max(0, last - since) / 3.6e12
    if all_runs:
        hours = sum(
            max(0, l - max(st, since))
            for st, l in c.execute(f"select started_ns, last_ns from runs where id in ({','.join(map(str, runs))})")
        ) / 3.6e12
    return dict(
        quotes=q[0], qvol=q[1], edge=q[2], mk=q[3:8], adverse=q[8], q5=q[9],
        fills=allf[0], vol=allf[1], fees=allf[2], trips=rt[0], win=rt[1], rt_net=rt[2],
        net=net, dd=dd, drops=drops, pairs=pairs, hours=hours,
    )


def f(v, fmt):
    return "-" if v is None else format(v, fmt)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--hours", type=float, help="only the last N hours (default: whole run)")
    ap.add_argument("--test", choices=["feed", "ew"], default="feed",
                    help="feed: desk A vs B (Binance/Bybit feed); ew: desk C vs A (early warning)")
    ap.add_argument("--a", default=DESKS[0][1], help="desk A journal")
    ap.add_argument("--b", default=DESKS[1][1], help="desk B journal")
    ap.add_argument("--label-a", default=DESKS[0][0], help="column title for desk A")
    ap.add_argument("--label-b", default=DESKS[1][0], help="column title for desk B")
    ap.add_argument("--all-runs", action="store_true",
                    help="add up every run in the journals (a desk restarted into the same journal)")
    ap.add_argument("--what", default="The reference feed",
                    help="what desk A has and desk B lacks, for the verdict")
    a = ap.parse_args()
    if a.test == "ew":
        given = {k for k in ("a", "b", "label_a", "label_b", "what") if getattr(a, k) != ap.get_default(k)}
        preset = dict(a="/opt/mm_hft/data/ew/journal.sqlite", b=DESKS[0][1],
                      label_a="C  early warning ON", label_b="A  early warning off",
                      what="The early warning")
        for k, v in preset.items():
            if k not in given:
                setattr(a, k, v)
    since = 0 if a.hours is None else time.time_ns() - int(a.hours * 3.6e12)
    sa, sb = stats(a.a, since, a.all_runs), stats(a.b, since, a.all_runs)
    if not sa or not sb:
        sys.exit("one of the desks has no run yet")

    w = 26
    print(f"\nSide-by-side test, {'last %.1f h' % a.hours if a.hours else 'whole run'} "
          f"(A {sa['hours']:.1f} h, B {sb['hours']:.1f} h)\n")
    print(f"{'':{w}}{a.label_a:>24}{a.label_b:>24}")
    rows = [
        ("Net P&L after fees", lambda s: f"${s['net']:,.2f}"),
        ("Max drawdown", lambda s: f"${s['dd']:,.2f}"),
        ("Volume", lambda s: f"${s['vol']:,.0f}"),
        ("Fills (our quotes)", lambda s: f"{s['fills']} ({s['quotes']})"),
        ("Completed trades / win", lambda s: f"{s['trips']} / {f(s['win'] and s['win'] * 100, '.0f')}%"),
        ("Fees", lambda s: f"${s['fees']:,.2f}"),
        ("Pairs switched off", lambda s: f"{s['drops']}"),
        ("Edge at our fills", lambda s: f"{f(s['edge'], '+.1f')} bps"),
    ]
    rows += [
        (f"Price move after {h}", (lambda i: lambda s: f"{f(s['mk'][i], '+.1f')} bps")(i))
        for i, h in enumerate(HORIZONS)
    ]
    rows += [
        ("Fills moved against us 5s", lambda s: f"{f(s['adverse'] and s['adverse'] * 100, '.0f')}%"),
        ("Quote fills net after 5 s", lambda s: f"${f(s['q5'], ',.2f')}"),
    ]
    for name, fn in rows:
        print(f"{name:{w}}{fn(sa):>24}{fn(sb):>24}")

    print(f"\nPer pair: price move 5 s after our fills (bps; closer to 0 is better)")
    print(f"{'pair':8}{'A fills':>9}{'A move':>9}{'B fills':>9}{'B move':>9}{'A better by':>13}")
    for p in sorted(set(sa["pairs"]) | set(sb["pairs"])):
        pa, pb = sa["pairs"].get(p, (0, None, None)), sb["pairs"].get(p, (0, None, None))
        diff = None if pa[2] is None or pb[2] is None else pa[2] - pb[2]
        print(f"{p:8}{pa[0]:>9}{f(pa[2], '+.1f'):>9}{pb[0]:>9}{f(pb[2], '+.1f'):>9}{f(diff, '+.1f'):>13}")

    print("\nVerdict:")
    if min(sa["quotes"], sb["quotes"]) < MIN_FILLS:
        print(f"  Not enough data yet: each desk needs {MIN_FILLS} quote fills "
              f"(A {sa['quotes']}, B {sb['quotes']}). Check again later.")
        return
    d = sa["mk"][2] - sb["mk"][2]
    if d >= 2.0:
        print(f"  {a.what} HELPS: after our fills the price moves {d:.1f} bps less against us with it.")
    elif d <= -2.0:
        print(f"  {a.what} does NOT help (desk {a.label_a.split()[0]} is {-d:.1f} bps worse).")
    else:
        print(f"  No clear difference ({d:+.1f} bps): {a.what.lower()} does not change the price move after fills.")
    if sa["edge"] is not None and sa["mk"][2] is not None:
        gap = sa["edge"] + sa["mk"][2]
        print(f"  Desk {a.label_a.split()[0]} keeps {gap:+.1f} bps per quote fill after the 5 s move "
              f"({'profitable' if gap > 0 else 'still losing'} before the fee tier is applied).")


if __name__ == "__main__":
    main()
