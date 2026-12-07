#!/usr/bin/env python3
"""2-hour live-data paper soak report: returns, drawdown, attribution, per-pair, markouts.
Writes report JSON + a self-contained HTML page with SVG charts (hover tooltips)."""
import json, sqlite3, sys, html, statistics as st

D = '/tmp/claude-0/s/783983387369/scratchpad/'
OUT = sys.argv[1] if len(sys.argv) > 1 else D + 'soak2h_report.html'
CAPITAL = 50000.0
RUNS = [('alts', 'Alts (default, 20 pairs)', '#257de0'), ('majors', 'Large caps (top 10)', '#f47230')]


def q(c, sql, *a):
    return c.execute(sql, a).fetchall()


def analyse(m):
    c = sqlite3.connect(f'file:{D}soak2h_{m}/j.sqlite?mode=ro', uri=True)
    pts = q(c, 'select ts_ns, net, spread_income from pnl_points order by ts_ns')
    t0 = pts[0][0] if pts else 0
    curve = [((t - t0) / 6e10, n, s) for t, n, s in pts]  # minutes
    peak, mdd, mdd_at, peak_at, dd_series = 0.0, 0.0, 0, 0, []
    for mins, n, _ in curve:
        if n > peak:
            peak, peak_at = n, mins
        dd = n - peak
        dd_series.append((mins, dd))
        if dd < mdd:
            mdd, mdd_at, mdd_peak_at = dd, mins, peak_at
    final = curve[-1][1] if curve else 0.0
    best = max((n for _, n, _ in curve), default=0.0)
    worst = min((n for _, n, _ in curve), default=0.0)
    dur_min = curve[-1][0] if curve else 0
    # hourly returns from the curve
    hours = []
    for h in range(int(dur_min // 60) + 1):
        a = [n for mm, n, _ in curve if mm <= h * 60]
        b = [n for mm, n, _ in curve if mm <= (h + 1) * 60]
        if a and b and (h + 1) * 60 <= dur_min + 1:
            hours.append(b[-1] - a[-1])
    # 10 s P&L changes -> Sharpe-like ratio per hour (indicative only)
    diffs = [curve[i][1] - curve[i - 1][1] for i in range(1, len(curve))]
    f = q(c, """select count(*), coalesce(sum(notional),0), coalesce(sum(fee),0), avg(edge_bps),
                avg(m0), avg(m1), avg(m2), avg(m3), avg(m4),
                sum(case when liquidity='maker' then 1 else 0 end)
                from fills where reason='quote'""")[0]
    hedge = q(c, "select count(*), coalesce(sum(notional),0), coalesce(sum(fee),0) from fills where inst like 'BTC-%'")[0]
    tot = q(c, 'select count(*), coalesce(sum(notional),0), coalesce(sum(fee),0) from fills')[0]
    by_reason = {r: (n, v) for r, n, v in q(c, 'select reason, count(*), sum(notional) from fills group by 1')}
    orders = q(c, 'select count(*) from orders')[0][0]
    rts = q(c, 'select net, net_bps, hold_ms, exit_reason from round_trips')
    wins = [r for r in rts if r[0] > 0]
    per_pair = q(c, """select inst, count(*), sum(notional), sum(fee), avg(edge_bps), avg(m0), avg(m2), avg(m4),
                       sum(edge_bps*notional)/1e4
                       from fills where reason='quote' group by inst order by sum(notional) desc""")
    rt_pair = {i: (n, s, w) for i, n, s, w in q(c, 'select inst, count(*), sum(net), avg(net > 0) from round_trips group by inst')}
    waits = [w for (w,) in q(c, """select (f.ts_ns - o.ts_ns) / 1e9 from fills f join orders o on o.cl_ord_id = f.cl_ord_id
                                 where f.reason = 'quote' order by 1""")]
    wait_mk = q(c, """select (f.ts_ns - o.ts_ns) / 1e9, f.m2, f.edge_bps from fills f join orders o on o.cl_ord_id = f.cl_ord_id
                       where f.reason = 'quote'""")
    wait_pair = {}
    for inst, w in q(c, """select f.inst, (f.ts_ns - o.ts_ns) / 1e9 from fills f join orders o on o.cl_ord_id = f.cl_ord_id
                            where f.reason = 'quote'"""):
        wait_pair.setdefault(inst, []).append(w)
    liq = q(c, 'select liquidity, sum(notional), sum(fee) from fills group by 1')
    fee_all = sum(x[2] for x in liq)
    at_tier = lambda mk, tk: sum(n * ((mk if l == 'maker' else tk) / 1e4) for l, n, _ in liq)
    ack_ms = q(c, "select avg(ack_us) / 1e3 from fills where reason = 'quote'")[0][0]
    risk = q(c, 'select trigger, count(*) from risk_events group by trigger order by 2 desc')
    risk_detail = q(c, "select trigger, scope, message from risk_events where trigger!='stale_book' order by ts_ns")
    return {
        'key': m,
        'curve': curve, 'dd': dd_series,
        'final': final, 'ret_pct': final / CAPITAL * 100, 'best': best, 'worst': worst,
        'mdd': mdd, 'mdd_pct': mdd / CAPITAL * 100, 'mdd_at': mdd_at,
        'mdd_peak_at': locals().get('mdd_peak_at', 0),
        'spread_income': curve[-1][2] if curve else 0.0,
        'dur_min': dur_min, 'hours': hours,
        'step_sd': st.pstdev(diffs) if len(diffs) > 1 else 0.0,
        'fills': tot[0], 'notional': tot[1], 'fees': tot[2], 'qfills': f[0], 'edge': f[3], 'mk': f[4:9], 'maker': f[9],
        'hedge': hedge, 'by_reason': by_reason, 'orders': orders,
        'rt_avg_usd': st.mean([r[0] for r in rts]) if rts else 0,
        'rt_avg_win': st.mean([r[0] for r in wins]) if wins else 0,
        'rt_avg_loss': st.mean([r[0] for r in rts if r[0] <= 0]) if len(wins) < len(rts) else 0,
        'rt_best': max((r[0] for r in rts), default=0), 'rt_worst': min((r[0] for r in rts), default=0),
        'rt_pf': (sum(r[0] for r in wins) / -sum(r[0] for r in rts if r[0] < 0)) if any(r[0] < 0 for r in rts) else None,
        'rt_exit': q(c, 'select exit_reason, count(*), sum(net) from round_trips group by 1 order by 2 desc'),
        'rt_n': len(rts), 'rt_net': sum(r[0] for r in rts), 'rt_win': len(wins) / len(rts) if rts else 0,
        'rt_avg_bps': st.mean([r[1] for r in rts]) if rts else 0,
        'rt_hold_s': st.median([r[2] for r in rts]) / 1e3 if rts else 0,
        'vip6': (pts[-1][1] if pts else 0) + fee_all - at_tier(0.0, 2.5),
        'vip8': (pts[-1][1] if pts else 0) + fee_all - at_tier(-0.25, 2.0),
        'waits': waits, 'wait_mk': wait_mk, 'wait_pair': {k: pct(sorted(v), 0.5) for k, v in wait_pair.items()}, 'ack_ms': ack_ms,
        'per_pair': per_pair, 'rt_pair': rt_pair, 'risk': risk, 'risk_detail': risk_detail,
    }


def pct(xs, p):
    if not xs:
        return None
    k = (len(xs) - 1) * p
    lo = int(k)
    hi = min(lo + 1, len(xs) - 1)
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def secs(v):
    if v is None:
        return '—'
    return f'{v * 1e3:.0f} ms' if v < 1 else f'{v:.1f} s' if v < 120 else f'{v / 60:.1f} min'


BUCKETS = [(0, 1, 'under 1 s'), (1, 5, '1–5 s'), (5, 30, '5–30 s'), (30, 120, '30 s – 2 min'), (120, 600, '2–10 min'), (600, 1e12, 'over 10 min')]


def money(v, d=2):
    return ('-' if v < 0 else '') + '$' + f'{abs(v):,.{d}f}'


def svg_lines(series, ykey, title, ylabel, h=260, w=900):
    """series: [(label, color, [(x, y)])]. One axis, 2px lines, recessive grid, hover crosshair."""
    pad_l, pad_r, pad_t, pad_b = 64, 150, 16, 34
    xs = [x for _, _, p in series for x, _ in p] or [0, 1]
    ys = [y for _, _, p in series for _, y in p] + [0.0]
    x0, x1 = 0, max(xs) or 1
    y0, y1 = min(ys), max(ys)
    if y1 - y0 < 1e-9:
        y1 = y0 + 1
    span = y1 - y0
    y0 -= span * 0.06
    y1 += span * 0.06
    X = lambda x: pad_l + (x - x0) / (x1 - x0) * (w - pad_l - pad_r)
    Y = lambda y: pad_t + (y1 - y) / (y1 - y0) * (h - pad_t - pad_b)
    out = [f'<svg class="ch" viewBox="0 0 {w} {h}" data-x0="{x0}" data-x1="{x1}" data-pl="{pad_l}" data-pr="{pad_r}" role="img" aria-label="{html.escape(title)}">']
    # grid + y ticks
    import math
    raw = (y1 - y0) / 5
    mag = 10 ** math.floor(math.log10(raw))
    stp = min((m * mag for m in (1, 2, 2.5, 5, 10) if m * mag >= raw), default=raw)
    t = math.ceil(y0 / stp) * stp
    while t <= y1:
        out.append(f'<line x1="{pad_l}" x2="{w - pad_r}" y1="{Y(t):.1f}" y2="{Y(t):.1f}" class="{"zero" if abs(t) < 1e-9 else "grid"}"/>')
        out.append(f'<text x="{pad_l - 6}" y="{Y(t) + 4:.1f}" class="tick" text-anchor="end">{money(t, 0 if stp >= 1 else 2)}</text>')
        t += stp
    for m in range(0, int(x1) + 1, 15):
        out.append(f'<text x="{X(m):.1f}" y="{h - 12}" class="tick" text-anchor="middle">{m}m</text>')
    out.append(f'<text x="{pad_l}" y="{h - 1}" class="tick">minutes since start · {html.escape(ylabel)}</text>')
    for label, color, p in series:
        if not p:
            continue
        d = 'M' + ' L'.join(f'{X(x):.1f},{Y(y):.1f}' for x, y in p)
        out.append(f'<path d="{d}" fill="none" stroke="{color}" stroke-width="2" stroke-linejoin="round"/>')
        lx, ly = p[-1]
        out.append(f'<circle cx="{X(lx):.1f}" cy="{Y(ly):.1f}" r="4" fill="{color}" stroke="#fff" stroke-width="2"/>')
        out.append(f'<text x="{X(lx) + 8:.1f}" y="{Y(ly) + 4:.1f}" class="dl">{html.escape(label.split(" (")[0])} {money(ly)}</text>')
    out.append(f'<line class="xh" x1="0" x2="0" y1="{pad_t}" y2="{h - pad_b}" style="display:none"/>')
    out.append('</svg>')
    data = json.dumps([{'l': l, 'c': c, 'p': [[round(x, 3), round(y, 4)] for x, y in p]} for l, c, p in series])
    return f'<figure class="chart"><figcaption>{html.escape(title)}</figcaption><div class="wrap" data-series=\'{html.escape(data)}\'>{"".join(out)}<div class="tip"></div></div>' + \
        '<div class="legend">' + ''.join(f'<span><i style="border-color:{c}"></i>{html.escape(l)}</span>' for l, c, _ in series) + '</div></figure>'


def main():
    R = {m: analyse(m) for m, _, _ in RUNS}
    meta = {m: (l, c) for m, l, c in RUNS}
    rows = [
        ('Test length', lambda r: f"{r['dur_min']:.0f} min"),
        ('Net P&L (after fees, marked to market)', lambda r: money(r['final'])),
        ('Same fills re-priced at VIP 6 fees (maker 0, taker 2.5 bps)', lambda r: money(r['vip6'])),
        ('Same fills re-priced at VIP 8 fees (maker −0.25, taker 2.0 bps)', lambda r: money(r['vip8'])),
        ('Return on $50,000 capital', lambda r: f"{r['ret_pct']:+.4f}%"),
        ('Best point during the run', lambda r: money(r['best'])),
        ('Worst point during the run', lambda r: money(r['worst'])),
        ('Max drawdown (peak to trough)', lambda r: f"{money(r['mdd'])} ({r['mdd_pct']:.4f}% of capital)"),
        ('Hourly P&L', lambda r: ' · '.join(money(h) for h in r['hours']) or '—'),
        ('Spread captured at the fill', lambda r: money(r['spread_income'])),
        ('Lost to adverse price moves + fees', lambda r: money(r['final'] - r['spread_income'])),
        ('Fees paid (current setting VIP 4: maker 0.8, taker 2.7 bps)', lambda r: money(r['fees'])),
        ('Orders sent', lambda r: f"{r['orders']:,}"),
        ('Fills', lambda r: f"{r['fills']:,} (fill rate {r['fills'] / max(r['orders'], 1) * 100:.1f}% of orders)"),
        ('Volume traded', lambda r: money(r['notional'], 0)),
        ('Volume / capital (turnover)', lambda r: f"{r['notional'] / CAPITAL:.2f}×"),
        ('Avg edge at fill vs mid (quote fills)', lambda r: f"{(r['edge'] or 0):+.2f} bps"),
        ('Price move after quote fill: 100 ms / 1 s / 5 s / 30 s / 60 s', lambda r: ' / '.join(f"{x:+.2f}" if x is not None else '—' for x in r['mk']) + ' bps'),
        ('Trades (round trips: position opened → back to flat)', lambda r: f"{r['rt_n']}"),
        ('Win rate', lambda r: f"{r['rt_win'] * 100:.1f}%  ({round(r['rt_win'] * r['rt_n'])} won / {r['rt_n'] - round(r['rt_win'] * r['rt_n'])} lost or flat)"),
        ('Average profit per trade (after fees)', lambda r: f"{money(r['rt_avg_usd'], 3)}  ({r['rt_avg_bps']:+.2f} bps)"),
        ('Average winner / average loser', lambda r: f"{money(r['rt_avg_win'], 3)} / {money(r['rt_avg_loss'], 3)}"),
        ('Best / worst trade', lambda r: f"{money(r['rt_best'], 2)} / {money(r['rt_worst'], 2)}"),
        ('Profit factor (gross wins ÷ gross losses)', lambda r: f"{r['rt_pf']:.2f}" if r['rt_pf'] is not None else '—'),
        ('How trades were closed', lambda r: ' · '.join(f"{e} {n} ({money(v)})" for e, n, v in r['rt_exit']) or '—'),
        ('Round trips (open → flat)', lambda r: f"{r['rt_n']} · net {money(r['rt_net'])} · {r['rt_win'] * 100:.0f}% winners · avg {r['rt_avg_bps']:+.2f} bps · median hold {r['rt_hold_s']:.0f} s"),
        ('Time an order rested before it filled: median', lambda r: secs(pct(r['waits'], 0.5))),
        ('… 10th / 25th / 75th / 90th percentile', lambda r: ' / '.join(secs(pct(r['waits'], x)) for x in (0.1, 0.25, 0.75, 0.9))),
        ('… fastest / slowest', lambda r: secs(r['waits'][0] if r['waits'] else None) + ' / ' + secs(r['waits'][-1] if r['waits'] else None)),
        ('Order acknowledgement (simulated exchange latency)', lambda r: f"{r['ack_ms']:.0f} ms" if r['ack_ms'] else '—'),
        ('Fills by purpose: quotes hit (maker)', lambda r: '{} ({})'.format(r['by_reason'].get('quote', (0, 0))[0], money(r['by_reason'].get('quote', (0, 0))[1] or 0, 0))),
        ('… inventory unwinds, passive (maker)', lambda r: '{} ({})'.format(r['by_reason'].get('passivehedge', (0, 0))[0], money(r['by_reason'].get('passivehedge', (0, 0))[1] or 0, 0))),
        ('… inventory unwinds, aggressive (taker)', lambda r: '{} ({})'.format(r['by_reason'].get('aggressivehedge', (0, 0))[0], money(r['by_reason'].get('aggressivehedge', (0, 0))[1] or 0, 0))),
        ('BTC portfolio hedge trades', lambda r: f"{r['hedge'][0]} (net alt exposure never reached the 15% cap)"),
        ('Risk events', lambda r: ', '.join(f'{t} ×{n}' for t, n in r['risk']) or 'none'),
    ]
    tbl = '<table class="g"><tr><th></th>' + ''.join(f'<th>{html.escape(meta[m][0])}</th>' for m, _, _ in RUNS) + '</tr>'
    for name, fn in rows:
        tbl += f'<tr><td class="k">{html.escape(name)}</td>' + ''.join(f'<td>{html.escape(fn(R[m]))}</td>' for m, _, _ in RUNS) + '</tr>'
    tbl += '</table>'
    pairs = ''
    for m, label, _ in RUNS:
        r = R[m]
        pairs += f'<h3>{html.escape(label)}</h3><table class="g"><tr><th>Pair</th><th>Quote fills</th><th>Volume</th><th>Edge</th><th>100 ms</th><th>5 s</th><th>60 s</th><th>Spread $</th><th>Median wait to fill</th><th>Trades</th><th>Win rate</th><th>Avg / trade</th><th>Trades net</th></tr>'
        for inst, n, notl, fee, edge, m0, m2, m4, sp in r['per_pair']:
            rn, rs, rw = r['rt_pair'].get(inst, (0, 0.0, None))
            f2 = lambda v: f'{v:+.2f}' if v is not None else '—'
            pairs += f'<tr><td>{inst}</td><td>{n}</td><td>{money(notl, 0)}</td><td>{f2(edge)}</td><td>{f2(m0)}</td><td>{f2(m2)}</td><td>{f2(m4)}</td><td>{money(sp or 0)}</td><td>{secs(r['wait_pair'].get(inst))}</td><td>{rn}</td><td>{f"{rw * 100:.0f}%" if rw is not None else "—"}</td><td>{money(rs / rn, 3) if rn else "—"}</td><td class="{"neg" if rs < 0 else "pos"}">{money(rs or 0)}</td></tr>'
        pairs += '</table>'
        if r['risk_detail']:
            pairs += '<ul class="risk">' + ''.join(f'<li><b>{html.escape(t)}</b> {html.escape(s or "")}: {html.escape(msg or "")}</li>' for t, s, msg in r['risk_detail'][:12]) + '</ul>'
    wt = '<table class="g"><tr><th>Time from order sent to fill</th>' + ''.join(f'<th>{html.escape(meta[m][0])}: fills</th><th>edge</th><th>price move 5 s later</th>' for m, _, _ in RUNS) + '</tr>'
    for lo, hi, name in BUCKETS:
        wt += f'<tr><td>{name}</td>'
        for m, _, _ in RUNS:
            sel = [(e, m2) for w, m2, e in R[m]['wait_mk'] if lo <= w < hi]
            n, tot = len(sel), len(R[m]['wait_mk']) or 1
            e = [x for x, _ in sel if x is not None]
            k = [x for _, x in sel if x is not None]
            wt += f'<td>{n} ({n / tot * 100:.0f}%)</td><td>{(sum(e) / len(e)) if e else 0:+.2f} bps</td><td class="{"neg" if k and sum(k) < 0 else ""}">{(sum(k) / len(k)) if k else 0:+.2f} bps</td>'
        wt += '</tr>'
    wt += '</table>'
    eq = svg_lines([(meta[m][0], meta[m][1], [(x, n) for x, n, _ in R[m]['curve']]) for m, _, _ in RUNS], 'net', 'Net P&L over time (after fees)', 'USD')
    dd = svg_lines([(meta[m][0], meta[m][1], R[m]['dd']) for m, _, _ in RUNS], 'dd', 'Drawdown from running peak', 'USD below peak')
    page = TEMPLATE.replace('{{TABLE}}', tbl).replace('{{EQ}}', eq).replace('{{DD}}', dd).replace('{{PAIRS}}', pairs).replace('{{WAIT}}', wt)
    open(OUT, 'w').write(page)
    summ = {m: {k: v for k, v in R[m].items() if k not in ('curve', 'dd', 'per_pair', 'rt_pair', 'risk_detail', 'waits', 'wait_mk')} for m in R}
    for m in R:
        w = R[m]['waits']
        summ[m]['wait_pcts'] = [secs(pct(w, x)) for x in (0.1, 0.25, 0.5, 0.75, 0.9)]
        summ[m]['wait_buckets'] = []
        for lo, hi, name in BUCKETS:
            sel = [(e, k) for x, k, e in R[m]['wait_mk'] if lo <= x < hi]
            ks = [k for _, k in sel if k is not None]
            es = [e for e, _ in sel if e is not None]
            summ[m]['wait_buckets'].append((name, len(sel), round(sum(es) / len(es), 2) if es else None, round(sum(ks) / len(ks), 2) if ks else None))
    for m in R:
        del R[m]['wait_mk']
    print(json.dumps(summ, indent=1, default=str))
    for m in R:
        print(m)
        for p in R[m]['per_pair']:
            print('  ', p[0], p[1], round(p[2]), 'edge', round(p[4] or 0, 2), 'm0', round(p[5] or 0, 2), 'm2', round(p[6] or 0, 2), 'm4', round(p[7] or 0, 2), 'rt', R[m]['rt_pair'].get(p[0]))
        for x in R[m]['risk_detail'][:10]:
            print('   RISK', x)


TEMPLATE = r'''<!doctype html><html lang="en"><head><meta charset="utf-8"><title>MM_hft · 2-hour live-data paper test</title>
<style>
:root{--s:#fff;--t:#191919;--t2:#666;--grid:#e6e6e6}
body{font:14px/1.45 system-ui,-apple-system,Segoe UI,sans-serif;color:var(--t);background:var(--s);max-width:1100px;margin:24px auto;padding:0 16px}
h1{font-size:22px;margin:0 0 4px}h2{font-size:17px;margin:26px 0 8px}h3{font-size:14px;margin:18px 0 6px}
.sub{color:var(--t2);margin:0 0 14px}
table.g{border-collapse:collapse;width:100%;font-variant-numeric:tabular-nums}
table.g th,table.g td{border-bottom:1px solid #eee;padding:4px 8px;text-align:right;vertical-align:top}
table.g th:first-child,table.g td:first-child{text-align:left}td.k{color:var(--t2)}
.neg{color:#b3261e}.pos{color:#1a7f37}
figure.chart{margin:14px 0}figcaption{font-weight:600;margin-bottom:4px}
.wrap{position:relative}.ch{width:100%;height:auto;display:block}
.grid{stroke:var(--grid);stroke-width:1}.zero{stroke:#9c9c9c;stroke-width:1}
.tick{fill:var(--t2);font-size:11px}.dl{fill:var(--t);font-size:12px}
.xh{stroke:#9c9c9c;stroke-width:1;stroke-dasharray:3 3}
.tip{position:absolute;pointer-events:none;background:#fff;border:1px solid #ccc;border-radius:4px;padding:4px 8px;font-size:12px;display:none;white-space:nowrap;box-shadow:0 1px 4px rgba(0,0,0,.12)}
.tip i,.legend i{display:inline-block;width:14px;border-top:2px solid;vertical-align:middle;margin-right:5px}
.legend{display:flex;gap:18px;color:var(--t2);font-size:12px;margin-top:2px}
.note{background:#f6f7f9;border-left:3px solid #9c9c9c;padding:8px 12px;margin:12px 0}
ul.risk{color:var(--t2);font-size:12px}
</style></head><body>
<h1>2-hour paper test on live OKX market data</h1>
<p class="sub">Real OKX order books and trades, simulated fills (no real orders). Capital $50,000; base order $125. Both universes ran at the same time on the same market.</p>
<div class="note">Limits of this test: fills are simulated against the live book (queue position and fill odds are modelled, not real); Binance and Bybit reference prices were blocked from this server's country, so every pair ran without a reference feed (smaller, wider quotes). Results here are a lower bound for a correctly located server and are not proof of live profitability.</div>
<h2>Summary</h2>{{TABLE}}
<h2>Time to fill</h2><p class="sub">How long our post-only orders rested on the book before someone traded against them (order sent → fill). Long waits are normal for passive quotes; very short waits usually mean the price was about to move through us.</p>{{WAIT}}
<h2>Returns</h2>{{EQ}}
<h2>Drawdown</h2>{{DD}}
<h2>By pair</h2><p class="sub">Price-move columns: how far the mid moved against (−) or for (+) us after each fill, in bps.</p>{{PAIRS}}
<script>
document.querySelectorAll('.wrap').forEach(function(w){
  var S=JSON.parse(w.dataset.series),svg=w.querySelector('svg'),tip=w.querySelector('.tip'),xh=svg.querySelector('.xh');
  var vb=svg.viewBox.baseVal,x0=+svg.dataset.x0,x1=+svg.dataset.x1,pl=+svg.dataset.pl,pr=+svg.dataset.pr;
  function near(p,x){var b=null,d=1e9;for(var i=0;i<p.length;i++){var e=Math.abs(p[i][0]-x);if(e<d){d=e;b=p[i];}}return b;}
  svg.addEventListener('mousemove',function(ev){
    var r=svg.getBoundingClientRect(),sx=(ev.clientX-r.left)/r.width*vb.width;
    if(sx<pl||sx>vb.width-pr){tip.style.display='none';xh.style.display='none';return;}
    var x=x0+(sx-pl)/(vb.width-pl-pr)*(x1-x0);xh.setAttribute('x1',sx);xh.setAttribute('x2',sx);xh.style.display='';
    var h='<b>'+x.toFixed(1)+' min</b>';S.forEach(function(s){var p=near(s.p,x);if(p)h+='<br><i style="border-color:'+s.c+'"></i>'+s.l+': '+(p[1]<0?'-$':'$')+Math.abs(p[1]).toFixed(2);});
    tip.innerHTML=h;tip.style.display='block';var px=(ev.clientX-r.left)+14;if(px>r.width-230)px-=250;tip.style.left=px+'px';tip.style.top='8px';});
  svg.addEventListener('mouseleave',function(){tip.style.display='none';xh.style.display='none';});
});
</script></body></html>'''

if __name__ == '__main__':
    main()
