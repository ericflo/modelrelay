// Machines: the account's own that are connected, the ones rented for its
// virtual models, what was rented before, and what happened.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var root = L.mount('machines');
  if (!root) return;
  var el = MR.el, fmt = MR.fmt;

  var notice = el('div');
  var own = L.panel({ title: 'Your machines', sub: 'Connected with one of your API keys. They cost nothing here.' });
  var rented = L.panel({ title: 'Rented now', sub: 'GPUs rented for virtual models. Idle machines can linger briefly in warm standby or be repurposed across models as demand shifts.' });
  var leasesPanel = L.panel({ title: 'Active warm leases', sub: 'Temporary holds that pre-warm virtual models and protect their rented GPUs from idle scale-down or reallocation.' });
  var history = L.panel({ title: 'Rental history' });
  var activity = L.panel({ title: 'Activity' });
  activity.node.id = 'activity';
  var filter = 'all';
  var shown = 10;
  var eventsShown = 25;

  var seg = el('div', 'seg');
  seg.setAttribute('role', 'group');
  seg.setAttribute('aria-label', 'Which rentals to list');
  [['all', 'All'], ['failed', 'Failed']].forEach(function(f) {
    var b = MR.button(f[1], 'seg-btn', function() {
      filter = f[0];
      shown = 10;
      render();
    });
    b.setAttribute('data-filter', f[0]);
    seg.appendChild(b);
  });
  history.tools.appendChild(seg);

  var built = false;
  function build() {
    if (built) return;
    built = true;
    MR.clear(root);
    [notice, own.node, rented.node, leasesPanel.node, history.node, activity.node].forEach(function(n) { root.appendChild(n); });
  }

  function more(label, onClick) {
    var b = MR.button(label, 'row row-more', onClick);
    return b;
  }

  function ownTable(workers, routing) {
    var known = {};
    ((routing && routing.workers) || []).forEach(function(w) { known[w.worker_id] = w; });
    return L.table([
      { label: 'Machine', lead: true },
      { label: 'Status', cls: 'pin' },
      { label: 'In use' },
      { label: 'First token', r: true },
      { label: 'Models', cls: 'clip bare' }
    ], workers.map(function(w) {
      var k = known[w.worker_id] || {};
      var busy = Number(w.in_flight_count) || 0;
      var served = (w.models || []).filter(function(m) { return m !== '*'; });
      return [
        { main: w.worker_name || w.worker_id, sub: L.provider(w.provider || k.provider) },
        w.is_draining ? L.status('warn', 'Draining', 'Finishing what it has; no new requests are sent to it')
          : busy ? L.status('busy', 'Serving') : L.status('ok', 'Ready'),
        L.load(busy, Number(w.max_concurrent) || 0),
        L.ms(k.avg_ttft_ms) || '—',
        served.length ? L.chips(served, 4) : el('span', 'muted', (w.models || []).indexOf('*') >= 0 ? 'any model' : 'none reported')
      ];
    }));
  }

  function rentedTable(list, workers) {
    var byId = {}, byName = {};
    (workers || []).forEach(function(w) { byId[w.worker_id] = w; byName[w.worker_name] = w; });
    return L.table([
      { label: 'Model', lead: true },
      { label: 'Machine' },
      { label: 'State' },
      { label: 'Up', r: true },
      { label: 'Rate', r: true, fold: true },
      { label: 'Cost', r: true },
      { name: 'Actions' }
    ], list.map(function(i) {
      var st = L.instanceState(i);
      var w = byId[i.worker_id] || byName[i.name];
      var state = [L.status(st.tone, st.text)];
      if (st.sub) state.push(el('span', 'cell-sub', st.sub));
      if (w && i.state === 'ready') state = [L.status(st.tone, st.text), L.load(Number(w.in_flight_count) || 0, Number(w.max_concurrent) || 0)];
      var modelSub = [
        i.model_id ? L.runtime(i.runtime) : (i.last_model_id ? 'last: ' + i.last_model_id : 'ready to reuse'),
        i.model_id && L.leasesForModel(i.model_id).length ? 'warm lease' : '',
        i.repurposes ? 'reused ×' + i.repurposes : ''
      ].filter(Boolean).join(' · ');
      return [
        { main: i.model_id || 'Warm spare', sub: modelSub, mono: !!i.model_id },
        i.gpu ? { main: L.gpu(i), sub: [L.cloud(i.cloud), i.region, i.reported_cuda_version ? 'CUDA ' + i.reported_cuda_version : ''].filter(Boolean).join(' · ') } : el('span', 'muted', 'Not rented yet'),
        state,
        L.upFor(i),
        i.hourly_usd ? fmt.rate(i.hourly_usd) : '—',
        L.folded(fmt.money(i.cost_usd), i.hourly_usd ? fmt.rate(i.hourly_usd) : ''),
        L.instanceMenu(i)
      ];
    }));
  }

  function leasesTable(list) {
    return L.table([
      { label: 'Lease', lead: true },
      { label: 'Models', cls: 'clip bare' },
      { label: 'Minimum', r: true },
      { label: 'Expires', r: true },
      { name: 'Actions' }
    ], list.map(function(l) {
      var canonical = l.models || [];
      var requested = (l.requested_models || []).filter(function(id) { return canonical.indexOf(id) < 0; });
      var modelsCell = [canonical.length ? L.chips(canonical, 6) : el('span', 'muted', 'none')];
      if (requested.length) modelsCell.push(el('span', 'cell-sub', 'via ' + requested.join(', ')));
      return [
        { main: l.lease_id, sub: l.reason || '', mono: true },
        modelsCell,
        fmt.plural(l.min_instances || 1, 'machine'),
        { main: fmt.duration(L.leaseRemaining(l)) + ' left', sub: fmt.clock(l.expires_at) },
        MR.button('Release', 'btn btn-sm btn-quiet-danger', function() { L.releaseLease(l); })
      ];
    }));
  }

  function historyTable(list) {
    return L.table([
      { label: 'Model', lead: true },
      { label: 'Machine' },
      { label: 'Ended' },
      { label: 'Ran', r: true },
      { label: 'Rate', r: true, fold: true },
      { label: 'Cost', r: true },
      { name: 'Actions' }
    ], list.map(function(i) {
      var st = L.instanceState(i);
      var ended = [i.failed ? L.status('err', 'Failed') : el('span', 'cell-main', fmt.clock(i.ended_at))];
      ended.push(el('span', 'cell-sub', (i.failed ? fmt.clock(i.ended_at) + (st.sub ? ' · ' : '') : '') + (st.sub || '')));
      var histModel = i.model_id || i.last_model_id || 'Warm spare';
      var histSub = [
        i.model_id ? L.runtime(i.runtime) : 'warm spare',
        i.repurposes ? 'reused ×' + i.repurposes : ''
      ].filter(Boolean).join(' · ');
      return [
        { main: histModel, sub: histSub, mono: !!(i.model_id || i.last_model_id) },
        i.gpu ? { main: L.gpu(i), sub: [L.cloud(i.cloud), i.region, i.reported_cuda_version ? 'CUDA ' + i.reported_cuda_version : ''].filter(Boolean).join(' · ') } : el('span', 'muted', 'Never rented'),
        ended,
        L.upFor(i),
        i.hourly_usd ? fmt.rate(i.hourly_usd) : '—',
        L.folded(fmt.money(i.cost_usd), i.hourly_usd ? fmt.rate(i.hourly_usd) : ''),
        L.instanceMenu(i)
      ];
    }));
  }

  function render() {
    build();
    var workers = MR.data('workers');
    var routing = MR.data('routing');
    var fleet = L.fleetProblem();
    var noFleet = !!(fleet && fleet.missing);
    var isRented = L.rentedWorkers();
    var mine = (workers || []).filter(function(w) { return !isRented(w); });
    var live = L.liveInstances();
    var ended = L.endedInstances();
    var activeLeases = L.activeLeases();
    var events = MR.data('events');
    var beat = L.beat();

    L.draw(notice, [fleet], function() {
      return fleet && fleet.off ? L.callout('warn', 'Nothing will be rented yet.', fleet.text) : null;
    });

    own.count(mine.length);
    L.draw(own.body, [mine, (routing && routing.workers || []).map(function(w) { return [w.worker_id, Math.round((w.avg_ttft_ms || 0) / 10)]; }), !!workers, !!MR.failure('workers')], function() {
      if (!workers) return MR.failure('workers') ? L.empty(null, 'Could not load the connected machines just now.') : L.skeleton();
      if (!mine.length) {
        return L.empty('None of your machines is connected',
          'Run ModelRelay Desktop or modelrelay-worker on a machine with a GPU, next to LM Studio, Ollama, llama.cpp or vLLM. It dials out to the relay, so nothing has to be opened to the internet.',
          [L.link('/setup', 'Connect a machine', 'btn btn-sm')]);
      }
      return ownTable(mine, routing);
    });

    rented.node.hidden = leasesPanel.node.hidden = history.node.hidden = activity.node.hidden = noFleet;
    if (noFleet) return;
    // Before anything has been rented there is no history to show, and a
    // panel that says so twice over is only in the way.
    var all = MR.data('instances') || [];
    leasesPanel.node.hidden = !activeLeases.length;
    history.node.hidden = MR.loaded('instances') && !all.some(function(i) { return !L.isLive(i); });
    activity.node.hidden = MR.loaded('events') && !(MR.data('events') || []).length;
    // With no virtual model there is nothing that could be rented.
    rented.node.hidden = MR.loaded('instances') && MR.loaded('models') && !live.length && !L.virtualModels().length;

    rented.count(live.length);
    L.draw(rented.body, [live, (workers || []).map(function(w) { return [w.worker_id, w.in_flight_count, w.max_concurrent]; }), activeLeases.map(function(l) { return [l.lease_id, l.models]; }), MR.loaded('instances'), beat], function() {
      if (!MR.loaded('instances')) return MR.failure('instances') ? L.empty(null, 'Could not load the rented machines just now.') : L.skeleton();
      if (!live.length) return L.empty(null, 'Nothing is rented right now, so nothing is being spent.');
      return rentedTable(live, workers);
    });

    leasesPanel.count(activeLeases.length);
    L.draw(leasesPanel.body, [activeLeases, beat], function() {
      return activeLeases.length ? leasesTable(activeLeases) : null;
    });

    var failed = ended.filter(function(i) { return i.failed; });
    var list = filter === 'failed' ? failed : ended;
    Array.prototype.forEach.call(seg.children, function(b) {
      var on = b.getAttribute('data-filter') === filter;
      b.setAttribute('aria-pressed', on ? 'true' : 'false');
      if (b.getAttribute('data-filter') === 'failed') b.textContent = 'Failed' + (failed.length ? ' ' + failed.length : '');
    });
    seg.hidden = !ended.length;
    history.count(ended.length);
    L.draw(history.body, [list.slice(0, shown).map(function(i) { return i.id; }), list.length, shown, filter, MR.loaded('instances')], function() {
      if (!MR.loaded('instances')) return L.skeleton();
      if (!ended.length) return L.empty(null, 'No machine has been rented yet.');
      if (!list.length) return L.empty(null, 'No rental has failed.');
      var out = [historyTable(list.slice(0, shown))];
      if (list.length > shown) out.push(more('Show ' + Math.min(25, list.length - shown) + ' more of ' + list.length, function() { shown += 25; render(); }));
      return out;
    });

    L.draw(activity.body, [(events || []).length, events && events[0] && events[0].id, eventsShown, MR.loaded('events'), beat], function() {
      if (!MR.loaded('events')) return L.skeleton();
      if (!events || !events.length) return L.empty(null, 'Nothing has happened yet. Rentals, failures and changes to models are listed here.');
      var out = [L.events(events, eventsShown)];
      if (events.length > eventsShown) out.push(more('Show more', function() { eventsShown += 50; render(); }));
      return out;
    });
  }

  MR.page('machines', { needs: ['workers', 'routing', 'models', 'instances', 'events', 'leases'], render: render });
})();
