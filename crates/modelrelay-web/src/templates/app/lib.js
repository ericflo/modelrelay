// What the dashboard's pages share: names, small components, charts, and the
// things more than one page does with a rented machine.
(function() {
  'use strict';
  var MR = window.MR;
  if (!MR) return;
  var el = MR.el, clear = MR.clear, fmt = MR.fmt;
  var L = MR.lib = {};

  var RUNTIMES = { vllm: 'vLLM', sglang: 'SGLang', llama_cpp: 'llama.cpp', ninfer: 'NInfer', basalt: 'Basalt', tensorrt_llm: 'TensorRT-LLM', dockerfile: 'Dockerfile' };
  var CLOUDS = { runpod: 'RunPod', vast: 'Vast.ai', lium: 'Lium', salad: 'SaladCloud', clore: 'Clore.ai', huggingface: 'Hugging Face' };
  L.RUNTIMES = RUNTIMES;
  L.CLOUDS = CLOUDS;
  L.runtime = function(key) { return RUNTIMES[key] || key || '—'; };
  L.cloud = function(key) { return CLOUDS[key] || key || '—'; };

  L.mount = function(view) { return document.getElementById('pg-' + view); };

  // Which connected machines are ones rented for a virtual model.
  L.rentedWorkers = function() {
    var ids = {}, names = {};
    (MR.data('instances') || []).forEach(function(i) {
      if (i.state === 'terminated') return;
      if (i.worker_id) ids[i.worker_id] = true;
      if (i.name) names[i.name] = true;
    });
    return function(w) { return !!(ids[w.worker_id] || names[w.worker_name]); };
  };
  // A message from the relay as a sentence of its own: "the cloud did not
  // answer in time" reads "The cloud did not answer in time."
  L.sentence = function(text) {
    text = String(text || '').trim();
    if (!text) return '';
    text = text.charAt(0).toUpperCase() + text.slice(1);
    return /[.!?]$/.test(text) ? text : text + '.';
  };

  // A worker's provider is "local" unless someone chose another: only a
  // chosen one is worth showing.
  L.provider = function(name) { return name && name !== 'local' ? name : ''; };
  L.ms = function(ms) {
    ms = Number(ms);
    if (!(ms > 0)) return '';
    return ms >= 1000 ? (ms / 1000).toFixed(ms >= 10000 ? 0 : 2) + 's' : Math.round(ms) + 'ms';
  };
  L.chips = function(names, limit) {
    var box = el('div', 'chips');
    names.slice(0, limit).forEach(function(n) {
      var chip = el('span', 'chip', n);
      chip.title = n;
      box.appendChild(chip);
    });
    if (names.length > limit) {
      var more = el('span', 'chip', '+' + (names.length - limit));
      more.title = names.slice(limit).join(', ');
      box.appendChild(more);
    }
    return box;
  };

  // Draw into `node` only when what it shows has changed. Pages are asked to
  // draw every few seconds; what is the same is left alone, with its focus,
  // its scroll and whatever is open in it.
  L.draw = function(node, key, build) {
    var k = typeof key === 'string' ? key : JSON.stringify(key);
    if (node.__mrKey === k) return;
    node.__mrKey = k;
    clear(node);
    var made = build();
    [].concat(made || []).forEach(function(child) { if (child) node.appendChild(child); });
  };
  // A number that changes twice a minute, for what says "5m ago".
  L.beat = function() { return Math.floor(Date.now() / 30000); };

  L.link = function(href, text, cls) {
    var a = el('a', cls || null, text);
    a.href = href;
    return a;
  };
  L.status = function(tone, text, title) {
    var s = el('span', 'status' + (tone ? ' ' + tone : ''), text);
    if (title) s.title = title;
    return s;
  };
  L.tag = function(text, tone, title) {
    var t = el('span', 'tag' + (tone ? ' ' + tone : ''), text);
    if (title) t.title = title;
    return t;
  };
  L.callout = function(tone, strong, text, action) {
    var box = el('div', 'callout' + (tone ? ' ' + tone : ''));
    var body = el('div', 'callout-body');
    if (strong) body.appendChild(el('strong', null, strong + ' '));
    body.appendChild(document.createTextNode(text || ''));
    box.appendChild(body);
    if (action) box.appendChild(action);
    return box;
  };
  L.empty = function(title, text, actions) {
    var box = el('div', 'empty');
    if (title) box.appendChild(el('div', 'empty-title', title));
    if (text) box.appendChild(el('p', null, text));
    if (actions && actions.length) {
      var row = el('div', 'empty-actions');
      actions.forEach(function(a) { row.appendChild(a); });
      box.appendChild(row);
    }
    return box;
  };
  L.skeleton = function() {
    var box = el('div', 'panel-body');
    ['w70', 'w45', 'w30'].forEach(function(w) { box.appendChild(el('div', 'skel ' + w)); });
    return box;
  };

  // panel({ title, sub, link: [href, text], flush }) → { node, body, count, tools }
  L.panel = function(opts) {
    var node = el('section', 'panel' + (opts.cls ? ' ' + opts.cls : ''));
    var head = el('div', 'panel-head');
    var titles = el('div', 'panel-titles');
    var title = el('h2', 'panel-title', opts.title);
    var count = el('span', 'count');
    title.appendChild(count);
    titles.appendChild(title);
    if (opts.sub) titles.appendChild(el('p', 'panel-sub', opts.sub));
    head.appendChild(titles);
    var tools = el('div', 'panel-tools');
    if (opts.link) tools.appendChild(L.link(opts.link[0], opts.link[1], 'panel-link'));
    head.appendChild(tools);
    node.appendChild(head);
    var body = el('div', opts.flush === false ? 'panel-body' : 'panel-body flush');
    node.appendChild(body);
    return {
      node: node, head: head, body: body, tools: tools,
      count: function(n) { count.textContent = n ? String(n) : ''; }
    };
  };

  // A figure with a label: { label, value, unit, sub, meter: 0–100, tone, href }
  L.stat = function(o) {
    var node = el(o.href ? 'a' : 'div', 'stat');
    if (o.href) node.href = o.href;
    node.appendChild(el('div', 'stat-label', o.label));
    var value = el('div', 'stat-value', o.value);
    if (o.unit) value.appendChild(el('small', null, o.unit));
    node.appendChild(value);
    if (o.meter !== undefined && o.meter !== null) node.appendChild(L.meter(o.meter, o.tone, o.label));
    node.appendChild(el('div', 'stat-sub', o.sub || ''));
    return node;
  };
  L.meter = function(pct, tone, label) {
    pct = Math.max(0, Math.min(100, Number(pct) || 0));
    var m = el('div', 'meter' + (tone ? ' ' + tone : ''));
    m.setAttribute('role', 'meter');
    m.setAttribute('aria-valuemin', '0');
    m.setAttribute('aria-valuemax', '100');
    m.setAttribute('aria-valuenow', String(Math.round(pct)));
    if (label) m.setAttribute('aria-label', label);
    var fill = el('span');
    fill.style.width = pct + '%';
    m.appendChild(fill);
    return m;
  };
  // How much of something is used, as a meter with its numbers beside it.
  L.load = function(used, cap) {
    var wrap = el('div', 'load');
    var pct = cap > 0 ? (used / cap) * 100 : 0;
    wrap.appendChild(L.meter(pct, pct >= 100 ? 'warn' : null, 'In use'));
    wrap.appendChild(el('span', 'load-text num', used + ' / ' + cap));
    return wrap;
  };

  function put(parent, cell) {
    if (cell === null || cell === undefined || cell === '') { parent.appendChild(document.createTextNode('—')); return; }
    if (cell instanceof Node) { parent.appendChild(cell); return; }
    if (Array.isArray(cell)) { cell.forEach(function(c) { if (c) put(parent, c); }); return; }
    if (typeof cell === 'object') {
      parent.appendChild(el('span', 'cell-main' + (cell.mono ? ' mono' : ''), cell.main));
      if (cell.sub) parent.appendChild(el('span', 'cell-sub', cell.sub));
      return;
    }
    parent.appendChild(document.createTextNode(String(cell)));
  }
  // table([{ label, r, lead, cls, fold }], [[cell…]…]) — a table on a wide
  // screen and a list of cards on a phone, where each cell says what it is.
  // The `lead` column heads the card. A `fold` column is left out where the
  // table is narrow; its neighbour carries what it said, with L.folded.
  L.folded = function(main, under) {
    var out = [document.createTextNode(String(main))];
    if (under) out.push(el('span', 'cell-sub folded', under));
    return out;
  };
  L.table = function(cols, rows) {
    var wrap = el('div', 'dtable-wrap');
    var t = el('table', 'dtable cards');
    var thead = el('thead');
    var head = el('tr');
    cols.forEach(function(col) {
      var th = el('th', [col.r ? 'r' : '', col.fold ? 'fold' : ''].join(' ').trim() || null, col.label || '');
      th.scope = 'col';
      if (!col.label) th.setAttribute('aria-label', col.name || 'Actions');
      head.appendChild(th);
    });
    thead.appendChild(head);
    t.appendChild(thead);
    var tbody = el('tbody');
    rows.forEach(function(cells) {
      var tr = el('tr');
      cells.forEach(function(cell, i) {
        var col = cols[i] || {};
        var td = el('td', [col.r ? 'r' : '', col.cls || '', col.lead ? 'lead' : '', col.fold ? 'fold' : ''].join(' ').trim() || null);
        var box = el('div', 'cell');
        put(box, cell);
        if (col.label && !col.lead) td.setAttribute('data-label', col.label);
        if (!col.label) td.className = (td.className + ' acts').trim();
        td.appendChild(box);
        tr.appendChild(td);
      });
      tbody.appendChild(tr);
    });
    t.appendChild(tbody);
    wrap.appendChild(t);
    return wrap;
  };

  // Do something, say that it is done, and show what it changed.
  L.act = function(call, done, sources) {
    return Promise.resolve().then(call).then(function() {
      if (done) MR.toast(done, false);
      return MR.refresh(sources || []).then(function() { return true; });
    }, function(e) {
      MR.toast(e && e.message ? e.message : 'That did not work.', true);
      return false;
    });
  };

  // ── Forms ──
  var uid = 0;
  // field('Label', control, 'help') — the label is the control's, and the
  // help is read out with it.
  L.field = function(label, control, help, cls) {
    var wrap = el('div', 'field' + (cls ? ' ' + cls : ''));
    if (!control.id) control.id = 'f-' + (++uid);
    var lab = el('label', null, label);
    lab.htmlFor = control.id;
    wrap.appendChild(lab);
    wrap.appendChild(control.__wrap || control);
    if (help) {
      var h = help instanceof Node ? help : el('div', 'field-help', help);
      h.id = control.id + '-help';
      control.setAttribute('aria-describedby', h.id);
      wrap.appendChild(h);
    }
    return wrap;
  };
  L.input = function(value, opts) {
    opts = opts || {};
    var node = el('input', 'input' + (opts.mono ? ' mono' : ''));
    node.type = opts.type || 'text';
    if (opts.id) node.id = opts.id;
    if (node.type === 'number') {
      node.inputMode = opts.step ? 'decimal' : 'numeric';
      node.min = opts.min === undefined ? '0' : String(opts.min);
      if (opts.step) node.step = opts.step;
    }
    if (opts.placeholder) node.placeholder = opts.placeholder;
    node.value = value === undefined || value === null ? '' : String(value);
    node.autocomplete = 'off';
    node.spellcheck = false;
    node.setAttribute('autocapitalize', 'off');
    if (opts.unit || opts.pre) {
      var box = el('div', 'input-unit' + (opts.pre ? ' has-pre' : '') + (opts.unit && opts.unit.length > 5 ? ' long' : ''));
      box.appendChild(node);
      if (opts.pre) box.appendChild(el('span', 'pre', opts.pre));
      if (opts.unit) box.appendChild(el('span', null, opts.unit));
      node.__wrap = box;
    }
    return node;
  };
  L.textarea = function(value, opts) {
    opts = opts || {};
    var node = el('textarea', 'textarea' + (opts.mono === false ? '' : ' mono'));
    if (opts.id) node.id = opts.id;
    node.rows = opts.rows || 3;
    node.value = value || '';
    node.spellcheck = false;
    node.setAttribute('autocapitalize', 'off');
    if (opts.placeholder) node.placeholder = opts.placeholder;
    return node;
  };
  // A number in an input: null when empty, NaN when it is not one.
  L.num = function(input) {
    var raw = input.value.trim();
    if (raw === '') return null;
    var n = Number(raw);
    return isFinite(n) && n >= 0 ? n : NaN;
  };
  // A length of time, typed in whichever unit is natural and kept in seconds.
  L.duration = function(secs, id) {
    var units = [['seconds', 1], ['minutes', 60], ['hours', 3600]];
    secs = Number(secs) || 0;
    var pick = secs > 0 && secs % 3600 === 0 ? 2 : secs > 0 && secs % 60 === 0 ? 1 : 0;
    var box = el('div', 'input-pair');
    var num = L.input(secs / units[pick][1], { type: 'number', id: id });
    var unit = el('select', 'select');
    unit.setAttribute('aria-label', 'Unit');
    units.forEach(function(u, i) {
      var o = el('option', null, u[0]);
      o.value = String(i);
      unit.appendChild(o);
    });
    unit.value = String(pick);
    box.appendChild(num);
    box.appendChild(unit);
    num.__wrap = box;
    num.__secs = function() {
      var n = L.num(num);
      return n === null || isNaN(n) ? n : Math.round(n * units[Number(unit.value)][1]);
    };
    return num;
  };
  // A part of a form that is closed until it is wanted.
  L.fold = function(title, hint, open, minor) {
    var node = el('details', 'fold' + (minor ? ' minor' : ''));
    var summary = el('summary', null, title);
    if (hint) summary.appendChild(el('small', null, hint));
    node.appendChild(summary);
    var body = el('div', 'fold-body');
    node.appendChild(body);
    node.open = !!open;
    return { node: node, body: body };
  };
  // One of a few choices, each with a line saying what it does.
  L.cards = function(name, options, value, onChange) {
    var grid = el('div', 'cards-opt');
    grid.setAttribute('role', 'radiogroup');
    options.forEach(function(opt) {
      var card = el('label', 'card-opt');
      var radio = el('input');
      radio.type = 'radio';
      radio.name = name;
      radio.value = opt[0];
      radio.checked = opt[0] === value;
      radio.addEventListener('change', function() { if (radio.checked) onChange(opt[0]); });
      card.appendChild(radio);
      card.appendChild(el('strong', null, opt[1]));
      card.appendChild(el('span', null, opt[2]));
      grid.appendChild(card);
    });
    return grid;
  };
  L.check = function(label, checked, onChange) {
    var wrap = el('label', 'check');
    var box = el('input');
    box.type = 'checkbox';
    box.checked = !!checked;
    if (onChange) box.addEventListener('change', function() { onChange(box.checked); });
    wrap.appendChild(box);
    wrap.appendChild(label instanceof Node ? label : el('span', null, label));
    wrap.__box = box;
    return wrap;
  };

  // ── Whether this relay rents machines at all ──
  // null when it does; otherwise why not. `missing` when the relay has no
  // virtual models to offer, which no setting here changes.
  L.fleetProblem = function() {
    var got = MR.data('models');
    var err = MR.failure('models');
    if (!got && err) {
      if (err.status === 404) return { missing: true, text: 'This relay does not have virtual models. Update modelrelay-server to use them.' };
      if (err.status === 401 || err.status === 403) return { missing: true, text: 'This account may not manage virtual models here.' };
      // The line above every page already says the relay is not answering.
      if (MR.down()) return null;
      return { text: 'Could not reach the relay just now.' };
    }
    if (got && got.fleet && got.fleet.enabled === false) {
      return { off: true, text: got.fleet.reason || 'Renting is not set up on this relay.' };
    }
    return null;
  };
  L.virtualModels = function() {
    var got = MR.data('models');
    return (got && got.data) || [];
  };
  L.loraEntries = function(v) {
    var map = (v && v.lora_modules) || {};
    return Object.keys(map).sort().map(function(name) { return [name, map[name]]; });
  };
  L.extraModels = function(v) {
    return (v && Array.isArray(v.additional_models)) ? v.additional_models.slice() : [];
  };
  L.activeLeases = function() {
    return (MR.data('leases') || []).slice().sort(function(a, b) {
      return (a.expires_at || 0) - (b.expires_at || 0) || String(a.lease_id || '').localeCompare(String(b.lease_id || ''));
    });
  };
  L.leaseRemaining = function(l) {
    return Math.max(0, Number(l && l.remaining_secs) || 0);
  };
  L.leasesForModel = function(modelId) {
    if (!modelId) return [];
    return L.activeLeases().filter(function(l) {
      return (l.models || []).indexOf(modelId) >= 0 || (l.requested_models || []).indexOf(modelId) >= 0;
    });
  };
  L.releaseLease = function(lease) {
    var target = (lease.models || lease.requested_models || []).join(', ') || lease.lease_id;
    return MR.confirm({
      title: 'Release warm lease?',
      body: 'Release lease “' + lease.lease_id + '” holding ' + target + ' warm. Its rented machines will return to normal idle scale-down once idle.',
      confirm: 'Release lease', danger: true
    }).then(function(sure) {
      if (!sure) return false;
      return L.act(function() {
        return MR.fleet('DELETE', '/fleet/leases/' + encodeURIComponent(lease.lease_id));
      }, 'Released warm lease ' + lease.lease_id + '.', ['leases', 'models', 'instances', 'events']);
    });
  };

  // ── Everything a key can call ──
  // The models the account's machines serve and its virtual models, as one
  // list: what each is, how it is doing, and one line on why.
  var MODEL_STATE = {
    ready: ['ok', 'Ready'], starting: ['busy', 'Starting'], cold: ['off', 'Cold'],
    blocked: ['err', 'Blocked'], disabled: ['off', 'Off']
  };
  var MODEL_RANK = { blocked: 0, starting: 1, ready: 2, cold: 4, disabled: 5 };
  function mergeLiveWorkers(primary, extras) {
    var byId = {}, order = [];
    function ingest(w) {
      var id = w.worker_id || w.worker_name;
      var cur = byId[id];
      var disp = Number(w.total_dispatches) || 0;
      var ttft = Number(w.ewma_ttft_ms) || 0;
      if (!cur) {
        cur = Object.assign({}, w);
        cur.__ttftSum = ttft > 0 ? ttft * (disp || 1) : 0;
        cur.__ttftWeight = ttft > 0 ? (disp || 1) : 0;
        byId[id] = cur;
        order.push(cur);
        return;
      }
      cur.in_flight = Math.max(Number(cur.in_flight) || 0, Number(w.in_flight) || 0);
      cur.max_concurrent = Math.max(Number(cur.max_concurrent) || 0, Number(w.max_concurrent) || 0);
      cur.is_draining = cur.is_draining && w.is_draining;
      cur.context_window = Math.max(Number(cur.context_window) || 0, Number(w.context_window) || 0);
      cur.consecutive_errors = Math.max(Number(cur.consecutive_errors) || 0, Number(w.consecutive_errors) || 0);
      cur.total_dispatches = (Number(cur.total_dispatches) || 0) + disp;
      cur.cached_prompt_tokens_total = (Number(cur.cached_prompt_tokens_total) || 0) + (Number(w.cached_prompt_tokens_total) || 0);
      cur.prompt_tokens_total = (Number(cur.prompt_tokens_total) || 0) + (Number(w.prompt_tokens_total) || 0);
      if (ttft > 0) {
        cur.__ttftSum += ttft * (disp || 1);
        cur.__ttftWeight += (disp || 1);
        cur.ewma_ttft_ms = cur.__ttftSum / cur.__ttftWeight;
      }
    }
    ((primary && primary.workers) || []).forEach(ingest);
    (extras || []).forEach(function(lm) { ((lm && lm.workers) || []).forEach(ingest); });
    return order.map(function(cur) {
      delete cur.__ttftSum;
      delete cur.__ttftWeight;
      return cur;
    });
  }
  L.allModels = function() {
    var routing = MR.data('routing');
    var stats = MR.data('stats');
    var depth = (stats && stats.queue_depth) || {};
    var byId = {}, aliasOf = {}, list = [];
    L.virtualModels().forEach(function(v) {
      var loras = L.loraEntries(v);
      var aliases = L.extraModels(v);
      var leases = L.leasesForModel(v.model_id);
      var entry = { id: v.model_id, virtual: v, live: null, loras: loras, aliases: aliases, leases: leases, liveExtra: [] };
      byId[v.model_id] = entry;
      aliases.forEach(function(a) { aliasOf[a] = entry; });
      loras.forEach(function(pair) { aliasOf[pair[0]] = entry; });
      list.push(entry);
    });
    ((routing && routing.live_models) || []).forEach(function(lm) {
      var m = byId[lm.model_id];
      if (m) { m.live = lm; return; }
      var parent = aliasOf[lm.model_id];
      if (parent) {
        parent.liveExtra.push(lm);
        return;
      }
      m = byId[lm.model_id] = { id: lm.model_id, virtual: null, live: lm, loras: [], aliases: [], leases: [], liveExtra: [] };
      list.push(m);
    });
    list.forEach(function(m) {
      var ws = m.liveExtra.length ? mergeLiveWorkers(m.live, m.liveExtra) : ((m.live && m.live.workers) || []);
      var up = ws.filter(function(w) { return !w.is_draining; });
      m.workers = ws;
      m.inFlight = ws.reduce(function(t, w) { return t + (Number(w.in_flight) || 0); }, 0);
      m.cap = up.reduce(function(t, w) { return t + (Number(w.max_concurrent) || 0); }, 0);
      var q = Number(depth[m.id]) || 0;
      m.aliases.forEach(function(a) { q += Number(depth[a]) || 0; });
      m.loras.forEach(function(pair) { q += Number(depth[pair[0]]) || 0; });
      m.queued = q;
      var load = m.inFlight ? m.inFlight + ' of ' + m.cap + ' slots in use' : 'idle';
      if (m.virtual) {
        var st = m.virtual.status || {};
        var known = MODEL_STATE[st.state] || MODEL_STATE.cold;
        m.kind = 'Virtual';
        m.tone = known[0];
        m.state = known[1];
        m.queued = Math.max(m.queued, st.queued_requests || 0);
        m.rank = MODEL_RANK[st.state] === undefined ? 4 : MODEL_RANK[st.state];
        var parts = [];
        if (st.state === 'blocked') parts.push(st.last_error || 'No machine can be rented for it.');
        else if (st.state === 'disabled') parts.push('Requests for it are refused');
        else if (st.state === 'cold') parts.push('Rents a machine when a request arrives');
        else {
          if (st.instances_ready) parts.push(st.instances_ready + ' rented');
          if (st.instances_starting) parts.push(st.instances_starting + ' starting');
          if (st.state === 'ready') parts.push(st.in_flight_requests ? fmt.plural(st.in_flight_requests, 'request') + ' in flight' : 'idle');
          if (st.scale_down && !m.queued) {
            if (st.scale_down.eligible) parts.push(st.scale_down.eligible + ' eligible for scale-down');
            else if (st.scale_down.next_at) parts.push('scale-down possible at ' + fmt.clock(st.scale_down.next_at));
          }
        }
        if (m.leases.length && st.state !== 'blocked' && st.state !== 'disabled') {
          var maxLeft = m.leases.reduce(function(best, l) { return Math.max(best, L.leaseRemaining(l)); }, 0);
          parts.push((m.leases.length === 1 ? 'warm lease' : fmt.plural(m.leases.length, 'warm lease')) + ' (' + fmt.duration(maxLeft) + ' left)');
        }
        if (m.queued && st.state !== 'blocked') parts.push(m.queued + (st.waiting_for_slot ? ' waiting for a rental slot' : ' waiting'));
        m.summary = parts.join(' · ');
      } else {
        m.kind = m.live.is_unified_pool ? 'Pool' : '';
        if (!up.length) { m.tone = 'warn'; m.state = 'Draining'; m.rank = 3; }
        else if (m.cap > 0 && m.inFlight >= m.cap) { m.tone = 'busy'; m.state = 'Busy'; m.rank = 2; }
        else { m.tone = 'ok'; m.state = 'Ready'; m.rank = 2; }
        m.summary = fmt.plural(ws.length, 'machine') + ' · ' + load + (m.queued ? ' · ' + m.queued + ' queued' : '');
      }
    });
    // What needs attention first, then what is serving, then what is not, each
    // by name. Not by how busy a model is: a row would trade places with its
    // neighbour every few seconds, under the pointer of whoever was reading.
    list.sort(function(a, b) {
      return a.rank - b.rank || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
    });
    return list;
  };

  // ── Rented machines ──
  var INSTANCE_STATE = {
    requested: ['busy', 'Finding a machine'], provisioning: ['busy', 'Renting'], booting: ['busy', 'Booting'],
    ready: ['ok', 'Serving'], standby: ['ok', 'Warm spare'], draining: ['warn', 'Draining'], terminating: ['warn', 'Ending'],
    terminated: ['off', 'Ended']
  };
  L.gpu = function(i) {
    if (!i.gpu) return 'No machine yet';
    return (i.gpu_count > 1 ? i.gpu_count + '× ' : '') + i.gpu + (i.vram_gb ? ' ' + i.vram_gb + ' GB' : '');
  };
  L.isLive = function(i) { return i.state !== 'terminated'; };
  L.liveInstances = function() {
    return (MR.data('instances') || []).filter(L.isLive)
      .sort(function(a, b) { return (a.created_at || 0) - (b.created_at || 0); });
  };
  L.endedInstances = function() {
    return (MR.data('instances') || []).filter(function(i) { return !L.isLive(i); })
      .sort(function(a, b) { return (b.ended_at || 0) - (a.ended_at || 0); });
  };
  L.instanceState = function(i) {
    if (i.state === 'terminated') {
      return { tone: i.failed ? 'err' : 'off', text: i.failed ? 'Failed' : 'Ended', sub: i.end_reason || '' };
    }
    var known = INSTANCE_STATE[i.state] || ['', i.state];
    var sub = [i.phase, i.detail].filter(Boolean).join(': ');
    if (i.state === 'ready') {
      sub = i.in_flight ? fmt.plural(i.in_flight, 'request') + ' in flight' : 'idle';
      if (i.outdated) sub += ' · being replaced';
    } else if (i.state === 'standby') {
      var parts = [];
      if (i.last_model_id) parts.push('last: ' + i.last_model_id);
      if (i.standby_since) parts.push('idle ' + fmt.duration(Math.max(0, fmt.now() - i.standby_since)));
      if (i.cached_models && i.cached_models.length) parts.push(fmt.plural(i.cached_models.length, 'cached model'));
      sub = parts.join(' · ') || 'ready to reuse';
    } else if (i.state === 'draining' && i.reassign_to) {
      return {
        tone: 'busy',
        text: 'Switching',
        sub: (i.in_flight ? 'finishing ' + fmt.plural(i.in_flight, 'request') + ' · ' : '') + 'to ' + i.reassign_to
      };
    } else if ((i.state === 'booting' || i.state === 'provisioning') && i.repurposes > 0) {
      sub = [sub, 'reused ×' + i.repurposes].filter(Boolean).join(' · ');
    }
    return { tone: known[0], text: known[1], sub: sub };
  };
  L.upFor = function(i) {
    var start = i.rented_at || i.created_at;
    return fmt.duration((i.ended_at || fmt.now()) - start);
  };
  L.endInstance = function(i) {
    var what = i.model_id ? 'rented for ' + i.model_id : 'kept as a warm spare';
    return MR.confirm({
      title: 'End this machine?',
      body: 'The ' + L.gpu(i) + ' ' + what + ' is given back. Requests it is serving are sent elsewhere or fail, and it stops being charged.',
      confirm: 'End machine', danger: true
    }).then(function(sure) {
      if (!sure) return false;
      return L.act(function() { return MR.fleet('DELETE', '/fleet/instances/' + encodeURIComponent(i.id)); },
        'Ending the machine.', ['instances', 'spend', 'models', 'events']);
    });
  };
  L.parkStandby = function(i) {
    return L.act(function() {
      return MR.fleet('POST', '/fleet/instances/' + encodeURIComponent(i.id) + '/standby', { reason: 'parked from dashboard' });
    }, 'Parking machine in warm standby.', ['instances', 'spend', 'models', 'events']);
  };
  L.reallocateDialog = function(i) {
    var candidates = L.virtualModels().filter(function(v) { return v.enabled && v.model_id !== i.model_id; });
    if (!candidates.length) {
      MR.toast('No other enabled virtual model to switch this machine to.', true);
      return;
    }
    var cached = {};
    (i.cached_models || []).forEach(function(m) { cached[m] = true; });
    var body = el('div', 'stack-sm');
    var sel = el('select', 'select');
    candidates.forEach(function(v) {
      var tags = [L.runtime(v.runtime)];
      if (cached[v.model_id]) tags.push('cached on disk');
      var o = el('option', null, v.model_id + ' (' + tags.join(', ') + ')');
      o.value = v.model_id;
      sel.appendChild(o);
    });
    body.appendChild(L.field('Target virtual model', sel,
      'Reuses this rental without ending it. Same-image models reload in place and keep cached weights; different images replace the container on supported clouds.'));
    var reimage = L.check('Allow replacing the container image if needed (RunPod, Lium, Salad)', true);
    body.appendChild(reimage);
    MR.dialog({
      title: 'Switch model on ' + (i.gpu ? L.gpu(i) : 'machine'),
      size: 'sm',
      body: body,
      actions: [
        { label: 'Cancel', cls: 'btn btn-sm btn-secondary' },
        { label: 'Switch model', primary: true, cls: 'btn btn-sm', onClick: function(dlg) {
          var target = sel.value;
          var allow = !!reimage.__box.checked;
          dlg.close();
          L.act(function() {
            return MR.fleet('POST', '/fleet/instances/' + encodeURIComponent(i.id) + '/reallocate', {
              model_id: target, allow_reimage: allow, reason: 'reallocated from dashboard'
            });
          }, 'Switching machine to ' + target + '.', ['instances', 'spend', 'models', 'events']);
        } }
      ]
    });
  };
  L.instanceDialog = function(i) {
    var body = el('div', 'stack-sm');
    var st = L.instanceState(i);
    var top = el('div', 'kv-top');
    top.appendChild(L.status(st.tone, st.text));
    if (st.sub) top.appendChild(el('span', 'muted', st.sub));
    body.appendChild(top);
    var dl = el('dl', 'kv');
    var leases = i.model_id ? L.leasesForModel(i.model_id) : [];
    [
      ['Model', i.model_id || (i.last_model_id ? 'Warm spare (last: ' + i.last_model_id + ')' : 'Warm spare')],
      ['Switching to', i.reassign_to],
      ['Warm lease', leases.length ? leases.map(function(l) { return l.lease_id + ' (' + fmt.duration(L.leaseRemaining(l)) + ' left)'; }).join(', ') : null],
      ['Served by', i.model_id ? L.runtime(i.runtime) : null],
      ['Image', i.image],
      ['Reused', i.repurposes ? fmt.plural(i.repurposes, 'time') : null],
      ['Cached weights', i.cached_models && i.cached_models.length ? i.cached_models.join(', ') : null],
      ['Machine', i.gpu ? L.gpu(i) : null],
      ['CUDA', i.reported_cuda_version],
      ['Cloud', i.cloud ? L.cloud(i.cloud) : null], ['Region', i.region],
      ['Price', i.hourly_usd ? fmt.rate(i.hourly_usd) + (i.fixed_usd ? ' + ' + fmt.money(i.fixed_usd) + ' per rental' : '') : null],
      ['Cost so far', fmt.money(i.cost_usd)],
      ['Asked for', fmt.clock(i.created_at)], ['Rented', i.rented_at ? fmt.clock(i.rented_at) : null],
      ['Serving since', i.ready_at ? fmt.clock(i.ready_at) : null],
      ['Standby since', i.standby_since ? fmt.clock(i.standby_since) : null],
      ['Ended', i.ended_at ? fmt.clock(i.ended_at) + (i.end_reason ? ' — ' + i.end_reason : '') : null],
      ['Instance', i.id], ['Name', i.name], ['Cloud ID', i.cloud_instance_id], ['Worker', i.worker_id]
    ].forEach(function(row) {
      if (!row[1]) return;
      dl.appendChild(el('dt', null, row[0]));
      dl.appendChild(el('dd', null, row[1]));
    });
    body.appendChild(dl);
    if (i.log_tail) {
      body.appendChild(el('div', 'field-label', 'Last lines of its log'));
      var log = el('pre', 'log', i.log_tail);
      log.tabIndex = 0;
      body.appendChild(log);
    }
    var canSwitch = L.isLive(i) && (i.state === 'ready' || i.state === 'standby' || i.state === 'booting' || i.state === 'draining')
      && L.virtualModels().some(function(v) { return v.enabled && v.model_id !== i.model_id; });
    var canStandby = L.isLive(i) && (i.state === 'ready' || i.state === 'booting');
    var actions = [];
    if (L.isLive(i) && i.state !== 'terminating') {
      actions.push({ label: 'End machine', cls: 'btn btn-sm btn-quiet-danger', onClick: function(dlg) {
        dlg.close();
        L.endInstance(i);
      } });
      if (canStandby) {
        actions.push({ label: 'Warm standby', cls: 'btn btn-sm btn-secondary', onClick: function(dlg) {
          dlg.close();
          L.parkStandby(i);
        } });
      }
      if (canSwitch) {
        actions.push({ label: 'Switch model', cls: 'btn btn-sm btn-secondary', onClick: function(dlg) {
          dlg.close();
          L.reallocateDialog(i);
        } });
      }
      actions.push({ spacer: true });
    }
    actions.push({ label: 'Close', primary: true, cls: 'btn btn-sm btn-secondary' });
    MR.dialog({ title: (i.gpu ? L.gpu(i) : 'Machine') + (i.cloud ? ' on ' + L.cloud(i.cloud) : ''), size: 'md', body: body, actions: actions });
  };
  // The rented machines as rows: [title, sub, state, rate] for a short list.
  L.instanceMenu = function(i) {
    var label = i.model_id || 'warm spare';
    return MR.kebab('Actions for the ' + label + ' machine', function() {
      var canSwitch = L.isLive(i) && (i.state === 'ready' || i.state === 'standby' || i.state === 'booting' || i.state === 'draining')
        && L.virtualModels().some(function(v) { return v.enabled && v.model_id !== i.model_id; });
      var canStandby = L.isLive(i) && (i.state === 'ready' || i.state === 'booting');
      return [
        { label: 'Details and log', onClick: function() { L.instanceDialog(i); } },
        canSwitch ? { label: 'Switch model…', onClick: function() { L.reallocateDialog(i); } } : null,
        canStandby ? { label: 'Park as warm spare', onClick: function() { L.parkStandby(i); } } : null,
        L.isLive(i) && i.state !== 'terminating' ? { sep: true } : null,
        L.isLive(i) && i.state !== 'terminating' ? { label: 'End machine', danger: true, onClick: function() { L.endInstance(i); } } : null
      ];
    });
  };

  // ── What happened ──
  function eventTone(ev) {
    var text = (ev.kind || '') + ' ' + (ev.message || '');
    if (/fail|refus|reject|never |timed out|blocked|error/i.test(text)) return 'err';
    if (/reclaim|budget|limit|waiting/i.test(text)) return 'warn';
    if (/serving|ready|accepted|warm_lease_created/i.test(text)) return 'ok';
    return '';
  }
  L.events = function(events, limit) {
    var list = el('ol', 'events');
    events.slice().sort(function(a, b) { return b.id - a.id; }).slice(0, limit).forEach(function(ev) {
      var row = el('li', 'event ' + eventTone(ev));
      var text = el('div', 'event-text');
      if (ev.model_id && ev.message.indexOf(ev.model_id) < 0) text.appendChild(el('strong', 'mono', ev.model_id + ' '));
      text.appendChild(document.createTextNode(ev.message));
      row.appendChild(text);
      var t = el('time', 'event-time', fmt.clock(ev.at));
      t.dateTime = new Date(ev.at * 1000).toISOString();
      row.appendChild(t);
      list.appendChild(row);
    });
    return list;
  };

  // ── Charts ──
  function dayName(key, long) {
    return new Date(key + 'T00:00:00Z').toLocaleDateString(undefined,
      long ? { weekday: 'short', month: 'short', day: 'numeric', timeZone: 'UTC' } : { month: 'short', day: 'numeric', timeZone: 'UTC' });
  }
  function dayDetail(d) {
    return [fmt.plural(d.launches, 'launch', 'launches'), (Number(d.instance_hours) || 0).toFixed(1) + ' machine-hours'];
  }
  function hover(target, anchor, value, lines) {
    function show() { MR.tip.show(anchor(), value, lines); }
    target.addEventListener('pointerenter', show);
    target.addEventListener('focus', show);
    target.addEventListener('pointerleave', MR.tip.hide);
    target.addEventListener('blur', MR.tip.hide);
  }
  // A scale that ends on a round number, with at most four steps.
  function scale(max) {
    if (!(max > 0)) return { top: 1, step: 1 };
    var rough = max / 4;
    var pow = Math.pow(10, Math.floor(Math.log(rough) / Math.LN10));
    var step = [1, 2, 2.5, 5, 10].map(function(m) { return m * pow; }).filter(function(s) { return s >= rough; })[0];
    return { top: Math.ceil(max / step - 1e-9) * step, step: step };
  }
  function axisMoney(n, step) {
    if (step >= 1) return '$' + Math.round(n).toLocaleString('en-US');
    return '$' + n.toFixed(step >= 0.1 ? 1 : 2);
  }

  // Spend per day as columns. `budget` draws the daily budget across them.
  L.dailyChart = function(days, budget) {
    var wrap = el('figure', 'chart');
    var max = Math.max.apply(null, days.map(function(d) { return Number(d.usd) || 0; }).concat([0]));
    // The budget is drawn when it is near enough to what was spent that
    // drawing it leaves the days readable.
    var showBudget = budget > 0 && budget <= Math.max(max, 0.01) * 4;
    var sc = scale(Math.max(max, showBudget ? budget : 0));
    var plot = el('div', 'chart-plot');
    for (var v = 0; v <= sc.top + 1e-9; v += sc.step) {
      var tick = el('div', 'chart-tick');
      tick.style.bottom = (v / sc.top) * 100 + '%';
      tick.appendChild(el('span', null, axisMoney(v, sc.step)));
      plot.appendChild(tick);
    }
    var cols = el('div', 'chart-cols');
    var peak = days.reduce(function(best, d, i) { return d.usd > days[best].usd ? i : best; }, 0);
    days.forEach(function(d, i) {
      var usd = Number(d.usd) || 0;
      var col = el('div', 'chart-col');
      col.tabIndex = 0;
      col.setAttribute('role', 'img');
      col.setAttribute('aria-label', dayName(d.key, true) + ': ' + fmt.money(usd) + ', ' + dayDetail(d).join(', '));
      var pct = usd > 0 ? Math.max((usd / sc.top) * 100, 1.2) : 0;
      var bar = el('div', 'chart-bar');
      bar.style.height = pct + '%';
      // Only the highest day and today carry their number; the rest are a
      // hover or the table away.
      if (usd > 0 && (i === peak || i === days.length - 1)) {
        var cap = el('span', 'chart-cap' + (i === peak ? '' : ' is-today'), fmt.money(usd));
        cap.style.bottom = 'calc(' + pct + '% + 4px)';
        col.appendChild(cap);
      }
      col.appendChild(bar);
      hover(col, function() { return bar.offsetHeight ? bar : col; }, fmt.money(usd), [dayName(d.key, true)].concat(dayDetail(d)));
      cols.appendChild(col);
    });
    plot.appendChild(cols);
    if (showBudget) {
      var ref = el('div', 'chart-ref');
      ref.style.bottom = (budget / sc.top) * 100 + '%';
      ref.appendChild(el('span', null, 'Daily budget ' + fmt.money(budget)));
      plot.appendChild(ref);
    }
    wrap.appendChild(plot);
    var axis = el('div', 'chart-axis');
    var stride = days.length <= 16 ? 2 : 7;
    days.forEach(function(d, i) {
      // A date under every seventh day, counted back from today.
      // A date under every seventh day counted back from today, or under
      // every other day when there are few enough to fit.
      var back = days.length - 1 - i;
      var slot = el('span');
      if (back % stride === 0) {
        var first = back + stride > days.length - 1;
        slot.appendChild(el('i', null, stride === 7 || back === 0 || first || d.key.slice(8) === '01' || d.key.slice(8) === '02'
          ? dayName(d.key) : String(Number(d.key.slice(8)))));
      }
      axis.appendChild(slot);
    });
    wrap.appendChild(axis);
    return wrap;
  };

  // The same days with nothing but their shape, for a corner of a page.
  L.spark = function(days) {
    var wrap = el('div', 'spark');
    var max = Math.max.apply(null, days.map(function(d) { return Number(d.usd) || 0; }).concat([0]));
    wrap.setAttribute('role', 'group');
    wrap.setAttribute('aria-label', 'Spend per day, last ' + days.length + ' days');
    days.forEach(function(d) {
      var usd = Number(d.usd) || 0;
      var col = el('div', 'spark-col');
      col.tabIndex = 0;
      col.setAttribute('role', 'img');
      col.setAttribute('aria-label', dayName(d.key, true) + ': ' + fmt.money(usd));
      var bar = el('div', 'spark-bar');
      bar.style.height = (max > 0 && usd > 0 ? Math.max((usd / max) * 100, 4) : 0) + '%';
      col.appendChild(bar);
      hover(col, function() { return bar.offsetHeight ? bar : col; }, fmt.money(usd), [dayName(d.key, true)].concat(dayDetail(d)));
      wrap.appendChild(col);
    });
    return wrap;
  };

  // Amounts by name, largest first, as bars with the amount at the tip.
  L.barList = function(buckets, name) {
    var rows = (buckets || []).filter(function(b) { return b.usd > 0 || b.launches > 0; })
      .sort(function(a, b) { return b.usd - a.usd; }).slice(0, 8);
    if (!rows.length) return el('p', 'muted pad', 'Nothing spent yet.');
    var max = Math.max.apply(null, rows.map(function(b) { return b.usd; })) || 1;
    var total = rows.reduce(function(t, b) { return t + b.usd; }, 0) || 1;
    var list = el('div', 'hbars');
    rows.forEach(function(b) {
      var label = name ? name(b.key) : b.key;
      var row = el('div', 'hbar');
      row.tabIndex = 0;
      row.setAttribute('role', 'img');
      var detail = [Math.round((b.usd / total) * 100) + '% of the total'].concat(dayDetail(b));
      row.setAttribute('aria-label', label + ': ' + fmt.money(b.usd) + ', ' + detail.join(', '));
      var lab = el('div', 'hbar-label' + (name ? '' : ' mono'), label);
      lab.title = label;
      row.appendChild(lab);
      var track = el('div', 'hbar-track');
      var bar = el('div', 'hbar-bar');
      // Room is kept for the amount, which sits at the bar's tip.
      bar.style.width = 'calc((100% - 72px) * ' + (b.usd / max).toFixed(4) + ')';
      track.appendChild(bar);
      track.appendChild(el('span', 'hbar-val num', fmt.money(b.usd)));
      row.appendChild(track);
      hover(row, function() { return bar; }, fmt.money(b.usd), [label].concat(detail));
      list.appendChild(row);
    });
    return list;
  };

  L.dayName = dayName;

  // ── What the navigation counts ──
  function count(view, text, warn) {
    ['nav-count-', 'sheet-count-'].forEach(function(prefix) {
      var node = document.getElementById(prefix + view);
      if (!node) return;
      node.textContent = text || '';
      node.classList.toggle('is-warn', !!warn);
    });
  }
  MR.on('workers', function(ws) { count('machines', ws && ws.length ? String(ws.length) : ''); });
  MR.on('spend', function(sp) {
    count('spend', sp && sp.current_hourly_usd > 0 ? fmt.rate(sp.current_hourly_usd) : '');
  });
  MR.on(['models', 'routing', 'leases'], function() {
    var n = L.allModels().length;
    count('models', n ? String(n) : '');
  });
  MR.on('creds', function(creds) {
    var refused = (creds || []).filter(function(c) { return c.configured && c.enabled && c.last_check && !c.last_check.ok; }).length;
    var working = (creds || []).filter(function(c) { return c.provider !== 'huggingface' && c.configured && c.enabled; }).length;
    count('clouds', refused ? refused + ' failing' : working ? String(working) : '', refused > 0);
  });
})();
