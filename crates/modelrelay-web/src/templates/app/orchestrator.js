// Orchestrator: swap between deterministic scaling and the optional everlasting
// pi-durable agentic workload manager powered by a ModelRelay-hosted model.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var root = L.mount('orchestrator');
  if (!root) return;
  var el = MR.el, fmt = MR.fmt;
  var SOURCES = ['settings', 'agentStatus', 'workloadSnapshot', 'models', 'instances'];

  var notice = el('div');
  var stats = el('div', 'stats');
  var configPanel = L.panel({
    title: 'Orchestrator mode & brain',
    sub: 'Deterministic scaling is the default. Switch to Agentic to let an everlasting pi-durable agent direct your GPU fleet using any ModelRelay-hosted model.',
    flush: false
  });
  var setupPanel = L.panel({
    title: 'Self-host the agent daemon',
    sub: 'No hosted orchestrator service is reporting online for this relay. Run modelrelay-agent backed by PostgreSQL to enable live agentic orchestration.',
    flush: false
  });
  var telemetryPanel = L.panel({
    title: 'Rolling queue & wait distributions',
    sub: 'What the agent receives in every briefing (min / avg / max / stdev / p95).',
    flush: true
  });
  var notesPanel = L.panel({
    title: 'Durable operational memory',
    sub: 'Notes saved by the agent in pi-durable storage that survive compaction and restarts.',
    flush: true
  });
  var turnsPanel = L.panel({
    title: 'Recent orchestration turns',
    sub: 'Newest decisions, tool calls, and token/cache usage from the everlasting session.',
    flush: true
  });

  // ── Header action buttons (Run check now, Compact session) ──
  var headerActions = el('div', 'form-actions');
  var triggerBtn = MR.button('Run check now', 'btn btn-sm btn-secondary', function() {
    triggerBtn.disabled = true;
    L.act(function() {
      return MR.fleet('POST', '/workload/agent/trigger', { reason: 'Requested from dashboard' });
    }, 'Triggered an immediate orchestration check.', ['agentStatus']).then(function() {
      triggerBtn.disabled = false;
    });
  });
  var compactBtn = MR.button('Compact session', 'btn btn-sm btn-ghost', function() {
    MR.confirm({
      title: 'Compact the everlasting session?',
      body: 'Older briefings and tool outputs will be summarized into an append-only compaction entry while keeping recent turns and all saved memory notes.',
      confirm: 'Compact now'
    }).then(function(ok) {
      if (!ok) return;
      compactBtn.disabled = true;
      L.act(function() {
        return MR.fleet('POST', '/workload/agent/compact', {});
      }, 'Requested session compaction.', ['agentStatus']).then(function() {
        compactBtn.disabled = false;
      });
    });
  });
  headerActions.appendChild(triggerBtn);
  headerActions.appendChild(compactBtn);
  headerActions.hidden = true;
  var headSlot = document.getElementById('orchestrator-actions');
  if (headSlot) headSlot.appendChild(headerActions);

  var dirty = false;

  function fmtDistVal(v, digits, unit) {
    if (v === undefined || v === null || !isFinite(Number(v))) return '—';
    var n = Number(v);
    var text = digits === 0 ? String(Math.round(n)) : n.toFixed(digits);
    return unit ? text + unit : text;
  }

  function fmtTokens(n) {
    n = Number(n) || 0;
    if (n >= 1000000) return (n / 1000000).toFixed(2) + 'M';
    if (n >= 1000) return (n / 1000).toFixed(1) + 'k';
    return String(Math.round(n));
  }

  function stateBadge(agentStatus) {
    if (!agentStatus) return L.status('', 'Loading');
    if (agentStatus.orchestrator_mode !== 'agentic') {
      if (agentStatus.connected) return L.status('', 'Connected (paused)');
      if (agentStatus.hosted_agent_online) return L.status('ok', 'Hosted agent ready');
      return L.status('', 'Deterministic');
    }
    if (!agentStatus.connected) {
      return agentStatus.hosted_agent_online
        ? L.status('warn', 'Activating')
        : L.status('warn', 'Daemon offline');
    }
    var st = agentStatus.report && agentStatus.report.state;
    if (st === 'thinking') return L.status('warn', 'Thinking');
    if (st === 'idle') return L.status('ok', 'Listening');
    if (st === 'paused') return L.status('warn', 'Paused');
    if (st === 'error') return L.status('err', 'Error');
    return L.status('', st || 'Starting');
  }

  function buildConfigForm(settings, catalog) {
    var form = el('form', 'stack-sm');
    form.noValidate = true;

    var mode = (settings && settings.orchestrator_mode) || 'deterministic';
    var ag = (settings && settings.agentic) || {};

    // Mode toggle row
    var modeWrap = el('div', 'field');
    var modeLabel = el('span', 'field-label', 'Workload manager');
    modeLabel.id = 'orch-mode-label';
    modeWrap.appendChild(modeLabel);
    var modeSeg = el('div', 'seg');
    modeSeg.setAttribute('role', 'group');
    modeSeg.setAttribute('aria-labelledby', 'orch-mode-label');

    var selectedMode = mode;
    var modeButtons = [];
    [
      ['deterministic', 'Deterministic (built-in)'],
      ['agentic', 'Agentic (pi-durable)']
    ].forEach(function(pair) {
      var btn = MR.button(pair[1], 'seg-btn' + (selectedMode === pair[0] ? ' is-active' : ''), function() {
        selectedMode = pair[0];
        modeButtons.forEach(function(b) {
          var on = b.__mode === selectedMode;
          b.classList.toggle('is-active', on);
          b.setAttribute('aria-pressed', on ? 'true' : 'false');
        });
        agenticFields.hidden = selectedMode !== 'agentic';
        markDirty();
      });
      btn.__mode = pair[0];
      btn.setAttribute('aria-pressed', selectedMode === pair[0] ? 'true' : 'false');
      modeButtons.push(btn);
      modeSeg.appendChild(btn);
    });
    modeWrap.appendChild(modeSeg);
    modeWrap.appendChild(el('div', 'field-help',
      'Spending limits, instance caps, stray cleanup, and kill switches are always enforced by the relay regardless of mode.'));
    form.appendChild(modeWrap);

    var agenticFields = el('div', 'stack-sm');
    agenticFields.hidden = selectedMode !== 'agentic';

    // Model selector (catalog dropdown + free-form model ID)
    var modelGrid = el('div', 'form-grid');

    var pickField = el('div', 'field');
    var pickLab = el('label', null, 'Select hosted model');
    pickLab.htmlFor = 'orch-model-select';
    pickField.appendChild(pickLab);
    var select = el('select', 'input');
    select.id = 'orch-model-select';
    var optCustom = el('option', null, 'Custom model ID…');
    optCustom.value = '';
    select.appendChild(optCustom);
    var catalogList = (catalog || []).slice().sort(function(a, b) {
      return String(a.kind).localeCompare(String(b.kind)) || String(a.model_id).localeCompare(String(b.model_id));
    });
    var matchedCatalog = false;
    catalogList.forEach(function(entry) {
      var kindName = entry.kind === 'grouped' ? 'Grouped' : entry.kind === 'virtual' ? 'Virtual' : 'Real';
      var o = el('option', null, entry.model_id + ' [' + kindName + ' · ' + entry.state + ']');
      o.value = entry.model_id;
      if (ag.model_id && ag.model_id === entry.model_id) {
        o.selected = true;
        matchedCatalog = true;
      }
      select.appendChild(o);
    });
    if (!matchedCatalog) optCustom.selected = true;
    pickField.appendChild(select);
    pickField.appendChild(el('div', 'field-help', 'Pick any virtual, self-hosted real, or unified pool model from your account.'));
    modelGrid.appendChild(pickField);

    var customField = el('div', 'field');
    var customLab = el('label', null, 'Model ID');
    customLab.htmlFor = 'orch-model-id';
    customField.appendChild(customLab);
    var modelInput = el('input', 'input mono');
    modelInput.id = 'orch-model-id';
    modelInput.type = 'text';
    modelInput.placeholder = 'e.g. my-coder-pool or acme/qwen3-32b';
    modelInput.value = ag.model_id || '';
    customField.appendChild(modelInput);
    customField.appendChild(el('div', 'field-help', 'Exact ModelRelay model ID used for every turn in the everlasting session.'));
    modelGrid.appendChild(customField);

    select.addEventListener('change', function() {
      if (select.value) modelInput.value = select.value;
      markDirty();
    });
    modelInput.addEventListener('input', function() {
      var val = modelInput.value.trim();
      var found = catalogList.some(function(c) { return c.model_id === val; });
      select.value = found ? val : '';
      markDirty();
    });

    agenticFields.appendChild(modelGrid);

    // Cadence & thinking grid
    var tuningGrid = el('div', 'form-grid');

    var thinkField = el('div', 'field');
    var thinkLab = el('label', null, 'Thinking level');
    thinkLab.htmlFor = 'orch-thinking';
    thinkField.appendChild(thinkLab);
    var thinkSel = el('select', 'input');
    thinkSel.id = 'orch-thinking';
    [
      ['off', 'Off (fastest)'],
      ['minimal', 'Minimal'],
      ['low', 'Low'],
      ['medium', 'Medium'],
      ['high', 'High'],
      ['xhigh', 'Extra high']
    ].forEach(function(pair) {
      var o = el('option', null, pair[1]);
      o.value = pair[0];
      if ((ag.thinking_level || 'off') === pair[0]) o.selected = true;
      thinkSel.appendChild(o);
    });
    thinkField.appendChild(thinkSel);
    thinkField.appendChild(el('div', 'field-help', 'Applied if the chosen model advertises reasoning support.'));
    tuningGrid.appendChild(thinkField);

    var pollField = el('div', 'field');
    var pollLab = el('label', null, 'Periodic check interval');
    pollLab.htmlFor = 'orch-poll';
    pollField.appendChild(pollLab);
    var pollBox = el('div', 'input-unit');
    var pollInput = el('input', 'input num');
    pollInput.id = 'orch-poll';
    pollInput.type = 'number';
    pollInput.min = '15';
    pollInput.max = '3600';
    pollInput.value = String(ag.poll_interval_secs || 150);
    pollBox.appendChild(pollInput);
    pollBox.appendChild(el('span', null, 'sec'));
    pollField.appendChild(pollBox);
    pollField.appendChild(el('div', 'field-help', 'Default 150s (2m 30s). Unfitted requests also wake the agent immediately.'));
    tuningGrid.appendChild(pollField);

    var cdField = el('div', 'field');
    var cdLab = el('label', null, 'On-demand cooldown');
    cdLab.htmlFor = 'orch-cooldown';
    cdField.appendChild(cdLab);
    var cdBox = el('div', 'input-unit');
    var cdInput = el('input', 'input num');
    cdInput.id = 'orch-cooldown';
    cdInput.type = 'number';
    cdInput.min = '1';
    cdInput.max = '600';
    cdInput.value = String(ag.on_demand_cooldown_secs || 15);
    cdBox.appendChild(cdInput);
    cdBox.appendChild(el('span', null, 'sec'));
    cdField.appendChild(cdBox);
    cdField.appendChild(el('div', 'field-help', 'Coalesces repeated unfitted-request wakes per model.'));
    tuningGrid.appendChild(cdField);

    agenticFields.appendChild(tuningGrid);

    // Self-bootstrap checkbox
    var bootWrap = el('div', 'field');
    var bootLabel = el('label', 'check');
    var bootInput = el('input');
    bootInput.type = 'checkbox';
    bootInput.id = 'orch-bootstrap';
    bootInput.checked = ag.auto_bootstrap_agent_model !== false;
    bootLabel.appendChild(bootInput);
    bootLabel.appendChild(document.createTextNode(' Auto-bootstrap the selected model if it is a cold virtual model'));
    bootWrap.appendChild(bootLabel);
    bootWrap.appendChild(el('div', 'field-help',
      'Prevents deadlocks when the agent’s own brain is a scale-to-zero virtual model.'));
    agenticFields.appendChild(bootWrap);

    // Operator instructions textarea
    var instrField = el('div', 'field');
    var instrLab = el('label', null, 'Operator instructions (optional)');
    instrLab.htmlFor = 'orch-instructions';
    instrField.appendChild(instrLab);
    var instrArea = el('textarea', 'input');
    instrArea.id = 'orch-instructions';
    instrArea.rows = 3;
    instrArea.placeholder = 'Example: Prefer RunPod over Vast when prices are within 20%. Pre-warm acme/qwen3-coder 5 minutes before 14:00 UTC weekday standups.';
    instrArea.value = ag.instructions || '';
    instrField.appendChild(instrArea);
    instrField.appendChild(el('div', 'field-help', 'Injected into the agent’s system prompt on every turn.'));
    agenticFields.appendChild(instrField);

    form.appendChild(agenticFields);

    // Save / discard bar
    var foot = el('div', 'form-actions');
    var saveBtn = el('button', 'btn btn-sm', 'Save orchestrator settings');
    saveBtn.type = 'submit';
    saveBtn.disabled = true;
    var resetBtn = MR.button('Discard changes', 'btn btn-sm btn-ghost', function() {
      dirty = false;
      configPanel.body.__mrKey = null;
      render();
    });
    resetBtn.hidden = true;
    var formNote = el('span', 'form-note');
    formNote.setAttribute('role', 'status');
    foot.appendChild(saveBtn);
    foot.appendChild(resetBtn);
    foot.appendChild(formNote);
    form.appendChild(foot);

    function markDirty() {
      dirty = true;
      saveBtn.disabled = false;
      resetBtn.hidden = false;
      formNote.textContent = '';
      formNote.classList.remove('err');
    }

    form.addEventListener('input', markDirty);
    form.addEventListener('change', markDirty);

    form.addEventListener('submit', function(e) {
      e.preventDefault();
      var current = MR.data('settings') || settings || {};
      var pollSecs = Number(pollInput.value.trim() || 150);
      var cdSecs = Number(cdInput.value.trim() || 15);
      if (selectedMode === 'agentic') {
        if (!isFinite(pollSecs) || pollSecs < 15 || pollSecs > 3600) {
          formNote.textContent = 'Periodic check interval must be between 15 and 3600 seconds.';
          formNote.classList.add('err');
          pollInput.focus();
          return;
        }
        if (!isFinite(cdSecs) || cdSecs < 1 || cdSecs > 600) {
          formNote.textContent = 'On-demand cooldown must be between 1 and 600 seconds.';
          formNote.classList.add('err');
          cdInput.focus();
          return;
        }
      }
      var agenticPayload = {
        model_id: modelInput.value.trim() || undefined,
        thinking_level: thinkSel.value || 'off',
        poll_interval_secs: Math.floor(pollSecs),
        on_demand_cooldown_secs: Math.floor(cdSecs),
        instructions: instrArea.value.trim() || undefined,
        auto_bootstrap_agent_model: !!bootInput.checked
      };
      var next = Object.assign({}, current, {
        orchestrator_mode: selectedMode,
        agentic: agenticPayload
      });
      saveBtn.disabled = true;
      L.act(function() { return MR.fleet('PUT', '/fleet/settings', next); },
        selectedMode === 'agentic'
          ? 'Saved agentic orchestrator settings.'
          : 'Switched back to deterministic scaling.',
        SOURCES).then(function(ok) {
        if (!ok) { saveBtn.disabled = false; return; }
        dirty = false;
        configPanel.body.__mrKey = null;
        render();
      });
    });

    return form;
  }

  function buildSetupCommands() {
    var relayUrl = (MR.cfg && MR.cfg.relayUrl) || 'http://127.0.0.1:8080';
    var box = el('div', 'stack-sm');

    function shell(label, cmd) {
      var wrap = el('div', 'code-shell');
      var head = el('div', 'code-shell-header');
      head.appendChild(el('span', null, label));
      var cp = MR.button('Copy', 'copy-btn');
      cp.setAttribute('data-copy-text', cmd);
      head.appendChild(cp);
      wrap.appendChild(head);
      var pre = el('pre');
      pre.appendChild(el('code', null, cmd));
      wrap.appendChild(pre);
      return wrap;
    }

    box.appendChild(shell(
      'Run with Node 22+ & PostgreSQL (packages/modelrelay-agent)',
      'cd packages/modelrelay-agent && npm install && npm run build\n' +
      'MODELRELAY_URL="' + relayUrl + '" \\\n' +
      'MODELRELAY_API_KEY="$MODELRELAY_API_KEY" \\\n' +
      'DATABASE_URL="postgres://modelrelay:password@127.0.0.1:5432/modelrelay_relay" \\\n' +
      'node dist/cli.js run'
    ));
    box.appendChild(shell(
      'Or run alongside Docker Compose (shares Postgres automatically)',
      'docker compose --profile agent up -d'
    ));
    return box;
  }

  var built = false;
  function build() {
    if (built) return;
    built = true;
    MR.clear(root);
    [notice, stats, configPanel.node, setupPanel.node, telemetryPanel.node, notesPanel.node, turnsPanel.node]
      .forEach(function(n) { root.appendChild(n); });
  }

  function render() {
    build();
    var settings = MR.data('settings');
    var agentStatus = MR.data('agentStatus');
    var snap = MR.data('workloadSnapshot');
    var fleet = L.fleetProblem();
    var beat = L.beat();

    if (fleet && fleet.missing) {
      L.draw(notice, [fleet], function() { return L.callout('', null, fleet.text); });
      stats.hidden = configPanel.node.hidden = setupPanel.node.hidden = telemetryPanel.node.hidden =
        notesPanel.node.hidden = turnsPanel.node.hidden = true;
      headerActions.hidden = true;
      return;
    }

    stats.hidden = configPanel.node.hidden = telemetryPanel.node.hidden =
      notesPanel.node.hidden = turnsPanel.node.hidden = false;

    var isAgentic = (settings && settings.orchestrator_mode === 'agentic') ||
      (agentStatus && agentStatus.orchestrator_mode === 'agentic');
    var connected = !!(agentStatus && agentStatus.connected);
    var hostedOnline = !!(agentStatus && agentStatus.hosted_agent_online);
    var report = agentStatus && agentStatus.report;

    headerActions.hidden = !connected;
    setupPanel.node.hidden = connected || hostedOnline;

    // ── Notices ──
    L.draw(notice, [isAgentic, connected, hostedOnline, report && report.last_error, settings && settings.agentic && settings.agentic.model_id], function() {
      var out = [];
      if (isAgentic && !connected && hostedOnline) {
        out.push(L.callout('', 'Hosted orchestrator is activating your session…',
          'The hosted pi-durable agent is online and loading your PostgreSQL session now.'));
      } else if (isAgentic && !connected) {
        out.push(L.callout('warn', 'Agentic mode is enabled, but no agent daemon is connected.',
          'Deterministic scaling is paused while Agentic mode is active. Start the pi-durable modelrelay-agent daemon below (or switch back to Deterministic).'));
      }
      if (isAgentic && settings && !(settings.agentic && settings.agentic.model_id)) {
        out.push(L.callout('warn', 'No brain model selected.',
          'Select a ModelRelay-hosted model (virtual, real, or grouped) below so the agent can run turns.'));
      }
      if (report && report.last_error) {
        out.push(L.callout('err', 'Latest agent error:', report.last_error));
      }
      return out;
    });

    // ── Summary tiles ──
    var nextPollSub = report && report.next_poll_at
      ? 'next poll ' + fmt.clock(report.next_poll_at)
      : isAgentic ? 'wakes on demand & every ' + fmt.duration((settings && settings.agentic && settings.agentic.poll_interval_secs) || 150) : 'built-in scaler';
    var daemonVal = connected
      ? ((report && report.state) ? report.state.charAt(0).toUpperCase() + report.state.slice(1) : 'Online')
      : hostedOnline ? (isAgentic ? 'Activating' : 'Ready (hosted)') : 'Offline';
    var daemonSub = report && report.last_heartbeat_at
      ? 'heartbeat ' + fmt.ago(report.last_heartbeat_at)
      : hostedOnline && !isAgentic ? 'toggle Agentic mode below to activate' : nextPollSub;
    var tiles = [
      {
        label: 'Mode',
        value: isAgentic ? 'Agentic' : 'Deterministic',
        sub: isAgentic ? ((report && report.model_id) || (settings && settings.agentic && settings.agentic.model_id) || 'no model chosen') : 'built-in rules'
      },
      {
        label: 'Orchestrator',
        value: daemonVal,
        sub: daemonSub
      },
      {
        label: 'Everlasting session',
        value: report ? String(report.total_turns || 0) : '—',
        unit: report ? 'turns' : '',
        sub: report ? fmt.plural(report.compactions || 0, 'compaction') + (report.session_id ? ' · ' + report.session_id.slice(0, 10) : '') : 'append-only PostgreSQL'
      },
      {
        label: 'Session tokens',
        value: report && report.usage ? fmtTokens((report.usage.input_tokens || 0) + (report.usage.output_tokens || 0)) : '—',
        sub: report && report.usage
          ? fmtTokens(report.usage.cache_read_tokens || 0) + ' cached · ' + fmtTokens(report.usage.output_tokens || 0) + ' out'
          : 'no usage yet'
      }
    ];
    L.draw(stats, [tiles, beat], function() { return tiles.map(L.stat); });

    // ── Configuration form ──
    var catalog = (snap && snap.model_catalog) || [];
    if (!settings) {
      L.draw(configPanel.body, [!!MR.failure('settings')], function() {
        return MR.failure('settings') ? el('p', 'muted', 'Could not load fleet settings just now.') : L.skeleton();
      });
    } else if (!dirty) {
      L.draw(configPanel.body, ['cfg', settings, catalog.map(function(c) { return [c.model_id, c.kind, c.state]; })], function() {
        return buildConfigForm(settings, catalog);
      });
    }

    // ── Setup panel ──
    L.draw(setupPanel.body, [MR.cfg && MR.cfg.relayUrl], buildSetupCommands);

    // ── Rolling queue & wait distributions ──
    var windows = (snap && snap.system_windows) || [];
    L.draw(telemetryPanel.body, [windows, !!snap, !!MR.failure('workloadSnapshot')], function() {
      if (!snap) return MR.failure('workloadSnapshot') ? L.empty(null, 'Could not load workload telemetry just now.') : L.skeleton();
      if (!windows.length) return L.empty(null, 'No telemetry windows yet.');
      return L.table([
        { label: 'Window', lead: true },
        { label: 'Requests', r: true },
        { label: 'Queue depth (min / avg / max / σ / p95)' },
        { label: 'Wait time (min / avg / max / σ / p95)' }
      ], windows.map(function(w) {
        var qd = w.queue_depth || {};
        var wt = w.wait_time_ms || {};
        var winLabel = w.window_secs === 150 ? '2.5m (150s)' : fmt.duration(w.window_secs);
        return [
          { main: winLabel, sub: (Number(w.requests_per_min) || 0).toFixed(2) + ' req/min' },
          { main: String(w.arrived || 0), sub: (w.queued || 0) + ' queued · ' + (w.timed_out || 0) + ' timeout' },
          qd.count > 0
            ? fmtDistVal(qd.min, 1) + ' / ' + fmtDistVal(qd.avg, 1) + ' / ' + fmtDistVal(qd.max, 1) + ' / ' + fmtDistVal(qd.stdev, 1) + ' / ' + fmtDistVal(qd.p95, 1)
            : '0 samples',
          wt.count > 0
            ? fmtDistVal(wt.min, 0, 'ms') + ' / ' + fmtDistVal(wt.avg, 0, 'ms') + ' / ' + fmtDistVal(wt.max, 0, 'ms') + ' / ' + fmtDistVal(wt.stdev, 0, 'ms') + ' / ' + fmtDistVal(wt.p95, 0, 'ms')
            : 'no waits'
        ];
      }));
    });

    // ── Durable operational memory notes ──
    var notes = (report && report.notes) || [];
    notesPanel.count(notes.length);
    L.draw(notesPanel.body, [notes, connected], function() {
      if (!notes.length) {
        return L.empty(null, 'No operational notes saved yet. As the agent learns traffic waves and host reliability patterns, it persists them here across compactions.');
      }
      var rows = el('div', 'rows');
      notes.forEach(function(text) {
        var row = el('div', 'row');
        var main = el('div', 'row-main');
        main.appendChild(el('div', 'row-title', text));
        row.appendChild(main);
        rows.appendChild(row);
      });
      return rows;
    });

    // ── Recent turns ──
    var turns = (report && report.recent_turns) || [];
    turnsPanel.count(turns.length);
    L.draw(turnsPanel.body, [turns, connected, hostedOnline, isAgentic, beat], function() {
      if (!turns.length) {
        return L.empty(null, connected
          ? 'No completed turns yet. Click "Run check now" or wait for the next periodic poll or unfitted request.'
          : hostedOnline
            ? (isAgentic
                ? 'Hosted orchestrator is waking up your session — turns will appear here shortly.'
                : 'Switch to Agentic mode above and pick a model to activate the hosted orchestrator.')
            : 'Start the modelrelay-agent daemon to begin orchestration turns.');
      }
      var rows = el('div', 'rows');
      turns.forEach(function(t) {
        var row = el('div', 'row');
        var main = el('div', 'row-main');
        var title = el('div', 'row-title');
        var trigTone = t.trigger_kind === 'on_demand' ? 'warn' : t.trigger_kind === 'manual' ? 'ok' : '';
        title.appendChild(L.tag(t.trigger_kind || 'poll', trigTone));
        title.appendChild(document.createTextNode(' '));
        title.appendChild(el('span', null, t.trigger_summary || t.turn_id));
        if (t.error) title.appendChild(L.tag('Error', 'err'));
        main.appendChild(title);
        main.appendChild(el('div', 'row-sub', t.decision_summary || ''));
        if (t.tool_calls && t.tool_calls.length) {
          var toolsWrap = el('div', 'chips');
          t.tool_calls.forEach(function(tc) {
            toolsWrap.appendChild(L.tag(
              tc.name + (tc.result_summary ? ': ' + tc.result_summary : ''),
              tc.ok ? 'ok' : 'err',
              tc.args_summary || ''
            ));
          });
          main.appendChild(toolsWrap);
        }
        row.appendChild(main);
        var side = el('div', 'row-side');
        var meta = el('div', 'row-sub');
        meta.textContent = fmt.ago(t.finished_at) + ' · ' + (t.model_id || '') +
          ' · ' + fmtTokens(t.input_tokens) + ' in / ' + fmtTokens(t.output_tokens) + ' out';
        side.appendChild(meta);
        row.appendChild(side);
        rows.appendChild(row);
      });
      return rows;
    });

    // Update panel header status pill
    L.draw(configPanel.tools, [agentStatus && agentStatus.connected, agentStatus && agentStatus.hosted_agent_online, agentStatus && agentStatus.orchestrator_mode, report && report.state], function() {
      return stateBadge(agentStatus);
    });
  }

  MR.page('orchestrator', {
    needs: ['settings', 'agentStatus', 'workloadSnapshot', 'models', 'instances'],
    render: render
  });
})();
