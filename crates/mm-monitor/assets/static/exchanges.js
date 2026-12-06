// Exchanges: every outside connection, with a plain-English Test and (for keys) Test & save.
'use strict';
(function () {
  const { $, el, setText, setCls, clear } = MM;
  const cards = new Map(); // id -> {root, ...nodes}
  let items = [];

  function verdict(it) {
    const t = it.last_test;
    if (!it.configured) return ['NOT SET UP', 'st-info'];
    if (!t) return ['NOT TESTED', 'st-info'];
    return t.ok ? ['OK', 'st-ok'] : ['PROBLEM', 'st-bad'];
  }

  function card(it) {
    const root = el('section', 'panel');
    root.id = 'x-' + it.id;
    const head = el('div', 'ptitle', it.name, root);
    const st = el('span', 'right', '', head);
    const body = el('div', 'howto', null, root);
    el('p', 'muted', it.group + ' · ' + it.what, body);
    const keys = el('div', null, null, body);
    const inputs = {};
    if (it.needs_key) {
      const tbl = el('table', 'g xkeys', null, keys);
      for (const f of it.fields) {
        const tr = el('tr', null, null, tbl);
        el('td', 'k', f.label, tr);
        const td = el('td', 'v', null, tr);
        const inp = el('input', 'xin', null, td);
        inp.type = f.secret ? 'password' : 'text';
        inp.autocomplete = 'off';
        inp.spellcheck = false;
        inp.name = f.env;
        inp.dataset.env = f.env;
        inputs[f.env] = inp;
        el('span', 'muted xprev', '', td);
      }
    }
    const btns = el('p', null, null, body);
    const bTest = el('button', 'sbtn', 'Test', btns);
    bTest.dataset.act = 'test';
    let bSave = null;
    if (it.needs_key) {
      el('span', null, ' ', btns);
      bSave = el('button', 'sbtn', 'Test & save', btns);
      bSave.dataset.act = 'save';
    }
    const when = el('span', 'muted', '', btns);
    const res = el('div', 'pbody', null, root);
    const restart = el('div', 'note warn', '', root);
    const c = { root, st, inputs, bTest, bSave, when, res, restart, tbl: keys };
    bTest.onclick = () => run(it.id, 'test');
    if (bSave) bSave.onclick = () => run(it.id, 'save');
    return c;
  }

  function values(c) {
    const v = {};
    for (const [k, inp] of Object.entries(c.inputs)) if (inp.value.trim()) v[k] = inp.value.trim();
    return v;
  }

  function renderResult(c, t) {
    clear(c.res);
    if (!t) return;
    const tbl = el('table', 'g', null, c.res);
    const hr = el('tr', null, null, tbl);
    el('th', null, 'Check', hr); el('th', null, 'Result', hr); el('th', null, 'Detail', hr);
    for (const d of t.details || []) {
      const tr = el('tr', null, null, tbl);
      el('td', null, d.check, tr);
      el('td', d.ok ? 'st-ok' : 'st-bad', d.ok ? 'OK' : 'FAIL', tr);
      el('td', 'expl', d.value, tr);
    }
    const s = el('div', 'note' + (t.ok ? '' : ' warn'), t.summary, c.res);
    s.dataset.summary = '1';
  }

  function render() {
    const host = $('x-cards');
    for (const it of items) {
      let c = cards.get(it.id);
      if (!c) { c = card(it); cards.set(it.id, c); host.appendChild(c.root); }
      const [v, cls] = verdict(it);
      setText(c.st, v); setCls(c.st, 'right ' + cls);
      const prevs = c.root.querySelectorAll('.xprev');
      it.fields.forEach((f, i) => {
        const p = prevs[i];
        if (p) setText(p, f.set ? '  saved: ' + f.preview : '  not set');
        const inp = c.inputs[f.env];
        if (inp) inp.placeholder = f.set ? 'leave empty to keep the saved value' : '';
      });
      const t = it.last_test;
      setText(c.when, t ? '  last tested ' + MM.dt(t.ts_ms) + ' UTC (' + t.took_ms + ' ms)' : '');
      if (t && c._shown !== t.ts_ms) { c._shown = t.ts_ms; renderResult(c, t); }
      setText(c.restart, it.restart_needed ? 'New keys saved. Restart the engine to start using them.' : '');
      c.restart.style.display = it.restart_needed ? '' : 'none';
    }
    const ok = items.filter((i) => verdict(i)[0] === 'OK').length;
    const bad = items.filter((i) => verdict(i)[0] === 'PROBLEM').length;
    const unset = items.filter((i) => !i.configured).length;
    const sum = $('x-sum');
    clear(sum);
    const tbl = el('table', 'g kv', null, sum);
    for (const it of items) {
      const tr = el('tr', null, null, tbl);
      el('td', 'k', it.name, tr);
      const [v, cls] = verdict(it);
      el('td', 'v ' + cls, v, tr);
    }
    const vd = $('x-verdict');
    setText(vd, bad ? bad + ' PROBLEM' + (bad > 1 ? 'S' : '') : ok + ' OK · ' + unset + ' not set up');
    setCls(vd, 'right ' + (bad ? 'st-bad' : 'st-ok'));
  }

  async function load() {
    try {
      const j = await MM.getJSON('/api/exchanges');
      items = j.items || [];
      setText($('x-envfile'), 'Key file: ' + j.env_file);
      render();
    } catch (e) {
      MM.toast('Exchanges unavailable: ' + e.message, false);
    }
  }

  async function run(id, act) {
    const c = cards.get(id);
    const it = items.find((i) => i.id === id);
    if (!c || !it) return;
    const body = { values: values(c) };
    if (act === 'save') {
      const live = (body.values.OKX_DEMO_MODE || '').toLowerCase() === 'false';
      if (live && !window.confirm('This is a REAL-MONEY key. Save it after the test passes?')) return;
    }
    c.bTest.disabled = true; if (c.bSave) c.bSave.disabled = true;
    setText(c.st, 'TESTING…'); setCls(c.st, 'right st-run');
    try {
      const r = await fetch('/api/exchanges/' + id + '/' + act, {
        method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
      });
      const j = await r.json();
      const t = act === 'save' ? j.test : j;
      if (t) renderResult(c, t);
      if (act === 'save') {
        MM.toast(it.name + ': ' + j.message, j.ok);
        if (j.ok) for (const inp of Object.values(c.inputs)) inp.value = '';
      } else {
        MM.toast(it.name + ': ' + j.summary, j.ok);
      }
    } catch (e) {
      MM.toast(it.name + ': request failed: ' + e.message, false);
    }
    c.bTest.disabled = false; if (c.bSave) c.bSave.disabled = false;
    c._shown = null;
    await load();
  }

  $('x-refresh').onclick = load;
  $('x-testall').onclick = async () => {
    for (const it of items) if (it.configured) await run(it.id, 'test');
  };
  load();
})();
