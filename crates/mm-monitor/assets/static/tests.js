// Order Tests (§6.4): start the suite, poll status every 500 ms while it runs (5 s when idle).
'use strict';
(function () {
  const { $, setText, setCls, isNum, Grid } = MM;
  const D = MM.DASH;
  const gSc = new Grid($('p-sc'), [
    { h: '#', a: 'r', f: (r, x) => String(x.idx.get(r) + 1), w: '34px' },
    { h: 'Scenario', f: (r) => r.name },
    { h: 'Status', a: 'c', f: (r) => r.status, c: (r) => (r.status === 'RUNNING' ? 'st-run' : MM.stCls(r.status)), w: '86px' },
    { h: 'Latency', a: 'r', f: (r) => (isNum(r.latency_ms) ? MM.fix(r.latency_ms, 1) + ' ms' : D), w: '86px' },
    { h: 'Detail', a: 'wrap', f: (r) => r.detail || '', c: () => 'muted' },
  ], { key: (r) => r.name, rowCls: (r) => (r.status === 'FAIL' ? 'pulled' : r.status === 'RUNNING' ? 'sel' : '') });
  const sumRows = [
    ['Pass', (s) => [String(s.pass ?? D), s.pass ? 'st-ok' : '']],
    ['Fail', (s) => [String(s.fail ?? D), s.fail ? 'st-bad' : '']],
    ['Expected (post-only rejects etc.)', (s) => [String(s.expected ?? D), s.expected ? 'st-warn' : '']],
    ['Total scenarios', (s) => [String(s.total ?? D), '']],
    ['Latency p50', (s) => [isNum(s.p50_ms) ? MM.fix(s.p50_ms, 1) + ' ms' : D, '']],
    ['Latency p99', (s) => [isNum(s.p99_ms) ? MM.fix(s.p99_ms, 1) + ' ms' : D, isNum(s.p99_ms) && s.p99_ms > 100 ? 'st-warn' : '']],
  ];
  const gSum = new Grid($('p-sum'), [
    { a: 'k', f: (r) => r[0] },
    { a: 'v', f: (r, s) => r[1](s)[0], c: (r, s) => r[1](s)[1] },
  ], { noHead: true, cls: 'kv' });

  let timer = 0, running = false;
  async function poll() {
    clearTimeout(timer);
    try {
      const j = await MM.getJSON('/api/test-suite/status');
      render(j);
      running = !!j.running;
    } catch (e) {
      setText($('pg-now'), 'Status unavailable: ' + e.message);
    }
    timer = setTimeout(poll, running ? 500 : 5000);
  }
  function render(j) {
    const sc = j.scenarios || [], s = j.summary || {};
    const idx = new Map(sc.map((r, i) => [r, i]));
    gSc.update(sc, { idx });
    gSum.update(sumRows, s);
    setText($('t-target'), j.target || D);
    const total = s.total || sc.length || 0;
    const ok = (s.pass || 0) + (s.expected || 0), fail = s.fail || 0, done = ok + fail;
    $('pg-ok').style.width = total ? (ok / total * 100).toFixed(1) + '%' : '0';
    const pf = $('pg-fail');
    pf.style.left = total ? (ok / total * 100).toFixed(1) + '%' : '0';
    pf.style.width = total ? (fail / total * 100).toFixed(1) + '%' : '0';
    setText($('pg-lbl'), done + ' / ' + total + ' done' + (total ? ' (' + MM.pct(done / total, 0) + ')' : ''));
    const cur = sc.find((r) => r.status === 'RUNNING');
    setText($('pg-now'), j.running ? 'RUNNING: ' + (cur ? cur.name : '…') : done ? 'Last run finished: ' + done + ' of ' + total + ' scenarios.' : 'Not run yet. Press Run test suite.');
    const rs = $('run-st');
    setText(rs, j.running ? 'RUNNING' : 'IDLE');
    setCls(rs, 'right ' + (j.running ? 'st-run' : 'st-info'));
    const v = $('verdict');
    const verdict = j.running || !done ? '' : fail ? 'FAIL · release blocked' : done === total ? 'PASS · release allowed' : 'INCOMPLETE';
    setText(v, verdict);
    setCls(v, 'right ' + (fail ? 'st-bad' : verdict.startsWith('PASS') ? 'st-ok' : 'st-warn'));
    setText($('sc-sum'), (s.pass || 0) + ' PASS · ' + fail + ' FAIL · ' + (s.expected || 0) + ' EXPECTED · ' + (sc.filter((r) => r.status === 'PENDING').length) + ' PENDING');
    $('t-run').disabled = !!j.running;
  }
  $('t-run').addEventListener('click', async () => {
    if (!window.confirm('Run the order test suite now? It places and cancels real orders on the target (' + ($('t-target').textContent || '') + ').')) return;
    const r = await MM.post('/api/test-suite/run', null, 'Order test suite');
    if (r.ok) { running = true; poll(); }
  });
  $('t-refresh').addEventListener('click', poll);
  poll();
})();
