use super::{
    FleetPanelConfig, RoutingPanelConfig, page_shell_full, render_fleet_panel, render_routing_panel,
};

/// Build the live OSS admin dashboard page (used by `modelrelay-web` standalone
/// and mounted under `/admin/dashboard`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn dashboard_page() -> String {
    let dashboard_css = r#"
    .oss-page {
      --oss-chrome-bg: linear-gradient(180deg, rgba(16, 20, 32, 0.78) 0%, rgba(11, 14, 22, 0.45) 100%);
      --oss-dot-color: rgba(148, 163, 184, 0.14);
      --oss-surface: #0d1018;
      --oss-surface-border: rgba(255, 255, 255, 0.08);
      --oss-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.045);
      --oss-well: rgba(255, 255, 255, 0.024);
      --oss-well-hover: rgba(255, 255, 255, 0.048);
      --oss-hairline: rgba(148, 163, 184, 0.12);
      --oss-shadow: 0 1px 2px rgba(0, 0, 0, 0.35), 0 12px 30px rgba(0, 0, 0, 0.22);
      position: relative;
      padding-bottom: 64px;
      overflow-x: clip;
    }
    @media (prefers-color-scheme: light) {
      :root:not([data-theme="dark"]) .oss-page {
        --oss-chrome-bg: linear-gradient(180deg, #ffffff 0%, #faf8f4 100%);
        --oss-dot-color: rgba(15, 23, 42, 0.08);
        --oss-surface: #ffffff;
        --oss-surface-border: rgba(15, 23, 42, 0.09);
        --oss-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.92);
        --oss-well: #f7f5f0;
        --oss-well-hover: #efece4;
        --oss-hairline: rgba(15, 23, 42, 0.085);
        --oss-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.045);
      }
      :root:not([data-theme="dark"]) .oss-chrome::before {
        background: radial-gradient(ellipse at 50% 0%, rgba(67, 56, 202, 0.075) 0%, rgba(2, 132, 199, 0.03) 48%, transparent 74%);
      }
    }
    :root[data-theme="light"] .oss-page {
      --oss-chrome-bg: linear-gradient(180deg, #ffffff 0%, #faf8f4 100%);
      --oss-dot-color: rgba(15, 23, 42, 0.08);
      --oss-surface: #ffffff;
      --oss-surface-border: rgba(15, 23, 42, 0.09);
      --oss-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.92);
      --oss-well: #f7f5f0;
      --oss-well-hover: #efece4;
      --oss-hairline: rgba(15, 23, 42, 0.085);
      --oss-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.045);
    }
    :root[data-theme="light"] .oss-chrome::before {
      background: radial-gradient(ellipse at 50% 0%, rgba(67, 56, 202, 0.075) 0%, rgba(2, 132, 199, 0.03) 48%, transparent 74%);
    }

    /* ── Full-Bleed App Chrome ── */
    .oss-chrome {
      position: relative;
      background: var(--oss-chrome-bg);
      border-bottom: 1px solid var(--oss-hairline);
      overflow: hidden;
    }
    .oss-chrome::before {
      content: ''; position: absolute; inset: 0; pointer-events: none;
      background: radial-gradient(ellipse at 50% -20%, rgba(99, 102, 241, 0.14) 0%, rgba(56, 189, 248, 0.045) 48%, transparent 75%);
    }
    .oss-chrome::after {
      content: ''; position: absolute; inset: 0; pointer-events: none;
      background-image: radial-gradient(var(--oss-dot-color) 1px, transparent 1px);
      background-size: 22px 22px;
      mask-image: linear-gradient(180deg, rgba(0, 0, 0, 0.65) 0%, transparent 100%);
      -webkit-mask-image: linear-gradient(180deg, rgba(0, 0, 0, 0.65) 0%, transparent 100%);
    }
    .oss-chrome > .container { position: relative; z-index: 1; }

    .dash-top {
      display: flex; justify-content: space-between; align-items: center;
      gap: 16px; flex-wrap: wrap;
      padding: 20px 0 14px;
    }
    .dash-top-left { min-width: 0; }
    .dash-title-lockup { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; margin-bottom: 4px; }
    .dash-top h1 { font-size: 1.52rem; font-weight: 800; letter-spacing: -0.035em; line-height: 1.12; margin: 0; color: var(--text-strong); }
    .dash-top p { color: var(--text-secondary); font-size: 0.82rem; margin: 0; }
    .dash-actions { display: flex; gap: 8px; flex-wrap: wrap; }

    .oss-status-pill {
      display: inline-flex; align-items: center; gap: 7px;
      padding: 3px 10px; border-radius: 999px;
      background: var(--oss-surface); border: 1px solid var(--oss-surface-border);
      font-size: 0.73rem; font-weight: 600; color: var(--text-secondary); white-space: nowrap;
    }
    .oss-status-pill.ok { color: var(--success-fg); border-color: rgba(5, 150, 105, 0.32); background: var(--success-soft); }
    .oss-status-pill.fail { color: var(--danger-fg); border-color: rgba(220, 38, 38, 0.32); background: var(--danger-soft); }

    /* ── Flush Workspace Tabs ── */
    .oss-tabs-bar { display: flex; align-items: center; justify-content: space-between; gap: 14px; }
    .oss-tabs { display: flex; align-items: center; gap: 4px; overflow-x: auto; scrollbar-width: none; }
    .oss-tabs::-webkit-scrollbar { display: none; }
    .oss-tab {
      position: relative; display: inline-flex; align-items: center; gap: 7px;
      padding: 10px 13px 11px; background: transparent; border: none; border-radius: 8px 8px 0 0;
      color: var(--text-secondary); font-family: inherit; font-size: 0.85rem; font-weight: 600;
      cursor: pointer; white-space: nowrap; transition: color 0.14s ease, background 0.14s ease;
    }
    .oss-tab:hover { color: var(--text-strong); background: var(--oss-well); }
    .oss-tab svg { width: 15px; height: 15px; opacity: 0.72; flex-shrink: 0; transition: opacity 0.14s ease; }
    .oss-tab.is-active { color: var(--text-strong); }
    .oss-tab.is-active svg { opacity: 1; color: var(--accent-bright); }
    .oss-tab.is-active::after {
      content: ''; position: absolute; left: 8px; right: 8px; bottom: 0; height: 2px;
      border-radius: 2px 2px 0 0;
      background: linear-gradient(90deg, var(--accent-bright), var(--cyan));
    }

    .oss-main { padding-top: 18px; }
    .oss-panel[hidden] { display: none !important; }
    .oss-panel { display: flex; flex-direction: column; gap: 16px; }

    /* ── Compact Fleet Status Strip ── */
    .kpi-grid {
      display: grid; grid-template-columns: repeat(5, minmax(0, 1fr));
      background: var(--oss-surface); border: 1px solid var(--oss-surface-border);
      border-radius: 13px; overflow: hidden;
      box-shadow: var(--oss-surface-sheen), var(--oss-shadow);
    }
    .kpi-card { padding: 11px 16px; min-width: 0; }
    .kpi-card + .kpi-card { border-left: 1px solid var(--oss-hairline); }
    .kpi-label {
      font-size: 0.65rem; font-weight: 700; text-transform: uppercase;
      letter-spacing: 0.085em; color: var(--text-muted);
    }
    .kpi-val {
      font-size: 1.12rem; font-weight: 750; letter-spacing: -0.03em; margin-top: 2px;
      font-variant-numeric: tabular-nums; color: var(--text-strong);
      white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
    }
    .kpi-val.ok { color: var(--success); }
    .kpi-val.warn { color: var(--warning); }
    .kpi-val.err { color: var(--danger); }

    .config-bar {
      display: flex; gap: 12px; align-items: center; flex-wrap: wrap;
      padding: 12px 16px;
      background: var(--oss-surface); border: 1px solid var(--oss-surface-border);
      border-radius: 12px;
      box-shadow: var(--oss-surface-sheen), var(--oss-shadow);
    }
    .config-field { display: inline-flex; align-items: center; gap: 8px; flex: 1 1 240px; min-width: 0; }
    .config-bar label {
      font-size: 0.69rem; font-weight: 700; color: var(--text-muted);
      text-transform: uppercase; letter-spacing: 0.07em; white-space: nowrap;
    }
    .config-bar input {
      flex: 1; min-width: 0; padding: 7px 11px;
      background: var(--bg-input); border: 1px solid var(--border-strong);
      border-radius: 8px; color: var(--text-primary);
      font-family: var(--font-mono); font-size: 0.81rem;
    }
    .config-bar input:focus { border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-soft); outline: none; }

    .panel {
      background: var(--oss-surface); border: 1px solid var(--oss-surface-border);
      border-radius: 14px; padding: 20px 22px;
      box-shadow: var(--oss-surface-sheen), var(--oss-shadow);
    }
    .panel-head {
      display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap;
      margin-bottom: 14px;
    }
    .panel h2 {
      font-size: 1.02rem; font-weight: 700; letter-spacing: -0.02em; margin: 0; color: var(--text-strong);
      display: inline-flex; align-items: center; gap: 9px;
    }
    .dot {
      width: 8px; height: 8px; border-radius: 50%; background: var(--success);
      box-shadow: 0 0 0 3px var(--success-soft); display: inline-block;
    }

    .empty-state {
      color: var(--text-muted); text-align: center; padding: 24px 16px; font-size: 0.86rem;
      background: var(--oss-well); border: 1px dashed var(--border-strong); border-radius: 12px;
    }

    .stat-row { display: flex; align-items: center; gap: 12px; margin-bottom: 10px; }
    .stat-label { min-width: 110px; color: var(--text-secondary); font-size: 0.84rem; font-family: var(--font-mono); }
    .stat-bar { flex: 1; height: 8px; background: var(--oss-hairline); border-radius: 999px; overflow: hidden; }
    .stat-fill { display: block; height: 100%; background: linear-gradient(90deg, var(--accent), var(--cyan)); border-radius: 999px; transition: width 0.25s; }
    .stat-num { min-width: 28px; text-align: right; font-weight: 700; font-variant-numeric: tabular-nums; font-size: 0.85rem; }

    .key-create { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; margin-bottom: 14px; }
    .key-create input {
      flex: 1 1 200px; min-width: 0; padding: 8px 12px;
      background: var(--bg-input); border: 1px solid var(--border-strong);
      border-radius: 8px; color: var(--text-primary); font-size: 0.85rem;
    }
    .oss-key-list {
      display: flex; flex-direction: column;
      border: 1px solid var(--oss-hairline); border-radius: 11px;
      background: var(--oss-well); overflow: hidden;
    }
    .oss-key-item {
      display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap;
      padding: 13px 15px; transition: background 0.14s ease;
    }
    .oss-key-item + .oss-key-item { border-top: 1px solid var(--oss-hairline); }
    .oss-key-item:hover { background: var(--oss-well-hover); }
    .oss-key-meta { display: flex; flex-direction: column; gap: 4px; min-width: 0; }
    .oss-key-top { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
    .oss-key-top strong { font-size: 0.87rem; color: var(--text-strong); font-family: var(--font-mono); overflow-wrap: anywhere; }
    .oss-key-sub { font-size: 0.76rem; color: var(--text-muted); display: flex; gap: 10px; flex-wrap: wrap; }
    .key-create-note { font-size: 0.8rem; color: var(--text-muted); margin: 8px 0 12px; line-height: 1.5; }

    .secret-box {
      margin-bottom: 14px; padding: 14px 76px 14px 16px; background: var(--bg-code);
      border: 1px solid var(--accent-border); border-radius: 10px;
      font-family: var(--font-mono); font-size: 0.83rem; color: #a5b4fc;
      word-break: break-all; position: relative;
    }
    .secret-box .warn { display: block; margin-top: 6px; font-family: var(--font-sans); font-size: 0.78rem; color: var(--warning); }
    .secret-box .copy-btn { position: absolute; top: 10px; right: 10px; }

    @media (max-width: 960px) {
      .kpi-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
      .kpi-card + .kpi-card { border-left: none; }
      .kpi-card:nth-child(2n) { border-left: 1px solid var(--oss-hairline); }
      .kpi-card:nth-child(n+3) { border-top: 1px solid var(--oss-hairline); }
    }
    @media (max-width: 640px) {
      .oss-page { padding-bottom: 44px; }
      .dash-top { padding: 15px 0 11px; gap: 11px; }
      .dash-top h1 { font-size: 1.36rem; }
      .panel { padding: 16px 14px; border-radius: 13px; }
      .config-field { flex-basis: 100%; }
    }
    "#;

    let dashboard_js = r#"
(function() {
  const POLL_MS = 4000;
  let adminToken = localStorage.getItem('mr_admin_token') || '';
  let serverUrl = localStorage.getItem('mr_server_url') || '';
  let latestWorkers = null;
  const $ = s => document.querySelector(s);

  // OSS Workspace Tabs
  const tabBtns = Array.from(document.querySelectorAll('.js-oss-tab'));
  const tabPanels = Array.from(document.querySelectorAll('.oss-panel[data-tab-panel]'));
  function activateTab(name) {
    if (!tabBtns.length) return;
    const valid = tabBtns.some(b => b.dataset.ossTab === name);
    if (!valid) name = tabBtns[0].dataset.ossTab;
    tabBtns.forEach(b => {
      const on = b.dataset.ossTab === name;
      b.classList.toggle('is-active', on);
      b.setAttribute('aria-selected', on ? 'true' : 'false');
    });
    tabPanels.forEach(p => { p.hidden = p.dataset.tabPanel !== name; });
  }
  tabBtns.forEach(b => b.addEventListener('click', () => activateTab(b.dataset.ossTab)));
  activateTab((window.location.hash || '').replace(/^#/, '') || 'overview');

  function baseUrl() { return serverUrl || window.location.origin; }
  function authHeaders() {
    const h = { 'Content-Type': 'application/json' };
    if (adminToken) h['Authorization'] = 'Bearer ' + adminToken;
    return h;
  }
  function fmtDuration(secs) {
    if (secs < 60) return Math.floor(secs) + 's';
    if (secs < 3600) return Math.floor(secs / 60) + 'm ' + Math.floor(secs % 60) + 's';
    return Math.floor(secs / 3600) + 'h ' + Math.floor((secs % 3600) / 60) + 'm';
  }
  function fmtTs(ts) { return ts ? new Date(ts * 1000).toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' }) : 'Never'; }
  function escHtml(s) { const d = document.createElement('div'); d.textContent = s; return d.innerHTML; }

  function renderMergedWorkers() {
    const el = $('#workers-body');
    if (!el || !latestWorkers) return;
    const rtMap = {};
    (window.__mrLastRoutingWorkers || []).forEach(rw => { rtMap[rw.worker_id] = rw; });
    const merged = latestWorkers.map(w => {
      const rw = rtMap[w.worker_id];
      return Object.assign({}, w, rw ? {
        avg_ttft_ms: rw.avg_ttft_ms,
        warm_prefix_count: rw.warm_prefix_count,
        provider: w.provider || rw.provider
      } : {});
    });
    if (typeof window.__mrRenderWorkerCards === 'function') {
      window.__mrRenderWorkerCards(el, merged, {
        emptyText: 'No GPU workers connected yet.',
        emptyCtaHref: '/setup',
        emptyCtaLabel: '+ Connect a Worker'
      });
    }
  }

  window.addEventListener('mr:routing-updated', renderMergedWorkers);

  function initConfig() {
    const tokenInput = $('#cfg-token');
    const urlInput = $('#cfg-url');
    tokenInput.value = adminToken;
    urlInput.value = serverUrl;
    tokenInput.addEventListener('change', () => { adminToken = tokenInput.value.trim(); localStorage.setItem('mr_admin_token', adminToken); pollAll(); });
    urlInput.addEventListener('change', () => { serverUrl = urlInput.value.trim().replace(/\/+$/, ''); localStorage.setItem('mr_server_url', serverUrl); pollAll(); });
  }

  async function pollHealth() {
    try {
      const r = await fetch(baseUrl() + '/health');
      if (!r.ok) throw new Error(r.status);
      const d = await r.json();
      const st = d.status === 'ok' ? 'Healthy' : (d.status || '\u2014');
      $('#h-status').textContent = st;
      $('#h-status').className = 'kpi-val ' + (d.status === 'ok' ? 'ok' : 'warn');
      $('#h-version').textContent = d.version || '\u2014';
      $('#h-workers').textContent = d.workers_connected ?? '\u2014';
      $('#h-workers').className = 'kpi-val ' + ((d.workers_connected || 0) > 0 ? 'ok' : 'warn');
      $('#h-queue').textContent = d.queue_depth ?? '\u2014';
      $('#h-queue').className = 'kpi-val ' + ((d.queue_depth || 0) > 0 ? 'warn' : 'ok');
      $('#h-uptime').textContent = fmtDuration(d.uptime_secs || 0);
      $('#cfg-status').textContent = 'Connected';
      $('#cfg-status').className = 'oss-status-pill ok';
    } catch (_) {
      $('#h-status').textContent = 'error';
      $('#h-status').className = 'kpi-val err';
      $('#cfg-status').textContent = 'Disconnected';
      $('#cfg-status').className = 'oss-status-pill fail';
    }
  }

  async function pollWorkers() {
    const el = $('#workers-body');
    if (!adminToken) { el.innerHTML = '<div class="empty-state">Enter your admin token in Queue &amp; Settings to inspect connected GPU workers.</div>'; return; }
    try {
      const r = await fetch(baseUrl() + '/admin/workers', { headers: authHeaders() });
      if (r.status === 403) { el.innerHTML = '<div class="empty-state" style="color:var(--danger);">Invalid admin token.</div>'; return; }
      if (!r.ok) throw new Error(r.status);
      latestWorkers = (await r.json()).workers || [];
      renderMergedWorkers();
    } catch (_) {
      el.innerHTML = '<div class="empty-state" style="color:var(--danger);">Failed to load workers.</div>';
    }
  }

  async function pollStats() {
    const el = $('#stats-body');
    if (!adminToken) { el.innerHTML = '<div class="empty-state">Enter your admin token below to inspect queue stats.</div>'; return; }
    try {
      const r = await fetch(baseUrl() + '/admin/stats', { headers: authHeaders() });
      if (r.status === 403) { el.innerHTML = '<div class="empty-state" style="color:var(--danger);">Invalid admin token.</div>'; return; }
      if (!r.ok) throw new Error(r.status);
      const d = await r.json();
      const qd = d.queue_depth || {};
      const providers = Object.keys(qd);
      if (!providers.length) { el.innerHTML = '<div class="empty-state">Queue is empty &mdash; all requests dispatched immediately.</div>'; return; }
      const maxQ = Math.max(1, ...providers.map(p => qd[p]));
      el.innerHTML = providers.map(p => {
        const pct = Math.round((qd[p] / maxQ) * 100);
        return '<div class="stat-row"><span class="stat-label">' + escHtml(p) + '</span><div class="stat-bar"><span class="stat-fill" style="width:' + pct + '%"></span></div><span class="stat-num">' + qd[p] + '</span></div>';
      }).join('');
    } catch (_) {
      el.innerHTML = '<div class="empty-state" style="color:var(--danger);">Failed to load stats.</div>';
    }
  }

  async function pollKeys() {
    const el = $('#keys-body');
    if (!adminToken) { el.innerHTML = '<div class="empty-state">Enter your admin token in Queue &amp; Settings to manage API keys.</div>'; return; }
    try {
      const r = await fetch(baseUrl() + '/admin/keys', { headers: authHeaders() });
      if (r.status === 403) { el.innerHTML = '<div class="empty-state" style="color:var(--danger);">Invalid admin token.</div>'; return; }
      if (!r.ok) throw new Error(r.status);
      const keys = (await r.json()).keys || [];
      if (!keys.length) { el.innerHTML = '<div class="empty-state">No API keys created yet.</div>'; return; }
      let html = '<div class="oss-key-list">';
      for (const k of keys) {
        const status = k.revoked ? '<span class="badge badge-cancel">Revoked</span>' : '<span class="badge badge-active">Active</span>';
        const revokeBtn = k.revoked ? '' : '<button type="button" class="btn btn-sm btn-danger js-revoke-key" data-key-id="' + escHtml(k.id) + '" data-key-name="' + escHtml(k.name) + '">Revoke</button>';
        html += '<div class="oss-key-item"><div class="oss-key-meta"><div class="oss-key-top"><strong>' + escHtml(k.name) + '</strong><code>' + escHtml(k.prefix) + '\u2026</code>' + status + '</div><div class="oss-key-sub"><span>Account <code>' + escHtml(k.account_id || 'relay') + '</code></span><span>Created ' + fmtTs(k.created_at) + '</span><span>Last used ' + fmtTs(k.last_used_at) + '</span></div></div>' + revokeBtn + '</div>';
      }
      el.innerHTML = html + '</div>';
      el.querySelectorAll('.js-revoke-key').forEach(btn => btn.addEventListener('click', () => window.__revokeKey(btn.dataset.keyId, btn.dataset.keyName)));
    } catch (_) {
      el.innerHTML = '<div class="empty-state" style="color:var(--danger);">Failed to load keys.</div>';
    }
  }

  window.__createKey = async function() {
    const nameInput = $('#new-key-name');
    const name = nameInput.value.trim();
    if (!name) { nameInput.focus(); return; }
    try {
      // This page is the relay's own account, so its keys are made there.
      const r = await fetch(baseUrl() + '/admin/keys', { method: 'POST', headers: authHeaders(), body: JSON.stringify({ name, account_id: 'relay' }) });
      if (!r.ok) throw new Error(r.status);
      const d = await r.json();
      nameInput.value = '';
      const box = document.createElement('div');
      box.className = 'secret-box';
      const copyBtn = document.createElement('button');
      copyBtn.type = 'button';
      copyBtn.className = 'copy-btn';
      copyBtn.textContent = 'Copy';
      copyBtn.addEventListener('click', () => {
        navigator.clipboard.writeText(d.secret);
        copyBtn.textContent = 'Copied';
        copyBtn.classList.add('copied');
      });
      box.appendChild(copyBtn);
      box.appendChild(document.createTextNode(d.secret));
      const warn = document.createElement('span');
      warn.className = 'warn';
      warn.textContent = 'Copy this key now \u2014 it is only displayed once.';
      box.appendChild(warn);
      const container = $('#new-key-secret');
      container.textContent = '';
      container.appendChild(box);
      pollKeys();
    } catch (e) {
      alert('Failed to create key: ' + e.message);
    }
  };

  window.__revokeKey = async function(id, name) {
    if (!confirm('Revoke API key "' + name + '"? This cannot be undone.')) return;
    try {
      const r = await fetch(baseUrl() + '/admin/keys/' + encodeURIComponent(id), { method: 'DELETE', headers: authHeaders() });
      if (!r.ok && r.status !== 204) throw new Error(r.status);
      pollKeys();
    } catch (e) {
      alert('Failed to revoke key: ' + e.message);
    }
  };

  function pollAll() {
    const tasks = [pollHealth(), pollWorkers(), pollStats(), pollKeys()];
    if (typeof window.__mrPollRouting === 'function') tasks.push(window.__mrPollRouting());
    if (typeof window.__mrPollFleet === 'function') tasks.push(window.__mrPollFleet());
    return Promise.all(tasks);
  }
  initConfig();
  pollAll();
  setInterval(pollAll, POLL_MS);
})();
    "#;

    let fleet_panel = render_fleet_panel(&FleetPanelConfig {
        api_base: String::new(),
        csrf_token: None,
        use_oss_admin_auth: true,
    });
    let routing_panel = render_routing_panel(&RoutingPanelConfig {
        get_url: String::new(),
        save_url: String::new(),
        save_method: "PUT".to_string(),
        csrf_token: None,
        use_oss_admin_auth: true,
        show_workers_table: false,
        sync_worker_kpi_id: None,
    });

    let body = format!(
        r#"<div class="oss-page">
    <header class="oss-chrome">
      <div class="container">
        <div class="dash-top">
          <div class="dash-top-left">
            <div class="dash-title-lockup">
              <h1>Control Plane</h1>
              <span id="cfg-status" class="oss-status-pill">&mdash;</span>
            </div>
            <p>Self-hosted GPU fleet telemetry, smart multi-worker routing, and API key management.</p>
          </div>
          <div class="dash-actions">
            <a href="/setup" class="btn btn-sm">+ Connect Machine</a>
            <a href="/integrate" class="btn btn-sm btn-secondary">Pi &amp; API Setup</a>
          </div>
        </div>

        <div class="oss-tabs-bar">
          <div class="oss-tabs" role="tablist" aria-label="Self-hosted dashboard sections">
            <button type="button" class="oss-tab is-active js-oss-tab" role="tab" aria-selected="true" data-oss-tab="overview">
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="2" y="2" width="5" height="5" rx="1.2"/><rect x="9" y="2" width="5" height="5" rx="1.2"/><rect x="2" y="9" width="5" height="5" rx="1.2"/><rect x="9" y="9" width="5" height="5" rx="1.2"/></svg>
              <span>Overview</span>
            </button>
            <button type="button" class="oss-tab js-oss-tab" role="tab" aria-selected="false" data-oss-tab="keys">
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="5.5" cy="8" r="3"/><path d="M8.5 8H14M12 8v2.2M14 8v1.6"/></svg>
              <span>API Keys</span>
            </button>
            <button type="button" class="oss-tab js-oss-tab" role="tab" aria-selected="false" data-oss-tab="virtual-models">
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4.5 12.5h7a3 3 0 0 0 .4-5.97 4 4 0 0 0-7.7-.9A3.5 3.5 0 0 0 4.5 12.5Z"/><path d="M8 7.2v3.3M6.5 9l1.5 1.5L9.5 9"/></svg>
              <span>Virtual Models</span>
            </button>
            <button type="button" class="oss-tab js-oss-tab" role="tab" aria-selected="false" data-oss-tab="settings">
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M2.5 5h11M2.5 11h11"/><circle cx="6" cy="5" r="1.5"/><circle cx="10.5" cy="11" r="1.5"/></svg>
              <span>Queue &amp; Settings</span>
            </button>
          </div>
        </div>
      </div>
    </header>

    <div class="oss-main">
      <div class="container">
        <div class="oss-panel" data-tab-panel="overview" role="tabpanel">
          <div class="kpi-grid">
            <div class="kpi-card"><div class="kpi-label">Status</div><div id="h-status" class="kpi-val">&mdash;</div></div>
            <div class="kpi-card"><div class="kpi-label">Version</div><div id="h-version" class="kpi-val">&mdash;</div></div>
            <div class="kpi-card"><div class="kpi-label">Workers</div><div id="h-workers" class="kpi-val">&mdash;</div></div>
            <div class="kpi-card"><div class="kpi-label">Queue Depth</div><div id="h-queue" class="kpi-val">&mdash;</div></div>
            <div class="kpi-card"><div class="kpi-label">Uptime</div><div id="h-uptime" class="kpi-val">&mdash;</div></div>
          </div>

          <div class="panel">
            <div class="panel-head"><h2><span class="dot"></span> Connected Machines</h2></div>
            <div id="workers-body"><div class="empty-state">Loading&hellip;</div></div>
          </div>

          {}
        </div>

        <div class="oss-panel" data-tab-panel="keys" role="tabpanel" hidden>
          <div class="panel">
            <div class="panel-head"><h2>API Keys</h2></div>
            <div class="key-create">
              <input id="new-key-name" type="text" placeholder="Key name (e.g. pi-laptop)">
              <button type="button" class="btn btn-sm" onclick="window.__createKey()">Create Key</button>
            </div>
            <p class="key-create-note">A key made here is in the relay&rsquo;s own account, <code>relay</code>: it reaches the machines that joined with the worker secret and everything this page shows. Keys in any other account reach only that account&rsquo;s machines and models, and are made with <code>POST /admin/keys</code>.</p>
            <div id="new-key-secret"></div>
            <div id="keys-body"><div class="empty-state">Loading&hellip;</div></div>
          </div>
        </div>

        <div class="oss-panel" data-tab-panel="virtual-models" role="tabpanel" hidden>
          {}
        </div>

        <div class="oss-panel" data-tab-panel="settings" role="tabpanel" hidden>
          <div class="config-bar">
            <div class="config-field">
              <label for="cfg-token">Admin Token</label>
              <input id="cfg-token" type="password" placeholder="MODELRELAY_ADMIN_TOKEN">
            </div>
            <div class="config-field">
              <label for="cfg-url">Server URL</label>
              <input id="cfg-url" type="text" placeholder="(same origin)">
            </div>
          </div>
          <div class="panel">
            <div class="panel-head"><h2>Queue Depth</h2></div>
            <div id="stats-body"><div class="empty-state">Loading&hellip;</div></div>
          </div>
        </div>
      </div>
    </div>
    </div>"#,
        routing_panel.html, fleet_panel.html
    );

    let extra_css = format!(
        "<style>{dashboard_css}</style>\n{}\n{}",
        routing_panel.css, fleet_panel.css
    );
    let extra_body_end = format!(
        "{}\n{}\n<script>{dashboard_js}</script>",
        routing_panel.js, fleet_panel.js
    );

    page_shell_full(
        "Dashboard",
        "/dashboard",
        &body,
        true,
        &extra_css,
        &extra_body_end,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oss_dashboard_embeds_shared_smart_routing_panel() {
        let html = dashboard_page();
        assert!(html.contains("Smart Multi-Worker Routing"));
        assert!(html.contains("+ Tie Models Together"));
        assert!(html.contains("mr-rt-telemetry"));
        assert!(html.contains(r#""useOssAdminAuth":true"#));
    }

    #[test]
    fn oss_dashboard_has_a_virtual_models_tab_with_the_fleet_panel() {
        let html = dashboard_page();
        assert!(html.contains(r#"data-oss-tab="virtual-models""#));
        assert!(html.contains(r#"data-tab-panel="virtual-models""#));
        assert!(html.contains("mr-fl-section"));
        assert!(html.contains("__mrFleetPanelConfig"));
        assert!(html.contains("__mrPollFleet"));
    }

    #[test]
    fn oss_dashboard_makes_its_keys_in_the_relays_own_account_by_name() {
        let html = dashboard_page();
        // Every key names its account; one that names none is refused.
        assert!(html.contains("JSON.stringify({ name, account_id: 'relay' })"));
        assert!(!html.contains("JSON.stringify({ name })"));
    }
}
