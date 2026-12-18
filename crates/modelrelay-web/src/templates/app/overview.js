// Overview: what needs attention, what is running, and what it is costing.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  // An account that may not use the relay yet has nothing to show here.
  if (!MR || !L || !MR.cfg.views || !MR.cfg.views.models) return;
  var root = L.mount('overview');
  if (!root) return;
  var el = MR.el, fmt = MR.fmt;
  var paths = {};
  Object.keys(MR.cfg.views).forEach(function(id) { paths[id] = MR.cfg.views[id].path; });

  var attn = el('div', 'attn-slot');
  var start = el('div', 'start-slot');
  var stats = el('div', 'stats');
  var models = L.panel({ title: 'Models', link: [paths.models, 'All models'] });
  var machines = L.panel({ title: 'Your machines', link: [paths.machines, 'All machines'] });
  var spend = L.panel({ title: 'Spend', link: [paths.spend, 'Details'], flush: false });
  var rented = L.panel({ title: 'Rented now', link: [paths.machines, 'All rentals'] });
  var activity = L.panel({ title: 'Activity', link: [paths.machines + '#activity', 'All activity'] });
  var grid = el('div', 'grid-2');
  var left = el('div', 'stack');
  var right = el('div', 'stack');
  left.appendChild(models.node);
  left.appendChild(machines.node);
  var renting = el('div', 'rent-slot');
  right.appendChild(renting);
  right.appendChild(spend.node);
  right.appendChild(rented.node);
  right.appendChild(activity.node);
  grid.appendChild(left);
  grid.appendChild(right);
  var built = false;
  function build() {
    if (built) return;
    built = true;
    MR.clear(root);
    [attn, start, stats, grid].forEach(function(node) { root.appendChild(node); });
  }

  // ── What needs attention ──
  function problems(ctx) {
    var out = [];
    var virtual = L.virtualModels();
    if (ctx.fleet && !ctx.fleet.missing && virtual.length) {
      out.push({ tone: 'warn', strong: 'Nothing will be rented.', text: ctx.fleet.text, href: paths.models, go: 'Models' });
    }
    if (ctx.settings && ctx.settings.enabled === false && virtual.length) {
      out.push({ tone: 'warn', strong: 'Renting is turned off.', text: 'Requests for virtual models are refused until it is turned on again.', href: paths.spend, go: 'Spend' });
    }
    if (ctx.settings && ctx.settings.orchestrator_mode === 'agentic' && ctx.agentStatus && !ctx.agentStatus.connected && !ctx.agentStatus.hosted_agent_online && paths.orchestrator) {
      out.push({ tone: 'warn', strong: 'Agentic orchestrator daemon is offline.', text: 'Deterministic scaling is paused until modelrelay-agent connects or mode is switched back.', href: paths.orchestrator, go: 'Orchestrator' });
    }
    virtual.forEach(function(v) {
      var st = v.status || {};
      if (st.state === 'blocked') {
        out.push({ tone: 'err', strong: v.model_id + ' cannot start.', text: st.last_error || 'No machine can be rented for it.', href: paths.models, go: 'Models' });
      } else if (st.queued_requests > 0 && st.waiting_for_slot) {
        out.push({ tone: 'warn', strong: fmt.plural(st.queued_requests, 'request') + ' for ' + v.model_id + ' cannot get a machine.', text: 'The account is at its limit of rented machines.', href: paths.spend, go: 'Limits' });
      }
    });
    var creds = ctx.creds || [];
    creds.forEach(function(c) {
      if (c.configured && c.enabled && c.last_check && !c.last_check.ok) {
        // A check fails when the cloud refuses the key, and also when the cloud
        // does not answer: the message says which.
        out.push({ tone: 'err', strong: c.title + '’s key is not working.', text: L.sentence(c.last_check.message), href: paths.clouds, go: 'GPU Clouds' });
      }
    });
    var working = creds.filter(function(c) { return c.provider !== 'huggingface' && c.configured && c.enabled; });
    if (ctx.creds && !working.length && virtual.length) {
      out.push({ tone: 'warn', strong: 'No GPU cloud key is stored.', text: 'Virtual models have nowhere to rent a machine from.', href: paths.clouds, go: 'GPU Clouds' });
    }
    if (ctx.settings && ctx.spend) {
      var budget = Number(ctx.settings.daily_budget_usd) || 0;
      var today = Number(ctx.spend.today_usd) || 0;
      if (budget > 0 && today >= budget) {
        out.push({ tone: 'err', strong: 'Today’s budget is spent.', text: fmt.money(today) + ' of ' + fmt.money(budget) + '. Nothing new is rented until midnight UTC.', href: paths.spend, go: 'Spend' });
      } else if (budget > 0 && today >= budget * 0.8) {
        out.push({ tone: 'warn', strong: 'Today’s budget is nearly spent.', text: fmt.money(today) + ' of ' + fmt.money(budget) + '.', href: paths.spend, go: 'Spend' });
      }
      var cap = Number(ctx.settings.max_hourly_usd) || 0;
      var burn = Number(ctx.spend.current_hourly_usd) || 0;
      if (cap > 0 && burn >= cap * 0.9) {
        out.push({ tone: 'warn', strong: 'Renting is at its hourly limit.', text: fmt.rate(burn) + ' of ' + fmt.rate(cap) + '. Another machine may not be rented.', href: paths.spend, go: 'Limits' });
      }
    }
    var hour = fmt.now() - 3600;
    var failed = L.endedInstances().filter(function(i) { return i.failed && (i.ended_at || 0) >= hour; });
    if (failed.length >= 2) {
      out.push({ tone: 'warn', strong: failed.length + ' rented machines failed in the last hour.', text: failed[0].end_reason ? 'The latest: ' + failed[0].end_reason + '.' : '', href: paths.machines, go: 'Machines' });
    }
    ((ctx.routing && ctx.routing.live_models) || []).forEach(function(m) {
      (m.workers || []).forEach(function(w) {
        if ((w.consecutive_errors || 0) >= 3) {
          out.push({ tone: 'warn', strong: (w.worker_name || 'A machine') + ' keeps failing ' + m.model_id + '.', text: w.consecutive_errors + ' requests in a row.', href: paths.machines, go: 'Machines' });
        }
      });
    });
    return out;
  }
  function drawProblems(list) {
    if (!list.length) return null;
    var panel = el('section', 'panel attn');
    var rows = el('div', 'rows');
    list.forEach(function(p) {
      var row = L.link(p.href, null, 'row attn-row ' + p.tone);
      var mark = el('span', 'attn-mark');
      mark.appendChild(MR.icon(p.tone === 'err' ? 'alert' : 'warn'));
      row.appendChild(mark);
      var main = el('div', 'row-main');
      var text = el('div', 'attn-text');
      text.appendChild(el('strong', null, p.strong + ' '));
      text.appendChild(document.createTextNode(p.text || ''));
      main.appendChild(text);
      row.appendChild(main);
      row.appendChild(el('span', 'attn-go', p.go + ' →'));
      rows.appendChild(row);
    });
    panel.appendChild(rows);
    return panel;
  }

  // ── Starting out ──
  function drawStart() {
    var keys = Number(root.getAttribute('data-keys')) || 0;
    var panel = el('section', 'panel start');
    var head = el('div', 'start-head');
    head.appendChild(el('h2', 'start-title', 'Three steps to your first request'));
    head.appendChild(el('p', 'start-sub', 'ModelRelay gives your models one address. They can run on machines of your own, or on GPUs it rents only while there are requests.'));
    panel.appendChild(head);
    var steps = el('ol', 'steps');
    function step(done, title, text, actions) {
      var li = el('li', 'step' + (done ? ' done' : ''));
      var mark = el('span', 'step-mark');
      if (done) mark.appendChild(MR.icon('check'));
      li.appendChild(mark);
      var body = el('div', 'step-body');
      body.appendChild(el('div', 'step-title', title));
      body.appendChild(el('p', null, text));
      var row = el('div', 'step-actions');
      actions.forEach(function(a) { row.appendChild(a); });
      body.appendChild(row);
      li.appendChild(body);
      steps.appendChild(li);
    }
    step(keys > 0, 'Make an API key',
      'One key connects your machines and authenticates the clients that call your models.',
      [L.link(paths.keys, keys > 0 ? 'View keys' : 'Create a key', keys > 0 ? 'btn btn-sm btn-secondary' : 'btn btn-sm')]);
    step(false, 'Give it something to run on',
      'Connect a machine that runs LM Studio, Ollama, llama.cpp or vLLM. Or store a GPU cloud key and register a virtual model: a GPU is rented when a request arrives and given back when it is idle.',
      [L.link('/setup', 'Connect a machine', 'btn btn-sm' + (keys > 0 ? '' : ' btn-secondary')),
        paths.clouds ? L.link(paths.clouds, 'Rent GPUs on demand', 'btn btn-sm btn-secondary') : null].filter(Boolean));
    step(false, 'Call it',
      'Point any OpenAI or Anthropic client at the relay and use a model’s ID.',
      [L.link(paths.keys + '#connect', 'Show me how', 'btn btn-sm btn-secondary')]);
    panel.appendChild(steps);
    return panel;
  }

  // Shown in place of the renting panels to an account that has never rented:
  // what a virtual model is, and the next thing to do about one.
  function drawRenting(hasCloud) {
    var panel = el('section', 'panel rent-intro');
    panel.appendChild(el('h2', 'start-title', 'Rent GPUs only while they are used'));
    panel.appendChild(el('p', 'start-sub', 'A virtual model has no machine of its own. When a request for it arrives, the relay rents a GPU from your cloud account, starts the model there, and gives the machine back once it is idle. The cloud bills you for the time it ran.'));
    var row = el('div', 'step-actions');
    if (hasCloud) {
      row.appendChild(L.link(paths.models + '#new', 'New virtual model', 'btn btn-sm'));
    } else {
      row.appendChild(L.link(paths.clouds, 'Connect a GPU cloud', 'btn btn-sm'));
      row.appendChild(L.link(paths.models + '#new', 'New virtual model', 'btn btn-sm btn-secondary'));
    }
    var docs = el('a', 'btn btn-sm btn-ghost', 'How it works');
    docs.href = '/docs/virtual-models';
    docs.target = '_blank';
    docs.rel = 'noopener';
    row.appendChild(docs);
    panel.appendChild(row);
    return panel;
  }

  function split(text, at) {
    var i = text.indexOf(at);
    return i < 0 ? [text, ''] : [text.slice(0, i), text.slice(i)];
  }

  function render() {
    build();
    var workers = MR.data('workers');
    var routing = MR.data('routing');
    var st = MR.data('stats');
    var sp = MR.data('spend');
    var settings = MR.data('settings');
    var events = MR.data('events');
    var fleet = L.fleetProblem();
    var noFleet = !!(fleet && fleet.missing);
    var live = L.liveInstances();
    var isRented = L.rentedWorkers();
    var ws = workers || [];
    var own = ws.filter(function(w) { return !isRented(w); });
    var all = L.allModels();
    var beat = L.beat();

    L.draw(attn, [problems({ fleet: fleet, settings: settings, spend: sp, creds: MR.data('creds'), routing: routing, agentStatus: MR.data('agentStatus') })], function() {
      return drawProblems(problems({ fleet: fleet, settings: settings, spend: sp, creds: MR.data('creds'), routing: routing, agentStatus: MR.data('agentStatus') }));
    });

    // Nothing connected and nothing registered: say how to begin instead of
    // showing a page of zeros.
    var blank = MR.loaded('workers') && MR.loaded('models') && MR.loaded('routing') && !ws.length && !all.length && !live.length;
    stats.hidden = blank;
    grid.hidden = blank;
    // The first steps offer the same thing as the button in the heading.
    var headAction = document.querySelector('.view[data-view="overview"] .page-actions');
    if (headAction) headAction.hidden = blank;
    L.draw(start, [blank, root.getAttribute('data-keys')], function() { return blank ? drawStart() : null; });
    if (blank) return;

    // ── Figures ──
    var used = 0, cap = 0;
    ws.forEach(function(w) { used += Number(w.in_flight_count) || 0; cap += Number(w.max_concurrent) || 0; });
    var pct = cap > 0 ? Math.round((used / cap) * 100) : 0;
    var queued = 0;
    Object.keys((st && st.queue_depth) || {}).forEach(function(k) { queued += Number(st.queue_depth[k]) || 0; });
    var waiting = 0;
    L.virtualModels().forEach(function(v) { waiting += (v.status && v.status.queued_requests) || 0; });
    queued = Math.max(queued, waiting);
    var tiles = [
      { label: 'Machines online', value: workers ? String(ws.length) : '—', href: paths.machines,
        sub: !workers ? '' : !ws.length ? 'none connected' : own.length + ' yours' + (ws.length > own.length ? ' · ' + (ws.length - own.length) + ' rented' : '') },
      { label: 'In use', value: workers ? used + ' / ' + cap : '—', unit: workers ? 'slots' : '', href: paths.machines,
        meter: workers ? pct : null, tone: pct >= 100 ? 'warn' : null, sub: !workers ? '' : cap ? pct + '% busy' : 'no capacity yet' },
      { label: 'Queued', value: st ? String(queued) : '—', href: paths.models,
        sub: !st ? '' : queued ? (waiting >= queued ? 'waiting for a machine to start' : 'waiting for a free slot') : 'nothing waiting' }
    ];
    // Machines of your own and nothing ever rented: the renting figures and
    // panels would be zeros and three boxes of nothing.
    var unused = !noFleet && MR.loaded('spend') && MR.loaded('instances') && MR.loaded('events') && MR.loaded('models')
      && !L.virtualModels().length && !live.length && !(sp && sp.total_usd > 0) && !(events && events.length);
    if (!noFleet && !unused) {
      var burn = sp ? split(fmt.rate(sp.current_hourly_usd), '/') : ['—', ''];
      var standby = live.filter(function(i) { return i.state === 'standby'; }).length;
      var starting = live.filter(function(i) { return i.state !== 'ready' && i.state !== 'standby'; }).length;
      var activeLeases = L.activeLeases();
      var rentSub = [fmt.plural(live.length, 'machine')];
      if (starting) rentSub.push(starting + ' starting');
      if (standby) rentSub.push(fmt.plural(standby, 'warm spare'));
      if (activeLeases.length) rentSub.push(fmt.plural(activeLeases.length, 'warm lease'));
      tiles.push({ label: 'Renting now', value: burn[0], unit: burn[1], href: paths.spend,
        sub: !sp ? '' : live.length ? rentSub.join(' · ') : (activeLeases.length ? fmt.plural(activeLeases.length, 'warm lease') + ' warming' : 'nothing rented') });
      var budget = settings ? Number(settings.daily_budget_usd) || 0 : 0;
      var today = sp ? Number(sp.today_usd) || 0 : 0;
      var share = budget > 0 ? (today / budget) * 100 : null;
      tiles.push({ label: 'Spent today', value: sp ? fmt.money(today) : '—', href: paths.spend,
        meter: sp && budget > 0 ? share : null, tone: share >= 100 ? 'err' : share >= 80 ? 'warn' : null,
        sub: !sp ? '' : budget > 0 ? 'of ' + fmt.money(budget) + ' daily budget' : '7 days ' + fmt.money(sp.last_7d_usd) });
    }
    L.draw(stats, tiles, function() { return tiles.map(L.stat); });

    // ── Models ──
    models.count(all.length);
    L.draw(models.body, [all.map(function(m) { return [m.id, m.tone, m.state, m.summary, m.kind, m.loras.length, m.leases.length]; }), MR.loaded('routing'), MR.loaded('models')], function() {
      if (!MR.loaded('routing') && !MR.loaded('models')) return L.skeleton();
      if (!all.length) {
        return L.empty('No models yet', 'A model appears here when a machine that serves it connects, or when you register a virtual model.',
          [L.link(paths.models, 'Go to Models', 'btn btn-sm btn-secondary')]);
      }
      var rows = el('div', 'rows');
      all.slice(0, 8).forEach(function(m) {
        var row = L.link(paths.models + '#' + encodeURIComponent('m-' + m.id), null, 'row');
        var main = el('div', 'row-main');
        var title = el('div', 'row-title');
        title.appendChild(el('span', 'mono truncate', m.id));
        if (m.kind) title.appendChild(L.tag(m.kind, m.virtual ? 'accent' : ''));
        if (m.loras.length) title.appendChild(L.tag(fmt.plural(m.loras.length, 'LoRA'), 'cyan'));
        if (m.leases.length) title.appendChild(L.tag('Warm lease', 'ok'));
        main.appendChild(title);
        main.appendChild(el('div', 'row-sub truncate', m.summary));
        row.appendChild(main);
        var side = el('div', 'row-side');
        side.appendChild(L.status(m.tone, m.state));
        row.appendChild(side);
        rows.appendChild(row);
      });
      if (all.length > 8) rows.appendChild(L.link(paths.models, fmt.plural(all.length - 8, 'more model') + ' →', 'row row-more'));
      return rows;
    });

    // ── The account's own machines ──
    machines.count(own.length);
    L.draw(machines.body, [own.map(function(w) { return [w.worker_id, w.worker_name, w.in_flight_count, w.max_concurrent, w.is_draining, w.models]; }), !!workers, !!MR.failure('workers')], function() {
      if (!workers) return MR.failure('workers') ? L.empty(null, 'Could not load the connected machines just now.') : L.skeleton();
      if (!own.length) {
        return L.empty('None of your machines is connected', 'Run ModelRelay Desktop or modelrelay-worker next to LM Studio, Ollama, llama.cpp or vLLM.',
          [L.link('/setup', 'Connect a machine', 'btn btn-sm btn-secondary')]);
      }
      var rows = el('div', 'rows');
      own.slice(0, 6).forEach(function(w) {
        var row = L.link(paths.machines, null, 'row');
        var main = el('div', 'row-main');
        var title = el('div', 'row-title');
        title.appendChild(el('span', 'truncate', w.worker_name || w.worker_id));
        if (w.is_draining) title.appendChild(L.tag('Draining', 'warn'));
        main.appendChild(title);
        var served = (w.models || []).filter(function(m) { return m !== '*'; });
        main.appendChild(el('div', 'row-sub truncate mono', served.length ? served.join(', ') : 'no models reported'));
        row.appendChild(main);
        var side = el('div', 'row-side');
        side.appendChild(L.load(Number(w.in_flight_count) || 0, Number(w.max_concurrent) || 0));
        row.appendChild(side);
        rows.appendChild(row);
      });
      if (own.length > 6) rows.appendChild(L.link(paths.machines, fmt.plural(own.length - 6, 'more machine') + ' →', 'row row-more'));
      return rows;
    });

    // ── Renting ──
    spend.node.hidden = rented.node.hidden = activity.node.hidden = noFleet || unused;
    var creds = MR.data('creds') || [];
    var hasCloud = creds.some(function(c) { return c.provider !== 'huggingface' && c.configured && c.enabled; });
    L.draw(renting, [unused, hasCloud], function() { return unused ? drawRenting(hasCloud) : null; });
    if (noFleet || unused) return;
    L.draw(spend.body, [sp, !!MR.failure('spend')], function() {
      if (!sp) return MR.failure('spend') ? el('p', 'muted', 'Could not load spend just now.') : L.skeleton();
      var box = el('div', 'spend-mini');
      var figure = el('div', 'spend-mini-fig');
      figure.appendChild(el('div', 'stat-label', 'Last 7 days'));
      figure.appendChild(el('div', 'stat-value', fmt.money(sp.last_7d_usd)));
      figure.appendChild(el('div', 'stat-sub', '30 days ' + fmt.money(sp.last_30d_usd)));
      box.appendChild(figure);
      var days = (sp.daily || []).slice(-14);
      if (days.some(function(d) { return d.usd > 0; })) box.appendChild(L.spark(days));
      else box.appendChild(el('div', 'spend-mini-none muted', 'Nothing spent in the last ' + days.length + ' days.'));
      return box;
    });

    rented.count(live.length);
    L.draw(rented.body, [live.map(function(i) { return [i.id, i.model_id, i.last_model_id, i.reassign_to, i.state, i.phase, i.detail, i.in_flight, i.hourly_usd, i.gpu, i.reported_cuda_version, i.outdated, i.repurposes, i.standby_since]; }), L.activeLeases().map(function(l) { return [l.lease_id, l.models]; }), MR.loaded('instances'), beat], function() {
      if (!MR.loaded('instances')) return L.skeleton();
      if (!live.length) return L.empty(null, 'Nothing is rented right now, so nothing is being spent.');
      var rows = el('div', 'rows');
      live.slice(0, 6).forEach(function(i) {
        var state = L.instanceState(i);
        var row = el('button', 'row');
        row.type = 'button';
        row.addEventListener('click', function() { L.instanceDialog(i); });
        var main = el('div', 'row-main');
        var title = el('div', 'row-title');
        title.appendChild(el('span', (i.model_id ? 'mono ' : '') + 'truncate', i.model_id || 'Warm spare'));
        if (i.repurposes > 0) title.appendChild(L.tag('reused ×' + i.repurposes, ''));
        if (i.model_id && L.leasesForModel(i.model_id).length) title.appendChild(L.tag('Warm lease', 'ok'));
        main.appendChild(title);
        main.appendChild(el('div', 'row-sub truncate', i.gpu
          ? [L.gpu(i), L.cloud(i.cloud), i.reported_cuda_version ? 'CUDA ' + i.reported_cuda_version : '', fmt.rate(i.hourly_usd), 'up ' + L.upFor(i)].filter(Boolean).join(' · ')
          : state.sub || 'Looking for a machine'));
        row.appendChild(main);
        var side = el('div', 'row-side');
        side.appendChild(L.status(state.tone, state.text, state.sub));
        row.appendChild(side);
        rows.appendChild(row);
      });
      if (live.length > 6) rows.appendChild(L.link(paths.machines, fmt.plural(live.length - 6, 'more machine') + ' →', 'row row-more'));
      return rows;
    });

    L.draw(activity.body, [(events || []).slice(0, 8).map(function(e) { return e.id; }), MR.loaded('events'), beat], function() {
      if (!MR.loaded('events')) return L.skeleton();
      if (!events || !events.length) return L.empty(null, 'Nothing has happened yet. Rentals, failures and changes to models are listed here.');
      return L.events(events, 6);
    });
  }

  MR.page('overview', {
    needs: ['workers', 'stats', 'routing', 'models', 'instances', 'leases', 'spend', 'settings', 'creds', 'events', 'agentStatus'],
    render: render
  });
})();
