// Spend: what renting costs right now, what it has cost, and the limits on it.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var root = L.mount('spend');
  if (!root) return;
  var el = MR.el, fmt = MR.fmt;
  var SOURCES = ['settings', 'models', 'instances', 'spend'];

  var notice = el('div');
  var stats = el('div', 'stats');
  var daily = L.panel({ title: 'Spend per day', sub: 'The last two weeks' });
  var byCloud = L.panel({ title: 'By cloud', sub: 'All time' });
  var byModel = L.panel({ title: 'By model', sub: 'All time' });
  var limits = L.panel({ title: 'Limits', sub: 'A machine is rented only while every one of these allows it.', flush: false });
  var split = el('div', 'grid-even');
  split.appendChild(byCloud.node);
  split.appendChild(byModel.node);
  var asTable = false;

  // ── Chart or table ──
  var seg = el('div', 'seg');
  seg.setAttribute('role', 'group');
  seg.setAttribute('aria-label', 'How to show spend per day');
  [[false, 'Chart'], [true, 'Table']].forEach(function(choice) {
    var b = MR.button(choice[1], 'seg-btn', function() { asTable = choice[0]; render(); });
    b.__table = choice[0];
    seg.appendChild(b);
  });
  daily.tools.appendChild(seg);

  // ── The off switch ──
  var sw = el('label', 'switch');
  var swInput = el('input');
  swInput.type = 'checkbox';
  swInput.setAttribute('role', 'switch');
  var swText = el('span', null, 'Renting');
  sw.appendChild(swInput);
  sw.appendChild(el('span', 'switch-track'));
  sw.appendChild(swText);
  sw.hidden = true;
  function setRenting(on) {
    var s = MR.data('settings');
    if (!s) return Promise.resolve(false);
    var next = Object.assign({}, s, { enabled: on });
    return L.act(function() { return MR.fleet('PUT', '/fleet/settings', next); },
      on ? 'Renting is on.' : 'Renting is off. Rented machines are being given back.', SOURCES);
  }
  swInput.addEventListener('change', function() {
    var on = swInput.checked;
    if (on) { setRenting(true).then(render); return; }
    var live = L.liveInstances().length;
    MR.confirm({
      title: 'Turn renting off?',
      body: (live ? fmt.plural(live, 'rented machine') + (live === 1 ? ' is' : ' are') + ' ended at once. ' : '') +
        'Requests for virtual models are refused until renting is turned on again. Models on your own machines are not affected.',
      confirm: 'Turn renting off', danger: true
    }).then(function(sure) {
      if (!sure) { swInput.checked = true; return; }
      setRenting(false).then(render);
    });
  });
  var actions = document.getElementById('spend-actions');
  if (actions) actions.appendChild(sw);

  // ── Limits ──
  var dirty = false;
  function numberField(id, label, value, opts) {
    var wrap = el('div', 'field');
    var lab = el('label', null, label);
    lab.htmlFor = id;
    wrap.appendChild(lab);
    var box = el('div', 'input-unit' + (opts.pre ? ' has-pre' : '') + (opts.unit && opts.unit.length > 5 ? ' long' : ''));
    var input = el('input', 'input num');
    input.id = id;
    input.type = 'number';
    input.inputMode = opts.step ? 'decimal' : 'numeric';
    input.min = '0';
    if (opts.step) input.step = opts.step;
    if (opts.placeholder) input.placeholder = opts.placeholder;
    input.value = value === undefined || value === null ? '' : String(value);
    input.setAttribute('aria-describedby', id + '-help');
    box.appendChild(input);
    if (opts.pre) box.appendChild(el('span', 'pre', opts.pre));
    if (opts.unit) box.appendChild(el('span', null, opts.unit));
    wrap.appendChild(box);
    var help = el('div', 'field-help', opts.help);
    help.id = id + '-help';
    wrap.appendChild(help);
    return { node: wrap, input: input, label: label };
  }
  function buildLimits(s) {
    var node = el('form', 'stack-sm');
    node.noValidate = true;
    var grid = el('div', 'form-grid');
    var max = numberField('lim-max', 'Machines at once', s.max_instances, { unit: 'machines', help: 'Across every virtual model.' });
    var hourly = numberField('lim-hourly', 'Total per hour', s.max_hourly_usd, { pre: '$', unit: '/h', step: '0.01', help: 'Everything rented at once, added up.' });
    var each = numberField('lim-each', 'One machine', s.max_instance_hourly_usd, { pre: '$', unit: '/h', step: '0.01', help: 'A dearer machine is never rented.' });
    var day = numberField('lim-day', 'Per day', s.daily_budget_usd, { pre: '$', unit: '/day', step: '0.01', placeholder: 'No limit', help: 'Empty for no limit. Days are UTC.' });
    var spares = numberField('lim-spares', 'Warm spares', s.warm_spare_max_instances === undefined ? 1 : s.warm_spare_max_instances, { unit: 'machines', help: 'Idle GPUs kept ready for another model (0 disables warm standby).' });
    var spareTtl = numberField('lim-spare-ttl', 'Warm spare hold time', s.warm_spare_ttl_secs === undefined ? 300 : s.warm_spare_ttl_secs, { unit: 'seconds', help: 'How long an unassigned warm spare waits before it is ended.' });
    [max, hourly, each, day, spares, spareTtl].forEach(function(f) { grid.appendChild(f.node); });
    node.appendChild(grid);
    var reuse = L.check('Reuse and dynamically reallocate rented GPUs across models (faster restarts and automatic load shifting)', s.reuse_instances !== false);
    node.appendChild(reuse);
    var foot = el('div', 'form-actions');
    var save = el('button', 'btn btn-sm', 'Save limits');
    save.type = 'submit';
    save.disabled = true;
    var reset = MR.button('Discard changes', 'btn btn-sm btn-ghost', function() { dirty = false; limits.body.__mrKey = null; render(); });
    reset.hidden = true;
    var note = el('span', 'form-note');
    note.setAttribute('role', 'status');
    foot.appendChild(save);
    foot.appendChild(reset);
    foot.appendChild(note);
    node.appendChild(foot);
    var fields = [max, hourly, each, day, spares, spareTtl];
    function mark(bad, text) {
      fields.forEach(function(f) {
        if (f === bad) f.input.setAttribute('aria-invalid', 'true'); else f.input.removeAttribute('aria-invalid');
      });
      note.textContent = text || '';
      note.classList.toggle('err', !!text);
    }
    function onDirty() {
      dirty = true;
      save.disabled = false;
      reset.hidden = false;
      mark(null);
    }
    node.addEventListener('input', onDirty);
    node.addEventListener('change', onDirty);
    function read(f) {
      var raw = f.input.value.trim();
      if (raw === '') return null;
      var n = Number(raw);
      return isFinite(n) && n >= 0 ? n : NaN;
    }
    node.addEventListener('submit', function(e) {
      e.preventDefault();
      var current = MR.data('settings') || s;
      var next = Object.assign({}, current, {
        max_instances: read(max),
        max_hourly_usd: read(hourly),
        max_instance_hourly_usd: read(each),
        reuse_instances: !!reuse.__box.checked,
        warm_spare_max_instances: read(spares),
        warm_spare_ttl_secs: read(spareTtl)
      });
      var budget = read(day);
      if (budget === null) delete next.daily_budget_usd; else next.daily_budget_usd = budget;
      var bad = [
        [max, next.max_instances],
        [hourly, next.max_hourly_usd],
        [each, next.max_instance_hourly_usd],
        [spares, next.warm_spare_max_instances],
        [spareTtl, next.warm_spare_ttl_secs]
      ].filter(function(pair) { return pair[1] === null || isNaN(pair[1]); })[0];
      if (!bad && budget !== null && isNaN(budget)) bad = [day];
      if (bad) {
        // An empty box and a box of letters both read as empty; only the
        // daily budget may be left so.
        var empty = bad[0].input.value.trim() === '' && bad[0].input.validity.valid;
        mark(bad[0], '“' + bad[0].label + '” ' + (empty ? 'needs a number: 0 disables it.' : 'needs a number of zero or more.'));
        bad[0].input.focus();
        return;
      }
      var whole = [[max, next.max_instances], [spares, next.warm_spare_max_instances], [spareTtl, next.warm_spare_ttl_secs]]
        .filter(function(pair) { return Math.floor(pair[1]) !== pair[1]; })[0];
      if (whole) {
        mark(whole[0], '“' + whole[0].label + '” needs a whole number.');
        whole[0].input.focus();
        return;
      }
      save.disabled = true;
      L.act(function() { return MR.fleet('PUT', '/fleet/settings', next); }, 'Saved the limits.', SOURCES).then(function(ok) {
        if (!ok) { save.disabled = false; return; }
        dirty = false;
        limits.body.__mrKey = null;
        render();
      });
    });
    return node;
  }

  var built = false;
  function build() {
    if (built) return;
    built = true;
    MR.clear(root);
    [notice, stats, daily.node, split, limits.node].forEach(function(n) { root.appendChild(n); });
  }

  function perDay(total, days) { return total > 0 ? fmt.money(total / days) + ' a day' : ''; }

  function render() {
    build();
    var sp = MR.data('spend');
    var s = MR.data('settings');
    var fleet = L.fleetProblem();
    var live = L.liveInstances();

    if (fleet && fleet.missing) {
      L.draw(notice, [fleet], function() { return L.callout('', null, fleet.text); });
      stats.hidden = daily.node.hidden = split.hidden = limits.node.hidden = true;
      return;
    }
    L.draw(notice, [fleet, s && s.enabled], function() {
      var out = [];
      if (fleet) out.push(L.callout('warn', 'Nothing will be rented yet.', fleet.text));
      if (s && s.enabled === false) {
        out.push(L.callout('warn', 'Renting is turned off.', 'Requests for virtual models are refused until it is turned on again.',
          MR.button('Turn on', 'btn btn-sm btn-secondary', function() { setRenting(true).then(render); })));
      }
      return out;
    });
    if (s) {
      sw.hidden = false;
      if (document.activeElement !== swInput) swInput.checked = !!s.enabled;
      swText.textContent = s.enabled ? 'Renting is on' : 'Renting is off';
    }

    // ── Figures ──
    var tiles = [];
    if (sp) {
      var burn = Number(sp.current_hourly_usd) || 0;
      var cap = s ? Number(s.max_hourly_usd) || 0 : 0;
      var rate = fmt.rate(burn);
      var budget = s ? Number(s.daily_budget_usd) || 0 : 0;
      var today = Number(sp.today_usd) || 0;
      var share = budget > 0 ? (today / budget) * 100 : null;
      var burnShare = cap > 0 ? (burn / cap) * 100 : null;
      tiles = [
        { label: 'Renting now', value: rate.slice(0, rate.indexOf('/')), unit: '/h',
          meter: burnShare, tone: burnShare >= 100 ? 'err' : burnShare >= 90 ? 'warn' : null,
          sub: (live.length ? fmt.plural(live.length, 'machine') : 'nothing rented') + (cap > 0 ? ' · limit ' + fmt.rate(cap) : '') },
        { label: 'Today', value: fmt.money(today), meter: share, tone: share >= 100 ? 'err' : share >= 80 ? 'warn' : null,
          sub: budget > 0 ? 'of ' + fmt.money(budget) + ' budget' : 'since midnight UTC' },
        { label: 'Last 7 days', value: fmt.money(sp.last_7d_usd), sub: perDay(Number(sp.last_7d_usd) || 0, 7) },
        { label: 'Last 30 days', value: fmt.money(sp.last_30d_usd), sub: perDay(Number(sp.last_30d_usd) || 0, 30) },
        { label: 'All time', value: fmt.money(sp.total_usd),
          sub: fmt.plural(sp.total_launches || 0, 'rental') + (sp.failed_launches ? ' · ' + sp.failed_launches + ' failed' : '') }
      ];
    }
    // Until the figures arrive their tiles hold their places, so that what
    // is below does not jump down when they do.
    if (!sp && !MR.failure('spend')) {
      tiles = ['Renting now', 'Today', 'Last 7 days', 'Last 30 days', 'All time'].map(function(label) {
        return { label: label, value: '—' };
      });
    }
    L.draw(stats, [tiles, !!sp, !!MR.failure('spend')], function() {
      if (!sp && MR.failure('spend')) return L.callout('err', null, 'Could not load spend just now.');
      return tiles.map(L.stat);
    });

    // Nothing has ever been spent: there is nothing to break down.
    var never = !!sp && !(sp.total_usd > 0);
    split.hidden = never;
    seg.hidden = never;
    // Nor are five figures of $0.00 worth showing.
    stats.hidden = never && !live.length;

    // ── Per day ──
    var days = (sp && sp.daily) || [];
    Array.prototype.forEach.call(seg.children, function(b) { b.setAttribute('aria-pressed', b.__table === asTable ? 'true' : 'false'); });
    L.draw(daily.body, [days, s && s.daily_budget_usd, asTable, !!sp, never, L.virtualModels().length], function() {
      if (!sp) return L.skeleton();
      var any = days.some(function(d) { return d.usd > 0; });
      if (never) {
        return L.empty('Nothing has been rented yet',
          'A virtual model rents a GPU when a request for it arrives, and what that costs appears here. Machines of your own cost nothing here.',
          L.virtualModels().length || !MR.cfg.views.models ? null : [L.link(MR.cfg.views.models.path, 'Go to Models', 'btn btn-sm btn-secondary')]);
      }
      if (!any) return L.empty(null, 'Nothing has been spent in the last ' + days.length + ' days.');
      var note = el('p', 'chart-note', 'Days are UTC. Cost is each machine’s hourly price for the time it was rented, plus any fixed fee; the cloud’s own bill is the final word.');
      if (asTable) {
        return [L.table([
          { label: 'Day', lead: true }, { label: 'Spend', r: true }, { label: 'Rentals', r: true }, { label: 'Machine-hours', r: true }
        ], days.slice().reverse().map(function(d) {
          return [L.dayName(d.key, true), fmt.money(d.usd), String(d.launches), (Number(d.instance_hours) || 0).toFixed(1)];
        })), note];
      }
      var box = el('div', 'panel-body');
      box.appendChild(L.dailyChart(days, s ? Number(s.daily_budget_usd) || 0 : 0));
      note.style.margin = '12px 0 0';
      box.appendChild(note);
      return box;
    });

    var paid = function(b) { return b.usd > 0; };
    L.draw(byCloud.body, [sp && sp.by_cloud], function() {
      if (!sp) return L.skeleton();
      return L.barList((sp.by_cloud || []).filter(paid), function(key) { return key === 'none' ? 'Never rented' : L.cloud(key); });
    });
    L.draw(byModel.body, [sp && sp.by_model], function() {
      if (!sp) return L.skeleton();
      return L.barList((sp.by_model || []).filter(paid), function(key) {
        return key === 'warm_spare' ? 'Warm standby' : key;
      });
    });

    // ── Limits ── left alone while someone is typing in them.
    if (!s) {
      L.draw(limits.body, [!!MR.failure('settings')], function() {
        return MR.failure('settings') ? el('p', 'muted', 'Could not load the limits just now.') : L.skeleton();
      });
    } else if (!dirty) {
      L.draw(limits.body, ['form', s], function() { return buildLimits(s); });
    }
  }

  MR.page('spend', { needs: ['spend', 'settings', 'models', 'instances'], render: render });
})();
