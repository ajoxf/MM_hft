// MM monitor common runtime: live snapshot (WebSocket + RFC 7386 merge patches, polling
// fallback), cell-diff tables, formatters, SVG helpers, POST actions. No framework.
'use strict';
(function () {
  const MM = window.MM = {};
  const $ = MM.$ = (id) => document.getElementById(id);
  const DASH = '—';
  MM.DASH = DASH;

  // ---------- DOM helpers (text only, never innerHTML with data) ----------
  MM.el = (tag, cls, text, parent) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    if (parent) parent.appendChild(e);
    return e;
  };
  MM.setText = (n, t) => { if (n._t !== t) { n._t = t; n.textContent = t; } };
  MM.setCls = (n, c) => { if (n._c !== c) { n._c = c; n.className = c; } };
  MM.clear = (n) => { while (n.firstChild) n.removeChild(n.firstChild); };

  // ---------- formatters ----------
  const isNum = MM.isNum = (v) => typeof v === 'number' && isFinite(v);
  const NF = {};
  const nf = (d) => NF[d] || (NF[d] = new Intl.NumberFormat('en-US', { minimumFractionDigits: d, maximumFractionDigits: d }));
  const nfq = new Intl.NumberFormat('en-US', { maximumFractionDigits: 4 });
  const z = (v, d) => (Math.abs(v) < 0.5 * Math.pow(10, -d) ? 0 : v); // no "-0.00"
  MM.fix = (v, d = 2) => (isNum(v) ? nf(d).format(z(v, d)) : DASH);
  MM.signed = (v, d = 2) => { if (!isNum(v)) return DASH; v = z(v, d); return (v > 0 ? '+' : '') + nf(d).format(v); };
  MM.usd = (v, d = 2) => { if (!isNum(v)) return DASH; v = z(v, d); return (v < 0 ? '-$' : '$') + nf(d).format(Math.abs(v)); };
  MM.usdS = (v, d = 2) => { if (!isNum(v)) return DASH; v = z(v, d); return (v > 0 ? '+$' : v < 0 ? '-$' : '$') + nf(d).format(Math.abs(v)); };
  MM.usdK = (v) => {
    if (!isNum(v)) return DASH;
    const a = Math.abs(v), s = v < 0 ? '-$' : '$';
    if (a >= 1e9) return s + nf(2).format(a / 1e9) + 'B';
    if (a >= 1e6) return s + nf(1).format(a / 1e6) + 'M';
    if (a >= 1e4) return s + nf(0).format(a / 1e3) + 'k';
    return s + nf(0).format(a);
  };
  MM.bps = (v) => MM.signed(v, 1);
  MM.pct = (f, d = 1) => (isNum(f) ? nf(d).format(z(f * 100, d)) + '%' : DASH);
  MM.pctS = (f, d = 1) => (isNum(f) ? MM.signed(f * 100, d) + '%' : DASH);
  MM.qty = (v) => (isNum(v) ? nfq.format(z(v, 4)) : DASH);
  MM.px = (v, dec) => MM.fix(v, isNum(dec) ? dec : 4);
  const p2 = (n) => (n < 10 ? '0' : '') + n;
  const p3 = (n) => (n < 10 ? '00' : n < 100 ? '0' : '') + n;
  MM.hms = (ms) => { if (!isNum(ms)) return DASH; const d = new Date(ms); return p2(d.getUTCHours()) + ':' + p2(d.getUTCMinutes()) + ':' + p2(d.getUTCSeconds()) + '.' + p3(d.getUTCMilliseconds()); };
  MM.ymd = (ms) => { const d = new Date(ms); return d.getUTCFullYear() + '-' + p2(d.getUTCMonth() + 1) + '-' + p2(d.getUTCDate()); };
  MM.dt = (ms) => (isNum(ms) ? MM.ymd(ms) + ' ' + MM.hms(ms) : DASH);
  MM.dur = (ms) => {
    if (!isNum(ms)) return DASH;
    if (ms < 1000) return nf(0).format(ms) + ' ms';
    const s = ms / 1000;
    if (s < 60) return nf(1).format(s) + ' s';
    if (s < 3600) return Math.floor(s / 60) + 'm ' + p2(Math.floor(s % 60)) + 's';
    return Math.floor(s / 3600) + 'h ' + p2(Math.floor((s % 3600) / 60)) + 'm';
  };
  MM.ms = (us) => (isNum(us) ? nf(1).format(us / 1000) : DASH);
  MM.pn = (v) => (!isNum(v) || Math.abs(v) < 1e-9 ? '' : v > 0 ? 'pos' : 'neg');
  MM.side = (s) => (s ? String(s).toUpperCase() : DASH);
  MM.sideCls = (s) => (/^b/i.test(s || '') ? 'buy' : /^s/i.test(s || '') ? 'sell' : '');
  const OK = /^(OK|MATCH|PASS|QUOTING|ACTIVE|RUNNING|CLEAN|UP|LIVE)$/;
  const WARN = /^(WARN|EXPLAINED|ONE-SIDED|TIER AT RISK|EXPECTED|AUTO-DROP|FLATTENING|ELEVATED|STALE|POLLING)/;
  const BAD = /^(HALT|HALTED|MISMATCH|FAIL|PULLED|CRITICAL|FEE MISMATCH|DISABLED|DOWN|KILLED|EXTREME)/;
  MM.stCls = (s) => { s = String(s == null ? '' : s).toUpperCase(); return OK.test(s) ? 'st-ok' : BAD.test(s) ? 'st-bad' : WARN.test(s) ? 'st-warn' : s === 'PENDING' ? 'st-info' : s === 'INFO' ? 'st-info' : ''; };

  // ---------- RFC 7386 JSON merge patch ----------
  MM.merge = function merge(t, p) {
    if (p === null || typeof p !== 'object' || Array.isArray(p)) return p;
    if (t === null || typeof t !== 'object' || Array.isArray(t)) t = {};
    for (const k in p) { const v = p[k]; if (v === null) delete t[k]; else t[k] = merge(t[k], v); }
    return t;
  };

  // ---------- keyed grid with per-cell diffing ----------
  // cols: [{h: header, a: 'l'|'r'|'c'|'m', f: (row, ctx) => text, c: (row, ctx) => extra class,
  //         mk: td => void, up: (td, row, ctx) => void, t: tooltip}]
  function Grid(parent, cols, opts) {
    opts = opts || {};
    this.cols = cols; this.key = opts.key; this.rowCls = opts.rowCls; this.rows = new Map();
    const tbl = MM.el('table', 'g' + (opts.cls ? ' ' + opts.cls : ''), null, parent);
    if (!opts.noHead) {
      const tr = MM.el('tr', null, null, MM.el('thead', null, null, tbl));
      for (const c of cols) { const th = MM.el('th', /(^| )(r|v)( |$)/.test(c.a || '') ? 'r' : '', c.h, tr); if (c.t) th.title = c.t; if (c.w) th.style.width = c.w; }
    }
    this.tb = MM.el('tbody', null, null, tbl);
    if (opts.foot) { this.tf = MM.el('tfoot', null, null, tbl); this.footRow = this._mk(); this.tf.appendChild(this.footRow); }
    this.table = tbl;
    if (opts.onClick) {
      this.tb.addEventListener('click', (e) => { const tr = e.target.closest('tr'); if (tr && tr._d && !e.target.closest('button')) opts.onClick(tr._d, tr._k, e); });
    }
  }
  Grid.prototype._mk = function () {
    const tr = document.createElement('tr'); tr._cells = [];
    for (const c of this.cols) {
      const td = MM.el('td', null, null, tr);
      td._base = c.a || 'l';
      td.className = td._c = td._base;
      if (c.mk) c.mk(td);
      tr._cells.push(td);
    }
    return tr;
  };
  Grid.prototype._fill = function (tr, d, ctx) {
    const cols = this.cols;
    for (let j = 0; j < cols.length; j++) {
      const c = cols[j], td = tr._cells[j];
      if (c.up) c.up(td, d, ctx); else MM.setText(td, c.f(d, ctx));
      if (c.c) { const x = c.c(d, ctx); MM.setCls(td, x ? td._base + ' ' + x : td._base); }
    }
  };
  Grid.prototype.update = function (data, ctx) {
    data = data || [];
    const seen = new Map(), order = [];
    for (let i = 0; i < data.length; i++) {
      const d = data[i];
      let k = this.key ? this.key(d, i) : i;
      if (seen.has(k)) k = k + '#' + i;
      let tr = this.rows.get(k);
      if (!tr) { tr = this._mk(); tr._k = k; this.rows.set(k, tr); }
      seen.set(k, tr); tr._d = d;
      this._fill(tr, d, ctx);
      if (this.rowCls) MM.setCls(tr, this.rowCls(d, ctx) || '');
      order.push(tr);
    }
    for (const [k, tr] of this.rows) if (!seen.has(k)) { tr.remove(); this.rows.delete(k); }
    let ref = this.tb.firstChild;
    for (const tr of order) { if (tr !== ref) this.tb.insertBefore(tr, ref); else ref = ref.nextSibling; }
  };
  Grid.prototype.foot = function (d, ctx) { if (this.footRow) this._fill(this.footRow, d, ctx); };
  MM.Grid = Grid;

  // utilisation / progress bar cell (always carries a text label)
  MM.barCol = (h, frac, cls, label) => ({
    h, a: 'barcell', w: '28%',
    mk: (td) => { td._bar = MM.el('div', 'bar', null, td); td._fill = MM.el('i', null, null, td._bar); td._lbl = MM.el('b', null, null, td._bar); },
    up: (td, d) => {
      const f = frac(d), w = isNum(f) ? Math.max(0, Math.min(1, f)) * 100 : 0;
      const ws = w.toFixed(1) + '%';
      if (td._w !== ws) { td._w = ws; td._fill.style.width = ws; }
      MM.setCls(td._bar, 'bar ' + (cls ? cls(d) : ''));
      MM.setText(td._lbl, label ? label(d) : MM.pct(f));
    },
  });

  // ---------- SVG ----------
  const NS = 'http://www.w3.org/2000/svg';
  MM.svg = (tag, attrs, parent, text) => {
    const e = document.createElementNS(NS, tag);
    for (const k in attrs) e.setAttribute(k, attrs[k]);
    if (text != null) e.textContent = text;
    if (parent) parent.appendChild(e);
    return e;
  };
  MM.ticks = (lo, hi, n) => {
    if (!(hi > lo)) { hi = lo + 1; lo = lo - 1; }
    const raw = (hi - lo) / Math.max(1, n), mag = Math.pow(10, Math.floor(Math.log10(raw)));
    const step = [1, 2, 2.5, 5, 10].map((m) => m * mag).find((s) => s >= raw) || raw;
    const out = [];
    for (let v = Math.ceil(lo / step) * step; v <= hi + step * 1e-9; v += step) out.push(Math.abs(v) < step * 1e-9 ? 0 : v);
    return out;
  };
  // Prepare an <svg class="chart"> sized to its container in CSS pixels (text stays 10.5 px).
  MM.chartFrame = (svg, h, pad) => {
    const w = Math.max(200, svg.parentNode.clientWidth || 300);
    svg.setAttribute('viewBox', '0 0 ' + w + ' ' + h);
    svg.setAttribute('height', h);
    MM.clear(svg);
    return { w, h, x0: pad[3], x1: w - pad[1], y0: pad[0], y1: h - pad[2] };
  };
  // Line chart. o: {h, pad, xlo, xhi, series:[{pts:[[x,y]], cls, dots}], xticks:[[x,label]], yfmt, ref:{y, label}}
  MM.lineChart = (svg, o) => {
    const F = MM.chartFrame(svg, o.h || 180, o.pad || [8, 10, 20, 52]);
    let ylo = Infinity, yhi = -Infinity;
    for (const s of o.series) for (const p of s.pts) if (isNum(p[1])) { ylo = Math.min(ylo, p[1]); yhi = Math.max(yhi, p[1]); }
    if (o.ref && isNum(o.ref.y)) { ylo = Math.min(ylo, o.ref.y); yhi = Math.max(yhi, o.ref.y); }
    if (!isFinite(ylo)) { ylo = -1; yhi = 1; }
    ylo = Math.min(ylo, 0); yhi = Math.max(yhi, 0);
    const padY = (yhi - ylo) * 0.08 || 1; ylo -= padY; yhi += padY;
    const xs = (x) => F.x0 + ((x - o.xlo) / ((o.xhi - o.xlo) || 1)) * (F.x1 - F.x0);
    const ys = (y) => F.y1 - ((y - ylo) / (yhi - ylo)) * (F.y1 - F.y0);
    const yf = o.yfmt || ((v) => MM.fix(v, 2));
    for (const t of MM.ticks(ylo, yhi, 4)) {
      MM.svg('line', { x1: F.x0, x2: F.x1, y1: ys(t), y2: ys(t), class: t === 0 ? 'zero' : 'gr' }, svg);
      MM.svg('text', { x: F.x0 - 4, y: ys(t) + 3.5, 'text-anchor': 'end' }, svg, yf(t));
    }
    MM.svg('line', { x1: F.x0, x2: F.x0, y1: F.y0, y2: F.y1, class: 'ax' }, svg);
    MM.svg('line', { x1: F.x0, x2: F.x1, y1: F.y1, y2: F.y1, class: 'ax' }, svg);
    for (const t of o.xticks || []) {
      MM.svg('line', { x1: xs(t[0]), x2: xs(t[0]), y1: F.y1, y2: F.y1 + 3, class: 'ax' }, svg);
      MM.svg('text', { x: xs(t[0]), y: F.y1 + 14, 'text-anchor': 'middle' }, svg, t[1]);
    }
    if (o.ref && isNum(o.ref.y)) {
      MM.svg('line', { x1: F.x0, x2: F.x1, y1: ys(o.ref.y), y2: ys(o.ref.y), class: 'ref' }, svg);
      MM.svg('text', { x: F.x1 - 2, y: ys(o.ref.y) - 3, 'text-anchor': 'end', style: 'fill:#a15c00' }, svg, o.ref.label);
    }
    for (const s of o.series) {
      let d = '', pen = false;
      for (const p of s.pts) {
        if (!isNum(p[1])) { pen = false; continue; }
        d += (pen ? 'L' : 'M') + xs(p[0]).toFixed(1) + ' ' + ys(p[1]).toFixed(1); pen = true;
      }
      if (d) MM.svg('path', { d, class: s.cls }, svg);
      if (s.dots) for (const p of s.pts) if (isNum(p[1])) MM.svg('circle', { cx: xs(p[0]), cy: ys(p[1]), r: 2.6, class: s.dots }, svg);
    }
    return F;
  };
  // Vertical bars. o: {h, pad, vals:[n|null], labels:[str], cls:(i,v)=>class, vfmt, every}
  MM.barChart = (svg, o) => {
    const F = MM.chartFrame(svg, o.h || 160, o.pad || [14, 6, 20, 40]);
    const n = o.vals.length || 1;
    let lo = 0, hi = 0;
    for (const v of o.vals) if (isNum(v)) { lo = Math.min(lo, v); hi = Math.max(hi, v); }
    if (hi === lo) hi = lo + 1;
    const ys = (y) => F.y1 - ((y - lo) / (hi - lo)) * (F.y1 - F.y0);
    for (const t of MM.ticks(lo, hi, 3)) {
      MM.svg('line', { x1: F.x0, x2: F.x1, y1: ys(t), y2: ys(t), class: t === 0 ? 'zero' : 'gr' }, svg);
      MM.svg('text', { x: F.x0 - 4, y: ys(t) + 3.5, 'text-anchor': 'end' }, svg, (o.yfmt || MM.qty)(t));
    }
    const bw = (F.x1 - F.x0) / n;
    o.vals.forEach((v, i) => {
      const x = F.x0 + i * bw;
      if (isNum(v) && v !== 0) {
        const y = Math.min(ys(v), ys(0)), hgt = Math.max(1, Math.abs(ys(v) - ys(0)));
        MM.svg('rect', { x: x + 1, y, width: Math.max(1, bw - 2), height: hgt, class: o.cls(i, v) }, svg);
      }
      if (o.vfmt && isNum(v) && v !== 0) MM.svg('text', { x: x + bw / 2, y: v >= 0 ? ys(v) - 2 : ys(v) + 10, 'text-anchor': 'middle', style: 'fill:#1a1f26' }, svg, o.vfmt(v));
      if (o.labels && i % (o.every || 1) === 0) MM.svg('text', { x: x + bw / 2, y: F.y1 + 13, 'text-anchor': 'middle' }, svg, o.labels[i]);
    });
    MM.svg('line', { x1: F.x0, x2: F.x1, y1: F.y1, y2: F.y1, class: 'ax' }, svg);
    return F;
  };
  // Re-run chart renderers when the window width changes.
  const resizers = [];
  MM.onResize = (fn) => resizers.push(fn);
  let rzT = 0;
  window.addEventListener('resize', () => { clearTimeout(rzT); rzT = setTimeout(() => resizers.forEach((f) => f()), 150); });

  // ---------- toasts, POST actions ----------
  MM.local = []; // operator actions shown in the event log
  MM.toast = (msg, ok) => {
    const t = MM.el('div', 'toast' + (ok ? '' : ' bad'), msg, $('toasts'));
    setTimeout(() => t.remove(), ok ? 5000 : 9000);
  };
  MM.getJSON = async (url) => {
    const r = await fetch(url, { cache: 'no-store' });
    if (!r.ok) throw new Error(url + ': HTTP ' + r.status);
    return r.json();
  };
  MM.post = async (url, body, label) => {
    let res;
    try {
      const r = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body || {}) });
      res = await r.json().catch(() => ({ ok: r.ok, message: 'HTTP ' + r.status }));
      if (typeof res.ok !== 'boolean') res.ok = r.ok;
    } catch (e) {
      res = { ok: false, message: 'request failed: ' + e.message };
    }
    const msg = (label ? label + ': ' : '') + (res.message || (res.ok ? 'done' : 'failed'));
    MM.toast(msg, res.ok);
    MM.local.unshift({ ts_ms: Date.now(), severity: res.ok ? 'INFO' : 'WARN', source: 'operator', message: msg });
    if (MM.local.length > 50) MM.local.length = 50;
    emit();
    return res;
  };
  document.addEventListener('click', (e) => {
    const b = e.target.closest('[data-post]');
    if (!b) return;
    e.preventDefault();
    if (b.dataset.confirm && !window.confirm(b.dataset.confirm)) return;
    let body = null;
    if (b.dataset.body) { try { body = JSON.parse(b.dataset.body); } catch (_) { body = null; } }
    MM.post(b.dataset.post, body, b.dataset.label || b.textContent.trim());
  });

  // ---------- live snapshot: WebSocket, polling fallback ----------
  const live = MM.live = { s: null, subs: [], mode: 'CONNECTING', last: 0 };
  MM.onSnap = (fn) => { live.subs.push(fn); if (live.s) fn(live.s); };
  let queued = false;
  function emit() {
    if (queued || !live.s) return;
    queued = true;
    requestAnimationFrame(() => {
      queued = false;
      for (const f of live.subs) { try { f(live.s); } catch (e) { console.error(e); } }
    });
  }
  MM.emit = emit;
  function setMode(m) {
    live.mode = m;
    const n = $('sb-conn');
    MM.setText(n, m);
    MM.setCls(n, 'conn ' + (m === 'LIVE' ? 'c-live' : m === 'POLLING' || m === 'STALE' ? 'c-poll' : 'c-down'));
  }
  let ws = null, backoff = 500, pollT = 0, polling = false;
  function connect() {
    try {
      ws = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws');
    } catch (_) { ws = null; startPoll(); setTimeout(connect, backoff); return; }
    ws.onopen = () => { backoff = 500; stopPoll(); setMode('LIVE'); };
    ws.onmessage = (ev) => {
      let m;
      try { m = JSON.parse(ev.data); } catch (_) { return; }
      if (m.type === 'full') live.s = m.data;
      else if (m.type === 'patch' && live.s) live.s = MM.merge(live.s, m.data);
      else return;
      live.last = Date.now();
      if (live.mode !== 'LIVE') setMode('LIVE');
      emit();
    };
    ws.onclose = () => {
      ws = null;
      startPoll();
      setTimeout(connect, backoff);
      backoff = Math.min(backoff * 2, 15000);
    };
  }
  function startPoll() {
    if (polling) return;
    polling = true;
    if (live.mode !== 'DOWN') setMode('POLLING');
    const tick = async () => {
      if (!polling) return;
      try {
        const j = await MM.getJSON('/api/engine/status');
        live.s = j && j.type === 'full' && j.data ? j.data : j;
        live.last = Date.now();
        setMode('POLLING');
        emit();
      } catch (_) { setMode('DOWN'); }
      if (polling) pollT = setTimeout(tick, 500);
    };
    tick();
  }
  function stopPoll() { polling = false; clearTimeout(pollT); }

  // ---------- chrome shared by every page: badge, status bar, clock ----------
  const body = document.body;
  MM.onSnap((s) => {
    const halted = /HALT|KILL/.test(s.desk_state || '');
    let mode = String(s.mode || '').toUpperCase();
    if (mode === 'RECORD') mode = 'RECORDING';
    const label = halted ? 'HALTED' : mode || DASH;
    const badge = $('mode-badge');
    MM.setText(badge, label + (s.desk_state && !halted && s.desk_state !== 'RUNNING' ? ' · ' + s.desk_state : ''));
    MM.setCls(badge, 'badge ' + ({ LIVE: 'm-live', PAPER: 'm-paper', RECORDING: 'm-recording', HALTED: 'm-halted' }[label] || 'm-unknown'));
    MM.setText($('desk-reason'), s.desk_reason ? s.desk_state + ': ' + s.desk_reason : '');
    MM.setText($('tb-account'), s.account_label || 'OKX');
    MM.setText($('tb-sub'), s.sub_account || DASH);
    MM.setText($('tb-user'), s.user || 'operator');
    const L = s.latency || {};
    const ack = L.ack_cur_min && L.ack_cur_min.count ? L.ack_cur_min : L.ack_last_min && L.ack_last_min.count ? L.ack_last_min : L.ack_total || {};
    MM.setText($('sb-ack'), ack.count ? MM.ms(ack.p50_us) + ' / ' + MM.ms(ack.p99_us) + ' ms' : DASH);
    const c = L.cancel_last_min || {};
    MM.setText($('sb-cancel'), c.count ? MM.ms(c.p99_us) + ' ms' : DASH);
    const link = $('sb-link');
    MM.setText(link, L.trading_link_up ? 'UP' : 'DOWN');
    MM.setCls(link, L.trading_link_up ? 'st-ok' : 'st-bad');
    let lag = null;
    for (const p of s.pairs || []) if (isNum(p.lag_ms)) lag = Math.max(lag || 0, p.lag_ms);
    MM.setText($('sb-ref'), lag == null ? DASH : MM.fix(lag, 0) + ' ms');
    MM.setText($('sb-clock'), isNum(L.clock_offset_ms) ? MM.signed(L.clock_offset_ms, 1) + ' ms' : DASH);
    MM.setText($('sb-ops'), MM.fix(L.orders_per_s, 1));
    const rec = $('sb-rec');
    MM.setText(rec, L.last_reconcile_ms ? MM.hms(L.last_reconcile_ms) + (L.reconcile_clean ? ' CLEAN' : ' MISMATCH') : DASH);
    MM.setCls(rec, L.last_reconcile_ms ? (L.reconcile_clean ? 'st-ok' : 'st-bad') : '');
    MM.setText($('sb-dec'), isNum(L.decision_p99_us) ? MM.fix(L.decision_p99_us, 0) + ' µs' : DASH);
    MM.setText($('sb-age'), MM.hms(s.ts_ms));
  });
  const clock = $('utc-clock');
  setInterval(() => {
    MM.setText(clock, MM.hms(Date.now()) + ' UTC');
    if (live.mode === 'LIVE' && Date.now() - live.last > 3000) setMode('STALE');
  }, 100);

  connect();
})();
