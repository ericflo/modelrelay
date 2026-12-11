// Routing: how requests are spread when more than one machine serves a
// model. The policy for everything, for one model, and for a group of them.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var el = MR.el;
  var R = L.routing = {};

  var DEFAULT_POLICY = {
    strategy: 'prefix_aware', spillover_mode: 'spill_on_busy', min_prefix_bytes: 512, prefix_ttl_secs: 900,
    prefix_aware_queue: true, respect_context_window: true, prefer_loaded_models: true,
    allow_client_overrides: true, worker_priority: [], sticky_after_overflow: true
  };
  var STRATEGIES = [
    ['prefix_aware', 'Keep conversations warm', 'Each turn goes to the machine that already holds the conversation in its cache. A burst of parallel requests spreads to idle machines.'],
    ['priority_failover', 'Preferred machines first', 'Machines are tried in an order you set. The next one is used when the one before is busy or away.'],
    ['least_loaded', 'Least busy', 'Each request goes to the machine with the most free slots; ties go to the quickest.'],
    ['round_robin', 'Take turns', 'Requests go to each machine in turn.']
  ];
  var STRATEGY_NAME = {};
  STRATEGIES.forEach(function(s) { STRATEGY_NAME[s[0]] = s[1]; });
  var SPILL = [
    ['spill_on_busy', 'Use an idle machine', 'A request that finds its warm machine busy goes to an idle one at once. Best for GPUs of your own.'],
    ['cost_balanced', 'Weigh the cost', 'Stays on the busy warm machine unless recomputing the prompt elsewhere would be quicker.'],
    ['strict_sticky', 'Stay put', 'Stays on the warm machine until every one of its slots is full.']
  ];
  var SPILL_NAME = {};
  SPILL.forEach(function(s) { SPILL_NAME[s[0]] = s[1]; });

  function clone(obj) { return JSON.parse(JSON.stringify(obj)); }
  function merged(policy) {
    var out = clone(DEFAULT_POLICY);
    if (policy && typeof policy === 'object') {
      Object.keys(policy).forEach(function(k) { if (policy[k] !== undefined && policy[k] !== null) out[k] = clone(policy[k]); });
    }
    if (!Array.isArray(out.worker_priority)) out.worker_priority = [];
    return out;
  }
  function ttl(secs) {
    secs = Number(secs) || 900;
    if (secs % 3600 === 0) return secs / 3600 + 'h';
    if (secs % 60 === 0) return secs / 60 + 'm';
    return secs + 's';
  }
  // One line that says what a policy does.
  R.label = function(policy) {
    var p = merged(policy);
    var name = STRATEGY_NAME[p.strategy] || p.strategy;
    if (p.strategy === 'prefix_aware') return name + ' · ' + (SPILL_NAME[p.spillover_mode] || '').toLowerCase() + ' when busy · remembered ' + ttl(p.prefix_ttl_secs);
    if (p.strategy === 'priority_failover' && p.worker_priority.length) {
      return name + ' · ' + p.worker_priority.slice(0, 3).join(' → ') + (p.worker_priority.length > 3 ? ' …' : '');
    }
    return name;
  };

  function state() { return MR.data('routing'); }
  function config() {
    var s = state();
    return s && s.config ? clone(s.config) : null;
  }
  R.save = function(next) {
    return MR.api('POST', '/dashboard/routing', { config: next }).then(function() { return MR.refresh('routing'); });
  };

  // ── The policy editor ──
  // editor(policy, machineNames) → { node, value() }
  function editor(initial, machines) {
    var draft = merged(initial);
    var wrap = el('div', 'stack-sm');
    var options = el('div', 'stack-sm');
    var group = 'rt-strategy-' + Math.random().toString(36).slice(2, 8);
    var pick = el('div', 'field');
    pick.appendChild(el('div', 'field-label', 'How to choose a machine'));
    pick.appendChild(L.cards(group, STRATEGIES, draft.strategy, function(v) { draft.strategy = v; drawOptions(); }));
    wrap.appendChild(pick);
    wrap.appendChild(options);

    function drawOptions() {
      MR.clear(options);
      if (draft.strategy === 'prefix_aware') {
        var spill = el('div', 'field');
        spill.appendChild(el('div', 'field-label', 'When the warm machine is busy'));
        var seg = el('div', 'seg');
        var help = el('div', 'field-help');
        function sync() {
          Array.prototype.forEach.call(seg.children, function(b) { b.setAttribute('aria-pressed', b.__v === draft.spillover_mode ? 'true' : 'false'); });
          help.textContent = (SPILL.filter(function(s) { return s[0] === draft.spillover_mode; })[0] || SPILL[0])[2];
        }
        SPILL.forEach(function(s) {
          var b = MR.button(s[1], 'seg-btn', function() { draft.spillover_mode = s[0]; sync(); });
          b.__v = s[0];
          seg.appendChild(b);
        });
        sync();
        spill.appendChild(seg);
        spill.appendChild(help);
        options.appendChild(spill);

        var grid = el('div', 'form-grid');
        var keep = L.duration(draft.prefix_ttl_secs);
        keep.addEventListener('input', read);
        keep.__wrap.querySelector('select').addEventListener('change', read);
        var min = L.input(draft.min_prefix_bytes, { type: 'number', min: 64, unit: 'bytes' });
        min.addEventListener('input', read);
        function read() {
          var secs = keep.__secs();
          if (secs && !isNaN(secs)) draft.prefix_ttl_secs = Math.max(10, secs);
          var bytes = L.num(min);
          if (bytes && !isNaN(bytes)) draft.min_prefix_bytes = Math.max(64, Math.round(bytes));
        }
        grid.appendChild(L.field('Remember a conversation for', keep, 'How long after its last turn a conversation still has a machine of its own.'));
        grid.appendChild(L.field('Shortest prompt to remember', min, 'About four bytes to a token. Shorter prompts are cheap to recompute anywhere.'));
        options.appendChild(grid);
        options.appendChild(L.check('When requests are queued, give a freed machine the one it is already warm for', draft.prefix_aware_queue,
          function(on) { draft.prefix_aware_queue = on; }));
      } else if (draft.strategy === 'priority_failover') {
        if (!draft.worker_priority.length && machines && machines.length) draft.worker_priority = machines.slice();
        var field = el('div', 'field');
        field.appendChild(el('div', 'field-label', 'Order, most preferred first'));
        var list = el('div', 'order');
        field.appendChild(list);
        function drawOrder() {
          MR.clear(list);
          if (!draft.worker_priority.length) list.appendChild(el('div', 'field-help', 'No machine is named yet. Add one below.'));
          draft.worker_priority.forEach(function(name, i) {
            var item = el('div', 'order-item');
            item.appendChild(el('span', 'order-rank', String(i + 1)));
            item.appendChild(el('span', 'truncate', name));
            function move(by) {
              var to = i + by;
              var tmp = draft.worker_priority[to];
              draft.worker_priority[to] = draft.worker_priority[i];
              draft.worker_priority[i] = tmp;
              drawOrder();
            }
            var up = MR.button('↑', 'kebab', function() { move(-1); });
            up.disabled = i === 0;
            up.setAttribute('aria-label', 'Move ' + name + ' up');
            var down = MR.button('↓', 'kebab', function() { move(1); });
            down.disabled = i === draft.worker_priority.length - 1;
            down.setAttribute('aria-label', 'Move ' + name + ' down');
            var drop = MR.button('×', 'kebab', function() { draft.worker_priority.splice(i, 1); drawOrder(); });
            drop.setAttribute('aria-label', 'Take ' + name + ' out of the order');
            [up, down, drop].forEach(function(b) { item.appendChild(b); });
            list.appendChild(item);
          });
        }
        drawOrder();
        var add = el('div', 'input-pair');
        var name = L.input('', { placeholder: 'A machine’s name' });
        name.setAttribute('aria-label', 'Machine to add to the order');
        function addName() {
          var v = name.value.trim();
          if (!v) return;
          if (draft.worker_priority.indexOf(v) < 0) draft.worker_priority.push(v);
          name.value = '';
          drawOrder();
        }
        name.addEventListener('keydown', function(e) { if (e.key === 'Enter') { e.preventDefault(); addName(); } });
        add.appendChild(name);
        add.appendChild(MR.button('Add', 'btn btn-sm btn-secondary', addName));
        field.appendChild(add);
        field.appendChild(el('div', 'field-help', 'A machine that is not in the order is used after every machine that is.'));
        options.appendChild(field);
        options.appendChild(L.check('A conversation that overflowed to another machine stays there while that machine is free', draft.sticky_after_overflow,
          function(on) { draft.sticky_after_overflow = on; }));
      }
    }
    drawOptions();

    var more = L.fold('More rules', null, false, true);
    [
      ['respect_context_window', 'Skip machines whose context window is too small for the prompt'],
      ['prefer_loaded_models', 'Prefer machines that already have the model loaded'],
      ['allow_client_overrides', 'Let a request choose its own routing with provider.sort']
    ].forEach(function(rule) {
      more.body.appendChild(L.check(rule[1], draft[rule[0]], function(on) { draft[rule[0]] = on; }));
    });
    wrap.appendChild(more.node);
    return { node: wrap, value: function() { return clone(draft); } };
  }

  function names(workers) {
    var out = [];
    (workers || []).forEach(function(w) { if (w.worker_name && out.indexOf(w.worker_name) < 0) out.push(w.worker_name); });
    return out;
  }
  function saving(dlg, button, label, call, done) {
    dlg.error('');
    button.disabled = true;
    button.textContent = 'Saving…';
    call().then(function() {
      dlg.close();
      MR.toast(done, false);
    }, function(e) {
      dlg.error(e.message || 'That could not be saved.');
      button.disabled = false;
      button.textContent = label;
    });
  }

  // The policy for every model without one of its own, or for one model.
  R.editPolicy = function(modelId) {
    var s = state();
    if (!s || !s.config) { MR.toast('Routing has not loaded yet.', true); return; }
    var live = modelId ? (s.live_models || []).filter(function(m) { return m.model_id === modelId; })[0] : null;
    var own = modelId && s.config.model_overrides ? s.config.model_overrides[modelId] : null;
    var ed = editor(modelId ? (own || (live && live.effective_policy) || s.config.default_policy) : s.config.default_policy,
      names(modelId && live ? live.workers : s.workers));
    var actions = [];
    if (own) {
      actions.push({ label: 'Use the default instead', cls: 'btn btn-sm btn-ghost', onClick: function(dlg, button) {
        var next = config();
        delete next.model_overrides[modelId];
        saving(dlg, button, 'Use the default instead', function() { return R.save(next); }, modelId + ' uses the default routing again.');
      } });
      actions.push({ spacer: true });
    }
    actions.push({ label: 'Cancel' });
    actions.push({ label: 'Save', primary: true, onClick: function(dlg, button) {
      var next = config();
      if (modelId) {
        if (!next.model_overrides) next.model_overrides = {};
        next.model_overrides[modelId] = ed.value();
      } else {
        next.default_policy = ed.value();
      }
      saving(dlg, button, 'Save', function() { return R.save(next); },
        modelId ? 'Saved the routing for ' + modelId + '.' : 'Saved the default routing.');
    } });
    MR.dialog({
      title: modelId ? 'Routing for ' + modelId : 'Default routing',
      sub: modelId
        ? (own ? 'This model has a policy of its own.' : 'This model uses the default. Saving gives it a policy of its own.')
        : 'Used by every model that has no policy of its own and is in no group.',
      size: 'md', body: ed.node, actions: actions
    });
  };

  // ── Groups ──
  function sameTarget(a, b) { return (a.worker_name || null) === (b.worker_name || null) && a.model_id === b.model_id; }

  R.editGroup = function(existing) {
    var s = state();
    if (!s || !s.config) { MR.toast('Routing has not loaded yet.', true); return; }
    var draft = existing ? clone(existing) : { id: '', name: '', mode: 'shared_policy', pool_model_id: '', targets: [], policy: clone(s.config.default_policy || DEFAULT_POLICY) };
    if (!Array.isArray(draft.targets)) draft.targets = [];
    var workers = s.workers || [];
    var body = el('div', 'stack-sm');

    var name = L.input(draft.name, { placeholder: 'Coding machines' });
    name.addEventListener('input', function() { draft.name = name.value; });
    body.appendChild(L.field('Name', name));

    var mode = el('div', 'field');
    mode.appendChild(el('div', 'field-label', 'What tying them together does'));
    mode.appendChild(L.cards('rt-group-mode', [
      ['shared_policy', 'One policy', 'The models keep their own IDs and share one routing policy.'],
      ['unified_pool', 'One model ID', 'Differently named models on different machines are served under one ID. The relay rewrites the name for each machine.']
    ], draft.mode, function(v) { draft.mode = v; sync(); }));
    body.appendChild(mode);

    var pool = L.input(draft.pool_model_id, { mono: true, placeholder: 'coder-combined' });
    pool.addEventListener('input', function() { draft.pool_model_id = pool.value; });
    var poolField = L.field('Model ID clients use', pool, 'Listed in /v1/models. Empty uses the group’s name.');
    body.appendChild(poolField);

    var targets = el('div', 'field');
    targets.appendChild(el('div', 'field-label', 'Models in the group'));
    var list = el('div', 'check-list');
    targets.appendChild(list);
    function has(worker, model) { return draft.targets.some(function(t) { return sameTarget(t, { worker_name: worker, model_id: model }); }); }
    function toggle(worker, model, on) {
      draft.targets = draft.targets.filter(function(t) { return !sameTarget(t, { worker_name: worker, model_id: model }); });
      if (on) draft.targets.push(worker ? { worker_name: worker, model_id: model } : { model_id: model });
    }
    function item(text, note, checked, onChange) {
      var label = el('span');
      label.appendChild(el('code', null, text));
      if (note) label.appendChild(el('span', 'muted', '  ' + note));
      return L.check(label, checked, onChange);
    }
    function drawTargets() {
      MR.clear(list);
      var listed = {};
      if (draft.mode === 'unified_pool') {
        // A pool names a model on a machine, since the same weights go by
        // different names on different machines.
        workers.forEach(function(w) {
          var exact = (w.models || []).filter(function(m) { return m && m !== '*'; });
          if (!exact.length) return;
          list.appendChild(el('div', 'check-group', w.worker_name + (w.provider ? ' · ' + w.provider : '')));
          exact.forEach(function(m) {
            var key = w.worker_name + '::' + m;
            if (listed[key]) return;
            listed[key] = true;
            list.appendChild(item(m, null, has(w.worker_name, m) || has(null, m), function(on) {
              toggle(null, m, false);
              toggle(w.worker_name, m, on);
            }));
          });
        });
      } else {
        var served = {}, order = [];
        workers.forEach(function(w) {
          (w.models || []).forEach(function(m) {
            if (!m || m === '*') return;
            if (!served[m]) { served[m] = []; order.push(m); }
            if (served[m].indexOf(w.worker_name) < 0) served[m].push(w.worker_name);
          });
        });
        order.forEach(function(m) {
          listed['::' + m] = true;
          list.appendChild(item(m, 'on ' + served[m].join(', '), draft.targets.some(function(t) { return t.model_id === m; }), function(on) {
            draft.targets = draft.targets.filter(function(t) { return t.model_id !== m; });
            if (on) draft.targets.push({ model_id: m });
          }));
        });
      }
      var away = draft.targets.filter(function(t) {
        return !listed[draft.mode === 'unified_pool' ? (t.worker_name || '') + '::' + t.model_id : '::' + t.model_id];
      });
      if (away.length) {
        list.appendChild(el('div', 'check-group', 'Not connected right now'));
        away.forEach(function(t) {
          list.appendChild(item(t.worker_name ? t.worker_name + ': ' + t.model_id : t.model_id, null, true, function(on) {
            toggle(t.worker_name || null, t.model_id, on);
          }));
        });
      }
      if (!list.firstChild) list.appendChild(el('div', 'field-help', 'No machine is connected. Name a model below to set the group up ahead of time.'));
    }
    var manual = L.fold('Add a model that is not connected', null, false, true);
    var pair = el('div', 'input-pair');
    var mModel = L.input('', { mono: true, placeholder: 'Exact model ID' });
    mModel.setAttribute('aria-label', 'Model ID to add');
    var mWorker = L.input('', { placeholder: 'Machine (optional)' });
    mWorker.setAttribute('aria-label', 'Machine that serves it');
    pair.appendChild(mModel);
    pair.appendChild(mWorker);
    pair.appendChild(MR.button('Add', 'btn btn-sm btn-secondary', function() {
      var id = mModel.value.trim();
      if (!id || id === '*') { dlg.error('Name one exact model ID.'); return; }
      dlg.error('');
      toggle(mWorker.value.trim() || null, id, true);
      mModel.value = mWorker.value = '';
      drawTargets();
    }));
    manual.body.appendChild(pair);
    targets.appendChild(manual.node);
    body.appendChild(targets);

    var ed = editor(draft.policy, names(workers));
    var policy = el('div', 'form-section');
    policy.appendChild(el('h3', null, 'Routing for the group'));
    policy.appendChild(ed.node);
    body.appendChild(policy);

    function sync() {
      poolField.hidden = draft.mode !== 'unified_pool';
      drawTargets();
    }
    sync();

    var dlg = MR.dialog({
      title: existing ? 'Edit ' + (existing.name || 'group') : 'Tie models together',
      sub: 'Give several models one policy, or serve them under one ID.',
      size: 'md', body: body,
      actions: [{ label: 'Cancel' }, { label: existing ? 'Save group' : 'Create group', primary: true, onClick: function(d, button) {
        var title = (draft.name || '').trim();
        if (!title) { dlg.error('Give the group a name.'); name.focus(); return; }
        if (!draft.targets.length) { dlg.error('Tick at least one model.'); return; }
        var poolId = draft.mode === 'unified_pool' ? ((draft.pool_model_id || '').trim() || title) : null;
        if (draft.mode === 'unified_pool' && (!poolId || poolId === '*')) { dlg.error('Give the pool a model ID.'); pool.focus(); return; }
        var group = { id: draft.id || '', name: title, mode: draft.mode, pool_model_id: poolId, targets: clone(draft.targets), policy: ed.value() };
        var next = config();
        if (!Array.isArray(next.groups)) next.groups = [];
        var at = existing ? next.groups.map(function(g) { return g.id; }).indexOf(existing.id) : -1;
        if (at >= 0) next.groups[at] = group; else next.groups.push(group);
        saving(dlg, button, existing ? 'Save group' : 'Create group', function() { return R.save(next); },
          (existing ? 'Saved ' : 'Created ') + title + '.');
      } }]
    });
  };

  R.deleteGroup = function(group) {
    MR.confirm({
      title: 'Delete ' + (group.name || 'this group') + '?',
      body: group.mode === 'unified_pool'
        ? 'Requests for ' + (group.pool_model_id || group.name) + ' will fail. Its models go back to their own IDs and the default routing.'
        : 'Its models go back to the default routing.',
      confirm: 'Delete group', danger: true
    }).then(function(sure) {
      if (!sure) return;
      var next = config();
      if (!next) return;
      next.groups = (next.groups || []).filter(function(g) { return g.id !== group.id; });
      L.act(function() { return R.save(next); }, 'Deleted ' + (group.name || 'the group') + '.', []);
    });
  };

  R.setDebugHeaders = function(on) {
    var next = config();
    if (!next) return Promise.resolve(false);
    next.expose_debug_headers = on;
    return L.act(function() { return R.save(next); },
      on ? 'Responses now say which machine served them.' : 'Responses no longer say which machine served them.', []);
  };
})();
