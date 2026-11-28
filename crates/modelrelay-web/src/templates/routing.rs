//! Shared Smart Multi-Worker Routing dashboard panel.
//!
//! Rendered identically in both the self-hosted `modelrelay-web` dashboard and
//! the hosted `modelrelay-cloud` dashboard (for both admins and subscribers).
//! Uses zero external JS/CSS dependencies, respects the shared light/dark theme
//! tokens from `BASE_CSS`, and communicates with the single unified server
//! routing contract (`RoutingStateResponse` / `UpdateRoutingConfigRequest`).

use serde::Serialize;

/// Runtime configuration passed to the shared Smart Routing UI component.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingPanelConfig {
    /// Endpoint for `GET` routing state (used when `use_oss_admin_auth` is `false`).
    pub get_url: String,
    /// Endpoint for saving routing config (used when `use_oss_admin_auth` is `false`).
    pub save_url: String,
    /// HTTP method for saving config (`"PUT"` for `/admin/routing`, `"POST"` for Cloud `/dashboard/routing`).
    pub save_method: String,
    /// Optional CSRF token sent via `X-CSRF-Token` header on save requests.
    pub csrf_token: Option<String>,
    /// When `true`, read `mr_admin_token` and `mr_server_url` from `localStorage`
    /// and target `<serverUrl || origin>/admin/routing`.
    pub use_oss_admin_auth: bool,
    /// When `true`, render the Connected Machines (Speed & Prefix Cache) card inside the panel.
    pub show_workers_table: bool,
    /// Optional DOM element ID of a KPI counter (e.g. `"sub-kpi-workers"`) to sync with live worker count.
    pub sync_worker_kpi_id: Option<String>,
}

/// Rendered CSS, HTML, and JavaScript fragments for embedding the shared routing panel.
#[derive(Debug, Clone)]
pub struct RoutingPanelAssets {
    /// Inline `<style>` block containing `.mr-rt-*` rules.
    pub css: String,
    /// Dashboard section HTML markup (telemetry, exact models, custom groups, modal).
    pub html: String,
    /// Inline `<script>` block bootstrapping and driving the panel.
    pub js: String,
}

/// Render the shared Smart Multi-Worker Routing dashboard UI assets.
#[must_use]
pub fn render_routing_panel(config: &RoutingPanelConfig) -> RoutingPanelAssets {
    let config_json = serde_json::to_string(config)
        .unwrap_or_else(|_| "{}".to_string())
        .replace("</", "<\\/");

    let css = format!("<style>{ROUTING_CSS}</style>");
    let html = if config.show_workers_table {
        ROUTING_HTML.replace("<!--WORKERS_CARD-->", ROUTING_WORKERS_CARD_HTML)
    } else {
        ROUTING_HTML.replace("<!--WORKERS_CARD-->", "")
    };
    let js = format!(
        "<script>window.__mrRoutingPanelConfig = {config_json};</script>\n<script>{ROUTING_JS}</script>"
    );

    RoutingPanelAssets { css, html, js }
}

const ROUTING_WORKERS_CARD_HTML: &str = r#"
  <div class="mr-rt-surface mr-rt-fleet-surface">
    <div class="mr-rt-head">
      <div class="mr-rt-head-title">
        <div class="mr-rt-title-row">
          <h2><span class="mr-rt-live-dot" aria-hidden="true"></span> Connected Machines &amp; Cache Telemetry</h2>
          <span class="mr-rt-count-pill" id="mr-rt-workers-count">&mdash;</span>
        </div>
        <p class="mr-rt-sub">Live slot occupancy, EWMA time-to-first-token, and warm KV prefix nodes per GPU box.</p>
      </div>
    </div>
    <div id="mr-rt-workers-body"><div class="mr-rt-empty">Loading connected machines&hellip;</div></div>
  </div>
"#;

const ROUTING_HTML: &str = r##"
<section class="mr-rt-section" id="smart-routing-section" aria-label="Smart Multi-Worker Routing">
  <!--WORKERS_CARD-->
  <div class="mr-rt-surface">
    <div class="mr-rt-head">
      <div class="mr-rt-head-title">
        <div class="mr-rt-title-row">
          <h2>Smart Multi-Worker Routing</h2>
          <span id="mr-rt-multi-banner" class="mr-rt-active-pill" hidden></span>
        </div>
        <p class="mr-rt-sub">Keeps sequential turns warm in KV cache and spills concurrent bursts to idle machines.</p>
      </div>
      <div class="mr-rt-head-actions">
        <button type="button" class="btn btn-sm btn-secondary" id="mr-rt-edit-default-btn">Edit Default Policy</button>
        <button type="button" class="btn btn-sm" id="mr-rt-new-group-btn">+ Tie Models Together</button>
      </div>
    </div>

    <div id="mr-rt-toast" class="mr-rt-toast" role="status" aria-live="polite" hidden></div>

    <div class="mr-rt-telemetry" id="mr-rt-telemetry">
      <div class="mr-rt-kpi mr-rt-kpi--ring">
        <div class="mr-rt-kpi-main">
          <div class="mr-rt-kpi-label">Verified Cache Hit</div>
          <div class="mr-rt-kpi-val" id="mr-rt-kpi-verified">&mdash;</div>
          <div class="mr-rt-kpi-sub" id="mr-rt-kpi-verified-sub">awaiting token usage</div>
        </div>
        <div class="mr-rt-ring-wrap" aria-hidden="true">
          <svg class="mr-rt-ring" viewBox="0 0 48 48">
            <defs>
              <linearGradient id="mr-rt-ring-grad" x1="0%" y1="0%" x2="100%" y2="100%">
                <stop offset="0%" stop-color="#34d399"/>
                <stop offset="100%" stop-color="#38bdf8"/>
              </linearGradient>
            </defs>
            <circle class="mr-rt-ring-bg" cx="24" cy="24" r="19"></circle>
            <circle class="mr-rt-ring-fg" id="mr-rt-verified-arc" cx="24" cy="24" r="19" stroke-dasharray="119.38" stroke-dashoffset="119.38"></circle>
          </svg>
        </div>
      </div>

      <div class="mr-rt-kpi">
        <div class="mr-rt-kpi-label">Prefix Hit Rate</div>
        <div class="mr-rt-kpi-val" id="mr-rt-kpi-hitrate">&mdash;</div>
        <div class="mr-rt-comp-bar" id="mr-rt-hit-bar" aria-hidden="true">
          <span class="mr-rt-comp-seg mr-rt-comp-hits" id="mr-rt-seg-hits" style="width:0%"></span>
          <span class="mr-rt-comp-seg mr-rt-comp-spills" id="mr-rt-seg-spills" style="width:0%"></span>
          <span class="mr-rt-comp-seg mr-rt-comp-cold" id="mr-rt-seg-cold" style="width:0%"></span>
        </div>
        <div class="mr-rt-kpi-sub" id="mr-rt-kpi-hitrate-sub">0 routed</div>
      </div>

      <div class="mr-rt-kpi">
        <div class="mr-rt-kpi-label">Avg Matched Prefix</div>
        <div class="mr-rt-kpi-val" id="mr-rt-kpi-avgmatch">&mdash;</div>
        <div class="mr-rt-kpi-sub" id="mr-rt-kpi-avgmatch-sub">0 tracked nodes</div>
      </div>

      <div class="mr-rt-kpi">
        <div class="mr-rt-kpi-label">Concurrent Spillovers</div>
        <div class="mr-rt-kpi-val" id="mr-rt-kpi-spills">0</div>
        <div class="mr-rt-kpi-sub" id="mr-rt-kpi-spills-sub">bursts fanned to peers</div>
      </div>
    </div>

    <div class="mr-rt-toolbar">
      <button type="button" class="mr-rt-default-pill" id="mr-rt-default-trigger" title="Click to edit default routing policy">
        <span class="mr-rt-toolbar-tag">Default Policy</span>
        <strong id="mr-rt-default-summary">Prefix-Aware &middot; Spill on Busy</strong>
      </button>
      <label class="mr-rt-switch" for="mr-rt-debug-headers">
        <input type="checkbox" id="mr-rt-debug-headers">
        <span class="mr-rt-switch-track" aria-hidden="true"><span class="mr-rt-switch-thumb"></span></span>
        <span class="mr-rt-switch-text">Expose <code>X-ModelRelay-*</code> debug headers</span>
      </label>
    </div>

    <div class="mr-rt-block">
      <div class="mr-rt-subhead">
        <div class="mr-rt-subhead-left">
          <h3>Exact Models &amp; Unified Pools</h3>
          <span class="mr-rt-count-pill" id="mr-rt-models-count">0</span>
        </div>
        <span class="mr-rt-subhead-hint">Exact model IDs group automatically; click Configure to override policy per model.</span>
      </div>
      <div id="mr-rt-models-body"><div class="mr-rt-empty">Loading live models&hellip;</div></div>
    </div>

    <div class="mr-rt-block mr-rt-block--groups">
      <div class="mr-rt-subhead">
        <div class="mr-rt-subhead-left">
          <h3>Custom Model Groups</h3>
          <span class="mr-rt-count-pill" id="mr-rt-groups-count">0</span>
        </div>
        <span class="mr-rt-subhead-hint">Share one policy across models or pool differently-named backends under a single model ID.</span>
      </div>
      <div id="mr-rt-groups-body"><div class="mr-rt-empty">No custom groups configured yet.</div></div>
    </div>
  </div>

  <div class="mr-rt-backdrop" id="mr-rt-modal-backdrop" hidden>
    <div class="mr-rt-modal" role="dialog" aria-modal="true" aria-labelledby="mr-rt-modal-title">
      <div class="mr-rt-modal-head">
        <div style="min-width:0;">
          <h3 id="mr-rt-modal-title">Configure Routing</h3>
          <p id="mr-rt-modal-subtitle" class="mr-rt-sub"></p>
        </div>
        <button type="button" class="mr-rt-close" id="mr-rt-modal-close" aria-label="Close">&times;</button>
      </div>
      <div id="mr-rt-modal-error" class="mr-rt-error" hidden></div>
      <div class="mr-rt-modal-body" id="mr-rt-modal-body"></div>
      <div class="mr-rt-modal-foot" id="mr-rt-modal-foot"></div>
    </div>
  </div>
</section>
"##;

