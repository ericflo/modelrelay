// Models: everything a key can call, in one list. A model on the account's
// own machines and a virtual model are the same thing to a client, so they
// are listed together; opening one shows where it runs and how it is routed.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib, R = L && L.routing;
  if (!MR || !L || !R) return;
  var root = L.mount('models');
  if (!root) return;
  var el = MR.el, fmt = MR.fmt;

  var notice = el('div');
  var list = L.panel({ title: 'All models' });
  var routing = L.panel({ title: 'Routing', sub: 'How requests are spread when more than one machine serves a model.' });
  var groups = L.panel({ title: 'Groups', sub: 'Models tied together: several under one policy, or several served as one ID.' });
  var open = {};
  var filter = 'all';
  var query = '';
  var wanted = null;

  // ── Tools above the list ──
  var seg = el('div', 'seg');
  seg.setAttribute('role', 'group');
  seg.setAttribute('aria-label', 'Which models to list');
  [['all', 'All'], ['virtual', 'Virtual'], ['own', 'Your machines']].forEach(function(f) {
    var b = MR.button(f[1], 'seg-btn', function() { filter = f[0]; render(); });
    b.__v = f[0];
    seg.appendChild(b);
  });
  var search = el('input', 'input search');
  search.type = 'search';
  search.placeholder = 'Find a model';
  search.setAttribute('aria-label', 'Find a model');
  search.addEventListener('input', function() { query = search.value.trim().toLowerCase(); render(); });
  list.tools.classList.add('toolbar');
  list.tools.appendChild(search);
  list.tools.appendChild(seg);
  groups.tools.appendChild(MR.button('Tie models together', 'btn btn-sm btn-secondary', function() { R.editGroup(null); }));

  // The buttons at the top of the page.
  document.addEventListener('click', function(e) {
    var b = e.target.closest ? e.target.closest('[data-action]') : null;
    if (!b) return;
    var action = b.getAttribute('data-action');
    if (action === 'new-model') { e.preventDefault(); L.modelForm(null); }
  });

  var built = false;
  function build() {
    if (built) return;
    built = true;
    MR.clear(root);
    [notice, list.node, routing.node, groups.node].forEach(function(n) { root.appendChild(n); });
  }

  // ── What can be done to a model ──
  function toggle(v) {
    var spec = L.modelSpec(v);
    spec.enabled = !v.enabled;
    function go() {
      return L.act(function() { return MR.fleet('PUT', L.modelPath(v.model_id), spec); },
        (spec.enabled ? 'Turned on ' : 'Turned off ') + v.model_id + '.', ['models', 'instances']);
    }
    if (spec.enabled) return go();
    return MR.confirm({
      title: 'Turn off ' + v.model_id + '?',
      body: 'Requests for it are refused, and any machine rented for it is given back. Its settings are kept.',
      confirm: 'Turn off', danger: true
    }).then(function(sure) { return sure ? go() : false; });
  }
  function remove(v) {
    MR.confirm({
      title: 'Delete ' + v.model_id + '?',
      body: 'Requests for this model will fail, and any machine rented for it is ended. This cannot be undone.',
      confirm: 'Delete model', danger: true
    }).then(function(sure) {
      if (sure) L.act(function() { return MR.fleet('DELETE', L.modelPath(v.model_id)); }, 'Deleted ' + v.model_id + '.', ['models', 'instances']);
    });
  }
  function menu(m) {
    return MR.kebab('Actions for ' + m.id, function() {
      var items = [];
      if (m.virtual) {
        items.push({ label: 'Edit…', onClick: function() { L.modelForm(m.virtual); } });
        items.push({ label: m.virtual.enabled ? 'Turn off' : 'Turn on', onClick: function() { toggle(m.virtual); } });
      }
      items.push({ label: 'Routing…', onClick: function() { R.editPolicy(m.id); } });
      items.push({ label: 'Copy model ID', onClick: function() { MR.copy(m.id, 'Copied the model ID'); } });
      if (m.virtual) {
        items.push({ sep: true });
        items.push({ label: 'Delete', danger: true, onClick: function() { remove(m.virtual); } });
      }
      return items;
    });
  }

  function fact(label, value) {
    var box = el('div', 'fact');
    box.appendChild(el('dt', null, label));
    var dd = el('dd');
    [].concat(value).forEach(function(v) {
      if (v instanceof Node) dd.appendChild(v); else dd.appendChild(document.createTextNode(String(v)));
    });
    box.appendChild(dd);
    return box;
  }
  function pct(part, whole) { return whole > 0 ? Math.round((part / whole) * 100) + '%' : '—'; }
  function compact(n) {
    n = Number(n) || 0;
    if (n >= 1e9) return (n / 1e9).toFixed(1) + 'B';
    if (n >= 1e6) return (n / 1e6).toFixed(1) + 'M';
    if (n >= 1e4) return (n / 1e3).toFixed(1) + 'K';
    return n.toLocaleString('en-US');
  }

  function machinesTable(m) {
    var rentedBy = {};
    L.liveInstances().forEach(function(i) {
      if (i.worker_id) rentedBy[i.worker_id] = i;
      if (i.name) rentedBy['name:' + i.name] = i;
    });
    return L.table([
      { label: 'Machine', lead: true }, { label: 'State' }, { label: 'In use' },
      { label: 'First token', r: true }, { label: 'From cache', r: true }, { label: 'Requests', r: true }
    ], m.workers.map(function(w) {
      var rented = rentedBy[w.worker_id] || rentedBy['name:' + w.worker_name];
      var sub = rented ? [L.gpu(rented), L.cloud(rented.cloud), rented.reported_cuda_version ? 'CUDA ' + rented.reported_cuda_version : '', fmt.rate(rented.hourly_usd)].filter(Boolean).join(' · ') : L.provider(w.provider);
      if (w.native_model_id && w.native_model_id !== m.id && !m.loras.length && !m.aliases.length) sub = (sub ? sub + ' · ' : '') + 'serves it as ' + w.native_model_id;
      var state = w.is_draining ? L.status('warn', 'Draining')
        : (w.consecutive_errors || 0) >= 3 ? L.status('err', 'Failing', w.consecutive_errors + ' requests in a row have failed')
        : w.loaded_state === 'unloaded' ? L.status('off', 'Not loaded', 'The machine loads the model when a request arrives')
        : (Number(w.in_flight) || 0) > 0 ? L.status('busy', 'Serving') : L.status('ok', 'Ready');
      var ctx = w.context_window > 0 ? Math.round(w.context_window / 1024) + 'K context' : '';
      return [
        { main: w.worker_name || w.worker_id, sub: [sub, ctx].filter(Boolean).join(' · ') },
        state,
        L.load(Number(w.in_flight) || 0, Number(w.max_concurrent) || 0),
        L.ms(w.ewma_ttft_ms) || '—',
        pct(w.cached_prompt_tokens_total, w.prompt_tokens_total),
        compact(w.total_dispatches)
      ];
    }));
  }

  function policyFact(m, state) {
    var cfg = (state && state.config) || {};
    var own = cfg.model_overrides && cfg.model_overrides[m.id];
    var policy = (m.live && m.live.effective_policy) || own || cfg.default_policy;
    var from = m.live && m.live.group_name ? 'from the group ' + m.live.group_name : own ? 'its own' : 'the default';
    var change = MR.button('Change', 'link-btn', function() { R.editPolicy(m.id); });
    var box = fact('Routing', [R.label(policy) + ' (' + from + ')', change]);
    box.className += ' wide';
    return box;
  }

  function detail(m, state) {
    var box = el('div', 'mrow-detail');
    var v = m.virtual;
    if (v) {
      var st = v.status || {};
      // Why a blocked model cannot start is already its line in the list.
      if (st.last_error && st.state !== 'blocked') {
        box.appendChild(L.callout(st.state === 'starting' ? '' : 'warn', st.state === 'starting' ? 'The attempt before this one:' : 'The last attempt:', st.last_error));
      }
      (v.warnings || []).forEach(function(w) { box.appendChild(L.callout('warn', null, w)); });
      var c = v.constraints || {}, s = v.scaling || {};
      var facts = el('dl', 'facts');
      var ask = (c.gpu_count || 1) + '× GPU with ' + (c.min_vram_gb || 0) + ' GB or more';
      if (c.min_cuda_version) ask += ' · CUDA ' + c.min_cuda_version + '+';
      if (c.max_hourly_usd) ask += ' · at most ' + fmt.rate(c.max_hourly_usd);
      if ((c.clouds || []).length) ask += ' · ' + c.clouds.map(L.cloud).join(', ') + ' only';
      if ((c.gpu_models || []).length) ask += ' · ' + c.gpu_models.join(', ') + ' only';
      if ((c.regions || []).length) ask += ' · regions ' + c.regions.join(', ');
      var scaling = [
        (s.min_instances || 0) + ' to ' + (s.max_instances || 1) + ' machines',
        fmt.duration(s.idle_timeout_secs) + ' idle timeout'
      ];
      if (s.max_concurrency) scaling.push('limit of ' + s.max_concurrency + ' requests per machine');
      if (s.scale_up_at_concurrency && s.max_instances > 1) scaling.push('scale up at ' + s.scale_up_at_concurrency + ' per machine');
      if (s.scale_up_sustain_secs && s.max_instances > 1) scaling.push('sustain for ' + fmt.duration(s.scale_up_sustain_secs));
      if (s.boot_hedge_after_secs > 0) scaling.push('boot hedge after ' + fmt.duration(s.boot_hedge_after_secs));
      facts.appendChild(fact('Served by', L.runtime(v.runtime) + (v.source ? ' · ' + v.source : '')));
      facts.appendChild(fact('Rents', ask));
      facts.appendChild(fact('Scaling', scaling.join(' · ')));
      if (st.scale_up) {
        var up = st.scale_up;
        var demand = up.demand + ' of ' + up.required_demand + ' requests needed. ';
        if (up.eligible) demand += 'Demand qualifies for another machine.';
        else if (up.eligible_at) demand += 'If demand holds, another machine qualifies at ' + fmt.clock(up.eligible_at) + '.';
        else demand += 'Below the threshold.';
        facts.appendChild(fact('Scale-up', demand));
      }
      if (st.scale_down && !m.queued) {
        var down = st.scale_down;
        var keep = Math.max(down.keep_ready, st.instances_ready - down.eligible);
        var review = down.eligible
          ? 'The agent can release ' + fmt.plural(down.eligible, 'machine') + ' and keep ' + keep + ' ready.'
          : 'The agent is waiting for the idle timeout.';
        if (down.next_at) review += ' If demand stays low, ' + (down.eligible ? 'another' : 'one') + ' qualifies at ' + fmt.clock(down.next_at) + '.';
        facts.appendChild(fact('Scale-down', review));
      }
      facts.appendChild(fact('Last request', st.last_request_at ? fmt.ago(st.last_request_at) : 'never'));
      if (m.aliases.length) {
        var aliasFact = fact('Additional model IDs', L.chips(m.aliases, 24));
        aliasFact.className += ' wide';
        facts.appendChild(aliasFact);
      }
      facts.appendChild(policyFact(m, state));
      box.appendChild(facts);
      if (m.loras.length) {
        var extraLive = {};
        (m.liveExtra || []).forEach(function(lm) {
          var disp = ((lm && lm.workers) || []).reduce(function(t, w) { return t + (Number(w.total_dispatches) || 0); }, 0);
          extraLive[lm.model_id] = disp;
        });
        var loraWrap = el('div');
        loraWrap.appendChild(el('div', 'subhead', 'LoRA adapters (' + m.loras.length + ')'));
        var loraBox = el('div', 'inset rows');
        m.loras.forEach(function(pair) {
          var name = pair[0], src = pair[1];
          var r = el('div', 'row');
          var rMain = el('div', 'row-main');
          var rTitle = el('div', 'row-title');
          rTitle.appendChild(el('span', 'mono', name));
          if (extraLive[name] > 0) rTitle.appendChild(L.tag(compact(extraLive[name]) + ' reqs', ''));
          rMain.appendChild(rTitle);
          rMain.appendChild(el('div', 'row-sub mono', src));
          r.appendChild(rMain);
          var rSide = el('div', 'row-side');
          rSide.appendChild(MR.button('Copy ID', 'btn btn-sm btn-ghost', function() { MR.copy(name, 'Copied ' + name); }));
          r.appendChild(rSide);
          loraBox.appendChild(r);
        });
        loraWrap.appendChild(loraBox);
        box.appendChild(loraWrap);
      }
      if (m.leases.length) {
        var leaseWrap = el('div');
        leaseWrap.appendChild(el('div', 'subhead', 'Active warm leases'));
        var leaseBox = el('div', 'inset rows');
        m.leases.forEach(function(l) {
          var lr = el('div', 'row');
          var lMain = el('div', 'row-main');
          var lTitle = el('div', 'row-title');
          lTitle.appendChild(el('span', 'mono', l.lease_id));
          lTitle.appendChild(L.tag('≥' + (l.min_instances || 1) + ' warm', 'ok'));
          lTitle.appendChild(L.tag(fmt.duration(L.leaseRemaining(l)) + ' left', ''));
          lMain.appendChild(lTitle);
          var lSub = [
            l.reason || '',
            l.expires_at ? 'expires ' + fmt.clock(l.expires_at) : ''
          ].filter(Boolean).join(' · ');
          if (lSub) lMain.appendChild(el('div', 'row-sub', lSub));
          lr.appendChild(lMain);
          var lSide = el('div', 'row-side');
          lSide.appendChild(MR.button('Release', 'btn btn-sm btn-quiet-danger', function() { L.releaseLease(l); }));
          lr.appendChild(lSide);
          leaseBox.appendChild(lr);
        });
        leaseWrap.appendChild(leaseBox);
        box.appendChild(leaseWrap);
      }
    } else {
      var only = el('dl', 'facts');
      only.appendChild(policyFact(m, state));
      if (m.live && m.live.is_unified_pool) only.appendChild(fact('Pool', 'Several models served under this one ID' + (m.live.group_name ? ', by the group ' + m.live.group_name : '')));
      box.appendChild(only);
    }
    if (m.workers.length) {
      var wrap = el('div');
      wrap.appendChild(el('div', 'subhead', v ? 'Rented machines serving it' : 'Machines serving it'));
      var inset = el('div', 'inset');
      inset.appendChild(machinesTable(m));
      wrap.appendChild(inset);
      box.appendChild(wrap);
    }
    if (v && v.command) {
      var cmd = L.fold('The command its server is started with', null, false, true);
      cmd.body.appendChild(el('pre', 'code-block', v.command));
      box.appendChild(cmd.node);
    }
    var actions = el('div', 'btn-row');
    if (v) {
      actions.appendChild(MR.button('Edit', 'btn btn-sm btn-secondary', function() { L.modelForm(v); }));
      actions.appendChild(MR.button(v.enabled ? 'Turn off' : 'Turn on', 'btn btn-sm btn-secondary', function() { toggle(v); }));
    }
    actions.appendChild(MR.button('Copy model ID', 'btn btn-sm btn-ghost', function() { MR.copy(m.id, 'Copied the model ID'); }));
    if (v) {
      actions.appendChild(el('span', 'spacer'));
      actions.appendChild(MR.button('Delete', 'btn btn-sm btn-quiet-danger', function() { remove(v); }));
    }
    box.appendChild(actions);
    return box;
  }

  function row(m, state) {
    var node = el('div', 'mrow' + (open[m.id] ? ' is-open' : ''));
    node.id = encodeURIComponent('m-' + m.id);
    var head = el('div', 'mrow-head');
    var toggleBtn = el('button', 'mrow-toggle');
    toggleBtn.type = 'button';
    toggleBtn.setAttribute('aria-expanded', open[m.id] ? 'true' : 'false');
    toggleBtn.appendChild(MR.icon('chevron'));
    var main = el('div', 'row-main');
    var title = el('div', 'row-title');
    title.appendChild(el('span', 'mono', m.id));
    // On a phone the ID has the line to itself, and what the model is and
    // how it is doing follow on the next.
    var meta = el('div', 'mrow-meta phone-only');
    meta.appendChild(L.status(m.tone, m.state));
    [
      m.kind ? L.tag(m.kind, m.virtual ? 'accent' : '') : null,
      m.virtual ? L.tag(L.runtime(m.virtual.runtime)) : null,
      m.loras.length ? L.tag(fmt.plural(m.loras.length, 'LoRA'), 'cyan', m.loras.map(function(p) { return p[0]; }).join(', ')) : null,
      m.aliases.length ? L.tag('+' + fmt.plural(m.aliases.length, 'alias', 'aliases'), '', m.aliases.join(', ')) : null,
      m.leases.length ? L.tag('Warm lease', 'ok', m.leases.map(function(l) { return l.lease_id + ' · ' + fmt.duration(L.leaseRemaining(l)) + ' left'; }).join('\n')) : null
    ].forEach(function(tag) {
      if (!tag) return;
      meta.appendChild(tag.cloneNode(true));
      tag.className += ' phone-hide';
      title.appendChild(tag);
    });
    main.appendChild(title);
    main.appendChild(meta);
    main.appendChild(el('div', 'row-sub', m.summary));
    toggleBtn.appendChild(main);
    var side = L.status(m.tone, m.state);
    side.className += ' phone-hide';
    toggleBtn.appendChild(side);
    toggleBtn.addEventListener('click', function() {
      open[m.id] = !open[m.id];
      render();
    });
    head.appendChild(toggleBtn);
    head.appendChild(menu(m));
    node.appendChild(head);
    if (open[m.id]) node.appendChild(detail(m, state));
    return node;
  }

  // ── Routing ──
  function routingBody(state) {
    var t = state.telemetry || {};
    var total = Number(t.total_routed) || 0;
    var hits = (Number(t.prefix_hits) || 0) + (Number(t.session_hits) || 0);
    var spills = Number(t.concurrent_spillovers) || 0;
    var matched = (Number(t.prefix_hits) || 0) + spills + (Number(t.warm_busy_stickies) || 0);
    var bytes = matched > 0 ? Math.round((Number(t.total_matched_prefix_bytes) || 0) / matched) : 0;
    var prompt = Number(t.verified_prompt_tokens) || 0;
    var cached = Number(t.verified_cached_prompt_tokens) || 0;
    var size = bytes >= 1048576 ? (bytes / 1048576).toFixed(1) + ' MB' : bytes >= 1024 ? (bytes / 1024).toFixed(1) + ' KB' : bytes ? bytes + ' B' : '—';
    var stats = el('div', 'stats mini');
    [
      { label: 'Prompt tokens read from cache', value: prompt ? pct(cached, prompt) : '—',
        sub: prompt ? compact(cached) + ' of ' + compact(prompt) + ' tokens' : 'no usage reported yet' },
      { label: 'Requests sent to a warm machine', value: total ? pct(hits, total) : '—',
        sub: total ? hits.toLocaleString('en-US') + ' of ' + total.toLocaleString('en-US') + ' requests' : 'no requests yet' },
      { label: 'Prompt reused on a warm machine', value: size, sub: bytes ? 'about ' + compact(Math.round(bytes / 4)) + ' tokens a request' : 'when a request finds one' },
      { label: 'Bursts spread to idle machines', value: spills.toLocaleString('en-US'), sub: 'parallel requests sent elsewhere' }
    ].forEach(function(s) { stats.appendChild(L.stat(s)); });

    var rows = el('div', 'rows');
    var def = el('div', 'row');
    var defMain = el('div', 'row-main');
    defMain.appendChild(el('div', 'row-title', 'Default policy'));
    defMain.appendChild(el('div', 'row-sub', R.label(state.config.default_policy) + '. Used by every model without a policy of its own.'));
    def.appendChild(defMain);
    var defSide = el('div', 'row-side');
    defSide.appendChild(MR.button('Change', 'btn btn-sm btn-secondary', function() { R.editPolicy(null); }));
    def.appendChild(defSide);
    rows.appendChild(def);

    var dbg = el('div', 'row');
    var dbgMain = el('div', 'row-main');
    dbgMain.appendChild(el('div', 'row-title', 'Say which machine served a request'));
    dbgMain.appendChild(el('div', 'row-sub', 'Adds X-ModelRelay-* headers to responses: the machine, and why it was chosen.'));
    dbg.appendChild(dbgMain);
    var sw = el('label', 'switch');
    var input = el('input');
    input.type = 'checkbox';
    input.setAttribute('role', 'switch');
    input.setAttribute('aria-label', 'Say which machine served a request');
    input.checked = !!state.config.expose_debug_headers;
    input.addEventListener('change', function() {
      R.setDebugHeaders(input.checked).then(function(ok) { if (!ok) input.checked = !input.checked; });
    });
    sw.appendChild(input);
    sw.appendChild(el('span', 'switch-track'));
    var dbgSide = el('div', 'row-side');
    dbgSide.appendChild(sw);
    dbg.appendChild(dbgSide);
    rows.appendChild(dbg);
    return [stats, rows];
  }

  function groupRows(state) {
    var all = (state.config && state.config.groups) || [];
    if (!all.length) {
      return L.empty(null, 'No groups. Tie models together to give several one routing policy, or to serve differently named models on different machines under one ID.');
    }
    var rows = el('div', 'rows');
    all.forEach(function(g) {
      var node = el('div', 'row');
      var main = el('div', 'row-main');
      var title = el('div', 'row-title');
      title.appendChild(el('span', null, g.name || 'Unnamed'));
      title.appendChild(g.mode === 'unified_pool' ? L.tag('Served as ' + (g.pool_model_id || g.name), 'accent') : L.tag('One policy'));
      main.appendChild(title);
      var members = (g.targets || []).map(function(t) { return t.worker_name ? t.model_id + ' on ' + t.worker_name : t.model_id; });
      main.appendChild(el('div', 'row-sub mono', members.join(', ') || 'no models'));
      main.appendChild(el('div', 'row-sub', R.label(g.policy)));
      node.appendChild(main);
      var side = el('div', 'row-side');
      side.appendChild(MR.kebab('Actions for ' + (g.name || 'the group'), function() {
        return [
          { label: 'Edit…', onClick: function() { R.editGroup(g); } },
          { sep: true },
          { label: 'Delete', danger: true, onClick: function() { R.deleteGroup(g); } }
        ];
      }));
      node.appendChild(side);
      rows.appendChild(node);
    });
    return rows;
  }

  // A link from elsewhere to one model opens it.
  function wantFromHash() {
    var hash = (location.hash || '').replace(/^#/, '');
    // "#new" opens the form for a new virtual model, then leaves the address
    // as the page's own so that a reload does not open it again.
    if (hash === 'new' && MR.view() === 'models') {
      try { history.replaceState(history.state, '', location.pathname); } catch (_) {}
      L.modelForm(null);
      return;
    }
    if (hash.indexOf('m-') !== 0) return;
    try { wanted = decodeURIComponent(hash).slice(2); } catch (_) { wanted = null; }
  }
  window.addEventListener('mr:view', function(e) { if (e.detail && e.detail.view === 'models') wantFromHash(); });
  wantFromHash();

  function render() {
    build();
    var state = MR.data('routing');
    var fleet = L.fleetProblem();
    var all = L.allModels();
    var settings = MR.data('settings');
    var beat = L.beat();

    L.draw(notice, [fleet, settings && settings.enabled, L.virtualModels().length > 0], function() {
      var out = [];
      if (fleet && !fleet.missing && L.virtualModels().length) out.push(L.callout('warn', 'Nothing will be rented yet.', fleet.text));
      if (settings && settings.enabled === false && L.virtualModels().length) {
        out.push(L.callout('warn', 'Renting is turned off.', 'Requests for virtual models are refused until it is turned on again.',
          L.link(MR.cfg.views.spend ? MR.cfg.views.spend.path : '#', 'Spend', 'btn btn-sm btn-secondary')));
      }
      return out;
    });

    if (wanted) {
      var found = all.filter(function(m) {
        return m.id === wanted || m.aliases.indexOf(wanted) >= 0 || m.loras.some(function(p) { return p[0] === wanted; });
      })[0];
      if (found) {
        wanted = found.id;
        open[found.id] = true;
        filter = 'all';
        query = '';
        search.value = '';
      }
    }
    var shown = all.filter(function(m) {
      if (filter === 'virtual' && !m.virtual) return false;
      if (filter === 'own' && m.virtual) return false;
      if (!query) return true;
      if (m.id.toLowerCase().indexOf(query) >= 0) return true;
      if (m.aliases.some(function(a) { return a.toLowerCase().indexOf(query) >= 0; })) return true;
      return m.loras.some(function(p) {
        return p[0].toLowerCase().indexOf(query) >= 0 || p[1].toLowerCase().indexOf(query) >= 0;
      });
    });
    Array.prototype.forEach.call(seg.children, function(b) { b.setAttribute('aria-pressed', b.__v === filter ? 'true' : 'false'); });
    var mixed = all.some(function(m) { return m.virtual; }) && all.some(function(m) { return !m.virtual; });
    seg.hidden = !mixed;
    var totalServed = all.reduce(function(n, m) { return n + 1 + m.loras.length + m.aliases.length; }, 0);
    search.hidden = totalServed < 8 && !query;
    list.count(all.length);

    var loaded = MR.loaded('routing') || MR.loaded('models');
    var key = [shown.map(function(m) { return [m.id, m.tone, m.state, m.summary, m.loras.length, m.aliases.length, m.leases.length, !!open[m.id]]; }), filter, query, loaded,
      // What an open model shows changes more often than its line.
      shown.filter(function(m) { return open[m.id]; }).map(function(m) { return [m.virtual, m.workers, m.liveExtra, m.leases, L.liveInstances().length]; }),
      state && state.config, beat];
    L.draw(list.body, key, function() {
      if (!loaded) return L.skeleton();
      if (!all.length) {
        return L.empty('No models yet',
          'A model appears here when a machine that serves it connects. A virtual model needs no machine of yours: the relay rents a GPU for it when a request arrives and gives it back when it is idle.',
          [L.link('/setup', 'Connect a machine', 'btn btn-sm btn-secondary'),
            fleet && fleet.missing ? null : MR.button('New virtual model', 'btn btn-sm', function() { L.modelForm(null); })].filter(Boolean));
      }
      if (!shown.length) return L.empty(null, query ? 'No model matches “' + query + '”.' : 'None of that kind.');
      var rows = el('div', 'rows');
      shown.forEach(function(m) { rows.appendChild(row(m, state)); });
      return rows;
    });
    if (wanted && open[wanted]) {
      var target = document.getElementById(encodeURIComponent('m-' + wanted));
      wanted = null;
      if (target) target.scrollIntoView({ block: 'center' });
    }

    // Routing is about models: with none, and no group set up, there is
    // nothing for these panels to say.
    var cfgNow = (state && state.config) || {};
    var bare = loaded && !all.length && !(cfgNow.groups || []).length &&
      !Object.keys(cfgNow.model_overrides || {}).length;
    routing.node.hidden = bare;
    groups.node.hidden = bare;

    L.draw(routing.body, [state && state.telemetry, state && state.config && state.config.default_policy,
      state && state.config && state.config.expose_debug_headers, !!state, !!MR.failure('routing')], function() {
      if (!state || !state.config) return MR.failure('routing') ? L.empty(null, 'Could not load routing just now.') : L.skeleton();
      return routingBody(state);
    });
    var count = state && state.config ? (state.config.groups || []).length : 0;
    groups.count(count);
    L.draw(groups.body, [state && state.config && state.config.groups, !!state], function() {
      if (!state || !state.config) return L.skeleton();
      return groupRows(state);
    });
  }

  MR.page('models', { needs: ['routing', 'models', 'stats', 'instances', 'settings', 'leases'], render: render });
})();
