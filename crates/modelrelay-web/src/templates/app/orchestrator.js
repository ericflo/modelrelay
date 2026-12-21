// Orchestrator: swap between deterministic scaling and the optional everlasting
// pi-durable agentic workload manager powered by a ModelRelay-hosted model.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var root = L.mount('orchestrator');
  if (!root) return;
  var el = MR.el, fmt = MR.fmt;
  var SOURCES = ['settings', 'agentStatus', 'agentHistory', 'workloadSnapshot', 'models', 'instances'];

  var notice = el('div');
  var stats = el('div', 'stats');
  var historyPanel = L.panel({
    title: 'Orchestrator history & thinking',
    sub: 'Everlasting append-only PostgreSQL transcript. Click any turn to inspect its full thinking trace, tool calls, results, prefix cache hits, and input briefing.',
    flush: true
  });
  var notesPanel = L.panel({
    title: 'Durable operational memory',
    sub: 'Notes saved by the agent in PostgreSQL that survive compactions and restarts without mutating the static system prompt.',
    flush: true
  });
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

  // ── Header action buttons (Run check now, Compact session) ──
  var headerActions = el('div', 'form-actions');
  var triggerBtn = MR.button('Run check now', 'btn btn-sm btn-secondary', function() {
    triggerBtn.disabled = true;
    L.act(function() {
      return MR.fleet('POST', '/workload/agent/trigger', { reason: 'Requested from dashboard' });
    }, 'Triggered an immediate orchestration check.', ['agentStatus', 'agentHistory']).then(function() {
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
      }, 'Requested session compaction.', ['agentStatus', 'agentHistory']).then(function() {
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

  // ── History browser local state (preserved across 5s/10s polls) ──
  var hist = {
    filter: 'all',
    q: '',
    customLoaded: false,
    items: [],
    hasMore: false,
    nextBeforeId: null,
    totalEntries: 0,
    cacheSummary: null,
    source: '',
    loading: false,
    loadingMore: false,
    error: null,
    reqSeq: 0
  };
  var expanded = {};
  var openThinking = {};
  var details = {};
  var searchTimer = null;

  var histListWrap = el('div');
  var histFootWrap = el('div');
  var histFilterButtons = [];
  var histSearchInput = null;
  var histBuilt = false;
  var lastHistRenderKey = null;

  function encodeQueryVal(raw) {
    return encodeURIComponent(String(raw || '')).replace(/[!'()*]/g, function(ch) {
      return '%' + ch.charCodeAt(0).toString(16).toUpperCase();
    });
  }

  function buildHistoryPath(beforeId) {
    var qs = ['limit=25'];
    if (beforeId) qs.push('before_id=' + encodeQueryVal(beforeId));
    if (hist.filter === 'actions') {
      qs.push('only_tools=true');
    } else if (hist.filter && hist.filter !== 'all') {
      qs.push('trigger=' + encodeQueryVal(hist.filter));
    }
    var trimmed = (hist.q || '').trim();
    if (trimmed) qs.push('q=' + encodeQueryVal(trimmed));
    return '/workload/agent/history?' + qs.join('&');
  }

  function isDefaultHistoryView() {
    return hist.filter === 'all' && !(hist.q || '').trim() && !hist.customLoaded;
  }

  function loadHistory(append) {
    var seq = ++hist.reqSeq;
    if (append) {
      hist.loadingMore = true;
    } else {
      hist.loading = true;
      hist.error = null;
    }
    renderHistoryBody();
    var beforeId = append ? hist.nextBeforeId : null;
    MR.fleet('GET', buildHistoryPath(beforeId)).then(function(data) {
      if (seq !== hist.reqSeq) return;
      hist.loading = false;
      hist.loadingMore = false;
      hist.error = null;
      hist.customLoaded = append || hist.filter !== 'all' || !!(hist.q || '').trim();
      var incoming = (data && data.items) || [];
      if (append) {
        var seen = {};
        hist.items.forEach(function(it) { seen[it.id] = true; });
        incoming.forEach(function(it) {
          if (!seen[it.id]) {
            hist.items.push(it);
            seen[it.id] = true;
          }
        });
      } else {
        hist.items = incoming;
      }
      hist.hasMore = !!(data && data.has_more);
      hist.nextBeforeId = (data && data.next_before_id) || null;
      hist.totalEntries = (data && data.total_entries) || 0;
      hist.cacheSummary = (data && data.cache_summary) || null;
      hist.source = (data && data.source) || '';
      renderHistoryBody();
    }, function(err) {
      if (seq !== hist.reqSeq) return;
      hist.loading = false;
      hist.loadingMore = false;
      hist.error = (err && err.message) || 'Could not load orchestrator history.';
      renderHistoryBody();
    });
  }

  function ensureDetail(item) {
    var key = item.id + ':' + item.end_entry_id + ':' + (item.in_progress ? 'live' : 'done');
    var cur = details[item.id];
    if (cur && cur.key === key && (cur.loading || cur.data)) return;
    details[item.id] = { key: key, loading: true, data: cur && cur.data ? cur.data : null, error: null };
    renderHistoryBody();
    MR.fleet('GET', '/workload/agent/history/' + encodeURIComponent(String(item.id))).then(function(full) {
      details[item.id] = { key: key, loading: false, data: full, error: null };
      renderHistoryBody();
    }, function(err) {
      details[item.id] = {
        key: key,
        loading: false,
        data: cur && cur.data ? cur.data : null,
        error: (err && err.message) || 'Could not load turn details.'
      };
      renderHistoryBody();
    });
  }

  function buildHistoryShell() {
    if (histBuilt) return;
    histBuilt = true;
    MR.clear(historyPanel.body);

    var bar = el('div', 'orch-bar');
    var seg = el('div', 'seg');
    seg.setAttribute('role', 'group');
    seg.setAttribute('aria-label', 'Filter orchestrator history');
    [
      ['all', 'All'],
      ['actions', 'With actions'],
      ['on_demand', 'On-demand'],
      ['poll', 'Polls'],
      ['compaction', 'Compactions']
    ].forEach(function(pair) {
      var btn = MR.button(pair[1], 'seg-btn' + (hist.filter === pair[0] ? ' is-active' : ''), function() {
        if (hist.filter === pair[0]) return;
        hist.filter = pair[0];
        hist.customLoaded = hist.filter !== 'all' || !!(hist.q || '').trim();
        histFilterButtons.forEach(function(b) {
          var on = b.__filter === hist.filter;
          b.classList.toggle('is-active', on);
          b.setAttribute('aria-pressed', on ? 'true' : 'false');
        });
        if (isDefaultHistoryView()) {
          syncHistoryFromDefaultSource();
          renderHistoryBody();
        } else {
          loadHistory(false);
        }
      });
      btn.__filter = pair[0];
      btn.setAttribute('aria-pressed', hist.filter === pair[0] ? 'true' : 'false');
      histFilterButtons.push(btn);
      seg.appendChild(btn);
    });
    bar.appendChild(seg);

    var right = el('div', 'orch-bar-right');
    histSearchInput = el('input', 'orch-search');
    histSearchInput.type = 'search';
    histSearchInput.placeholder = 'Search decisions, thinking, tools, models…';
    histSearchInput.setAttribute('aria-label', 'Search orchestrator history');
    histSearchInput.addEventListener('input', function() {
      hist.q = histSearchInput.value || '';
      if (searchTimer) clearTimeout(searchTimer);
      searchTimer = setTimeout(function() {
        searchTimer = null;
        if (isDefaultHistoryView()) {
          hist.customLoaded = false;
          syncHistoryFromDefaultSource();
          renderHistoryBody();
        } else {
          loadHistory(false);
        }
      }, 240);
    });
    right.appendChild(histSearchInput);

    var refreshBtn = MR.button('Refresh', 'btn btn-sm btn-ghost', function() {
      if (isDefaultHistoryView()) {
        MR.refresh(['agentStatus', 'agentHistory']);
      } else {
        loadHistory(false);
      }
      // Also refresh any currently expanded in-progress turn detail.
      Object.keys(expanded).forEach(function(idStr) {
        if (!expanded[idStr]) return;
        var found = hist.items.find(function(it) { return String(it.id) === idStr; });
        if (found) {
          delete details[found.id];
          ensureDetail(found);
        }
      });
    });
    right.appendChild(refreshBtn);
    bar.appendChild(right);

    historyPanel.body.appendChild(bar);
    historyPanel.body.appendChild(histListWrap);
    historyPanel.body.appendChild(histFootWrap);
  }

  function syncHistoryFromDefaultSource() {
    var src = MR.data('agentHistory');
    if (!src) return;
    hist.items = src.items || [];
    hist.hasMore = !!src.has_more;
    hist.nextBeforeId = src.next_before_id || null;
    hist.totalEntries = src.total_entries || 0;
    hist.cacheSummary = src.cache_summary || null;
    hist.source = src.source || '';
    hist.error = null;
    // Refresh detail cache if an open turn received new steps.
    hist.items.forEach(function(it) {
      if (!expanded[it.id]) return;
      var cur = details[it.id];
      var expectedKey = it.id + ':' + it.end_entry_id + ':' + (it.in_progress ? 'live' : 'done');
      if (!cur || cur.key !== expectedKey) {
        ensureDetail(it);
      }
    });
  }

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

  function fmtBytes(n) {
    n = Number(n) || 0;
    if (n >= 1024 * 1024) return (n / (1024 * 1024)).toFixed(1) + ' MB';
    if (n >= 1024) return (n / 1024).toFixed(1) + ' KB';
    return n + ' B';
  }

  function fmtUtcClock(ms) {
    if (!ms) return '';
    var d = new Date(Number(ms));
    if (isNaN(d.getTime())) return '';
    var p = function(v) { return String(v).padStart(2, '0'); };
    return p(d.getUTCHours()) + ':' + p(d.getUTCMinutes()) + ':' + p(d.getUTCSeconds()) + ' UTC';
  }

  function fmtElapsedMs(startMs, endMs) {
    if (!startMs || !endMs || endMs <= startMs) return '';
    var secs = Math.round((endMs - startMs) / 1000);
    return secs > 0 ? fmt.duration(secs) : '<1s';
  }

  function cacheTone(pct) {
    if (pct === null || pct === undefined) return '';
    if (pct >= 80) return 'ok';
    if (pct < 40) return 'warn';
    return '';
  }

  function triggerLabel(kind) {
    if (kind === 'on_demand') return ['on-demand', 'warn'];
    if (kind === 'manual') return ['manual', 'ok'];
    if (kind === 'compaction') return ['compaction', 'accent'];
    return ['poll', ''];
  }

  function copyButton(label, text) {
    var cp = MR.button(label, 'copy-btn');
    cp.setAttribute('data-copy-text', text || '');
    cp.addEventListener('click', function(e) { e.stopPropagation(); });
    return cp;
  }

  function renderTurnDetail(summaryItem) {
    var box = el('div', 'orch-detail');
    var slot = details[summaryItem.id];
    var item = (slot && slot.data) || summaryItem;

    if (summaryItem.kind === 'compaction') {
      box.appendChild(el('p', 'orch-prose', item.response_text || 'Session compacted.'));
      return box;
    }

    // Metric strip
    var metrics = el('div', 'orch-metrics');
    function addMetric(label, val) {
      var m = el('span');
      m.appendChild(document.createTextNode(label + ': '));
      m.appendChild(el('strong', null, val));
      metrics.appendChild(m);
    }
    if (item.cache_hit_pct !== null && item.cache_hit_pct !== undefined) {
      addMetric('Prefix cache', Number(item.cache_hit_pct).toFixed(1) + '%');
    }
    addMetric('Cached', fmtTokens(item.cache_read_tokens));
    addMetric('New input', fmtTokens(item.input_tokens));
    if (item.reasoning_tokens > 0) addMetric('Reasoning', fmtTokens(item.reasoning_tokens));
    addMetric('Output', fmtTokens(item.output_tokens));
    if (item.llm_call_count) addMetric('LLM calls', String(item.llm_call_count));
    if (item.briefing_bytes > 0) addMetric('Briefing', fmtBytes(item.briefing_bytes));
    var dur = fmtElapsedMs(item.timestamp_ms, item.finished_at_ms);
    if (dur) addMetric('Duration', dur);
    box.appendChild(metrics);

    if (slot && slot.loading && !slot.data) {
      box.appendChild(el('div', 'muted', 'Loading full thinking trace, tool payloads, and briefing…'));
      return box;
    }
    if (slot && slot.error && !slot.data) {
      box.appendChild(L.callout('err', 'Could not load full turn detail:', slot.error));
    }

    // Chronological steps
    var steps = (item.steps && item.steps.length) ? item.steps : [];
    if (steps.length) {
      var stepsWrap = el('div', 'orch-steps');
      var roundNum = 0;
      steps.forEach(function(step, idx) {
        var cls = 'orch-step';
        if (step.role === 'assistant') cls += ' is-assistant';
        else if (step.role === 'tool_result') cls += step.is_error ? ' is-tool-err' : ' is-tool';
        else if (step.role === 'system') cls += ' is-system';

        var card = el('div', cls);
        var head = el('div', 'orch-step-head');
        var label = el('span', 'orch-step-label');
        if (step.role === 'assistant') {
          roundNum += 1;
          label.appendChild(document.createTextNode('Assistant · Round ' + roundNum));
          if (step.model_id) label.appendChild(L.tag(step.model_id, ''));
          if (step.is_error) label.appendChild(L.tag('Error', 'err'));
        } else if (step.role === 'tool_result') {
          label.appendChild(document.createTextNode('Tool result'));
          if (step.tool_name) label.appendChild(L.tag(step.tool_name, step.is_error ? 'err' : 'ok'));
          label.appendChild(L.tag(step.is_error ? 'Error' : 'OK', step.is_error ? 'err' : 'ok'));
        } else {
          label.appendChild(document.createTextNode('System prompt update'));
          label.appendChild(L.tag('Cache reset', 'warn'));
        }
        head.appendChild(label);

        var rightMeta = el('span', 'mono');
        if (step.role === 'assistant') {
          var bits = [];
          if (step.cache_hit_pct !== null && step.cache_hit_pct !== undefined) {
            bits.push(Number(step.cache_hit_pct).toFixed(1) + '% cached');
          }
          bits.push(fmtTokens(step.cache_read_tokens) + ' hit / ' + fmtTokens(step.input_tokens) + ' new');
          if (step.reasoning_tokens > 0) bits.push(fmtTokens(step.reasoning_tokens) + ' think');
          bits.push(fmtTokens(step.output_tokens) + ' out');
          rightMeta.textContent = bits.join(' · ');
        } else if (step.timestamp_ms) {
          rightMeta.textContent = fmtUtcClock(step.timestamp_ms);
        }
        head.appendChild(rightMeta);
        card.appendChild(head);

        // Thinking collapsible block
        if (step.thinking) {
          var foldKey = item.id + ':' + step.entry_id + ':' + idx;
          var thinkFold = el('details', 'orch-fold is-thinking');
          if (openThinking[foldKey]) thinkFold.open = true;
          thinkFold.addEventListener('toggle', function() {
            openThinking[foldKey] = thinkFold.open;
          });
          var sum = el('summary');
          var sumLeft = el('span');
          var tokNote = step.reasoning_tokens > 0
            ? fmtTokens(step.reasoning_tokens) + ' tokens · '
            : '';
          sumLeft.textContent = 'Thinking / reasoning (' + tokNote + fmtTokens(step.thinking_chars || step.thinking.length) + ' chars)';
          sum.appendChild(sumLeft);
          sum.appendChild(copyButton('Copy', step.thinking));
          thinkFold.appendChild(sum);
          var fbody = el('div', 'orch-fold-body');
          fbody.appendChild(el('pre', 'orch-think-text', step.thinking));
          thinkFold.appendChild(fbody);
          card.appendChild(thinkFold);
        }

        // Tool calls made in this assistant step
        if (step.tool_calls && step.tool_calls.length) {
          var tcList = el('div', 'orch-tool-calls');
          step.tool_calls.forEach(function(tc) {
            var tcCard = el('div', 'orch-tool-card');
            tcCard.appendChild(el('div', 'orch-tool-name', 'call: ' + tc.name));
            if (tc.arguments_json) {
              tcCard.appendChild(el('pre', 'orch-pre', tc.arguments_json));
            }
            tcList.appendChild(tcCard);
          });
          card.appendChild(tcList);
        }

        // Assistant response text or tool result body
        if (step.text) {
          if (step.role === 'tool_result') {
            if (step.text.length > 500 && !step.is_error) {
              var trFold = el('details', 'orch-fold');
              var trSum = el('summary');
              trSum.appendChild(el('span', null, 'Tool output (' + fmtBytes(step.text.length) + ')'));
              trSum.appendChild(copyButton('Copy', step.text));
              trFold.appendChild(trSum);
              var trBody = el('div', 'orch-fold-body');
              trBody.appendChild(el('pre', 'orch-pre', step.text));
              trFold.appendChild(trBody);
              card.appendChild(trFold);
            } else {
              card.appendChild(el('pre', 'orch-pre', step.text));
            }
          } else {
            card.appendChild(el('p', 'orch-prose', step.text));
          }
        }

        stepsWrap.appendChild(card);
      });
      box.appendChild(stepsWrap);
    } else if (item.response_text) {
      box.appendChild(el('p', 'orch-prose', item.response_text));
    }

    // Input briefing collapsible drawer
    if (item.briefing_text) {
      var bFold = el('details', 'orch-fold');
      var bSum = el('summary');
      bSum.appendChild(el('span', null, 'Input system briefing (' + fmtBytes(item.briefing_bytes || item.briefing_text.length) + ')'));
      bSum.appendChild(copyButton('Copy briefing', item.briefing_text));
      bFold.appendChild(bSum);
      var bBody = el('div', 'orch-fold-body');
      bBody.appendChild(el('pre', 'orch-pre', item.briefing_text));
      bFold.appendChild(bBody);
      box.appendChild(bFold);
    }

    return box;
  }

  function computeHistRenderKey(connected, hostedOnline, isAgentic, beat) {
    var anyOpen = Object.keys(expanded).some(function(k) { return !!expanded[k]; });
    return JSON.stringify({
      loading: hist.loading,
      loadingMore: hist.loadingMore,
      error: hist.error,
      filter: hist.filter,
      q: hist.q,
      hasMore: hist.hasMore,
      nextBeforeId: hist.nextBeforeId,
      totalEntries: hist.totalEntries,
      source: hist.source,
      connected: connected,
      hostedOnline: hostedOnline,
      isAgentic: isAgentic,
      // Avoid redrawing open thinking drawers on 30s relative-time ticks.
      beat: anyOpen ? 0 : beat,
      items: hist.items.map(function(it) {
        var slot = details[it.id];
        return [
          it.id,
          it.end_entry_id,
          it.in_progress,
          it.tool_call_count,
          it.llm_call_count,
          it.cache_hit_pct,
          !!expanded[it.id],
          slot ? [slot.key, slot.loading, !!slot.data, slot.error] : null
        ];
      })
    });
  }

  function renderHistoryBody() {
    buildHistoryShell();
    var agentStatus = MR.data('agentStatus');
    var connected = !!(agentStatus && agentStatus.connected);
    var hostedOnline = !!(agentStatus && agentStatus.hosted_agent_online);
    var isAgentic = agentStatus && agentStatus.orchestrator_mode === 'agentic';

    historyPanel.count(hist.totalEntries ? hist.items.length + ' / ' + hist.totalEntries + ' entries' : hist.items.length);

    var rKey = computeHistRenderKey(connected, hostedOnline, isAgentic, L.beat());
    if (rKey === lastHistRenderKey) return;
    lastHistRenderKey = rKey;

    MR.clear(histListWrap);
    MR.clear(histFootWrap);

    if (hist.loading && !hist.items.length) {
      histListWrap.appendChild(L.skeleton());
      return;
    }
    if (hist.error && !hist.items.length) {
      histListWrap.appendChild(L.empty(null, hist.error));
      return;
    }
    if (!hist.items.length) {
      var emptyMsg = (hist.filter !== 'all' || (hist.q || '').trim())
        ? 'No orchestration turns match the current filter.'
        : connected
          ? 'No completed turns yet. Click "Run check now" or wait for the next periodic poll or demand event.'
          : hostedOnline
            ? (isAgentic
                ? 'Hosted orchestrator is waking up your session — turns will appear here shortly.'
                : 'Switch to Agentic mode below and pick a model to activate the hosted orchestrator.')
            : 'Start the modelrelay-agent daemon to begin orchestration turns.';
      histListWrap.appendChild(L.empty(null, emptyMsg));
      return;
    }

    var list = el('div', 'orch-list');
    hist.items.forEach(function(item) {
      var isOpen = !!expanded[item.id];
      var wrap = el('div', 'orch-item' + (isOpen ? ' is-open' : '') + (item.kind === 'compaction' ? ' is-compaction' : ''));

      var headBtn = el('button', 'orch-head');
      headBtn.type = 'button';
      headBtn.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
      headBtn.addEventListener('click', function() {
        expanded[item.id] = !expanded[item.id];
        if (expanded[item.id]) {
          ensureDetail(item);
        }
        renderHistoryBody();
      });

      headBtn.appendChild(el('span', 'orch-chev', '▸'));

      var main = el('div', 'orch-head-main');
      var top = el('div', 'orch-head-top');
      var trig = triggerLabel(item.trigger_kind);
      top.appendChild(L.tag(trig[0], trig[1]));
      top.appendChild(el('span', 'orch-id', '#' + item.id));
      top.appendChild(el('span', 'orch-title', item.trigger_summary || ('Turn #' + item.id)));
      if (item.in_progress) top.appendChild(L.tag('Thinking now…', 'warn'));
      if (item.has_error) top.appendChild(L.tag('Error', 'err'));
      if (item.system_mutated) top.appendChild(L.tag('Legacy sys prompt change', 'warn', 'A mid-session system prompt update occurred in this older turn.'));
      main.appendChild(top);

      if (item.tool_names && item.tool_names.length) {
        var tcChips = el('div', 'chips');
        item.tool_names.forEach(function(name) {
          tcChips.appendChild(L.tag(name, 'ok'));
        });
        main.appendChild(tcChips);
      }

      var previewText = item.response_text
        ? item.response_text
        : item.in_progress
          ? 'Reasoning in progress — click to inspect completed steps and thinking so far…'
          : item.tool_call_count > 0
            ? 'Executed ' + fmt.plural(item.tool_call_count, 'tool call') + '.'
            : '';
      if (previewText) {
        main.appendChild(el('div', 'orch-preview', previewText));
      }
      headBtn.appendChild(main);

      var side = el('div', 'orch-head-side');
      var tsUnix = item.finished_at_ms ? Math.floor(item.finished_at_ms / 1000) : (item.timestamp_ms ? Math.floor(item.timestamp_ms / 1000) : 0);
      var clock = fmtUtcClock(item.timestamp_ms || item.finished_at_ms);
      side.appendChild(el('div', 'orch-meta', (tsUnix ? fmt.ago(tsUnix) : '') + (clock ? ' · ' + clock : '')));

      var badges = el('div', 'orch-badges');
      if (item.kind === 'turn') {
        if (item.cache_hit_pct !== null && item.cache_hit_pct !== undefined) {
          badges.appendChild(L.tag(Number(item.cache_hit_pct).toFixed(1) + '% cached', cacheTone(item.cache_hit_pct)));
        }
        if (item.reasoning_tokens > 0 || item.thinking_chars > 0) {
          var thLabel = item.reasoning_tokens > 0
            ? 'Thought ' + fmtTokens(item.reasoning_tokens)
            : 'Thought';
          badges.appendChild(L.tag(thLabel, 'accent', 'Click to expand thinking trace'));
        }
      }
      if (badges.childNodes.length) side.appendChild(badges);

      if (item.kind === 'turn' && (item.input_tokens || item.output_tokens || item.cache_read_tokens)) {
        side.appendChild(el('div', 'orch-meta',
          (item.model_id ? item.model_id + ' · ' : '') +
          fmtTokens(item.input_tokens) + ' new / ' + fmtTokens(item.output_tokens) + ' out'));
      }
      headBtn.appendChild(side);
      wrap.appendChild(headBtn);

      if (isOpen) {
        wrap.appendChild(renderTurnDetail(item));
      }
      list.appendChild(wrap);
    });
    histListWrap.appendChild(list);

    // Pagination footer
    var foot = el('div', 'orch-foot');
    var footInfo = 'Showing ' + fmt.plural(hist.items.length, 'item');
    if (hist.totalEntries) {
      footInfo += ' · ' + hist.totalEntries + ' durable entries (' + (hist.source === 'postgres' ? 'PostgreSQL' : 'memory') + ')';
    }
    foot.appendChild(el('span', null, footInfo));
    if (hist.hasMore && hist.nextBeforeId) {
      var moreBtn = MR.button(hist.loadingMore ? 'Loading…' : 'Load older turns', 'btn btn-sm btn-secondary', function() {
        loadHistory(true);
      });
      moreBtn.disabled = !!hist.loadingMore;
      foot.appendChild(moreBtn);
    }
    histFootWrap.appendChild(foot);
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
    pollField.appendChild(el('div', 'field-help', 'Default 150s (2m 30s). Reaching a scale-up threshold or receiving a request that cannot fit also wakes the agent.'));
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
    cdField.appendChild(el('div', 'field-help', 'Groups repeated demand events for each model.'));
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
    instrField.appendChild(el('div', 'field-help', 'Delivered append-only in briefings (on startup, after compaction, or when changed) so editing instructions never invalidates your KV prefix cache.'));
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
    [notice, stats, historyPanel.node, notesPanel.node, configPanel.node, setupPanel.node, telemetryPanel.node]
      .forEach(function(n) { root.appendChild(n); });
  }

  function render() {
    build();
    var settings = MR.data('settings');
    var agentStatus = MR.data('agentStatus');
    var snap = MR.data('workloadSnapshot');
    var fleet = L.fleetProblem();
    var beat = L.beat();

    if (isDefaultHistoryView()) {
      syncHistoryFromDefaultSource();
    }

    if (fleet && fleet.missing) {
      L.draw(notice, [fleet], function() { return L.callout('', null, fleet.text); });
      stats.hidden = configPanel.node.hidden = setupPanel.node.hidden = telemetryPanel.node.hidden =
        notesPanel.node.hidden = historyPanel.node.hidden = true;
      headerActions.hidden = true;
      return;
    }

    stats.hidden = configPanel.node.hidden = telemetryPanel.node.hidden =
      notesPanel.node.hidden = historyPanel.node.hidden = false;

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

    // Compute prefix cache hit rate from Postgres cache_summary (most accurate) or heartbeat usage
    var cs = hist.cacheSummary;
    var cachedTok = cs && cs.total_calls > 0 ? cs.total_cache_read_tokens : (report && report.usage ? report.usage.cache_read_tokens || 0 : 0);
    var inputTok = cs && cs.total_calls > 0 ? cs.total_input_tokens : (report && report.usage ? report.usage.input_tokens || 0 : 0);
    var outTok = cs && cs.total_calls > 0 ? cs.total_output_tokens : (report && report.usage ? report.usage.output_tokens || 0 : 0);
    var totalPromptTok = cachedTok + inputTok;
    var hitPct = totalPromptTok > 0 ? (cachedTok / totalPromptTok) * 100 : null;
    var cacheSub = totalPromptTok > 0
      ? fmtTokens(cachedTok) + ' cached · ' + fmtTokens(inputTok) + ' new · ' + fmtTokens(outTok) + ' out'
      : 'no usage yet';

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
        label: 'Prefix cache hit',
        value: hitPct !== null ? hitPct.toFixed(1) + '%' : '—',
        meter: hitPct,
        tone: hitPct !== null ? (hitPct >= 80 ? 'ok' : hitPct < 50 ? 'warn' : null) : null,
        sub: cacheSub
      }
    ];
    L.draw(stats, [tiles, beat], function() { return tiles.map(L.stat); });

    // ── Everlasting history & thinking explorer ──
    renderHistoryBody();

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

    // Update panel header status pill
    L.draw(configPanel.tools, [agentStatus && agentStatus.connected, agentStatus && agentStatus.hosted_agent_online, agentStatus && agentStatus.orchestrator_mode, report && report.state], function() {
      return stateBadge(agentStatus);
    });
  }

  MR.page('orchestrator', {
    needs: ['settings', 'agentStatus', 'agentHistory', 'workloadSnapshot', 'models', 'instances'],
    render: render
  });
})();
