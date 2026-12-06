// Analysis page (§7.2, §7.2a thresholds, docs/09 fee rows). Data comes from REST endpoints;
// the live snapshot is used only for the instrument list and tick precision.
'use strict';
(function () {
  const { $, el, setText, setCls, isNum, Grid } = MM;
  const D = MM.DASH;
  const f = { period: $('f-period'), from: $('f-from'), to: $('f-to'), source: $('f-source'), compare: $('f-compare'), inst: $('f-inst') };
  let ticks = new Map();
  const pxd = (inst) => (ticks.has(inst) ? ticks.get(inst) : 4);
  const word = (w, cls) => [w, cls];

  // ---------- filters ----------
  const DAY = 864e5;
  function applyPeriod() {
    const now = Date.now(), today = MM.ymd(now);
    const v = f.period.value;
    if (v === 'custom') return;
    if (v === 'all') { f.from.value = ''; f.to.value = ''; return; }
    f.to.value = today;
    if (v === 'today') f.from.value = today;
    else if (v === '7d') f.from.value = MM.ymd(now - 6 * DAY);
    else if (v === '30d') f.from.value = MM.ymd(now - 29 * DAY);
    else if (v === 'mtd') f.from.value = today.slice(0, 8) + '01';
  }
  const qs = () => 'source=' + encodeURIComponent(f.source.value) + '&compare=' + encodeURIComponent(f.compare.value) +
    '&from=' + encodeURIComponent(f.from.value) + '&to=' + encodeURIComponent(f.to.value) + (f.inst.value ? '&inst=' + encodeURIComponent(f.inst.value) : '');
  f.period.addEventListener('change', () => { applyPeriod(); load(); });
  f.from.addEventListener('change', () => { f.period.value = 'custom'; load(); });
  f.to.addEventListener('change', () => { f.period.value = 'custom'; load(); });
  for (const k of ['source', 'compare', 'inst']) f[k].addEventListener('change', () => { rtPage = 1; load(); });
  $('t-refresh').addEventListener('click', () => load());
  $('t-recon').addEventListener('click', () => loadRecon(true));
  $('t-ai').addEventListener('click', async () => { await MM.post('/api/ai/run', null, 'AI analysis'); loadAI(); });
  let instsSeen = '';
  MM.onSnap((s) => {
    ticks = new Map((s.pairs || []).map((p) => [p.inst, p.tick_decimals]));
    const names = (s.pairs || []).map((p) => p.inst).join(',');
    if (names === instsSeen) return;
    instsSeen = names;
    const cur = f.inst.value;
    while (f.inst.options.length > 1) f.inst.remove(1);
    for (const p of s.pairs || []) el('option', null, p.inst, f.inst).value = p.inst;
    f.inst.value = cur;
  });

  function fail(box, what, e) { MM.clear(box); el('div', 'empty', what + ' unavailable: ' + (e && e.message ? e.message : e), box); }

  // ---------- Performance Summary ----------
  const lvl = (v, warn, act, hi) => (!isNum(v) ? '' : hi ? (v > act ? 'HALT' : v > warn ? 'WARN' : '') : (v < act ? 'HALT' : v < warn ? 'WARN' : ''));
  const perfRows = [
    ['Net P&L', (x) => word(MM.usdS(x.net_pnl), MM.pn(x.net_pnl))],
    ['Return', (x) => word(MM.pctS(x.return_frac, 2), MM.pn(x.return_frac))],
    ['Sharpe (daily)', (x) => word(MM.fix(x.sharpe, 2), '')],
    ['Max drawdown', (x) => word(isNum(x.max_drawdown) ? MM.usdS(-Math.abs(x.max_drawdown)) : D, MM.pn(-Math.abs(x.max_drawdown || 0)))],
    ['Winning days', (x) => word(isNum(x.winning_days) ? x.winning_days + ' / ' + (isNum(x.days) ? x.days : D) + (x.days ? ' (' + MM.pct(x.winning_days / x.days, 0) + ')' : '') : D, '')],
    ['Worst day', (x) => word(MM.usdS(x.worst_day), MM.pn(x.worst_day))],
    ['Fills', (x) => word(MM.fix(x.fills, 0), '')],
    ['Maker share', (x) => { const w = lvl(x.maker_share, 0.95, 0.9); return word(MM.pct(x.maker_share, 1) + (w ? ' ' + w : ''), MM.stCls(w)); }],
    ['Fill ratio', (x) => { const w = isNum(x.fill_ratio) && x.fill_ratio < 0.1 ? 'WARN' : ''; return word(MM.pct(x.fill_ratio, 1) + (w ? ' ' + w : ''), MM.stCls(w)); }],
    ['Spread captured', (x) => word(isNum(x.spread_captured) ? MM.bps(x.spread_captured) + ' bps' : D, MM.pn(x.spread_captured))],
    ['Markout ratio (5 s)', (x) => { const w = lvl(x.markout_ratio, 0.5, 0.7, true); return word(MM.pct(x.markout_ratio, 1) + (w ? ' ' + w : ''), MM.stCls(w)); }],
    ['Average hold', (x) => { const w = isNum(x.avg_hold_ms) && x.avg_hold_ms > 300000 ? 'WARN' : ''; return word(MM.dur(x.avg_hold_ms) + (w ? ' ' + w : ''), MM.stCls(w)); }],
    ['Fees paid at actual tier', (x) => word(isNum(x.fees_paid) ? MM.usdS(-x.fees_paid) : D, MM.pn(-(x.fees_paid || 0)))],
    ['Fees at next tier (what-if)', (x) => word(isNum(x.fees_next_tier_whatif) ? MM.usdS(-x.fees_next_tier_whatif) + (isNum(x.fees_paid) ? ' (saves ' + MM.usd(x.fees_paid - x.fees_next_tier_whatif) + ')' : '') : D, '')],
  ];
  let gPerf = null, perfHead = '';
  function drawPerf(a) {
    const src = String(a.source || f.source.value).toUpperCase(), cmp = f.compare.value ? f.compare.value.toUpperCase() : '';
    const head = src + '|' + cmp;
    if (head !== perfHead) {
      perfHead = head; MM.clear($('p-perf'));
      const cols = [{ h: 'Metric', a: 'k', f: (r) => r[0] }, { h: src, a: 'v', f: (r) => r[1](a.summary || {})[0], c: (r) => r[1](a.summary || {})[1] }];
      if (cmp) cols.push({ h: 'Compare: ' + cmp, a: 'v', f: (r) => (a.compare ? r[1](a.compare)[0] : D), c: (r) => (a.compare ? r[1](a.compare)[1] : '') });
      gPerf = new Grid($('p-perf'), cols, { cls: 'kv' });
    }
    // columns close over `a`; rebuild their functions for the new response
    gPerf.cols[1].f = (r) => r[1](a.summary || {})[0]; gPerf.cols[1].c = (r) => r[1](a.summary || {})[1];
    if (gPerf.cols[2]) { gPerf.cols[2].f = (r) => (a.compare ? r[1](a.compare)[0] : D); gPerf.cols[2].c = (r) => (a.compare ? r[1](a.compare)[1] : ''); }
    gPerf.update(perfRows);
    setText($('perf-range'), (f.from.value || 'start') + ' → ' + (f.to.value || 'now') + (f.inst.value ? ' · ' + f.inst.value : ''));
  }

  // ---------- Markout curve ----------
  const hzLabel = (ms) => (ms < 1000 ? ms + ' ms' : ms / 1000 + ' s');
  function drawMarkout(mc) {
    mc = mc || {};
    const hz = mc.horizons_ms || [];
    const ser = (arr, cls, dots) => ({ pts: (arr || []).map((v, i) => [i, v]), cls, dots });
    MM.lineChart($('mk-chart'), {
      h: 200, pad: [10, 14, 22, 46], xlo: -0.25, xhi: Math.max(1, hz.length - 1) + 0.25,
      xticks: hz.map((h, i) => [i, hzLabel(h)]), yfmt: (v) => MM.signed(v, 1),
      ref: isNum(mc.half_spread_ref_bps) ? { y: mc.half_spread_ref_bps, label: 'half spread ' + MM.bps(mc.half_spread_ref_bps) + ' bps' } : null,
      series: [ser(mc.buy, 'l-buy', 'd-buy'), ser(mc.sell, 'l-sell', 'd-sell'), ser(mc.all, 'l-all', 'd-all')],
    });
    const box = $('p-mk'); MM.clear(box);
    const cols = [{ h: 'bps', f: (r) => r[0] }].concat(hz.map((h, i) => ({ h: hzLabel(h), a: 'r', f: (r) => MM.bps(r[1] && r[1][i]), c: (r) => MM.pn(r[1] && r[1][i]) })));
    new Grid(box, cols).update([['Buys', mc.buy], ['Sells', mc.sell], ['All', mc.all]]);
  }

  // ---------- 5 s histogram ----------
  function drawHist(h) {
    h = h || {};
    const e = h.edges || [], c = h.counts || [], n = c.length;
    const labels = c.map((_, i) => (i === 0 ? '<' + (e[1] != null ? e[1] : '') : i === n - 1 ? '≥' + e[i] : String(e[i])));
    MM.barChart($('hist-chart'), {
      h: 200, pad: [14, 6, 22, 34], vals: c, labels, every: 2,
      cls: (i) => (i === 0 || (e[i] != null && e[i] < 0) ? 'b-loss' : 'b-gain'),
      vfmt: (v) => String(v), yfmt: (v) => MM.fix(v, 0),
    });
    for (const t of $('hist-chart').querySelectorAll('text[style]')) t.setAttribute('font-size', '8.5');
    let tot = 0, lossN = 0;
    c.forEach((v, i) => { tot += v || 0; if (i === 0 || e[i] < 0) lossN += v || 0; });
    setText($('hist-note'), tot ? tot + ' fills · ' + MM.pct(lossN / tot, 0) + ' in loss buckets (red) · ' + MM.pct(1 - lossN / tot, 0) + ' gain (green)' : 'No fills in range.');
  }

  // ---------- Attribution waterfall ----------
  const gAttr = new Grid($('p-attr'), [
    { h: 'Component', f: (r) => r.name },
    { h: 'USD', a: 'r', f: (r) => MM.usdS(r.v), c: (r) => MM.pn(r.v) },
    { h: '% of spread', a: 'r', f: (r, x) => (x.base ? MM.pctS(r.v / x.base, 1) : D) },
    {
      h: 'Waterfall', a: 'barcell', w: '45%',
      mk: (td) => { td._wf = el('div', 'wf', null, td); td._z = el('u', null, null, td._wf); td._b = el('i', null, null, td._wf); },
      up: (td, r, x) => {
        const sc = (v) => ((v - x.lo) / ((x.hi - x.lo) || 1)) * 100;
        const a = sc(r.from), b = sc(r.to);
        td._b.style.left = Math.min(a, b).toFixed(2) + '%';
        td._b.style.width = Math.max(0.5, Math.abs(b - a)).toFixed(2) + '%';
        td._b.className = r.total ? 't' : r.v >= 0 ? 'p' : 'n';
        td._z.style.left = sc(0).toFixed(2) + '%';
      },
    },
  ], { rowCls: (r) => (r.total ? 'tot' : '') });
  function drawAttr(at) {
    at = at || {};
    const n = (v) => (isNum(v) ? v : 0);
    const parts = [
      ['Spread capture', n(at.spread_capture)],
      ['Maker fees', -n(at.maker_fees)],
      ['Inventory MTM', n(at.inventory_mtm)],
      ['Hedging (taker edge + fees)', n(at.hedge_edge) - n(at.taker_fees)],
      ['Funding', -n(at.funding)],
    ];
    let cum = 0, lo = 0, hi = 0;
    const rows = parts.map(([name, v]) => { const r = { name, v, from: cum, to: cum + v }; cum += v; lo = Math.min(lo, cum); hi = Math.max(hi, cum); return r; });
    const net = isNum(at.net) ? at.net : cum;
    rows.push({ name: 'Net', v: net, from: 0, to: net, total: true });
    lo = Math.min(lo, net); hi = Math.max(hi, net);
    gAttr.update(rows, { lo, hi, base: at.spread_capture });
  }

  // ---------- hourly heatmap + daily ----------
  const heat = $('p-heat');
  const cells = [];
  for (let h = 0; h < 24; h++) { const d = el('div', null, null, heat); el('span', null, (h < 10 ? '0' : '') + h, d); cells.push(d.appendChild(document.createTextNode(''))); }
  function drawHourly(hr, take) {
    hr = hr || [];
    let mx = 0; for (const v of hr) if (isNum(v)) mx = Math.max(mx, Math.abs(v));
    for (let h = 0; h < 24; h++) {
      const v = hr[h], box = cells[h].parentNode;
      cells[h].textContent = isNum(v) ? MM.signed(v, 0) : D;
      const a = isNum(v) && mx ? 0.12 + 0.6 * Math.abs(v) / mx : 0;
      box.style.background = !isNum(v) ? '#f1f3f5' : v >= 0 ? 'rgba(10,122,59,' + a.toFixed(2) + ')' : 'rgba(179,38,30,' + a.toFixed(2) + ')';
      box.title = (h < 10 ? '0' : '') + h + ':00 UTC  ' + (isNum(v) ? MM.usdS(v) : 'no data');
    }
    setText($('heat-note'), take || '—');
  }
  function drawDaily(daily) {
    daily = daily || [];
    MM.barChart($('daily-chart'), {
      h: 120, pad: [8, 6, 20, 46], vals: daily.map((d) => d.net), labels: daily.map((d) => String(d.date).slice(5)),
      every: Math.max(1, Math.ceil(daily.length / 16)), cls: (i, v) => (v >= 0 ? 'b-gain' : 'b-loss'), yfmt: (v) => MM.usd(v, 0),
    });
    let tot = 0, w = 0; for (const d of daily) { if (isNum(d.net)) { tot += d.net; if (d.net > 0) w++; } }
    const s = $('daily-sum');
    setText(s, daily.length ? daily.length + ' days · ' + w + ' winning · total ' + MM.usdS(tot) : '');
    setCls(s, 'right ' + MM.pn(tot));
  }

  // ---------- per-instrument ----------
  const gInst = new Grid($('p-inst'), [
    { h: 'Instrument', f: (r) => r.inst },
    { h: 'Fills', a: 'r', f: (r) => MM.fix(r.fills, 0) },
    { h: 'Volume', a: 'r', f: (r) => MM.usd(r.volume, 0) },
    { h: 'Spread captured bps', a: 'r', f: (r) => MM.bps(r.spread_captured), c: (r) => MM.pn(r.spread_captured) },
    { h: 'Markout ratio', a: 'r', f: (r) => { const w = lvl(r.markout_ratio, 0.5, 0.7, true); return MM.pct(r.markout_ratio, 1) + (w ? ' ' + w : ''); }, c: (r) => MM.stCls(lvl(r.markout_ratio, 0.5, 0.7, true)) },
    { h: 'Avg hold', a: 'r', f: (r) => MM.dur(r.avg_hold_ms) },
    { h: 'Max inv %', a: 'r', f: (r) => MM.pct(r.max_inv_pct, 0) },
    { h: 'Fees', a: 'r', f: (r) => (isNum(r.fees) ? MM.usdS(-r.fees) : D), c: (r) => MM.pn(-(r.fees || 0)) },
    { h: 'Net P&L', a: 'r', f: (r) => MM.usdS(r.net_pnl), c: (r) => MM.pn(r.net_pnl) },
    { h: 'Scanner score', a: 'r', f: (r) => MM.fix(r.score, 2) },
    { h: 'Status', f: (r) => r.status || '', c: (r) => MM.stCls(r.status) },
  ], { key: (r) => r.inst, foot: true });
  function drawInst(rows) {
    rows = rows || [];
    gInst.update(rows);
    const t = { inst: 'TOTAL ' + rows.length, fills: 0, volume: 0, fees: 0, net_pnl: 0, status: '' };
    for (const r of rows) for (const k of ['fills', 'volume', 'fees', 'net_pnl']) if (isNum(r[k])) t[k] += r[k];
    gInst.foot(t);
  }

  // ---------- round trips ----------
  let rtPage = 1, rtTotal = 0;
  const RT_LIMIT = 50;
  const gRT = new Grid($('p-rt'), [
    { h: 'Opened (UTC)', a: 'm', f: (r) => MM.dt(r.opened_ns / 1e6) },
    { h: 'Closed', a: 'm', f: (r) => MM.hms(r.closed_ns / 1e6) },
    { h: 'Instrument', f: (r) => r.inst },
    { h: 'Side', a: 'c', f: (r) => MM.side(r.side), c: (r) => MM.sideCls(r.side) },
    { h: 'Qty', a: 'r', f: (r) => MM.qty(r.qty_base) },
    { h: 'Entry VWAP', a: 'r', f: (r) => MM.px(r.entry_vwap, pxd(r.inst)) },
    { h: 'Exit VWAP', a: 'r', f: (r) => MM.px(r.exit_vwap, pxd(r.inst)) },
    { h: 'Hold', a: 'r', f: (r) => MM.dur(r.hold_ms), c: (r) => (r.hold_ms > 600000 ? 'st-bad' : r.hold_ms > 300000 ? 'st-warn' : '') },
    { h: 'Gross', a: 'r', f: (r) => MM.usdS(r.gross), c: (r) => MM.pn(r.gross) },
    { h: 'Fees', a: 'r', f: (r) => MM.usdS(-r.fees, 4), c: (r) => MM.pn(-r.fees) },
    { h: 'Net', a: 'r', f: (r) => MM.usdS(r.net), c: (r) => MM.pn(r.net) },
    { h: 'Net bps', a: 'r', f: (r) => MM.bps(r.net_bps), c: (r) => MM.pn(r.net_bps) },
    { h: 'Exit reason', f: (r) => r.exit_reason || D, c: (r) => (/KILL|AGGRESSIVE/.test(r.exit_reason || '') ? 'st-warn' : '') },
  ]);
  async function loadRT() {
    try {
      const j = await MM.getJSON('/api/round-trips?source=' + encodeURIComponent(f.source.value) + '&page=' + rtPage + '&limit=' + RT_LIMIT +
        (f.inst.value ? '&inst=' + encodeURIComponent(f.inst.value) : '') + (f.from.value ? '&from=' + f.from.value : '') + (f.to.value ? '&to=' + f.to.value : ''));
      rtTotal = j.total || 0;
      gRT.update(j.rows || []);
      const pages = Math.max(1, Math.ceil(rtTotal / RT_LIMIT));
      setText($('rt-page'), 'page ' + rtPage + ' of ' + pages + ' · ' + rtTotal + ' round trips');
      $('rt-prev').disabled = rtPage <= 1; $('rt-next').disabled = rtPage >= pages;
      let net = 0, w = 0; for (const r of j.rows || []) { net += r.net || 0; if (r.net > 0) w++; }
      const s = $('rt-sum');
      setText(s, 'this page: ' + (j.rows || []).length + ' · ' + w + ' winners · net ' + MM.usdS(net));
      setCls(s, 'right ' + MM.pn(net));
    } catch (e) { setText($('rt-page'), 'round trips unavailable: ' + e.message); }
  }
  $('rt-prev').addEventListener('click', () => { if (rtPage > 1) { rtPage--; loadRT(); } });
  $('rt-next').addEventListener('click', () => { rtPage++; loadRT(); });

  // ---------- reconciliation ----------
  const gRec = new Grid($('p-rec'), [
    { h: 'Check', f: (r) => r.check },
    { h: 'Value', a: 'r', f: (r) => (r.value == null ? D : String(r.value)) },
    { h: 'Status', a: 'c', f: (r) => r.status, c: (r) => MM.stCls(r.status) },
    { h: 'Note', a: 'wrap', f: (r) => r.note || '', c: () => 'muted' },
  ], { key: (r) => r.check, rowCls: (r) => (r.status === 'MISMATCH' ? 'pulled' : '') });
  async function loadRecon(manual) {
    try {
      const j = await MM.getJSON('/api/reconcile');
      gRec.update(j.rows || []);
      const bad = (j.rows || []).filter((r) => r.status === 'MISMATCH').length;
      const s = $('rec-last');
      setText(s, (j.last_run_ms ? 'last run ' + MM.dt(j.last_run_ms) : 'never run') + ' · ' + (bad ? bad + ' MISMATCH' : 'CLEAN'));
      setCls(s, 'right ' + (bad ? 'st-bad' : 'st-ok'));
      if (manual) MM.toast('Reconciliation: ' + (bad ? bad + ' mismatch(es)' : 'clean'), !bad);
    } catch (e) { fail($('p-rec'), 'Reconciliation', e); }
  }

  // ---------- risk events ----------
  const gRisk = new Grid($('p-risk'), [
    { h: 'Time (UTC)', a: 'm', f: (r) => MM.hms(r.ts_ms), t: 'Hover for the date' },
    { h: 'Severity', a: 'c', f: (r) => String(r.severity || '').toUpperCase(), c: (r) => MM.stCls(r.severity) },
    { h: 'Trigger / scope', a: 'wrap', f: (r) => r.trigger + (r.scope ? ' · ' + r.scope : '') },
    { h: 'What happened → action', a: 'wrap', f: (r) => r.message + (r.action ? ' → ' + r.action : '') },
  ], { rowCls: () => '' });
  async function loadRisk() {
    try { gRisk.update((await MM.getJSON('/api/risk-events?limit=100')).rows || []); } catch (e) { fail($('p-risk'), 'Risk events', e); }
  }

  // ---------- AI insights ----------
  const gAI = new Grid($('p-ai'), [
    { h: 'Time (UTC)', a: 'm', f: (r) => MM.dt(r.ts_ms), w: '170px' },
    { h: 'Type', f: (r) => r.type, w: '130px' },
    { h: 'Confidence', a: 'r', f: (r) => MM.pct(r.confidence, 0), w: '70px' },
    { h: 'Finding', a: 'wrap', f: (r) => r.finding },
    { h: 'Recommendation', a: 'wrap', f: (r) => r.recommendation },
    {
      h: 'Action', a: 'c', w: '120px',
      mk: (td) => { td._ap = el('button', 'sbtn', 'Apply', td); td._ap.dataset.act = 'apply'; td.appendChild(document.createTextNode(' ')); td._di = el('button', 'sbtn', 'Dismiss', td); td._di.dataset.act = 'dismiss'; },
      up: (td, r) => { td._ap.dataset.id = td._di.dataset.id = r.id; td._ap.disabled = !r.applicable; td._ap.title = r.applicable ? 'Apply inside the safe corridor (versioned, one-click revert)' : 'Human review only for this type'; },
    },
  ], { key: (r) => r.id });
  $('p-ai').addEventListener('click', async (e) => {
    const b = e.target.closest('button[data-act]');
    if (!b || b.disabled) return;
    if (b.dataset.act === 'apply' && !window.confirm('Apply this recommendation?')) return;
    await MM.post('/api/ai-insights/' + encodeURIComponent(b.dataset.id) + '/' + b.dataset.act, null, 'AI ' + b.dataset.act);
    loadAI();
  });
  async function loadAI() {
    try {
      const j = await MM.getJSON('/api/ai-insights');
      gAI.update(j.rows || []);
      const s = $('ai-st');
      setText(s, j.enabled ? (j.rows || []).length + ' insights · analyzer ON' : 'analyzer OFF: ' + (j.reason || 'disabled'));
      setCls(s, 'right ' + (j.enabled ? 'st-ok' : 'st-warn'));
    } catch (e) { fail($('p-ai'), 'AI insights', e); }
  }

  // ---------- main load ----------
  let lastA = null;
  async function load() {
    const src = encodeURIComponent(f.source.value);
    $('t-csv-rt').href = '/api/round-trips/csv?source=' + src;
    $('t-csv-fills').href = '/api/fills/csv?source=' + src;
    loadRT(); loadRecon(false); loadRisk(); loadAI();
    try {
      const a = await MM.getJSON('/api/analysis?' + qs());
      lastA = a;
      drawAll(a);
    } catch (e) {
      for (const id of ['p-perf', 'p-attr', 'p-mk']) fail($(id), 'Analysis', e);
    }
  }
  function drawAll(a) {
    drawPerf(a); drawMarkout(a.markout_curve); drawHist(a.markout_hist); drawAttr(a.attribution);
    drawInst(a.instruments); drawHourly(a.hourly, a.hourly_takeaway); drawDaily(a.daily);
  }
  MM.onResize(() => { if (lastA) { drawMarkout(lastA.markout_curve); drawHist(lastA.markout_hist); drawDaily(lastA.daily); } });
  applyPeriod();
  load();
})();
