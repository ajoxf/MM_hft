// Settings (read-only): every configuration parameter grouped by section, with its plain-English
// explanation and the environment override that changes it. No forms, no writes.
'use strict';
(function () {
  const { $, el, Grid } = MM;
  let all = []; // [{tr, text}]

  const show = (v) => (v === null || v === undefined ? MM.DASH : typeof v === 'object' ? JSON.stringify(v) : String(v));
  function flatten(obj, prefix, out) {
    for (const k of Object.keys(obj)) {
      const v = obj[k], p = prefix ? prefix + '.' + k : k;
      if (v && typeof v === 'object' && !Array.isArray(v) && Object.keys(v).length) flatten(v, p, out);
      else out.push([p, v]);
    }
    return out;
  }
  function explain(ex, path) {
    if (!ex) return '';
    if (typeof ex[path] === 'string') return ex[path];
    let o = ex; // nested form {section: {key: "..."}}
    for (const part of path.split('.')) { if (o && typeof o === 'object') o = o[part]; else return ''; }
    return typeof o === 'string' ? o : '';
  }

  async function load() {
    let j;
    try { j = await MM.getJSON('/api/config'); } catch (e) {
      MM.clear($('cfg-left')); el('div', 'empty', 'Configuration unavailable: ' + e.message, $('cfg-left')); return;
    }
    const cfg = Object.assign({}, j.config || {});
    const ex = j.explanations || cfg.explanations || null;
    delete cfg.explanations;
    $('cfg-files').textContent = (j.files || []).join('  ·  ') || MM.DASH;
    $('cfg-note').textContent = j.note || '';

    // top-level scalars go to "general"; each object is its own section
    const sections = [['general', []]];
    for (const k of Object.keys(cfg)) {
      const v = cfg[k];
      if (v && typeof v === 'object' && !Array.isArray(v)) sections.push([k, flatten(v, '', [])]);
      else sections[0][1].push([k, v]);
    }
    if (!sections[0][1].length) sections.shift();

    const cols = [$('cfg-left'), $('cfg-right')], h = [0, 0];
    cols.forEach(MM.clear);
    all = [];
    let n = 0;
    for (const [name, rows] of sections) {
      const i = h[0] <= h[1] ? 0 : 1;
      h[i] += rows.length + 3;
      const p = el('section', 'panel', null, cols[i]);
      p.id = name;
      const t = el('div', 'ptitle', name, p);
      el('span', 'right', rows.length + ' parameters', t);
      const body = el('div', 'pbody', null, p);
      const g = new Grid(body, [
        { h: 'Key', a: 'm', f: (r) => r[0] },
        { h: 'Value', a: 'r', f: (r) => show(r[1]) },
        { h: 'Explanation', a: 'expl', f: (r) => r[2] || '' },
        { h: 'Environment override', a: 'm env', f: (r) => r[3], c: () => 'muted' },
      ]);
      const data = rows.map(([k, v]) => {
        const path = name === 'general' ? k : name + '.' + k;
        return [k, v, explain(ex, path), 'MM__' + path.split('.').join('__')];
      });
      g.update(data);
      for (const tr of g.tb.children) all.push({ tr, text: tr.textContent.toLowerCase() });
      n += rows.length;
    }
    $('cfg-count').textContent = n + ' parameters in ' + sections.length + ' sections';
    filter();
    if (location.hash) { const target = document.getElementById(location.hash.slice(1)); if (target) target.scrollIntoView(); }
  }
  function filter() {
    const q = $('f-find').value.trim().toLowerCase();
    for (const r of all) r.tr.classList.toggle('hidden', !!q && r.text.indexOf(q) < 0);
  }
  $('f-find').addEventListener('input', filter);
  $('t-reload').addEventListener('click', load);
  load();
})();