#[allow(clippy::too_many_lines)]
const ROUTING_CSS: &str = r#"
    .mr-rt-section,
    .mr-node-grid {
      --mr-surface: #0d1018;
      --mr-surface-border: rgba(255, 255, 255, 0.08);
      --mr-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.05);
      --mr-well: rgba(255, 255, 255, 0.024);
      --mr-well-strong: rgba(255, 255, 255, 0.048);
      --mr-hairline: rgba(148, 163, 184, 0.12);
      --mr-ring-track: rgba(148, 163, 184, 0.16);
      --mr-pip-empty: rgba(148, 163, 184, 0.18);
      --mr-shadow: 0 1px 2px rgba(0, 0, 0, 0.4), 0 12px 32px rgba(0, 0, 0, 0.24);
    }
    .mr-rt-section { margin-bottom: 0; }
    @media (prefers-color-scheme: light) {
      :root:not([data-theme="dark"]) .mr-rt-section,
      :root:not([data-theme="dark"]) .mr-node-grid {
        --mr-surface: #ffffff;
        --mr-surface-border: rgba(15, 23, 42, 0.085);
        --mr-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.9);
        --mr-well: #f7f5f0;
        --mr-well-strong: #efece4;
        --mr-hairline: rgba(15, 23, 42, 0.085);
        --mr-ring-track: rgba(15, 23, 42, 0.1);
        --mr-pip-empty: rgba(15, 23, 42, 0.13);
        --mr-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.04);
      }
    }
    :root[data-theme="light"] .mr-rt-section,
    :root[data-theme="light"] .mr-node-grid {
      --mr-surface: #ffffff;
      --mr-surface-border: rgba(15, 23, 42, 0.085);
      --mr-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.9);
      --mr-well: #f7f5f0;
      --mr-well-strong: #efece4;
      --mr-hairline: rgba(15, 23, 42, 0.085);
      --mr-ring-track: rgba(15, 23, 42, 0.1);
      --mr-pip-empty: rgba(15, 23, 42, 0.13);
      --mr-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.04);
    }

    .mr-rt-section [hidden],
    .mr-rt-backdrop[hidden],
    .mr-rt-modal [hidden] {
      display: none !important;
    }

    .mr-rt-surface {
      background: var(--mr-surface);
      border: 1px solid var(--mr-surface-border);
      border-radius: 15px;
      padding: 20px 22px;
      box-shadow: var(--mr-surface-sheen), var(--mr-shadow);
    }
    .mr-rt-fleet-surface { margin-bottom: 18px; }

    .mr-rt-head {
      display: flex; justify-content: space-between; align-items: flex-start;
      gap: 14px; flex-wrap: wrap; margin-bottom: 14px;
    }
    .mr-rt-head-title { min-width: 0; flex: 1 1 320px; }
    .mr-rt-title-row {
      display: flex; align-items: center; gap: 10px; flex-wrap: wrap; margin-bottom: 3px;
    }
    .mr-rt-head h2 {
      font-size: 1.04rem; font-weight: 700; letter-spacing: -0.02em;
      margin: 0; color: var(--text-strong);
      display: inline-flex; align-items: center; gap: 9px;
    }
    .mr-rt-live-dot {
      width: 8px; height: 8px; border-radius: 50%; background: var(--success);
      box-shadow: 0 0 0 3px var(--success-soft); display: inline-block; flex-shrink: 0;
      animation: mr-live-pulse 2.6s ease-in-out infinite;
    }
    .mr-rt-live-dot.is-idle {
      background: var(--warning);
      box-shadow: 0 0 0 3px var(--warning-soft);
      animation: none;
    }
    @keyframes mr-live-pulse {
      0%, 100% { box-shadow: 0 0 0 3px var(--success-soft); }
      50% { box-shadow: 0 0 0 6px rgba(52, 211, 153, 0.06); }
    }
    .mr-rt-active-pill {
      display: inline-flex; align-items: center; gap: 6px;
      padding: 2px 10px; border-radius: 999px;
      background: var(--accent-soft); border: 1px solid var(--accent-border);
      color: var(--accent-fg); font-size: 0.73rem; font-weight: 600;
    }
    .mr-rt-active-pill::before {
      content: ''; width: 6px; height: 6px; border-radius: 50%; background: var(--accent-bright);
    }
    .mr-rt-sub { font-size: 0.84rem; color: var(--text-secondary); margin: 0; line-height: 1.48; }
    .mr-rt-muted { color: var(--text-muted); }
    .mr-rt-head-actions { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; flex-shrink: 0; }

    .mr-rt-toast {
      margin-bottom: 14px; padding: 10px 14px; border-radius: 10px;
      font-size: 0.84rem; font-weight: 600;
      background: var(--success-soft); color: var(--success-fg);
      border: 1px solid rgba(5, 150, 105, 0.35);
    }
    .mr-rt-toast.err {
      background: var(--danger-soft); color: var(--danger-fg);
      border-color: rgba(220, 38, 38, 0.35);
    }

    /* ── Borderless Hairline Telemetry Ribbon ── */
    .mr-rt-telemetry {
      display: grid; grid-template-columns: repeat(4, minmax(0, 1fr));
      background: var(--mr-well);
      border: 1px solid var(--mr-hairline);
      border-radius: 12px;
      margin-bottom: 12px;
      overflow: hidden;
    }
    .mr-rt-kpi {
      padding: 14px 16px;
      position: relative;
      display: flex; flex-direction: column; justify-content: center;
      min-width: 0;
    }
    .mr-rt-kpi + .mr-rt-kpi { border-left: 1px solid var(--mr-hairline); }
    .mr-rt-kpi--ring {
      flex-direction: row; align-items: center; justify-content: space-between; gap: 10px;
    }
    .mr-rt-kpi-main { min-width: 0; }
    .mr-rt-kpi-label {
      font-size: 0.68rem; font-weight: 700; text-transform: uppercase;
      letter-spacing: 0.07em; color: var(--text-muted);
    }
    .mr-rt-kpi-val {
      font-size: 1.45rem; font-weight: 750; letter-spacing: -0.03em; line-height: 1.15;
      color: var(--text-strong); margin-top: 4px; font-variant-numeric: tabular-nums;
    }
    .mr-rt-kpi-val.is-great { color: var(--success); }
    .mr-rt-kpi-sub {
      font-size: 0.75rem; color: var(--text-muted); margin-top: 4px; line-height: 1.32;
      font-variant-numeric: tabular-nums;
    }
    .mr-rt-ring-wrap { width: 46px; height: 46px; flex-shrink: 0; }
    .mr-rt-ring { width: 46px; height: 46px; transform: rotate(-90deg); display: block; }
    .mr-rt-ring-bg { fill: none; stroke: var(--mr-ring-track); stroke-width: 4.2; }
    .mr-rt-ring-fg {
      fill: none; stroke: url(#mr-rt-ring-grad); stroke-width: 4.2; stroke-linecap: round;
      transition: stroke-dashoffset 0.45s cubic-bezier(0.22, 1, 0.36, 1);
    }
    .mr-rt-comp-bar {
      display: flex; gap: 2px; height: 5px; border-radius: 999px;
      background: var(--mr-ring-track); overflow: hidden; margin-top: 6px; max-width: 148px;
    }
    .mr-rt-comp-seg { display: block; height: 100%; transition: width 0.35s ease; }
    .mr-rt-comp-hits { background: var(--success); }
    .mr-rt-comp-spills { background: var(--cyan); }
    .mr-rt-comp-cold { background: var(--accent-bright); opacity: 0.65; }

    /* ── Policy Toolbar + Modern Toggle Switch ── */
    .mr-rt-toolbar {
      display: flex; justify-content: space-between; align-items: center; gap: 12px; flex-wrap: wrap;
      padding: 9px 14px; border-radius: 10px;
      background: var(--mr-well); border: 1px solid var(--mr-hairline);
      margin-bottom: 18px; font-size: 0.81rem;
    }
    .mr-rt-default-pill {
      display: inline-flex; align-items: center; gap: 8px; flex-wrap: wrap;
      color: var(--text-primary); background: transparent; border: none; padding: 0;
      font-family: inherit; font-size: inherit; cursor: pointer; text-align: left;
    }
    .mr-rt-default-pill:hover strong { color: var(--accent-bright); }
    .mr-rt-toolbar-tag {
      font-size: 0.68rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.06em;
      color: var(--text-muted); padding: 2px 7px; border-radius: 5px;
      background: var(--mr-well-strong); border: 1px solid var(--mr-hairline);
    }
    .mr-rt-switch {
      display: inline-flex; align-items: center; gap: 9px; cursor: pointer;
      user-select: none; color: var(--text-secondary); font-size: 0.8rem; position: relative;
    }
    .mr-rt-switch input {
      position: absolute; opacity: 0; width: 1px; height: 1px; pointer-events: none;
    }
    .mr-rt-switch-track {
      width: 34px; height: 19px; border-radius: 999px;
      background: var(--mr-ring-track); border: 1px solid var(--border-strong);
      position: relative; flex-shrink: 0; transition: background 0.18s ease, border-color 0.18s ease;
    }
    .mr-rt-switch-thumb {
      position: absolute; top: 2px; left: 2px; width: 13px; height: 13px; border-radius: 50%;
      background: var(--text-secondary); transition: transform 0.18s ease, background 0.18s ease;
    }
    .mr-rt-switch input:checked + .mr-rt-switch-track {
      background: var(--accent); border-color: var(--accent);
    }
    .mr-rt-switch input:checked + .mr-rt-switch-track .mr-rt-switch-thumb {
      transform: translateX(15px); background: #ffffff;
    }
    .mr-rt-switch input:focus-visible + .mr-rt-switch-track {
      outline: 2px solid var(--accent-bright); outline-offset: 2px;
    }
    .mr-rt-switch-text code { font-size: 0.77rem; }

    /* ── Subsections ── */
    .mr-rt-block { margin-top: 2px; }
    .mr-rt-block--groups { margin-top: 20px; padding-top: 18px; border-top: 1px solid var(--mr-hairline); }
    .mr-rt-subhead {
      display: flex; justify-content: space-between; align-items: baseline; gap: 10px;
      flex-wrap: wrap; margin-bottom: 10px;
    }
    .mr-rt-subhead-left { display: inline-flex; align-items: center; gap: 8px; }
    .mr-rt-subhead h3 {
      font-size: 0.76rem; font-weight: 700; text-transform: uppercase;
      letter-spacing: 0.07em; color: var(--text-secondary); margin: 0;
    }
    .mr-rt-count-pill {
      display: inline-flex; align-items: center; justify-content: center;
      min-width: 20px; height: 19px; padding: 0 6px; border-radius: 999px;
      background: var(--mr-well-strong); border: 1px solid var(--mr-hairline);
      font-size: 0.72rem; font-weight: 700; color: var(--text-secondary);
      font-variant-numeric: tabular-nums;
    }
    .mr-rt-subhead-hint { font-size: 0.78rem; color: var(--text-muted); }

    .mr-rt-empty {
      color: var(--text-muted); text-align: center; padding: 22px 16px;
      font-size: 0.86rem; background: var(--mr-well);
      border: 1px dashed var(--border-strong); border-radius: 12px;
    }

    /* ── Connected Machine Hardware Node Cards (Shared across Admin, Subscriber, OSS) ── */
    .mr-node-grid {
      display: grid; grid-template-columns: repeat(auto-fit, minmax(300px, 1fr)); gap: 14px;
    }
    .mr-node-card {
      background: var(--mr-well); border: 1px solid var(--mr-hairline);
      border-radius: 12px; padding: 14px 16px;
      display: flex; flex-direction: column; gap: 11px;
      transition: border-color 0.15s ease, background 0.15s ease;
    }
    .mr-node-card:hover { border-color: var(--border-strong); background: var(--mr-well-strong); }
    .mr-node-top {
      display: flex; justify-content: space-between; align-items: center; gap: 10px;
    }
    .mr-node-id { display: flex; align-items: center; gap: 8px; min-width: 0; }
    .mr-node-led {
      width: 9px; height: 9px; border-radius: 50%; flex-shrink: 0;
      background: var(--success); box-shadow: 0 0 0 3px var(--success-soft);
    }
    .mr-node-led.busy { background: var(--warning); box-shadow: 0 0 0 3px var(--warning-soft); }
    .mr-node-led.draining { background: var(--warning); box-shadow: 0 0 0 3px var(--warning-soft); }
    .mr-node-name {
      font-size: 0.94rem; font-weight: 700; color: var(--text-strong);
      letter-spacing: -0.015em; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
    }
    .mr-node-prov {
      font-family: var(--font-mono); font-size: 0.69rem; color: var(--text-muted);
      padding: 1px 6px; border-radius: 4px; background: var(--bg-hover);
      border: 1px solid var(--mr-hairline); flex-shrink: 0;
    }
    .mr-node-slots { display: flex; align-items: center; gap: 10px; }
    .mr-slot-pips { display: flex; gap: 5px; flex: 1; }
    .mr-slot-pip {
      display: block; flex: 1; height: 6px; border-radius: 999px;
      background: var(--mr-pip-empty); transition: background 0.2s ease;
    }
    .mr-slot-pip.filled { background: linear-gradient(90deg, var(--accent), var(--cyan)); }
    .mr-slot-pip.saturated { background: var(--warning); }
    .mr-slot-bar {
      flex: 1; height: 6px; border-radius: 999px; background: var(--mr-pip-empty); overflow: hidden;
    }
    .mr-slot-bar-fill {
      display: block; height: 100%; border-radius: 999px;
      background: linear-gradient(90deg, var(--accent), var(--cyan));
    }
    .mr-slot-bar-fill.saturated { background: var(--warning); }
    .mr-slot-num {
      font-family: var(--font-mono); font-size: 0.75rem; font-weight: 600;
      color: var(--text-secondary); font-variant-numeric: tabular-nums; white-space: nowrap;
    }
    .mr-node-stats {
      display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 8px;
      padding: 9px 12px; border-radius: 9px;
      background: var(--mr-surface); border: 1px solid var(--mr-hairline);
    }
    .mr-node-stat-lbl {
      font-size: 0.64rem; font-weight: 700; text-transform: uppercase;
      letter-spacing: 0.06em; color: var(--text-muted); white-space: nowrap;
    }
    .mr-node-stat-val {
      font-size: 0.89rem; font-weight: 700; color: var(--text-strong);
      font-variant-numeric: tabular-nums; margin-top: 2px;
      display: inline-flex; align-items: center; gap: 5px;
    }
    .mr-warm-dot {
      width: 6px; height: 6px; border-radius: 50%; background: var(--success); display: inline-block;
    }
    .mr-node-models { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; }

    /* ── Exact Models & Unified Pools Route Cards ── */
    .mr-rt-model-list {
      display: flex; flex-direction: column;
      border: 1px solid var(--mr-hairline); border-radius: 12px; overflow: hidden;
      background: var(--mr-well);
    }
    .mr-rt-model-row {
      padding: 14px 16px; display: flex; flex-direction: column; gap: 10px;
      transition: background 0.14s ease;
    }
    .mr-rt-model-row--pool {
      box-shadow: inset 3px 0 0 var(--cyan);
    }
    .mr-rt-model-row + .mr-rt-model-row { border-top: 1px solid var(--mr-hairline); }
    .mr-rt-model-row:hover { background: var(--mr-well-strong); }

    .mr-rt-model-top {
      display: flex; justify-content: space-between; align-items: center; gap: 12px; flex-wrap: wrap;
    }
    .mr-rt-model-ident {
      display: flex; align-items: center; gap: 8px; flex-wrap: wrap; min-width: 0;
    }
    .mr-rt-model-id {
      font-family: var(--font-mono); font-size: 0.91rem; font-weight: 700;
      color: var(--text-strong); letter-spacing: -0.01em; overflow-wrap: break-word;
    }
    .mr-rt-pool-label {
      font-size: 0.78rem; color: var(--text-muted); font-weight: 500;
    }
    .mr-rt-copy-mini {
      display: inline-flex; align-items: center; justify-content: center;
      width: 24px; height: 24px; border-radius: 6px;
      background: transparent; border: 1px solid transparent;
      color: var(--text-muted); cursor: pointer; padding: 0;
      transition: color 0.15s, background 0.15s, border-color 0.15s;
    }
    .mr-rt-copy-mini:hover {
      color: var(--text-strong); background: var(--bg-hover); border-color: var(--mr-hairline);
    }
    .mr-rt-copy-mini.copied { color: var(--success); border-color: rgba(5, 150, 105, 0.35); background: var(--success-soft); }

    .mr-rt-model-right {
      display: flex; align-items: center; gap: 12px; flex-wrap: wrap; margin-left: auto;
    }
    .mr-rt-policy-meta {
      text-align: right; line-height: 1.3;
    }
    .mr-rt-strat-name { font-weight: 600; color: var(--text-strong); font-size: 0.81rem; }
    .mr-rt-strat-sub { font-size: 0.73rem; color: var(--text-muted); }
    .mr-rt-cfg-btn { white-space: nowrap; flex-shrink: 0; }

    /* Worker Routing Lanes inside each Model Row */
    .mr-rt-lane-list { display: flex; flex-direction: column; gap: 6px; }
    .mr-rt-lane {
      display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap;
      padding: 8px 12px; border-radius: 9px;
      background: var(--mr-surface); border: 1px solid var(--mr-hairline);
    }
    .mr-rt-lane.err { border-color: rgba(220, 38, 38, 0.45); }
    .mr-rt-lane-left {
      display: flex; align-items: center; gap: 8px; flex-wrap: wrap; min-width: 0;
    }
    .mr-rt-chip-dot {
      width: 7px; height: 7px; border-radius: 50%; flex-shrink: 0; background: var(--text-muted);
    }
    .mr-rt-chip-dot.loaded { background: var(--success); box-shadow: 0 0 0 3px var(--success-soft); }
    .mr-rt-chip-dot.unloaded { background: var(--warning); box-shadow: 0 0 0 3px var(--warning-soft); }
    .mr-rt-chip-name { font-weight: 650; font-size: 0.83rem; color: var(--text-strong); }
    .mr-rt-native-map {
      font-family: var(--font-mono); font-size: 0.75rem; color: var(--text-secondary);
      padding: 1px 7px; border-radius: 5px; background: var(--mr-well);
      border: 1px solid var(--mr-hairline);
    }
    .mr-rt-lane-metrics {
      display: flex; align-items: center; gap: 10px; flex-wrap: wrap;
      font-variant-numeric: tabular-nums;
    }
    .mr-rt-stat {
      font-family: var(--font-mono); font-size: 0.74rem; color: var(--text-secondary);
      white-space: nowrap;
    }
    .mr-rt-stat.muted { color: var(--text-muted); }
    .mr-rt-stat-sep {
      width: 3px; height: 3px; border-radius: 50%; background: var(--border-strong); flex-shrink: 0;
    }
    .mr-rt-metric {
      display: inline-flex; align-items: center; gap: 4px;
      padding: 2px 8px; border-radius: 6px;
      background: var(--mr-well); border: 1px solid var(--mr-hairline);
      font-family: var(--font-mono); font-size: 0.72rem; font-weight: 600; color: var(--text-secondary);
      white-space: nowrap;
    }
    .mr-rt-metric.ok { background: var(--success-soft); border-color: rgba(5, 150, 105, 0.28); color: var(--success-fg); }
    .mr-rt-metric.warn { background: var(--warning-soft); border-color: rgba(217, 119, 6, 0.28); color: var(--warning-fg); }
    .mr-rt-metric.accent { background: var(--accent-soft); border-color: var(--accent-border); color: var(--accent-fg); }
    .mr-rt-metric.err { background: var(--danger-soft); border-color: rgba(220, 38, 38, 0.35); color: var(--danger-fg); }
    .mr-rt-metric.muted { color: var(--text-muted); font-weight: 500; }

    /* ── Custom Model Groups (Compact Architectural Row) ── */
    .mr-rt-group-list {
      display: flex; flex-direction: column;
      border: 1px solid var(--mr-hairline); border-radius: 12px; overflow: hidden;
      background: var(--mr-well);
    }
    .mr-rt-group-card {
      display: flex; justify-content: space-between; align-items: center; gap: 12px; flex-wrap: wrap;
      padding: 11px 15px;
      transition: background 0.14s ease;
    }
    .mr-rt-group-card + .mr-rt-group-card { border-top: 1px solid var(--mr-hairline); }
    .mr-rt-group-card:hover { background: var(--mr-well-strong); }
    .mr-rt-group-info { min-width: 0; flex: 1 1 320px; display: flex; flex-direction: column; gap: 6px; }
    .mr-rt-group-title { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
    .mr-rt-group-title strong { color: var(--text-strong); font-size: 0.88rem; letter-spacing: -0.01em; }
    .mr-rt-group-meta { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
    .mr-rt-group-targets { display: flex; flex-wrap: wrap; gap: 5px; align-items: center; }
    .mr-rt-target-pill {
      display: inline-flex; align-items: center; gap: 5px;
      padding: 2px 8px; border-radius: 6px;
      background: var(--accent-soft); border: 1px solid var(--accent-border);
      font-family: var(--font-mono); font-size: 0.73rem; color: var(--accent-fg);
      max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
    }
    .mr-rt-target-pill--copy { cursor: pointer; transition: background 0.14s, color 0.14s; }
    .mr-rt-target-pill--copy:hover { background: var(--accent); color: #ffffff; border-color: var(--accent); }
    .mr-rt-group-actions { display: flex; gap: 6px; flex-shrink: 0; }

    /* ── Modal ── */
    .mr-rt-backdrop {
      position: fixed; inset: 0; z-index: 500;
      background: rgba(5, 7, 12, 0.76); backdrop-filter: blur(6px); -webkit-backdrop-filter: blur(6px);
      display: flex; align-items: center; justify-content: center; padding: 20px;
    }
    .mr-rt-modal {
      width: 100%; max-width: 700px; max-height: 90vh;
      display: flex; flex-direction: column;
      background: var(--bg-surface); border: 1px solid var(--border-strong);
      border-radius: 18px; box-shadow: 0 28px 70px rgba(0, 0, 0, 0.55); overflow: hidden;
    }
    .mr-rt-modal-head {
      display: flex; justify-content: space-between; align-items: flex-start; gap: 12px;
      padding: 18px 22px 14px; border-bottom: 1px solid var(--border);
    }
    .mr-rt-modal-head h3 { font-size: 1.08rem; font-weight: 700; letter-spacing: -0.02em; color: var(--text-strong); margin: 0 0 3px; }
    .mr-rt-close {
      background: transparent; border: 1px solid var(--border); border-radius: 8px;
      color: var(--text-secondary); font-size: 1.25rem; line-height: 1;
      width: 32px; height: 32px; cursor: pointer; flex-shrink: 0;
      display: inline-flex; align-items: center; justify-content: center;
    }
    .mr-rt-close:hover { background: var(--bg-hover); color: var(--text-strong); }
    .mr-rt-error {
      margin: 12px 22px 0; padding: 10px 14px; border-radius: 10px;
      background: var(--danger-soft); border: 1px solid rgba(220, 38, 38, 0.35);
      color: var(--danger-fg); font-size: 0.84rem;
    }
    .mr-rt-modal-body {
      padding: 18px 22px; overflow-y: auto; display: flex; flex-direction: column; gap: 14px;
    }
    .mr-rt-modal-divider {
      height: 1px; background: var(--border); margin: 2px 0;
    }
    .mr-rt-modal-foot {
      display: flex; justify-content: space-between; align-items: center; gap: 10px; flex-wrap: wrap;
      padding: 13px 22px; border-top: 1px solid var(--border); background: var(--bg-subtle);
    }
    .mr-rt-foot-right { display: flex; gap: 8px; margin-left: auto; }

    .mr-rt-field { display: flex; flex-direction: column; gap: 6px; }
    .mr-rt-field label, .mr-rt-field-label {
      font-size: 0.77rem; font-weight: 650; color: var(--text-secondary);
    }
    .mr-rt-input, .mr-rt-select {
      width: 100%; padding: 8px 11px; border-radius: 9px;
      background: var(--bg-input); border: 1px solid var(--border-strong);
      color: var(--text-primary); font-size: 0.86rem; font-family: inherit;
      transition: border-color 0.15s, box-shadow 0.15s;
    }
    .mr-rt-input:focus, .mr-rt-select:focus {
      border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-soft); outline: none;
    }
    .mr-rt-help { font-size: 0.75rem; color: var(--text-muted); line-height: 1.42; }
    .mr-rt-row-2 { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; }
    .mr-rt-row-2--auto { display: grid; grid-template-columns: 1fr; gap: 12px; }
    .mr-rt-row-2--auto.is-split { grid-template-columns: 1fr 1fr; }

    /* Visual 2x2 Strategy Cards & Segmented Spillover Picker */
    .mr-rt-strat-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
    .mr-rt-strat-card {
      padding: 9px 12px; border-radius: 10px; cursor: pointer;
      border: 1px solid var(--border-strong); background: var(--bg-subtle);
      display: flex; flex-direction: column; gap: 2px; text-align: left; font-family: inherit;
      transition: border-color 0.15s, background 0.15s, box-shadow 0.15s;
    }
    .mr-rt-strat-card:hover { border-color: var(--accent-border); background: var(--bg-hover); }
    .mr-rt-strat-card.active {
      border-color: var(--accent); background: var(--accent-soft);
      box-shadow: 0 0 0 1px var(--accent-border);
    }
    .mr-rt-strat-card strong { font-size: 0.83rem; color: var(--text-strong); display: flex; align-items: center; justify-content: space-between; gap: 6px; }
    .mr-rt-strat-card span { font-size: 0.73rem; color: var(--text-secondary); line-height: 1.35; }

    .mr-rt-seg-group {
      display: grid; grid-template-columns: repeat(3, 1fr); gap: 4px;
      padding: 4px; border-radius: 10px;
      background: var(--bg-input); border: 1px solid var(--border);
    }
    .mr-rt-seg-btn {
      padding: 6px 10px; border-radius: 7px; border: 1px solid transparent;
      background: transparent; color: var(--text-secondary);
      font-size: 0.79rem; font-weight: 600; font-family: inherit; cursor: pointer;
      transition: background 0.14s, color 0.14s, border-color 0.14s;
    }
    .mr-rt-seg-btn:hover { color: var(--text-strong); }
    .mr-rt-seg-btn.active {
      background: var(--accent-soft); border-color: var(--accent-border); color: var(--accent-fg);
    }

    .mr-rt-mode-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 10px; }
    .mr-rt-mode-card {
      padding: 11px 13px; border-radius: 10px; cursor: pointer;
      border: 1px solid var(--border-strong); background: var(--bg-subtle);
      display: flex; align-items: flex-start; gap: 9px; text-align: left;
      transition: border-color 0.15s, background 0.15s;
    }
    .mr-rt-mode-card:hover { border-color: var(--accent-border); }
    .mr-rt-mode-card.active {
      border-color: var(--accent); background: var(--accent-soft);
      box-shadow: 0 0 0 1px var(--accent-border);
    }
    .mr-rt-mode-card input { margin-top: 3px; accent-color: var(--accent); }
    .mr-rt-mode-card strong { display: block; font-size: 0.85rem; color: var(--text-strong); margin-bottom: 2px; }
    .mr-rt-mode-card span { display: block; font-size: 0.74rem; color: var(--text-secondary); line-height: 1.35; }

    .mr-rt-check-box {
      border: 1px solid var(--border); border-radius: 10px;
      background: var(--bg-subtle); padding: 10px 12px;
      max-height: 200px; overflow-y: auto; display: flex; flex-direction: column; gap: 8px;
    }
    .mr-rt-check-group-label {
      font-size: 0.7rem; font-weight: 700; text-transform: uppercase;
      letter-spacing: 0.06em; color: var(--text-muted); margin-top: 3px;
    }
    .mr-rt-check-item {
      display: flex; align-items: center; gap: 8px; font-size: 0.83rem;
      color: var(--text-primary); cursor: pointer;
    }
    .mr-rt-check-item input { accent-color: var(--accent); cursor: pointer; }
    .mr-rt-check-item code { font-size: 0.79rem; }
    .mr-rt-manual-add { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; margin-top: 4px; }
    .mr-rt-manual-add .mr-rt-input { flex: 1; min-width: 140px; padding: 7px 10px; font-size: 0.82rem; }

    .mr-rt-prio-list { display: flex; flex-direction: column; gap: 6px; }
    .mr-rt-prio-item {
      display: flex; align-items: center; justify-content: space-between; gap: 8px;
      padding: 7px 10px; border-radius: 8px;
      background: var(--bg-elevated); border: 1px solid var(--border); font-size: 0.83rem;
    }
    .mr-rt-prio-rank {
      font-size: 0.73rem; font-weight: 700; color: var(--accent-fg);
      min-width: 24px; font-family: var(--font-mono);
    }
    .mr-rt-prio-btns { display: inline-flex; gap: 4px; }
    .mr-rt-icon-btn {
      padding: 3px 8px; border-radius: 6px; border: 1px solid var(--border-strong);
      background: var(--bg-surface); color: var(--text-secondary);
      font-size: 0.75rem; cursor: pointer;
    }
    .mr-rt-icon-btn:hover { background: var(--bg-hover); color: var(--text-strong); }

    .mr-rt-details {
      border: 1px solid var(--border); border-radius: 10px;
      padding: 10px 13px; background: var(--bg-subtle);
    }
    .mr-rt-details summary {
      cursor: pointer; font-size: 0.81rem; font-weight: 600; color: var(--text-secondary);
    }
    .mr-rt-details-body { display: flex; flex-direction: column; gap: 9px; margin-top: 10px; }

    @media (max-width: 900px) {
      .mr-rt-telemetry { grid-template-columns: repeat(2, minmax(0, 1fr)); }
      .mr-rt-kpi + .mr-rt-kpi { border-left: none; }
      .mr-rt-kpi:nth-child(2n) { border-left: 1px solid var(--mr-hairline); }
      .mr-rt-kpi:nth-child(n+3) { border-top: 1px solid var(--mr-hairline); }
      .mr-rt-mode-grid, .mr-rt-row-2, .mr-rt-row-2--auto.is-split, .mr-rt-strat-grid { grid-template-columns: 1fr; }
    }
    @media (max-width: 640px) {
      .mr-rt-surface { padding: 16px 14px; border-radius: 14px; }
      .mr-node-grid { grid-template-columns: 1fr; }
      .mr-rt-model-right { width: 100%; justify-content: space-between; margin-left: 0; }
      .mr-rt-policy-meta { text-align: left; }
      .mr-rt-seg-group { grid-template-columns: 1fr; }
      .mr-rt-backdrop { padding: 10px; align-items: flex-end; }
      .mr-rt-modal { max-height: 92vh; border-radius: 16px; }
      .mr-rt-modal-head, .mr-rt-modal-body, .mr-rt-modal-foot { padding-left: 16px; padding-right: 16px; }
    }
    @media (max-width: 460px) {
      .mr-rt-kpi { padding: 12px 12px; }
      .mr-rt-kpi--ring { gap: 8px; align-items: flex-start; }
      .mr-rt-kpi-val { font-size: 1.24rem; }
      .mr-rt-kpi-sub { font-size: 0.71rem; }
      .mr-rt-ring-wrap { width: 34px; height: 34px; margin-top: 2px; }
      .mr-rt-ring { width: 34px; height: 34px; }
    }
"#;

#[allow(clippy::too_many_lines)]
const ROUTING_JS: &str = r#"
(function() {
  var cfg = window.__mrRoutingPanelConfig;
  if (!cfg) return;

  var POLL_MS = 5000;
  var RING_CIRC = 119.381;
  var lastState = null;
  var toastTimer = null;

  var DEFAULT_POLICY = {
    strategy: 'prefix_aware',
    spillover_mode: 'spill_on_busy',
    min_prefix_bytes: 512,
    prefix_ttl_secs: 900,
    prefix_aware_queue: true,
    respect_context_window: true,
    prefer_loaded_models: true,
    allow_client_overrides: true,
    worker_priority: [],
    sticky_after_overflow: true
  };

  function el(tag, className, text) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function cloneJson(obj) {
    return JSON.parse(JSON.stringify(obj));
  }

  function mergePolicy(p) {
    var out = cloneJson(DEFAULT_POLICY);
    if (!p || typeof p !== 'object') return out;
    Object.keys(out).forEach(function(k) {
      if (p[k] !== undefined && p[k] !== null) out[k] = cloneJson(p[k]);
    });
    if (!Array.isArray(out.worker_priority)) out.worker_priority = [];
    return out;
  }

  function formatCompact(n) {
    n = Number(n) || 0;
    if (n >= 1e9) return (n / 1e9).toFixed(2).replace(/\.00$/, '') + 'B';
    if (n >= 1e6) return (n / 1e6).toFixed(2).replace(/\.?0+$/, '') + 'M';
    if (n >= 1e4) return (n / 1e3).toFixed(1).replace(/\.0$/, '') + 'K';
    return n.toLocaleString();
  }

  function formatTtft(ms) {
    if (ms === null || ms === undefined) return '\u2014';
    var n = Number(ms);
    if (!isFinite(n)) return '\u2014';
    if (n >= 1000) return (n / 1000).toFixed(2) + 's';
    return Math.round(n) + 'ms';
  }

  function formatTtl(secs) {
    secs = Number(secs) || 900;
    if (secs >= 3600 && secs % 3600 === 0) return (secs / 3600) + 'h';
    if (secs >= 60 && secs % 60 === 0) return (secs / 60) + 'm';
    return secs + 's';
  }

  function formatStrategyLabel(policy) {
    var p = mergePolicy(policy);
    switch (p.strategy) {
      case 'prefix_aware': return 'Prefix-Aware';
      case 'priority_failover': return 'Priority Failover';
      case 'least_loaded': return 'Least Loaded';
      case 'round_robin': return 'Round Robin';
      default: return p.strategy || 'Prefix-Aware';
    }
  }

  function formatSpilloverLabel(mode) {
    switch (mode) {
      case 'spill_on_busy': return 'Spill on Busy';
      case 'cost_balanced': return 'Cost Balanced';
      case 'strict_sticky': return 'Strict Sticky';
      default: return 'Spill on Busy';
    }
  }

  function formatStrategySub(policy) {
    var p = mergePolicy(policy);
    if (p.strategy === 'prefix_aware') {
      return formatSpilloverLabel(p.spillover_mode) + ' \u00b7 ' + formatTtl(p.prefix_ttl_secs) + ' TTL';
    }
    if (p.strategy === 'priority_failover') {
      if (p.worker_priority.length > 0) {
        return p.worker_priority.slice(0, 3).join(' \u2192 ') + (p.worker_priority.length > 3 ? ' \u2026' : '');
      }
      return 'Default worker order';
    }
    if (p.strategy === 'least_loaded') return 'Lowest load ratio + fastest TTFT';
    if (p.strategy === 'round_robin') return 'Deterministic rotation';
    return '';
  }

  function formatCtx(ctx) {
    if (!ctx || ctx <= 0) return '';
    if (ctx >= 1000) return Math.round(ctx / 1024) + 'K ctx';
    return ctx + ' ctx';
  }

  function makeCopyIconBtn(textToCopy, ariaLabel) {
    var btn = el('button', 'mr-rt-copy-mini');
    btn.type = 'button';
    btn.title = ariaLabel || 'Copy';
    btn.setAttribute('aria-label', ariaLabel || 'Copy');
    btn.innerHTML = '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>';
    btn.addEventListener('click', function(e) {
      e.stopPropagation();
      if (!navigator.clipboard) return;
      navigator.clipboard.writeText(textToCopy).then(function() {
        btn.classList.add('copied');
        btn.innerHTML = '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>';
        setTimeout(function() {
          btn.classList.remove('copied');
          btn.innerHTML = '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>';
        }, 1500);
      });
    });
    return btn;
  }

  function renderWorkerCardsInto(container, workers, opts) {
    if (!container) return;
    opts = opts || {};
    container.textContent = '';
    var surface = container.closest('.dash-surface, .mr-rt-surface, .panel');
    var liveDot = surface ? surface.querySelector('.mr-rt-live-dot, .dot') : null;
    if (liveDot) liveDot.classList.toggle('is-idle', !workers || !workers.length);
    if (!workers || !workers.length) {
      var empty = el('div', 'mr-rt-empty');
      empty.appendChild(el('div', null, opts.emptyText || 'No GPU machines connected right now. Launch ModelRelay Desktop or modelrelay-worker on your GPU boxes.'));
      if (opts.emptyCtaHref) {
        var cta = el('a', 'btn btn-sm', opts.emptyCtaLabel || 'Connect a Machine \u2192');
        cta.href = opts.emptyCtaHref;
        cta.style.marginTop = '12px';
        empty.appendChild(cta);
      }
      container.appendChild(empty);
      return;
    }

    var grid = el('div', 'mr-node-grid');
    workers.forEach(function(w) {
      var inflight = Number(w.in_flight_count) || 0;
      var maxc = Number(w.max_concurrent) || 0;
      var saturated = maxc > 0 && inflight >= maxc;
      var activeLoad = inflight > 0;
      var pct = maxc > 0 ? Math.min(100, Math.round((inflight / maxc) * 100)) : 0;

      var card = el('div', 'mr-node-card');

      // Header row
      var top = el('div', 'mr-node-top');
      var idWrap = el('div', 'mr-node-id');
      var ledClass = 'mr-node-led' + (w.is_draining ? ' draining' : (saturated ? ' busy' : ''));
      idWrap.appendChild(el('span', ledClass));
      idWrap.appendChild(el('span', 'mr-node-name', w.worker_name || w.worker_id || 'worker'));
      if (w.provider) {
        idWrap.appendChild(el('span', 'mr-node-prov', w.provider));
      }
      top.appendChild(idWrap);

      var badgeCls = 'badge badge-active';
      var badgeTxt = 'Ready';
      if (w.is_draining) { badgeCls = 'badge badge-warn'; badgeTxt = 'Draining'; }
      else if (saturated) { badgeCls = 'badge badge-warn'; badgeTxt = 'Busy'; }
      else if (activeLoad) { badgeCls = 'badge badge-cyan'; badgeTxt = 'Active'; }
      top.appendChild(el('span', badgeCls, badgeTxt));
      card.appendChild(top);

      // Slot utilization pips / bar
      var slotsRow = el('div', 'mr-node-slots');
      if (maxc > 0 && maxc <= 8) {
        var pips = el('div', 'mr-slot-pips');
        pips.title = inflight + ' of ' + maxc + ' concurrent slots in use';
        for (var i = 0; i < maxc; i++) {
          var pCls = 'mr-slot-pip';
          if (i < inflight) pCls += saturated ? ' saturated' : ' filled';
          pips.appendChild(el('span', pCls));
        }
        slotsRow.appendChild(pips);
      } else {
        var bar = el('div', 'mr-slot-bar');
        var fill = el('span', 'mr-slot-bar-fill' + (saturated ? ' saturated' : ''));
        fill.style.width = pct + '%';
        bar.appendChild(fill);
        slotsRow.appendChild(bar);
      }
      slotsRow.appendChild(el('span', 'mr-slot-num', inflight + ' / ' + maxc + ' slots'));
      card.appendChild(slotsRow);

      // 3-stat telemetry well
      var stats = el('div', 'mr-node-stats');

      var sTtft = el('div');
      sTtft.appendChild(el('div', 'mr-node-stat-lbl', 'Avg TTFT'));
      sTtft.appendChild(el('div', 'mr-node-stat-val', formatTtft(w.avg_ttft_ms)));
      stats.appendChild(sTtft);

      var sWarm = el('div');
      sWarm.appendChild(el('div', 'mr-node-stat-lbl', 'Warm Cache'));
      var warmVal = el('div', 'mr-node-stat-val');
      var warmCount = w.warm_prefix_count;
      if (warmCount !== undefined && warmCount !== null) {
        if (Number(warmCount) > 0) warmVal.appendChild(el('span', 'mr-warm-dot'));
        warmVal.appendChild(document.createTextNode(formatCompact(warmCount)));
      } else {
        warmVal.textContent = '\u2014';
      }
      sWarm.appendChild(warmVal);
      stats.appendChild(sWarm);

      var sModels = el('div');
      sModels.appendChild(el('div', 'mr-node-stat-lbl', 'Models'));
      var mList = w.models || [];
      sModels.appendChild(el('div', 'mr-node-stat-val', mList.length ? String(mList.length) : '0'));
      stats.appendChild(sModels);

      card.appendChild(stats);

      // Model pills footer
      if (mList.length) {
        var mRow = el('div', 'mr-node-models');
        mList.forEach(function(m) {
          var isWild = m === '*';
          var pill = el('span', isWild ? 'mr-rt-target-pill' : 'mr-rt-target-pill mr-rt-target-pill--copy', isWild ? 'All models' : m);
          if (!isWild) {
            pill.title = 'Click to copy model ID';
            pill.addEventListener('click', function() {
              if (!navigator.clipboard) return;
              navigator.clipboard.writeText(m).then(function() {
                var orig = pill.textContent;
                pill.textContent = 'Copied!';
                setTimeout(function() { pill.textContent = orig; }, 1200);
              });
            });
          }
          mRow.appendChild(pill);
        });
        card.appendChild(mRow);
      }

      grid.appendChild(card);
    });
    container.appendChild(grid);
  }

  window.__mrRenderWorkerCards = renderWorkerCardsInto;

  function showToast(msg, isError) {
    var node = document.getElementById('mr-rt-toast');
    if (!node) return;
    node.textContent = msg;
    node.className = 'mr-rt-toast' + (isError ? ' err' : '');
    node.hidden = false;
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(function() { node.hidden = true; }, 4500);
  }

  function ossBaseUrl() {
    var stored = '';
    try { stored = (localStorage.getItem('mr_server_url') || '').trim().replace(/\/+$/, ''); } catch (_) {}
    return stored || window.location.origin;
  }

  function ossAdminToken() {
    try { return (localStorage.getItem('mr_admin_token') || '').trim(); } catch (_) { return ''; }
  }

  function requestEndpoint(isSave) {
    if (cfg.useOssAdminAuth) {
      return ossBaseUrl() + '/admin/routing';
    }
    return isSave ? cfg.saveUrl : cfg.getUrl;
  }

  function requestHeaders(isSave) {
    var headers = {};
    if (isSave) headers['Content-Type'] = 'application/json';
    if (cfg.useOssAdminAuth) {
      var tok = ossAdminToken();
      if (tok) headers['Authorization'] = 'Bearer ' + tok;
    } else if (isSave && cfg.csrfToken) {
      headers['X-CSRF-Token'] = cfg.csrfToken;
    }
    return headers;
  }

  function fetchOptions(isSave, bodyObj) {
    var opts = {
      method: isSave ? (cfg.saveMethod || 'PUT') : 'GET',
      headers: requestHeaders(isSave)
    };
    if (!cfg.useOssAdminAuth) {
      opts.credentials = 'same-origin';
    }
    if (isSave) {
      opts.body = JSON.stringify(bodyObj);
    }
    return opts;
  }

  async function saveRoutingConfig(nextConfig) {
    var url = requestEndpoint(true);
    var resp = await fetch(url, fetchOptions(true, { config: nextConfig }));
    var text = await resp.text();
    var parsed = null;
    try { parsed = text ? JSON.parse(text) : null; } catch (_) {}
    if (!resp.ok) {
      var errMsg = (parsed && parsed.error && (parsed.error.message || parsed.error)) ||
        ('Save failed (HTTP ' + resp.status + ')');
      throw new Error(String(errMsg));
    }
    if (parsed && parsed.config) {
      lastState = parsed;
      renderAll(parsed);
    } else {
      await pollRouting();
    }
  }

  function renderTelemetry(t) {
    t = t || {};
    var total = Number(t.total_routed) || 0;
    var hits = (Number(t.prefix_hits) || 0) + (Number(t.session_hits) || 0);
    var spills = Number(t.concurrent_spillovers) || 0;
    var stickies = Number(t.warm_busy_stickies) || 0;
    var colds = Number(t.cold_spreads) || 0;
    var matchedReqs = (Number(t.prefix_hits) || 0) + spills + stickies;
    var totalMatchedBytes = Number(t.total_matched_prefix_bytes) || 0;
    var trackedNodes = Number(t.tracked_prefix_nodes) || 0;
    var vPrompt = Number(t.verified_prompt_tokens) || 0;
    var vCached = Number(t.verified_cached_prompt_tokens) || 0;

    // Verified Cache Hit + SVG ring
    var vf = document.getElementById('mr-rt-kpi-verified');
    var vfSub = document.getElementById('mr-rt-kpi-verified-sub');
    var arc = document.getElementById('mr-rt-verified-arc');
    var vPct = vPrompt > 0 ? Math.min(100, Math.round((vCached / vPrompt) * 100)) : null;
    if (vf) {
      vf.textContent = vPct !== null ? (vPct + '%') : '\u2014';
      vf.className = 'mr-rt-kpi-val' + (vPct !== null && vPct >= 50 ? ' is-great' : '');
    }
    if (vfSub) {
      vfSub.textContent = vPrompt > 0
        ? (formatCompact(vCached) + ' / ' + formatCompact(vPrompt) + ' tok')
        : 'awaiting token usage';
      vfSub.title = vPrompt > 0 ? (vCached.toLocaleString() + ' / ' + vPrompt.toLocaleString() + ' prompt tokens') : '';
    }
    if (arc) {
      var ratio = vPrompt > 0 ? Math.min(1, vCached / vPrompt) : 0;
      arc.setAttribute('stroke-dashoffset', (RING_CIRC * (1 - ratio)).toFixed(2));
    }

    // Prefix Hit Rate + composition bar
    var hr = document.getElementById('mr-rt-kpi-hitrate');
    var hrSub = document.getElementById('mr-rt-kpi-hitrate-sub');
    var hitPct = total > 0 ? Math.round((hits / total) * 100) : null;
    if (hr) hr.textContent = hitPct !== null ? (hitPct + '%') : '\u2014';
    if (hrSub) hrSub.textContent = hits.toLocaleString() + ' / ' + total.toLocaleString() + ' routed' + (colds > 0 ? (' \u00b7 ' + colds + ' cold') : '');

    var segH = document.getElementById('mr-rt-seg-hits');
    var segS = document.getElementById('mr-rt-seg-spills');
    var segC = document.getElementById('mr-rt-seg-cold');
    if (segH && segS && segC) {
      if (total > 0) {
        segH.style.width = Math.round((hits / total) * 100) + '%';
        segS.style.width = Math.round((spills / total) * 100) + '%';
        segC.style.width = Math.round((Math.max(0, total - hits - spills) / total) * 100) + '%';
      } else {
        segH.style.width = '0%';
        segS.style.width = '0%';
        segC.style.width = '0%';
      }
    }

    // Avg Matched Prefix
    var am = document.getElementById('mr-rt-kpi-avgmatch');
    var amSub = document.getElementById('mr-rt-kpi-avgmatch-sub');
    var avgBytes = matchedReqs > 0 ? Math.round(totalMatchedBytes / matchedReqs) : 0;
    if (am) {
      if (avgBytes >= 1048576) am.textContent = (avgBytes / 1048576).toFixed(2) + ' MB';
      else if (avgBytes >= 1024) am.textContent = (avgBytes / 1024).toFixed(1) + ' KB';
      else if (avgBytes > 0) am.textContent = avgBytes + ' B';
      else am.textContent = '\u2014';
    }
    if (amSub) {
      amSub.textContent = avgBytes > 0
        ? ('~' + formatCompact(Math.round(avgBytes / 4)) + ' tok \u00b7 ' + trackedNodes.toLocaleString() + ' nodes')
        : (trackedNodes.toLocaleString() + ' tracked prefix nodes');
    }

    // Spillovers
    var sp = document.getElementById('mr-rt-kpi-spills');
    if (sp) sp.textContent = spills.toLocaleString();
  }

  function renderWorkersCard(workers) {
    var container = document.getElementById('mr-rt-workers-body');
    if (!container) return;
    var cnt = document.getElementById('mr-rt-workers-count');
    if (cnt) cnt.textContent = String((workers || []).length);
    renderWorkerCardsInto(container, workers, {
      emptyText: 'No workers connected right now. Launch ModelRelay Desktop or modelrelay-worker on your GPU machines.',
      emptyCtaHref: '/setup',
      emptyCtaLabel: '+ Connect a Machine'
    });
  }

  function renderLiveModels(liveModels, config) {
    var body = document.getElementById('mr-rt-models-body');
    if (!body) return;
    body.textContent = '';

    var models = liveModels || [];
    var cntEl = document.getElementById('mr-rt-models-count');
    if (cntEl) cntEl.textContent = String(models.length);

    var multiCount = models.filter(function(m) { return (m.workers || []).length >= 2; }).length;
    var banner = document.getElementById('mr-rt-multi-banner');
    if (banner) {
      if (multiCount > 0) {
        banner.textContent = 'Multi-worker active on ' + multiCount + ' model' + (multiCount === 1 ? '' : 's');
        banner.hidden = false;
      } else {
        banner.hidden = true;
      }
    }

    if (!models.length) {
      body.appendChild(el('div', 'mr-rt-empty', 'No live models detected yet. Connect one or more GPU workers to inspect and customize routing.'));
      return;
    }

    var list = el('div', 'mr-rt-model-list');
    models.forEach(function(m) {
      var row = el('div', 'mr-rt-model-row' + (m.is_unified_pool ? ' mr-rt-model-row--pool' : ''));

      // Top line: Model ID + copy + badges | Strategy + Configure CTA
      var top = el('div', 'mr-rt-model-top');

      var ident = el('div', 'mr-rt-model-ident');
      ident.appendChild(el('span', 'mr-rt-model-id', m.model_id));
      ident.appendChild(makeCopyIconBtn(m.model_id, 'Copy model ID ' + m.model_id));

      if (m.is_unified_pool) {
        ident.appendChild(el('span', 'badge badge-cyan', 'Unified Pool'));
        if (m.group_name && m.group_name !== m.model_id) {
          ident.appendChild(el('span', 'mr-rt-pool-label', m.group_name));
        }
      } else if (m.group_name) {
        ident.appendChild(el('span', 'badge badge-accent', 'Group: ' + m.group_name));
      } else if (m.has_custom_override) {
        ident.appendChild(el('span', 'badge badge-warn', 'Custom Policy'));
      } else {
        ident.appendChild(el('span', 'badge', 'Default'));
      }

      var wCount = (m.workers || []).length;
      if (wCount >= 2) {
        ident.appendChild(el('span', 'badge badge-active', wCount + ' machines'));
      }
      top.appendChild(ident);

      var right = el('div', 'mr-rt-model-right');
      var pMeta = el('div', 'mr-rt-policy-meta');
      pMeta.appendChild(el('div', 'mr-rt-strat-name', formatStrategyLabel(m.effective_policy)));
      pMeta.appendChild(el('div', 'mr-rt-strat-sub', formatStrategySub(m.effective_policy)));
      right.appendChild(pMeta);

      var btn = el('button', 'btn btn-sm btn-secondary mr-rt-cfg-btn', m.group_id ? 'Edit Pool' : 'Configure');
      btn.type = 'button';
      btn.addEventListener('click', function() {
        if (m.group_id) {
          var existing = ((config && config.groups) || []).find(function(g) { return g.id === m.group_id; });
          if (existing) { openGroupModal(existing); return; }
        }
        openPolicyModal('model', m);
      });
      right.appendChild(btn);
      top.appendChild(right);
      row.appendChild(top);

      // Worker routing lanes
      var lanes = el('div', 'mr-rt-lane-list');
      if (!wCount) {
        lanes.appendChild(el('span', 'mr-rt-muted', 'No matching workers online'));
      } else {
        m.workers.forEach(function(w) {
          var lane = el('div', 'mr-rt-lane' + ((w.consecutive_errors || 0) > 0 ? ' err' : ''));

          var left = el('div', 'mr-rt-lane-left');
          var dot = el('span', 'mr-rt-chip-dot' + (w.loaded_state === 'loaded' ? ' loaded' : (w.loaded_state === 'unloaded' ? ' unloaded' : '')));
          dot.title = 'Model residency: ' + (w.loaded_state || 'unknown');
          left.appendChild(dot);
          left.appendChild(el('span', 'mr-rt-chip-name', w.worker_name));
          if (m.is_unified_pool && w.native_model_id && w.native_model_id !== m.model_id) {
            left.appendChild(el('span', 'mr-rt-native-map', '\u2192 ' + w.native_model_id));
          }
          lane.appendChild(left);

          var metrics = el('div', 'mr-rt-lane-metrics');

          // Calm un-boxed tabular telemetry (context, TTFT, dispatches)
          var rawStats = [];
          var ctxTxt = formatCtx(w.context_window);
          if (ctxTxt) rawStats.push(ctxTxt);
          if (w.ewma_ttft_ms != null) rawStats.push(formatTtft(w.ewma_ttft_ms) + ' TTFT');
          if ((w.total_dispatches || 0) > 0) rawStats.push(w.total_dispatches + ' req');
          else if (w.ewma_ttft_ms == null && !w.is_draining) rawStats.push('Standby');

          rawStats.forEach(function(txt, idx) {
            if (idx > 0) metrics.appendChild(el('span', 'mr-rt-stat-sep'));
            metrics.appendChild(el('span', txt === 'Standby' ? 'mr-rt-stat muted' : 'mr-rt-stat', txt));
          });

          // High-signal semantic badges only (cache hit, residency, live slot load, draining/errors)
          if ((w.prompt_tokens_total || 0) > 0) {
            var hitPct = Math.round(((w.cached_prompt_tokens_total || 0) / w.prompt_tokens_total) * 100);
            metrics.appendChild(el('span', 'mr-rt-metric' + (hitPct >= 50 ? ' ok' : ''), hitPct + '% cache'));
          }

          if (w.loaded_state === 'loaded') {
            metrics.appendChild(el('span', 'mr-rt-metric ok', 'Loaded'));
          } else if (w.loaded_state === 'unloaded') {
            metrics.appendChild(el('span', 'mr-rt-metric warn', 'Unloaded'));
          }

          var inf = Number(w.in_flight) || 0;
          var mc = Number(w.max_concurrent) || 0;
          var sat = mc > 0 && inf >= mc;
          metrics.appendChild(el('span', 'mr-rt-metric' + (sat ? ' warn' : (inf === 0 ? ' ok' : ' accent')), inf + '/' + mc + (sat ? ' busy' : (inf === 0 ? ' idle' : ''))));

          if (w.is_draining) {
            metrics.appendChild(el('span', 'mr-rt-metric warn', 'Draining'));
          }
          if ((w.consecutive_errors || 0) > 0) {
            metrics.appendChild(el('span', 'mr-rt-metric err', w.consecutive_errors + ' err'));
          }

          lane.appendChild(metrics);
          lanes.appendChild(lane);
        });
      }
      row.appendChild(lanes);
      list.appendChild(row);
    });
    body.appendChild(list);
  }

  function renderGroups(groups) {
    var body = document.getElementById('mr-rt-groups-body');
    if (!body) return;
    body.textContent = '';

    var listItems = groups || [];
    var cntEl = document.getElementById('mr-rt-groups-count');
    if (cntEl) cntEl.textContent = String(listItems.length);

    if (!listItems.length) {
      body.appendChild(el('div', 'mr-rt-empty', 'No custom model groups yet. Click "+ Tie Models Together" to share a routing policy or pool differently-named models across machines (e.g. Ollama + LM Studio).'));
      return;
    }

    var list = el('div', 'mr-rt-group-list');
    listItems.forEach(function(g) {
      var card = el('div', 'mr-rt-group-card');
      var info = el('div', 'mr-rt-group-info');

      var title = el('div', 'mr-rt-group-title');
      title.appendChild(el('strong', null, g.name));
      if (g.mode === 'unified_pool') {
        title.appendChild(el('span', 'badge badge-cyan', 'Unified Pool \u2192 ' + (g.pool_model_id || g.name)));
      } else {
        title.appendChild(el('span', 'badge badge-accent', 'Shared Policy'));
      }
      title.appendChild(el('span', 'mr-rt-strat-sub', formatStrategyLabel(g.policy) + ' \u00b7 ' + formatStrategySub(g.policy)));
      info.appendChild(title);

      var targets = el('div', 'mr-rt-group-targets');
      (g.targets || []).forEach(function(t) {
        var label = t.worker_name ? (t.worker_name + ': ' + t.model_id) : t.model_id;
        targets.appendChild(el('span', 'mr-rt-target-pill', label));
      });
      info.appendChild(targets);

      var actions = el('div', 'mr-rt-group-actions');
      var editBtn = el('button', 'btn btn-sm btn-secondary', 'Edit');
      editBtn.type = 'button';
      editBtn.addEventListener('click', function() { openGroupModal(g); });
      var delBtn = el('button', 'btn btn-sm btn-danger', 'Delete');
      delBtn.type = 'button';
      delBtn.addEventListener('click', async function() {
        if (!confirm('Delete custom group "' + g.name + '"?')) return;
        if (!lastState || !lastState.config) return;
        var nextCfg = cloneJson(lastState.config);
        nextCfg.groups = (nextCfg.groups || []).filter(function(item) { return item.id !== g.id; });
        try {
          await saveRoutingConfig(nextCfg);
          showToast('Deleted group "' + g.name + '"', false);
        } catch (err) {
          showToast(err.message || 'Failed to delete group', true);
        }
      });
      actions.appendChild(editBtn);
      actions.appendChild(delBtn);

      card.appendChild(info);
      card.appendChild(actions);
      list.appendChild(card);
    });
    body.appendChild(list);
  }

  function renderAll(state) {
    if (!state) return;
    renderTelemetry(state.telemetry);

    var defSummary = document.getElementById('mr-rt-default-summary');
    if (defSummary && state.config) {
      var dp = mergePolicy(state.config.default_policy);
      defSummary.textContent = formatStrategyLabel(dp) + ' \u00b7 ' + formatStrategySub(dp);
    }

    var dbg = document.getElementById('mr-rt-debug-headers');
    if (dbg && state.config) {
      dbg.checked = Boolean(state.config.expose_debug_headers);
    }

    renderLiveModels(state.live_models || [], state.config);
    renderGroups((state.config && state.config.groups) || []);
    if (cfg.showWorkersTable) {
      renderWorkersCard(state.workers || []);
    }

    if (cfg.syncWorkerKpiId) {
      var kpi = document.getElementById(cfg.syncWorkerKpiId);
      if (kpi) {
        var count = (state.workers || []).length;
        kpi.textContent = String(count);
        kpi.style.color = count > 0 ? 'var(--success)' : 'var(--warning)';
      }
    }

    window.__mrLastRoutingState = state;
    window.__mrLastRoutingWorkers = state.workers || [];
    try {
      window.dispatchEvent(new CustomEvent('mr:routing-updated', { detail: state }));
    } catch (_) {}
  }

  // ── Modal helpers ──────────────────────────────────────────────────────────

  function showModalError(msg) {
    var node = document.getElementById('mr-rt-modal-error');
    if (!node) return;
    if (!msg) { node.hidden = true; node.textContent = ''; return; }
    node.textContent = msg;
    node.hidden = false;
  }

  function closeModal() {
    var bd = document.getElementById('mr-rt-modal-backdrop');
    if (bd) bd.hidden = true;
    document.body.style.overflow = '';
    showModalError('');
  }

  function openBackdrop() {
    var bd = document.getElementById('mr-rt-modal-backdrop');
    if (!bd) return;
    if (bd.parentNode !== document.body) {
      document.body.appendChild(bd);
    }
    bd.hidden = false;
    document.body.style.overflow = 'hidden';
  }

  function buildPolicyEditor(initialPolicy, suggestedWorkerNames) {
    var draft = mergePolicy(initialPolicy);
    var wrap = el('div');
    wrap.style.display = 'flex';
    wrap.style.flexDirection = 'column';
    wrap.style.gap = '15px';

    // Visual 2x2 Strategy Card Selector
    var stratField = el('div', 'mr-rt-field');
    stratField.appendChild(el('span', 'mr-rt-field-label', 'Routing Strategy'));
    var stratGrid = el('div', 'mr-rt-strat-grid');
    var stratCards = [];
    [
      ['prefix_aware', 'Prefix-Aware', 'Stick sequential turns to warm KV cache, spill parallel bursts.'],
      ['priority_failover', 'Priority Failover', 'Prefer ranked machines first, overflow when busy or offline.'],
      ['least_loaded', 'Least Loaded', 'Lowest load ratio with fastest-TTFT tie-breaker.'],
      ['round_robin', 'Round Robin', 'Cycle evenly across eligible machines.']
    ].forEach(function(opt) {
      var btn = el('button', 'mr-rt-strat-card' + (draft.strategy === opt[0] ? ' active' : ''));
      btn.type = 'button';
      btn.setAttribute('data-strategy', opt[0]);
      var st = el('strong', null, opt[1]);
      if (opt[0] === 'prefix_aware') {
        st.appendChild(el('span', 'badge badge-accent', 'Default'));
      }
      btn.appendChild(st);
      btn.appendChild(el('span', null, opt[2]));
      btn.addEventListener('click', function() {
        draft.strategy = opt[0];
        stratCards.forEach(function(c) { c.classList.toggle('active', c === btn); });
        renderStrategyOptions();
      });
      stratCards.push(btn);
      stratGrid.appendChild(btn);
    });
    stratField.appendChild(stratGrid);
    wrap.appendChild(stratField);

    // Dynamic strategy-specific options box
    var dynBox = el('div');
    dynBox.style.display = 'flex';
    dynBox.style.flexDirection = 'column';
    dynBox.style.gap = '12px';
    wrap.appendChild(dynBox);

    var spilloverDescriptions = {
      spill_on_busy: 'Immediately farm concurrent requests to an idle peer machine (recommended for local GPUs).',
      cost_balanced: 'Compare estimated uncached prefill time against the busy worker\u2019s load penalty.',
      strict_sticky: 'Stay on the warm worker until its max_concurrent slots are completely full.'
    };

    function renderStrategyOptions() {
      dynBox.textContent = '';
      if (draft.strategy === 'prefix_aware') {
        var spField = el('div', 'mr-rt-field');
        spField.appendChild(el('span', 'mr-rt-field-label', 'Concurrent Burst Spillover'));
        var segGroup = el('div', 'mr-rt-seg-group');
        var segHelp = el('div', 'mr-rt-help', spilloverDescriptions[draft.spillover_mode] || spilloverDescriptions.spill_on_busy);
        var segBtns = [];
        [
          ['spill_on_busy', 'Spill on Busy'],
          ['cost_balanced', 'Cost Balanced'],
          ['strict_sticky', 'Strict Sticky']
        ].forEach(function(opt) {
          var sb = el('button', 'mr-rt-seg-btn' + (draft.spillover_mode === opt[0] ? ' active' : ''), opt[1]);
          sb.type = 'button';
          sb.addEventListener('click', function() {
            draft.spillover_mode = opt[0];
            segBtns.forEach(function(b) { b.classList.toggle('active', b === sb); });
            segHelp.textContent = spilloverDescriptions[opt[0]] || '';
          });
          segBtns.push(sb);
          segGroup.appendChild(sb);
        });
        spField.appendChild(segGroup);
        spField.appendChild(segHelp);
        dynBox.appendChild(spField);

        var row2 = el('div', 'mr-rt-row-2');
        var minField = el('div', 'mr-rt-field');
        minField.appendChild(el('label', null, 'Min Prefix Match (bytes)'));
        var minIn = el('input', 'mr-rt-input');
        minIn.type = 'number'; minIn.min = '64'; minIn.max = '65536'; minIn.value = String(draft.min_prefix_bytes);
        minIn.addEventListener('input', function() { draft.min_prefix_bytes = Math.max(64, parseInt(minIn.value, 10) || 512); });
        minField.appendChild(minIn);
        minField.appendChild(el('div', 'mr-rt-help', 'Default 512 bytes (~128 tokens) avoids pinning trivial short prompts.'));
        row2.appendChild(minField);

        var ttlField = el('div', 'mr-rt-field');
        ttlField.appendChild(el('label', null, 'Prefix Cache TTL (seconds)'));
        var ttlIn = el('input', 'mr-rt-input');
        ttlIn.type = 'number'; ttlIn.min = '10'; ttlIn.max = '86400'; ttlIn.value = String(draft.prefix_ttl_secs);
        ttlIn.addEventListener('input', function() { draft.prefix_ttl_secs = Math.max(10, parseInt(ttlIn.value, 10) || 900); });
        ttlField.appendChild(ttlIn);
        ttlField.appendChild(el('div', 'mr-rt-help', 'How long a warm prefix stays tracked before expiring (default 900s).'));
        row2.appendChild(ttlField);
        dynBox.appendChild(row2);

        var qLabel = el('label', 'mr-rt-check-item');
        var qCb = el('input'); qCb.type = 'checkbox'; qCb.checked = Boolean(draft.prefix_aware_queue);
        qCb.addEventListener('change', function() { draft.prefix_aware_queue = qCb.checked; });
        qLabel.appendChild(qCb);
        qLabel.appendChild(el('span', null, 'Prefix-aware queue drain (match warm queued prompts first with anti-starvation cap)'));
        dynBox.appendChild(qLabel);
      } else if (draft.strategy === 'priority_failover') {
        if (!draft.worker_priority.length && suggestedWorkerNames && suggestedWorkerNames.length) {
          draft.worker_priority = suggestedWorkerNames.slice();
        }
        var pField = el('div', 'mr-rt-field');
        pField.appendChild(el('label', null, 'Worker Priority Order (highest priority first)'));
        var prioList = el('div', 'mr-rt-prio-list');
        pField.appendChild(prioList);

        function renderPrio() {
          prioList.textContent = '';
          if (!draft.worker_priority.length) {
            prioList.appendChild(el('div', 'mr-rt-help', 'Add worker names below (e.g. inkling-4090-ubuntu, strix-halo).'));
          }
          draft.worker_priority.forEach(function(name, idx) {
            var item = el('div', 'mr-rt-prio-item');
            var left = el('div');
            left.style.display = 'flex'; left.style.alignItems = 'center'; left.style.gap = '8px';
            left.appendChild(el('span', 'mr-rt-prio-rank', '#' + (idx + 1)));
            left.appendChild(el('strong', null, name));
            item.appendChild(left);

            var btns = el('div', 'mr-rt-prio-btns');
            var up = el('button', 'mr-rt-icon-btn', '\u2191'); up.type = 'button'; up.disabled = idx === 0;
            up.addEventListener('click', function() {
              var tmp = draft.worker_priority[idx - 1];
              draft.worker_priority[idx - 1] = draft.worker_priority[idx];
              draft.worker_priority[idx] = tmp;
              renderPrio();
            });
            var dn = el('button', 'mr-rt-icon-btn', '\u2193'); dn.type = 'button'; dn.disabled = idx === draft.worker_priority.length - 1;
            dn.addEventListener('click', function() {
              var tmp = draft.worker_priority[idx + 1];
              draft.worker_priority[idx + 1] = draft.worker_priority[idx];
              draft.worker_priority[idx] = tmp;
              renderPrio();
            });
            var rm = el('button', 'mr-rt-icon-btn', '\u00d7'); rm.type = 'button';
            rm.addEventListener('click', function() {
              draft.worker_priority.splice(idx, 1);
              renderPrio();
            });
            btns.appendChild(up); btns.appendChild(dn); btns.appendChild(rm);
            item.appendChild(btns);
            prioList.appendChild(item);
          });
        }
        renderPrio();

        var addRow = el('div', 'mr-rt-manual-add');
        var addIn = el('input', 'mr-rt-input');
        addIn.type = 'text'; addIn.placeholder = 'Add worker or provider name (e.g. rtx-5090)';
        var addBtn = el('button', 'btn btn-sm btn-secondary', 'Add');
        addBtn.type = 'button';
        addBtn.addEventListener('click', function() {
          var v = addIn.value.trim();
          if (!v) return;
          if (draft.worker_priority.indexOf(v) === -1) {
            draft.worker_priority.push(v);
            renderPrio();
          }
          addIn.value = '';
        });
        addRow.appendChild(addIn);
        addRow.appendChild(addBtn);
        pField.appendChild(addRow);
        dynBox.appendChild(pField);

        var stLabel = el('label', 'mr-rt-check-item');
        var stCb = el('input'); stCb.type = 'checkbox'; stCb.checked = Boolean(draft.sticky_after_overflow);
        stCb.addEventListener('change', function() { draft.sticky_after_overflow = stCb.checked; });
        stLabel.appendChild(stCb);
        stLabel.appendChild(el('span', null, 'Keep overflowed conversation sticky on its warm secondary machine while idle'));
        dynBox.appendChild(stLabel);
      } else if (draft.strategy === 'least_loaded') {
        dynBox.appendChild(el('div', 'mr-rt-help', 'Routes each request to the machine with the lowest in_flight / max_concurrent ratio, breaking ties by fastest observed EWMA TTFT. Ideal for stateless workloads or embeddings.'));
      } else {
        dynBox.appendChild(el('div', 'mr-rt-help', 'Rotates deterministically across all eligible workers. Useful for benchmarking or stateless throughput tests.'));
      }
    }

    renderStrategyOptions();

    // Collapsible Advanced Guardrails
    var details = el('details', 'mr-rt-details');
    details.appendChild(el('summary', null, 'Advanced Guardrails'));
    var dBody = el('div', 'mr-rt-details-body');
    [
      ['respect_context_window', 'Respect context window (avoid workers whose advertised context is smaller than the prompt)'],
      ['prefer_loaded_models', 'Prefer models already loaded in VRAM over unloaded/sleeping instances'],
      ['allow_client_overrides', 'Allow clients to override routing per request via provider.sort']
    ].forEach(function(item) {
      var lbl = el('label', 'mr-rt-check-item');
      var cb = el('input'); cb.type = 'checkbox'; cb.checked = Boolean(draft[item[0]]);
      cb.addEventListener('change', function() { draft[item[0]] = cb.checked; });
      lbl.appendChild(cb);
      lbl.appendChild(el('span', null, item[1]));
      dBody.appendChild(lbl);
    });
    details.appendChild(dBody);
    wrap.appendChild(details);

    return {
      element: wrap,
      getValue: function() { return cloneJson(draft); }
    };
  }

  function openPolicyModal(kind, liveModel) {
    if (!lastState || !lastState.config) return;
    showModalError('');
    var isDefault = kind === 'default';
    var titleEl = document.getElementById('mr-rt-modal-title');
    var subEl = document.getElementById('mr-rt-modal-subtitle');
    var bodyEl = document.getElementById('mr-rt-modal-body');
    var footEl = document.getElementById('mr-rt-modal-foot');

    titleEl.textContent = isDefault ? 'Edit Default Routing Policy' : ('Configure Routing \u2014 ' + liveModel.model_id);
    subEl.textContent = isDefault
      ? 'Applies automatically to every exact model without a custom override or group.'
      : 'Custom per-model override for exact model ID "' + liveModel.model_id + '".';

    var initialPolicy = isDefault
      ? lastState.config.default_policy
      : ((lastState.config.model_overrides && lastState.config.model_overrides[liveModel.model_id]) || liveModel.effective_policy);

    var suggestedWorkers = isDefault
      ? (lastState.workers || []).map(function(w) { return w.worker_name; })
      : (liveModel.workers || []).map(function(w) { return w.worker_name; });

    var dedupSuggested = [];
    suggestedWorkers.forEach(function(n) { if (n && dedupSuggested.indexOf(n) === -1) dedupSuggested.push(n); });

    var editor = buildPolicyEditor(initialPolicy, dedupSuggested);
    bodyEl.textContent = '';
    bodyEl.appendChild(editor.element);

    footEl.textContent = '';
    if (!isDefault && liveModel.has_custom_override) {
      var resetBtn = el('button', 'btn btn-sm btn-danger', 'Reset to Default');
      resetBtn.type = 'button';
      resetBtn.addEventListener('click', async function() {
        var nextCfg = cloneJson(lastState.config);
        if (nextCfg.model_overrides) delete nextCfg.model_overrides[liveModel.model_id];
        resetBtn.disabled = true;
        try {
          await saveRoutingConfig(nextCfg);
          closeModal();
          showToast('Reset "' + liveModel.model_id + '" to default routing policy', false);
        } catch (err) {
          showModalError(err.message || 'Failed to reset policy');
          resetBtn.disabled = false;
        }
      });
      footEl.appendChild(resetBtn);
    }

    var right = el('div', 'mr-rt-foot-right');
    var cancelBtn = el('button', 'btn btn-sm btn-secondary', 'Cancel');
    cancelBtn.type = 'button';
    cancelBtn.addEventListener('click', closeModal);

    var saveBtn = el('button', 'btn btn-sm', 'Save Policy');
    saveBtn.type = 'button';
    saveBtn.addEventListener('click', async function() {
      var nextCfg = cloneJson(lastState.config);
      if (isDefault) {
        nextCfg.default_policy = editor.getValue();
      } else {
        if (!nextCfg.model_overrides) nextCfg.model_overrides = {};
        nextCfg.model_overrides[liveModel.model_id] = editor.getValue();
      }
      saveBtn.disabled = true;
      try {
        await saveRoutingConfig(nextCfg);
        closeModal();
        showToast(isDefault ? 'Saved default routing policy' : ('Saved routing policy for "' + liveModel.model_id + '"'), false);
      } catch (err) {
        showModalError(err.message || 'Failed to save routing policy');
        saveBtn.disabled = false;
      }
    });

    right.appendChild(cancelBtn);
    right.appendChild(saveBtn);
    footEl.appendChild(right);

    openBackdrop();
  }

  function openGroupModal(existingGroup) {
    if (!lastState || !lastState.config) return;
    showModalError('');
    var isEdit = Boolean(existingGroup);
    var draft = isEdit ? cloneJson(existingGroup) : {
      id: '',
      name: '',
      mode: 'shared_policy',
      pool_model_id: '',
      targets: [],
      policy: cloneJson(lastState.config.default_policy || DEFAULT_POLICY)
    };
    if (!Array.isArray(draft.targets)) draft.targets = [];

    var titleEl = document.getElementById('mr-rt-modal-title');
    var subEl = document.getElementById('mr-rt-modal-subtitle');
    var bodyEl = document.getElementById('mr-rt-modal-body');
    var footEl = document.getElementById('mr-rt-modal-foot');

    titleEl.textContent = isEdit ? ('Edit Group \u2014 ' + draft.name) : 'Tie Models Together';
    subEl.textContent = 'Select exact models from your connected machines \u2014 no glob patterns required.';
    bodyEl.textContent = '';

    // Mode toggle cards (first so user chooses mode clearly)
    var modeField = el('div', 'mr-rt-field');
    modeField.appendChild(el('span', 'mr-rt-field-label', 'How should these models be tied together?'));
    var modeGrid = el('div', 'mr-rt-mode-grid');

    // Name + Unified Pool ID paired row
    var identRow = el('div', 'mr-rt-row-2--auto' + (draft.mode === 'unified_pool' ? ' is-split' : ''));

    var nameField = el('div', 'mr-rt-field');
    nameField.appendChild(el('label', null, 'Group Name'));
    var nameIn = el('input', 'mr-rt-input');
    nameIn.type = 'text';
    nameIn.placeholder = 'e.g. Coding Cluster or Inkling-2-Mini (Combined)';
    nameIn.value = draft.name || '';
    nameIn.addEventListener('input', function() { draft.name = nameIn.value; });
    nameField.appendChild(nameIn);
    identRow.appendChild(nameField);

    var poolField = el('div', 'mr-rt-field');
    poolField.hidden = draft.mode !== 'unified_pool';
    poolField.appendChild(el('label', null, 'Unified Model ID (/v1/models)'));
    var poolIn = el('input', 'mr-rt-input');
    poolIn.type = 'text';
    poolIn.placeholder = 'e.g. inkling-2-mini-combined';
    poolIn.value = draft.pool_model_id || '';
    poolIn.addEventListener('input', function() { draft.pool_model_id = poolIn.value; });
    poolField.appendChild(poolIn);
    identRow.appendChild(poolField);

    function makeModeCard(modeVal, titleTxt, descTxt) {
      var lbl = el('label', 'mr-rt-mode-card' + (draft.mode === modeVal ? ' active' : ''));
      var rb = el('input');
      rb.type = 'radio'; rb.name = 'mr-rt-group-mode'; rb.value = modeVal;
      rb.checked = draft.mode === modeVal;
      rb.addEventListener('change', function() {
        if (!rb.checked) return;
        draft.mode = modeVal;
        cardShared.classList.toggle('active', modeVal === 'shared_policy');
        cardPool.classList.toggle('active', modeVal === 'unified_pool');
        poolField.hidden = modeVal !== 'unified_pool';
        identRow.classList.toggle('is-split', modeVal === 'unified_pool');
        poolHelp.hidden = modeVal !== 'unified_pool';
        renderTargetCheckboxes();
      });
      var txt = el('div');
      txt.appendChild(el('strong', null, titleTxt));
      txt.appendChild(el('span', null, descTxt));
      lbl.appendChild(rb);
      lbl.appendChild(txt);
      return lbl;
    }

    var cardShared = makeModeCard(
      'shared_policy',
      'Shared Routing Policy',
      'Checked models keep their own names and share one routing strategy.'
    );
    var cardPool = makeModeCard(
      'unified_pool',
      'Unified Pooled Model',
      'Combine differently-named models across machines under one model ID (auto-rewrites JSON "model").'
    );
    modeGrid.appendChild(cardShared);
    modeGrid.appendChild(cardPool);
    modeField.appendChild(modeGrid);
    bodyEl.appendChild(modeField);
    bodyEl.appendChild(identRow);

    var poolHelp = el('div', 'mr-rt-help', 'Clients request the Unified Model ID; ModelRelay translates it to each machine\u2019s native model name automatically.');
    poolHelp.hidden = draft.mode !== 'unified_pool';
    bodyEl.appendChild(poolHelp);

    // Checkboxes for exact targets
    var targetsField = el('div', 'mr-rt-field');
    targetsField.appendChild(el('span', 'mr-rt-field-label', 'Models & Machines in This Group'));
    var checkBox = el('div', 'mr-rt-check-box');
    targetsField.appendChild(checkBox);

    function targetMatches(a, b) {
      return (a.worker_name || null) === (b.worker_name || null) && a.model_id === b.model_id;
    }

    function hasTarget(workerName, modelId) {
      var wn = workerName || null;
      return draft.targets.some(function(t) { return targetMatches(t, { worker_name: wn, model_id: modelId }); });
    }

    function toggleTarget(workerName, modelId, checked) {
      var wn = workerName || null;
      draft.targets = draft.targets.filter(function(t) { return !targetMatches(t, { worker_name: wn, model_id: modelId }); });
      if (checked) {
        draft.targets.push(wn ? { worker_name: wn, model_id: modelId } : { model_id: modelId });
      }
    }

    function renderTargetCheckboxes() {
      checkBox.textContent = '';
      var workers = (lastState && lastState.workers) || [];
      var listedKeys = {};

      if (draft.mode === 'unified_pool') {
        if (!workers.length) {
          checkBox.appendChild(el('div', 'mr-rt-help', 'No connected workers right now. Use the manual add input below to pre-configure targets.'));
        }
        workers.forEach(function(w) {
          var exactModels = (w.models || []).filter(function(m) { return m && m !== '*'; });
          if (!exactModels.length) return;
          checkBox.appendChild(el('div', 'mr-rt-check-group-label', w.worker_name + ' (' + w.provider + ')'));
          exactModels.forEach(function(m) {
            var key = w.worker_name + '::' + m;
            if (listedKeys[key]) return;
            listedKeys[key] = true;
            var lbl = el('label', 'mr-rt-check-item');
            var cb = el('input'); cb.type = 'checkbox';
            cb.checked = hasTarget(w.worker_name, m) || hasTarget(null, m);
            cb.addEventListener('change', function() {
              toggleTarget(null, m, false);
              toggleTarget(w.worker_name, m, cb.checked);
            });
            lbl.appendChild(cb);
            lbl.appendChild(el('code', null, m));
            checkBox.appendChild(lbl);
          });
        });
      } else {
        var modelWorkersMap = {};
        var modelOrder = [];
        workers.forEach(function(w) {
          (w.models || []).forEach(function(m) {
            if (!m || m === '*') return;
            if (!modelWorkersMap[m]) { modelWorkersMap[m] = []; modelOrder.push(m); }
            if (modelWorkersMap[m].indexOf(w.worker_name) === -1) modelWorkersMap[m].push(w.worker_name);
          });
        });
        if (!modelOrder.length) {
          checkBox.appendChild(el('div', 'mr-rt-help', 'No connected models right now. Use the manual add input below to pre-configure targets.'));
        }
        modelOrder.forEach(function(m) {
          listedKeys['::' + m] = true;
          var lbl = el('label', 'mr-rt-check-item');
          var cb = el('input'); cb.type = 'checkbox';
          cb.checked = draft.targets.some(function(t) { return t.model_id === m; });
          cb.addEventListener('change', function() {
            draft.targets = draft.targets.filter(function(t) { return t.model_id !== m; });
            if (cb.checked) draft.targets.push({ model_id: m });
          });
          lbl.appendChild(cb);
          lbl.appendChild(el('code', null, m));
          lbl.appendChild(el('span', 'mr-rt-help', '(' + modelWorkersMap[m].join(', ') + ')'));
          checkBox.appendChild(lbl);
        });
      }

      var offlineTargets = draft.targets.filter(function(t) {
        if (draft.mode === 'unified_pool') {
          var k = (t.worker_name || '') + '::' + t.model_id;
          return !listedKeys[k];
        }
        return !listedKeys['::' + t.model_id];
      });
      if (offlineTargets.length) {
        checkBox.appendChild(el('div', 'mr-rt-check-group-label', 'Saved / Offline Targets'));
        offlineTargets.forEach(function(t) {
          var lbl = el('label', 'mr-rt-check-item');
          var cb = el('input'); cb.type = 'checkbox'; cb.checked = true;
          cb.addEventListener('change', function() {
            toggleTarget(t.worker_name || null, t.model_id, cb.checked);
          });
          lbl.appendChild(cb);
          lbl.appendChild(el('code', null, t.worker_name ? (t.worker_name + ': ' + t.model_id) : t.model_id));
          lbl.appendChild(el('span', 'mr-rt-help', '(offline)'));
          checkBox.appendChild(lbl);
        });
      }
    }

    renderTargetCheckboxes();

    var manualRow = el('div', 'mr-rt-manual-add');
    var manWorker = el('input', 'mr-rt-input');
    manWorker.type = 'text'; manWorker.placeholder = 'Worker name (optional)';
    var manModel = el('input', 'mr-rt-input');
    manModel.type = 'text'; manModel.placeholder = 'Exact model ID (for offline machine)';
    var manAddBtn = el('button', 'btn btn-sm btn-secondary', 'Add Target');
    manAddBtn.type = 'button';
    manAddBtn.addEventListener('click', function() {
      var mId = manModel.value.trim();
      var wName = manWorker.value.trim();
      if (!mId || mId === '*') {
        showModalError('Enter a non-empty exact model ID (no wildcards).');
        return;
      }
      showModalError('');
      toggleTarget(wName || null, mId, true);
      manModel.value = '';
      manWorker.value = '';
      renderTargetCheckboxes();
    });
    manualRow.appendChild(manWorker);
    manualRow.appendChild(manModel);
    manualRow.appendChild(manAddBtn);
    targetsField.appendChild(manualRow);
    bodyEl.appendChild(targetsField);

    var allWorkerNames = [];
    ((lastState && lastState.workers) || []).forEach(function(w) {
      if (w.worker_name && allWorkerNames.indexOf(w.worker_name) === -1) allWorkerNames.push(w.worker_name);
    });
    var policyEditor = buildPolicyEditor(draft.policy, allWorkerNames);
    bodyEl.appendChild(policyEditor.element);

    footEl.textContent = '';
    var right = el('div', 'mr-rt-foot-right');
    var cancelBtn = el('button', 'btn btn-sm btn-secondary', 'Cancel');
    cancelBtn.type = 'button';
    cancelBtn.addEventListener('click', closeModal);

    var saveBtn = el('button', 'btn btn-sm', isEdit ? 'Save Group' : 'Create Group');
    saveBtn.type = 'button';
    saveBtn.addEventListener('click', async function() {
      var trimmedName = (draft.name || '').trim();
      if (!trimmedName) { showModalError('Please enter a group name.'); return; }
      if (!draft.targets.length) { showModalError('Check at least one model target.'); return; }
      var poolId = draft.mode === 'unified_pool' ? ((draft.pool_model_id || '').trim() || trimmedName) : null;
      if (draft.mode === 'unified_pool' && (!poolId || poolId === '*')) {
        showModalError('Please enter a valid Unified Model ID.');
        return;
      }

      var finalGroup = {
        id: draft.id || '',
        name: trimmedName,
        mode: draft.mode,
        pool_model_id: poolId,
        targets: cloneJson(draft.targets),
        policy: policyEditor.getValue()
      };

      var nextCfg = cloneJson(lastState.config);
      if (!Array.isArray(nextCfg.groups)) nextCfg.groups = [];
      if (isEdit) {
        var idx = nextCfg.groups.findIndex(function(g) { return g.id === existingGroup.id; });
        if (idx >= 0) nextCfg.groups[idx] = finalGroup;
        else nextCfg.groups.push(finalGroup);
      } else {
        nextCfg.groups.push(finalGroup);
      }

      saveBtn.disabled = true;
      try {
        await saveRoutingConfig(nextCfg);
        closeModal();
        showToast(isEdit ? ('Updated group "' + trimmedName + '"') : ('Created group "' + trimmedName + '"'), false);
      } catch (err) {
        showModalError(err.message || 'Failed to save group');
        saveBtn.disabled = false;
      }
    });
    right.appendChild(cancelBtn);
    right.appendChild(saveBtn);
    footEl.appendChild(right);

    openBackdrop();
  }

  async function pollRouting() {
    var modelsEl = document.getElementById('mr-rt-models-body');
    if (cfg.useOssAdminAuth && !ossAdminToken()) {
      if (modelsEl) {
        modelsEl.textContent = '';
        modelsEl.appendChild(el('div', 'mr-rt-empty', 'Enter your admin token above to inspect and configure smart multi-worker routing.'));
      }
      return;
    }
    try {
      var resp = await fetch(requestEndpoint(false), fetchOptions(false));
      if (resp.status === 401 || resp.status === 403) {
        if (modelsEl) {
          modelsEl.textContent = '';
          var msg = el('div', 'mr-rt-empty', cfg.useOssAdminAuth ? 'Invalid admin token.' : 'Sign in with an active API key to manage smart routing.');
          msg.style.color = 'var(--danger)';
          modelsEl.appendChild(msg);
        }
        return;
      }
      if (!resp.ok) throw new Error('HTTP ' + resp.status);
      var data = await resp.json();
      lastState = data;
      renderAll(data);
    } catch (_) {
      if (!lastState && modelsEl) {
        modelsEl.textContent = '';
        modelsEl.appendChild(el('div', 'mr-rt-empty', 'Could not load smart routing state right now.'));
      }
    }
  }

  var editDefBtn = document.getElementById('mr-rt-edit-default-btn');
  if (editDefBtn) editDefBtn.addEventListener('click', function() { openPolicyModal('default', null); });

  var defTrigger = document.getElementById('mr-rt-default-trigger');
  if (defTrigger) defTrigger.addEventListener('click', function() { openPolicyModal('default', null); });

  var newGrpBtn = document.getElementById('mr-rt-new-group-btn');
  if (newGrpBtn) newGrpBtn.addEventListener('click', function() { openGroupModal(null); });

  var closeBtn = document.getElementById('mr-rt-modal-close');
  if (closeBtn) closeBtn.addEventListener('click', closeModal);

  var backdrop = document.getElementById('mr-rt-modal-backdrop');
  if (backdrop) {
    backdrop.addEventListener('click', function(e) {
      if (e.target === backdrop) closeModal();
    });
  }

  document.addEventListener('keydown', function(e) {
    if (e.key === 'Escape' && backdrop && !backdrop.hidden) closeModal();
  });

  var dbgToggle = document.getElementById('mr-rt-debug-headers');
  if (dbgToggle) {
    dbgToggle.addEventListener('change', async function() {
      if (!lastState || !lastState.config) return;
      var nextCfg = cloneJson(lastState.config);
      nextCfg.expose_debug_headers = dbgToggle.checked;
      try {
        await saveRoutingConfig(nextCfg);
        showToast(dbgToggle.checked ? 'Enabled X-ModelRelay-* debug headers' : 'Disabled X-ModelRelay-* debug headers', false);
      } catch (err) {
        dbgToggle.checked = !dbgToggle.checked;
        showToast(err.message || 'Failed to update debug header setting', true);
      }
    });
  }

  window.__mrPollRouting = pollRouting;
  pollRouting();
  setInterval(pollRouting, POLL_MS);
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_oss_routing_panel_with_expected_controls_and_no_globs() {
        let assets = render_routing_panel(&RoutingPanelConfig {
            get_url: String::new(),
            save_url: String::new(),
            save_method: "PUT".to_string(),
            csrf_token: None,
            use_oss_admin_auth: true,
            show_workers_table: false,
            sync_worker_kpi_id: None,
        });
        assert!(assets.css.contains(".mr-rt-telemetry"));
        assert!(assets.html.contains("Smart Multi-Worker Routing"));
        assert!(assets.html.contains("+ Tie Models Together"));
        assert!(assets.html.contains("Exact Models &amp; Unified Pools"));
        assert!(assets.html.contains("mr-rt-kpi-verified"));
        assert!(!assets.html.contains("mr-rt-workers-body"));
        assert!(assets.js.contains(r#""useOssAdminAuth":true"#));
        assert!(assets.js.contains("spill_on_busy"));
        assert!(assets.js.contains("unified_pool"));
    }

    #[test]
    fn renders_cloud_routing_panel_with_csrf_and_workers_table() {
        let assets = render_routing_panel(&RoutingPanelConfig {
            get_url: "/dashboard/routing".to_string(),
            save_url: "/dashboard/routing".to_string(),
            save_method: "POST".to_string(),
            csrf_token: Some("csrf-abc-123".to_string()),
            use_oss_admin_auth: false,
            show_workers_table: true,
            sync_worker_kpi_id: Some("sub-kpi-workers".to_string()),
        });
        assert!(assets.html.contains("mr-rt-workers-body"));
        assert!(
            assets
                .html
                .contains("Connected Machines &amp; Cache Telemetry")
        );
        assert!(assets.js.contains(r#""csrfToken":"csrf-abc-123""#));
        assert!(assets.js.contains(r#""saveMethod":"POST""#));
        assert!(assets.js.contains(r#""syncWorkerKpiId":"sub-kpi-workers""#));
    }

    #[test]
    fn escapes_closing_script_tag_in_config_json() {
        let assets = render_routing_panel(&RoutingPanelConfig {
            get_url: "/dashboard/routing".to_string(),
            save_url: "/dashboard/routing".to_string(),
            save_method: "POST".to_string(),
            csrf_token: Some("</script><script>alert(1)</script>".to_string()),
            use_oss_admin_auth: false,
            show_workers_table: false,
            sync_worker_kpi_id: None,
        });
        assert!(!assets.js.contains("</script><script>alert(1)"));
        assert!(assets.js.contains(r"<\/script>"));
    }

    #[test]
    fn enforces_hidden_attribute_and_shared_node_grid_tokens() {
        let assets = render_routing_panel(&RoutingPanelConfig {
            get_url: "/dashboard/routing".to_string(),
            save_url: "/dashboard/routing".to_string(),
            save_method: "POST".to_string(),
            csrf_token: None,
            use_oss_admin_auth: false,
            show_workers_table: true,
            sync_worker_kpi_id: None,
        });
        assert!(assets.css.contains(".mr-rt-modal [hidden]"));
        assert!(assets.css.contains("display: none !important;"));
        assert!(assets.css.contains(".mr-node-grid"));
        assert!(assets.css.contains("--mr-pip-empty"));
        assert!(assets.html.contains("mr-rt-verified-arc"));
        assert!(assets.js.contains("__mrRenderWorkerCards"));
    }
}
