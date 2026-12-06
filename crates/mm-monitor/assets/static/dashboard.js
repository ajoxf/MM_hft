// Dashboard (§7.1): every panel is built once, then only changed cells are written at 4 Hz.
'use strict';
(function () {
  const { $, el, setText, setCls, isNum, Grid } = MM;
  let selected = null;           // instrument shown in the depth ladder
  let pairByInst = new Map();
  const D = MM.DASH;

  // ---------- Account Summary (4 columns) ----------
  const acctRows = [
    ['Equity', (s, a) => [MM.usd(a.equity)], 'Day P&L', (s, a) => [MM.usdS(a.day_pnl), MM.pn(a.day_pnl)]],
    ['Available', (s, a) => [MM.usd(a.available)], 'Realised', (s, a) => [MM.usdS(a.realized), MM.pn(a.realized)]],
    ['Margin ratio', (s, a) => [isNum(a.margin_ratio) ? MM.pct(a.margin_ratio, 1) : D], 'Unrealised', (s, a) => [MM.usdS(a.unrealized), MM.pn(a.unrealized)]],
    ['Leverage', (s, a) => {
      const w = a.leverage >= 3 ? ' HALT' : a.leverage >= 2 ? ' WARN' : '';
      return [MM.fix(a.leverage, 2) + 'x' + w, w ? MM.stCls(w.trim()) : ''];
    }, 'Fees paid', (s, a) => [MM.usdS(-a.fees), MM.pn(-a.fees)]],
    ['Gross inventory', (s, a) => [MM.usd(a.gross_inventory)], 'Funding', (s, a) => [MM.usdS(-a.funding), MM.pn(-a.funding)]],
    ['Net delta', (s, a) => [MM.usdS(a.net_delta) + (a.net_delta > 0 ? ' LONG' : a.net_delta < 0 ? ' SHORT' : ''), MM.sideCls(a.net_delta > 0 ? 'b' : a.net_delta < 0 ? 's' : '')], 'Volume', (s, a) => [MM.usd(a.volume_usd)]],
    ['Peak equity', (s, a) => [MM.usd(a.peak_equity)], 'Drawdown', (s, a) => {
      const f = a.drawdown_frac, w = f >= 0.05 ? ' HALT' : f >= 0.03 ? ' WARN' : '';
      return [MM.usdS(-a.drawdown) + ' (' + MM.pct(f, 2) + ')' + w, w ? MM.stCls(w.trim()) : MM.pn(-a.drawdown)];
    }],
    ['Loss budget left', (s, a) => {
      const lb = (s.limits || []).find((l) => /loss budget/i.test(l.name));
      const f = lb && lb.limit ? a.loss_budget_left / lb.limit : null;
      const w = isNum(f) ? (f <= 0 ? ' HALT' : f < 0.25 ? ' WARN' : '') : '';
      return [MM.usd(a.loss_budget_left) + (isNum(f) ? ' (' + MM.pct(f, 1) + ')' : '') + w, w ? MM.stCls(w.trim()) : ''];
    }, 'Fill ratio', (s, a) => {
      const f = a.fill_ratio, w = isNum(f) && f < 0.1 ? ' WARN' : '';
      return [MM.pct(f, 1) + w, w ? 'st-warn' : ''];
    }],
    ['Maker share', (s, a) => {
      const f = a.maker_share, w = isNum(f) && f < 0.9 ? ' WARN' : '';
      return [MM.pct(f, 1) + w, w ? 'st-warn' : ''];
    }, 'Markout ratio 5 s', (s, a) => {
      const f = a.markout_ratio, w = !isNum(f) ? '' : f > 0.7 ? ' HALT' : f > 0.5 ? ' WARN' : '';
      return [MM.pct(f, 1) + w, w ? MM.stCls(w.trim()) : ''];
    }],
    ['Fills / orders', (s, a) => [MM.fix(a.fills, 0) + ' / ' + MM.fix(a.orders_sent, 0)], 'Open orders', (s, a) => [MM.fix(a.open_orders, 0)]],
  ];
  const kv = (i) => ({ f: (r, s) => r[i](s, s.account || {})[0], c: (r, s) => r[i](s, s.account || {})[1] || '' });
  const gAcct = new Grid($('p-account'), [
    { a: 'k', f: (r) => r[0] }, Object.assign({ a: 'v' }, kv(1)),
    { a: 'k k2', f: (r) => r[2] }, Object.assign({ a: 'v' }, kv(3)),
  ], { noHead: true, cls: 'kv' });

  // ---------- Risk Limits ----------
  const fmtUnit = (v, u) => (u === 'usd' ? MM.usd(v) : u === 'frac' ? MM.pct(v, 1) : u === 'x' ? MM.fix(v, 2) + 'x' : u === 'ms' ? MM.fix(v, 1) + ' ms' : MM.fix(v, 0));
  const gLim = new Grid($('p-limits'), [
    { h: 'Limit', f: (l) => l.name },
    { h: 'Current', a: 'r', f: (l) => fmtUnit(l.value, l.unit) },
    { h: 'Limit', a: 'r', f: (l) => fmtUnit(l.limit, l.unit) },
    MM.barCol('Utilisation', (l) => l.util, (l) => MM.stCls(l.status)),
    { h: 'Status', a: 'c', f: (l) => l.status, c: (l) => MM.stCls(l.status) },
  ], { key: (l) => l.name, rowCls: (l) => (/HALT/.test(l.status) ? 'pulled' : '') });

  // ---------- Stress Test ----------
  const loss = (v) => (isNum(v) ? MM.usdS(-v) : D);
  const stressRows = [
    ['Net β-weighted alt delta', (t) => [MM.usdS(t.net_delta_usd) + (t.net_delta_usd > 0 ? ' LONG' : t.net_delta_usd < 0 ? ' SHORT' : ' FLAT')]],
    ['Gross alt exposure', (t) => [MM.usd(t.gross_usd)]],
    ['All alts −30%', (t) => [loss(t.all_down_loss), MM.pn(-t.all_down_loss)]],
    ['All alts +30%', (t) => [loss(t.all_up_loss), MM.pn(-t.all_up_loss)]],
    ['Largest position gaps 40%', (t) => [loss(t.single_gap_loss), MM.pn(-t.single_gap_loss)]],
    ['Worst case', (t) => [loss(t.worst_loss) + ' (' + MM.pct(t.worst_frac_of_capital, 2) + ' of capital)', MM.pn(-t.worst_loss)]],
    ['Status', (t) => [t.warn ? 'WARN' : 'OK', t.warn ? 'st-warn' : 'st-ok']],
  ];
  const gStress = new Grid($('p-stress'), [
    { a: 'k', f: (r) => r[0] },
    { a: 'v', f: (r, t) => r[1](t)[0], c: (r, t) => r[1](t)[1] || '' },
  ], { noHead: true, cls: 'kv' });
  const sHead = $('stress-head');
  const sHeadParts = [document.createTextNode('If all alts drop 30% now we lose '), el('b'), document.createTextNode('.')];
  MM.clear(sHead); sHeadParts.forEach((n) => sHead.appendChild(n));

  // ---------- Risk Register ----------
  const gReg = new Grid($('p-register'), [
    { h: 'Risk', f: (r) => r.risk },
    { h: 'Control', a: 'wrap', f: (r) => r.control, c: () => 'muted' },
    { h: 'Live metric', a: 'm wrap', f: (r) => r.metric },
    { h: 'Status', a: 'c', f: (r) => r.status, c: (r) => MM.stCls(r.status) },
  ], { key: (r) => r.risk });

  // ---------- Quotes & Positions ----------
  const dec = (p) => p.tick_decimals;
  const gQ = new Grid($('p-quotes'), [
    { h: 'Instrument', f: (p) => p.inst + (p.hedge ? ' (hedge)' : '') },
    { h: 'Regime', f: (p) => p.regime || D, c: (p) => MM.stCls(p.regime) },
    { h: 'Bid', a: 'r', f: (p) => MM.px(p.bid, dec(p)) },
    { h: 'Ask', a: 'r', f: (p) => MM.px(p.ask, dec(p)) },
    { h: 'Fair value', a: 'r', f: (p) => MM.px(p.fair_value, dec(p) + 1), t: 'Lead-venue weighted fair value' },
    { h: 'Our bid', a: 'r', f: (p) => MM.px(p.our_bid, dec(p)), c: () => 'buy' },
    { h: 'Bid qty', a: 'r', f: (p) => (isNum(p.our_bid) ? MM.qty(p.bid_qty) : D), c: () => 'buy' },
    { h: 'Our ask', a: 'r', f: (p) => MM.px(p.our_ask, dec(p)), c: () => 'sell' },
    { h: 'Ask qty', a: 'r', f: (p) => (isNum(p.our_ask) ? MM.qty(p.ask_qty) : D), c: () => 'sell' },
    { h: 'Spread bps', a: 'r', f: (p) => MM.fix(p.spread_bps, 1), t: 'Our quoted spread' },
    { h: 'Position', a: 'r', f: (p) => (p.position_base > 0 ? '+' : '') + MM.qty(p.position_base), c: (p) => MM.sideCls(p.position_base > 0 ? 'b' : p.position_base < 0 ? 's' : '') },
    { h: 'Pos USD', a: 'r', f: (p) => MM.usdS(p.position_usd) },
    { h: 'Inv %', a: 'r', f: (p) => MM.pctS(p.inv_pct, 0) + (Math.abs(p.inv_pct) >= 0.7 ? ' WARN' : ''), c: (p) => (Math.abs(p.inv_pct) >= 1 ? 'st-bad' : Math.abs(p.inv_pct) >= 0.7 ? 'st-warn' : ''), t: 'Inventory as % of the pair limit; one side is pulled at 70%' },
    { h: '5 s mk bps', a: 'r', f: (p) => MM.bps(p.markout5_bps), c: (p) => MM.pn(p.markout5_bps), t: 'Average 5 s markout; + = good for us' },
    { h: 'Fills', a: 'r', f: (p) => MM.fix(p.fills, 0) },
    { h: 'P&L day', a: 'r', f: (p) => MM.usdS(p.pnl_day), c: (p) => MM.pn(p.pnl_day) },
    { h: 'State', up: (td, p) => { setText(td, p.state || D); if (td.title !== (p.note || '')) td.title = p.note || ''; }, c: (p) => MM.stCls(p.state) },
  ], {
    key: (p) => p.inst,
    rowCls: (p) => 'click' + (p.state === 'PULLED' ? ' pulled' : '') + (p.inst === selected ? ' sel' : ''),
    foot: true,
    onClick: (p) => { selected = p.inst; MM.emit(); },
  });

  // ---------- Depth Ladder ----------
  const gLad = new Grid($('p-ladder'), [
    { h: 'Our bid', a: 'r', f: (r) => MM.qty(r.our_bid), c: () => 'buy' },
    { h: 'Bid qty', a: 'r', f: (r) => MM.qty(r.bid_qty), c: () => 'buy' },
    { h: 'Price', a: 'r', f: (r, d) => MM.px(r.px, d), c: (r) => (isNum(r.ask_qty) ? 'sell' : 'buy') },
    { h: 'Ask qty', a: 'r', f: (r) => MM.qty(r.ask_qty), c: () => 'sell' },
    { h: 'Our ask', a: 'r', f: (r) => MM.qty(r.our_ask), c: () => 'sell' },
  ]);

  // ---------- Executions ----------
  let mk1 = 1;
  const gX = new Grid($('p-exec'), [
    { h: 'Time (UTC)', a: 'm', f: (x) => MM.hms(x.ts_ns / 1e6) },
    { h: 'Instrument', f: (x) => x.inst },
    { h: 'Side', a: 'c', f: (x) => MM.side(x.side), c: (x) => MM.sideCls(x.side) },
    { h: 'Price', a: 'r', f: (x) => { const p = pairByInst.get(x.inst); return MM.px(x.px, p ? p.tick_decimals : 4); } },
    { h: 'Qty', a: 'r', f: (x) => MM.qty(x.qty_base) },
    { h: 'Notional', a: 'r', f: (x) => MM.usd(x.notional) },
    { h: 'Liq', a: 'c', f: (x) => (x.liquidity === 'maker' ? 'M' : x.liquidity === 'taker' ? 'T' : D), c: (x) => (x.liquidity === 'taker' ? 'st-warn' : ''), t: 'M = maker, T = taker' },
    { h: 'Fee $', a: 'r', f: (x) => MM.usdS(-x.fee, 4), c: (x) => MM.pn(-x.fee) },
    { h: 'Edge bps', a: 'r', f: (x) => MM.bps(x.edge_fv_bps), c: (x) => MM.pn(x.edge_fv_bps), t: 'Edge vs fair value at fill; + = good for us' },
    { h: '1 s mk bps', a: 'r', f: (x) => MM.bps(x.markouts && x.markouts[mk1]), c: (x) => MM.pn(x.markouts && x.markouts[mk1]) },
    { h: 'Reason', f: (x) => x.reason || D, c: () => 'muted' },
  ], { key: (x) => x.id });

  // ---------- Event Log ----------
  const gEv = new Grid($('p-events'), [
    { h: 'Time (UTC)', a: 'm', f: (e) => MM.hms(e.ts_ms), w: '96px' },
    { h: 'Severity', a: 'c', f: (e) => String(e.severity || '').toUpperCase(), c: (e) => MM.stCls(e.severity), w: '76px' },
    { h: 'Source', f: (e) => e.source, w: '110px' },
    { h: 'Message', a: 'wrap', f: (e) => e.message },
  ], { key: (e) => e.ts_ms + '|' + e.source + '|' + e.message });

  // ---------- Intraday P&L chart ----------
  const pnlSvg = $('pnl-chart');
  let pnlKey = '';
  function drawPnl(s, force) {
    const pts = s.pnl_series || [];
    const last = pts[pts.length - 1];
    const key = pts.length + '|' + (last ? last.ts_ms + ':' + last.net + ':' + last.spread_income : '');
    if (key === pnlKey && !force) return;
    pnlKey = key;
    const t0 = Math.floor(((pts[0] && pts[0].ts_ms) || s.ts_ms || Date.now()) / 864e5) * 864e5;
    const tEnd = Math.max(last ? last.ts_ms : t0, t0 + 3600e3);
    const span = (tEnd - t0) / 3600e3, step = span > 12 ? 4 : span > 6 ? 2 : 1;
    const xt = [];
    for (let h = 0; h <= span + 1e-9; h += step) xt.push([t0 + h * 3600e3, (h < 10 ? '0' : '') + h + ':00']);
    MM.lineChart(pnlSvg, {
      h: 170, pad: [8, 12, 20, 54], xlo: t0, xhi: tEnd, xticks: xt,
      yfmt: (v) => MM.usd(v, Math.abs(v) < 10 ? 1 : 0),
      series: [
        { pts: pts.map((p) => [p.ts_ms, p.spread_income]), cls: 'l-spread' },
        { pts: pts.map((p) => [p.ts_ms, p.net]), cls: 'l-net' },
      ],
    });
    setText($('pnl-net'), last ? MM.usdS(last.net) : D);
    setCls($('pnl-net'), last ? MM.pn(last.net) : '');
    setText($('pnl-spr'), last ? MM.usdS(last.spread_income) : D);
  }
  MM.onResize(() => MM.live.s && drawPnl(MM.live.s, true));

  // ---------- toolbar ----------
  let snap = null;
  $('t-quoting').addEventListener('click', () => {
    const on = !(snap && snap.quoting_on);
    MM.post('/api/quoting', { on }, 'Quoting ' + (on ? 'ON' : 'OFF'));
  });
  const selPair = () => (selected ? pairByInst.get(selected) : null);
  const isPaused = (p) => p && p.state === 'PULLED' && /paused by operator/i.test(p.note || '');
  $('t-pause').addEventListener('click', () => {
    const p = selPair();
    if (!p) { MM.toast('Select an instrument in Quotes & Positions first.', false); return; }
    const act = isPaused(p) ? 'resume' : 'pause';
    MM.post('/api/pair/' + encodeURIComponent(p.inst) + '/' + act, null, p.inst + ' ' + act);
  });
  $('t-flatpair').addEventListener('click', () => {
    const p = selPair();
    if (!p) { MM.toast('Select an instrument in Quotes & Positions first.', false); return; }
    if (!window.confirm('Flatten ' + p.inst + ' now?')) return;
    MM.post('/api/pair/' + encodeURIComponent(p.inst) + '/flatten', null, p.inst + ' flatten');
  });
  $('t-mode').addEventListener('click', () => MM.toast('Mode is set in the config file (mode: record | paper | live) and needs a restart; see Settings.', true));
  $('t-layout').addEventListener('click', () => {
    const tall = document.body.classList.toggle('tall');
    setText($('t-layout-lbl'), tall ? 'Layout tall' : 'Layout std');
  });

  // totals row uses its own formatter on the shared columns
  const footFmt = [
    (f) => f.inst, () => '', () => '', () => '', () => '', () => '', () => '', () => '', () => '', () => '',
    () => '', (f) => MM.usdS(f.posUsd), () => '', () => '', (f) => MM.fix(f.fills, 0), (f) => MM.usdS(f.pnl),
    (f) => f.nq + ' Q / ' + f.n1 + ' 1S / ' + f.np + ' P',
  ];
  gQ.foot = function (f) {
    const cells = this.footRow._cells;
    for (let j = 0; j < cells.length; j++) setText(cells[j], footFmt[j] ? footFmt[j](f) : '');
    setCls(cells[15], 'r ' + MM.pn(f.pnl));
  };

  // ---------- render ----------
  MM.onSnap((s) => {
    snap = s;
    const a = s.account || {};
    pairByInst = new Map((s.pairs || []).map((p) => [p.inst, p]));
    if (!selected || !pairByInst.has(selected)) selected = s.pairs && s.pairs.length ? s.pairs[0].inst : null;

    // toolbar
    const qb = $('t-quoting');
    setText($('t-quoting-lbl'), 'Quoting ' + (s.quoting_on ? 'ON' : 'OFF'));
    setCls(qb, 'tbtn ' + (s.quoting_on ? 'on on-good' : 'on-bad'));
    setText($('t-pause-lbl'), isPaused(selPair()) ? 'Resume selected' : 'Pause selected');
    setText($('t-mode-lbl'), 'Mode ' + (s.mode || D));

    setText($('acct-src'), 'source ' + (s.source || D) + ' · capital ' + MM.usd(a.capital, 0));
    gAcct.update(acctRows, s);

    const lim = s.limits || [];
    gLim.update(lim);
    const nw = lim.filter((l) => l.status === 'WARN').length, nh = lim.filter((l) => /HALT/.test(l.status)).length;
    const ls = $('lim-sum');
    setText(ls, lim.length + ' limits · ' + nw + ' WARN · ' + nh + ' HALT');
    setCls(ls, 'right ' + (nh ? 'st-bad' : nw ? 'st-warn' : ''));

    const t = s.stress || {};
    gStress.update(stressRows, t);
    setText(sHeadParts[1], MM.usd(t.all_down_loss));
    setCls(sHeadParts[1], t.all_down_loss > 0 ? 'neg' : '');
    const st = $('stress-st');
    setText(st, t.warn ? 'WARN' : 'OK');
    setCls(st, 'right ' + (t.warn ? 'st-warn' : 'st-ok'));

    gReg.update(s.register || []);

    // quotes + totals
    const pairs = s.pairs || [];
    gQ.update(pairs);
    let posUsd = 0, gross = 0, fills = 0, pnl = 0, nq = 0, n1 = 0, np = 0;
    for (const p of pairs) {
      posUsd += p.position_usd || 0; gross += Math.abs(p.position_usd || 0); fills += p.fills || 0; pnl += p.pnl_day || 0;
      if (p.state === 'QUOTING') nq++; else if (p.state === 'ONE-SIDED') n1++; else np++;
    }
    gQ.foot({ inst: 'TOTAL ' + pairs.length + ' instruments', tot: true, posUsd, gross, fills, pnl, nq, n1, np });
    setText($('q-sum'), nq + ' QUOTING · ' + n1 + ' ONE-SIDED · ' + np + ' PULLED · gross ' + MM.usd(gross));

    // ladder
    const lad = (s.ladders || []).find((l) => l.inst === selected);
    const sp = selPair();
    setText($('lad-inst'), selected ? selected + (sp ? ' · ' + sp.state : '') : D);
    gLad.update(lad ? lad.rows : [], sp ? sp.tick_decimals : 4);
    const note = (lad && lad.note) || (sp && sp.note) || (lad ? 'Both sides quoted.' : 'No ladder for this instrument.');
    setText($('lad-note'), note);
    setCls($('lad-note'), 'note' + (sp && sp.state !== 'QUOTING' ? ' warn' : ''));

    // executions
    const hz = (s.markouts && s.markouts.horizons_ms) || [];
    const i1 = hz.indexOf(1000); mk1 = i1 >= 0 ? i1 : 1;
    const ex = s.executions || [];
    gX.update(ex);
    let mk = 0; for (const x of ex) if (x.liquidity === 'maker') mk++;
    setText($('x-sum'), ex.length + ' shown · ' + (ex.length ? MM.pct(mk / ex.length, 0) : D) + ' maker');

    // events (operator actions merged in)
    const evs = MM.local.length ? MM.local.concat(s.events || []).sort((x, y) => y.ts_ms - x.ts_ms) : s.events || [];
    gEv.update(evs);
    setText($('ev-sum'), evs.length + ' events');

    drawPnl(s);
  });
  // ---------- Fee Tier (GET /api/fee-tier every 60 s) ----------
  const feeFields = [
    ['Current tier', (r) => r.current_tier || D],
    ['Maker / taker now', (r) => MM.fix(r.maker_bps, 2) + ' / ' + MM.fix(r.taker_bps, 2) + ' bps'],
    ['30-day volume', (r) => MM.usdK(r.vol_30d_usd)],
    ['Next tier', (r) => r.next_tier || D],
    ['Volume needed', (r) => MM.usdK(r.volume_needed_usd)],
    ['Progress', null],
    ['Pace (7-day avg)', (r) => (isNum(r.pace_usd_per_day) ? MM.usdK(r.pace_usd_per_day) + '/day' : D)],
    ['Days to next tier', (r) => (isNum(r.days_to_next) && r.pace_usd_per_day > 0 ? MM.fix(r.days_to_next, 0) + ' d' : D)],
    ['Next-tier saving', (r) => (isNum(r.next_tier_saving_usd_30d) ? MM.usdS(r.next_tier_saving_usd_30d, 0) + ' / 30 d' : D)],
    ['Assets route', (r) => r.assets_route || D],
    ['Status', (r) => r.status || D],
  ];
  async function loadFee() {
    const box = $('p-fee');
    let rows;
    try { rows = (await MM.getJSON('/api/fee-tier')).rows || []; } catch (e) {
      MM.clear(box); el('div', 'empty', 'Fee tier unavailable: ' + e.message, box); return;
    }
    MM.clear(box);
    if (!rows.length) { el('div', 'empty', 'No fee tier data yet.', box); return; }
    const tbl = el('table', 'g kv', null, box);
    const hr = el('tr', null, null, el('thead', null, null, tbl));
    el('th', null, 'Product', hr);
    rows.forEach((r) => el('th', 'r', r.product, hr));
    const tb = el('tbody', null, null, tbl);
    for (const [name, fn] of feeFields) {
      const tr = el('tr', null, null, tb);
      el('td', 'k', name, tr);
      for (const r of rows) {
        const td = el('td', 'v', null, tr);
        if (!fn) {
          td.className = 'barcell';
          const bar = el('div', 'bar', null, td);
          el('i', null, null, bar).style.width = (Math.max(0, Math.min(1, r.progress || 0)) * 100).toFixed(1) + '%';
          el('b', null, MM.pct(r.progress, 1), bar);
        } else {
          td.textContent = fn(r);
          if (name === 'Status') td.className = 'v ' + MM.stCls(r.status === 'TIER AT RISK' ? 'WARN' : r.status);
          if (name === 'Next-tier saving') td.className = 'v ' + MM.pn(r.next_tier_saving_usd_30d);
        }
      }
    }
    setText($('fee-age'), 'updated ' + MM.hms(Date.now()));
  }
  loadFee();
  setInterval(loadFee, 60000);
})();
