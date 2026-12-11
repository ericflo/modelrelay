//! Shared Virtual Models dashboard panel.
//!
//! One panel, three views: the virtual models themselves, the GPU cloud keys
//! and spending limits they rent with, and the fleet (what is rented right
//! now, what it has done, and what it has cost). Rendered in the
//! `modelrelay-cloud` dashboard, where it calls a same-origin proxy with the
//! signed-in account's session.
//!
//! No external JS or CSS. Everything the server sends is put on the page
//! with `textContent`, never as markup.

use serde::Serialize;

/// Runtime configuration passed to the panel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetPanelConfig {
    /// Base URL of the fleet API, such as `/dashboard/fleet`. Paths like
    /// `/virtual-models` are appended, and every request carries the session
    /// cookie. Whatever answers there decides the account, as the dashboard
    /// does with the signed-in one, so the panel shows one account: to see
    /// another, sign in as it.
    pub api_base: String,
    /// Optional CSRF token sent as `X-CSRF-Token` on every write.
    pub csrf_token: Option<String>,
}

/// Rendered CSS, HTML, and JavaScript fragments for embedding the panel.
#[derive(Debug, Clone)]
pub struct FleetPanelAssets {
    /// Inline `<style>` block containing `.mr-fl-*` rules.
    pub css: String,
    /// The panel's markup.
    pub html: String,
    /// Inline `<script>` blocks that configure and drive the panel.
    pub js: String,
}

/// Render the shared Virtual Models dashboard panel.
#[must_use]
pub fn render_fleet_panel(config: &FleetPanelConfig) -> FleetPanelAssets {
    let config_json = serde_json::to_string(config)
        .unwrap_or_else(|_| "{}".to_string())
        .replace("</", "<\\/");
    FleetPanelAssets {
        css: format!("<style>{FLEET_CSS}</style>"),
        html: FLEET_HTML.to_string(),
        js: format!(
            "<script>window.__mrFleetPanelConfig = {config_json};</script>\n<script>{FLEET_JS}</script>"
        ),
    }
}

const FLEET_HTML: &str = r#"
<section class="mr-fl-section" id="mr-fl-section" aria-label="Virtual Models">
  <div class="mr-fl-surface">
    <div class="mr-fl-head">
      <div class="mr-fl-head-title">
        <h2>Virtual Models</h2>
        <p class="mr-fl-sub">A virtual model has no machine behind it until a request arrives. The relay then rents a GPU, boots the model, attaches a worker, and gives the machine back once it has been idle.</p>
      </div>
      <div class="mr-fl-head-actions">
        <button type="button" class="btn btn-sm" id="mr-fl-new-model">+ New Virtual Model</button>
      </div>
    </div>

    <div id="mr-fl-toast" class="mr-fl-toast" role="status" aria-live="polite" hidden></div>
    <div id="mr-fl-banner" class="mr-fl-banner" hidden></div>

    <div class="mr-fl-segs" role="tablist" aria-label="Virtual model views">
      <button type="button" class="mr-fl-seg is-active" role="tab" aria-selected="true" data-seg="models">Models <span class="mr-fl-seg-count" id="mr-fl-count-models"></span></button>
      <button type="button" class="mr-fl-seg" role="tab" aria-selected="false" data-seg="clouds">GPU Clouds <span class="mr-fl-seg-count" id="mr-fl-count-clouds"></span></button>
      <button type="button" class="mr-fl-seg" role="tab" aria-selected="false" data-seg="fleet">Fleet &amp; Spend <span class="mr-fl-seg-count" id="mr-fl-count-fleet"></span></button>
    </div>

    <div class="mr-fl-view" data-view="models" role="tabpanel">
      <div id="mr-fl-models"><div class="mr-fl-empty">Loading virtual models&hellip;</div></div>
    </div>

    <div class="mr-fl-view" data-view="clouds" role="tabpanel" hidden>
      <p class="mr-fl-note">Keys are stored on the relay and never shown again. The relay rents the cheapest machine that fits across every cloud with a working key.</p>
      <div id="mr-fl-clouds"><div class="mr-fl-empty">Loading GPU clouds&hellip;</div></div>
      <h3 class="mr-fl-h3">Spending limits</h3>
      <div id="mr-fl-limits"></div>
    </div>

    <div class="mr-fl-view" data-view="fleet" role="tabpanel" hidden>
      <div class="mr-fl-kpis" id="mr-fl-kpis"></div>
      <h3 class="mr-fl-h3">Rented now</h3>
      <div id="mr-fl-live"><div class="mr-fl-empty">Loading instances&hellip;</div></div>
      <h3 class="mr-fl-h3">Spend</h3>
      <div id="mr-fl-spend"></div>
      <h3 class="mr-fl-h3">Launch history</h3>
      <div id="mr-fl-history"></div>
      <h3 class="mr-fl-h3">Activity</h3>
      <div id="mr-fl-events"></div>
    </div>
  </div>

  <div class="mr-fl-tip" id="mr-fl-tip" role="tooltip" hidden></div>

  <div class="mr-fl-backdrop" id="mr-fl-backdrop" hidden>
    <div class="mr-fl-modal" role="dialog" aria-modal="true" aria-labelledby="mr-fl-modal-title">
      <div class="mr-fl-modal-head">
        <div>
          <h3 id="mr-fl-modal-title">New Virtual Model</h3>
          <p class="mr-fl-sub" id="mr-fl-modal-sub"></p>
        </div>
        <button type="button" class="mr-fl-close" id="mr-fl-modal-close" aria-label="Close">&times;</button>
      </div>
      <div id="mr-fl-modal-error" class="mr-fl-error" hidden></div>
      <div class="mr-fl-modal-body" id="mr-fl-modal-body"></div>
      <div class="mr-fl-modal-foot" id="mr-fl-modal-foot"></div>
    </div>
  </div>
</section>
"#;

const FLEET_CSS: &str = r"
    .mr-fl-section {
      --mr-surface: #0d1018;
      --mr-surface-border: rgba(255, 255, 255, 0.08);
      --mr-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.05);
      --mr-well: rgba(255, 255, 255, 0.024);
      --mr-well-strong: rgba(255, 255, 255, 0.048);
      --mr-hairline: rgba(148, 163, 184, 0.12);
      --mr-shadow: 0 1px 2px rgba(0, 0, 0, 0.4), 0 12px 32px rgba(0, 0, 0, 0.24);
      --mr-fl-mark: #818cf8;
      --mr-fl-mark-hover: #a5b4fc;
    }
    @media (prefers-color-scheme: light) {
      :root:not([data-theme='dark']) .mr-fl-section {
        --mr-surface: #ffffff;
        --mr-surface-border: rgba(15, 23, 42, 0.085);
        --mr-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.9);
        --mr-well: #f7f5f0;
        --mr-well-strong: #efece4;
        --mr-hairline: rgba(15, 23, 42, 0.085);
        --mr-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.04);
        --mr-fl-mark: #4f46e5;
        --mr-fl-mark-hover: #4338ca;
      }
    }
    :root[data-theme='light'] .mr-fl-section {
      --mr-surface: #ffffff;
      --mr-surface-border: rgba(15, 23, 42, 0.085);
      --mr-surface-sheen: inset 0 1px 0 rgba(255, 255, 255, 0.9);
      --mr-well: #f7f5f0;
      --mr-well-strong: #efece4;
      --mr-hairline: rgba(15, 23, 42, 0.085);
      --mr-shadow: 0 1px 2px rgba(15, 23, 42, 0.04), 0 8px 22px rgba(15, 23, 42, 0.04);
      --mr-fl-mark: #4f46e5;
      --mr-fl-mark-hover: #4338ca;
    }
    .mr-fl-section [hidden] { display: none !important; }

    .mr-fl-surface {
      background: var(--mr-surface); border: 1px solid var(--mr-surface-border);
      border-radius: 15px; padding: 20px 22px;
      box-shadow: var(--mr-surface-sheen), var(--mr-shadow);
    }
    .mr-fl-head {
      display: flex; justify-content: space-between; align-items: flex-start;
      gap: 14px; flex-wrap: wrap; margin-bottom: 14px;
    }
    .mr-fl-head-title { min-width: 0; flex: 1 1 320px; }
    .mr-fl-head h2 {
      font-size: 1.04rem; font-weight: 700; letter-spacing: -0.02em;
      margin: 0 0 3px; color: var(--text-strong);
    }
    .mr-fl-sub { font-size: 0.84rem; color: var(--text-secondary); margin: 0; line-height: 1.48; max-width: 74ch; }
    .mr-fl-note { font-size: 0.82rem; color: var(--text-muted); margin: 0 0 12px; line-height: 1.5; }
    .mr-fl-h3 {
      font-size: 0.7rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.085em;
      color: var(--text-muted); margin: 22px 0 9px;
    }
    .mr-fl-head-actions { display: flex; gap: 8px; flex-wrap: wrap; flex-shrink: 0; }

    .mr-fl-toast, .mr-fl-banner, .mr-fl-error {
      margin-bottom: 14px; padding: 10px 14px; border-radius: 10px;
      font-size: 0.84rem; line-height: 1.45;
    }
    .mr-fl-toast {
      font-weight: 600; background: var(--success-soft); color: var(--success-fg);
      border: 1px solid rgba(5, 150, 105, 0.35);
    }
    .mr-fl-toast.err, .mr-fl-error {
      background: var(--danger-soft); color: var(--danger-fg);
      border: 1px solid rgba(220, 38, 38, 0.35);
    }
    .mr-fl-banner {
      background: var(--warning-soft); color: var(--warning-fg);
      border: 1px solid rgba(217, 119, 6, 0.32);
    }
    .mr-fl-banner strong { font-weight: 700; }

    .mr-fl-segs {
      display: inline-flex; gap: 2px; padding: 3px; margin-bottom: 14px;
      background: var(--mr-well); border: 1px solid var(--mr-hairline); border-radius: 10px;
      max-width: 100%; overflow-x: auto;
    }
    .mr-fl-seg {
      display: inline-flex; align-items: center; gap: 7px;
      padding: 6px 13px; border: none; border-radius: 7px; background: transparent;
      color: var(--text-secondary); font-family: inherit; font-size: 0.82rem; font-weight: 600;
      cursor: pointer; white-space: nowrap;
    }
    .mr-fl-seg:hover { color: var(--text-strong); }
    .mr-fl-seg.is-active {
      background: var(--mr-surface); color: var(--text-strong);
      box-shadow: 0 1px 2px rgba(0, 0, 0, 0.18), inset 0 0 0 1px var(--mr-surface-border);
    }
    .mr-fl-seg:focus-visible, .mr-fl-col:focus-visible, .mr-fl-linkbtn:focus-visible {
      outline: 2px solid var(--accent); outline-offset: 2px;
    }
    .mr-fl-seg-count { font-variant-numeric: tabular-nums; color: var(--text-muted); font-weight: 600; }

    .mr-fl-empty {
      color: var(--text-muted); text-align: center; padding: 24px 16px; font-size: 0.86rem;
      background: var(--mr-well); border: 1px dashed var(--border-strong); border-radius: 12px;
      line-height: 1.5;
    }
    .mr-fl-empty .btn { margin-top: 12px; }

    .mr-fl-list {
      display: flex; flex-direction: column;
      border: 1px solid var(--mr-hairline); border-radius: 12px;
      background: var(--mr-well); overflow: hidden;
    }
    .mr-fl-item { padding: 13px 15px; min-width: 0; }
    .mr-fl-item + .mr-fl-item { border-top: 1px solid var(--mr-hairline); }
    .mr-fl-item-top {
      display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap;
    }
    .mr-fl-item-id { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; min-width: 0; }
    .mr-fl-item-id strong {
      font-family: var(--font-mono); font-size: 0.88rem; color: var(--text-strong); overflow-wrap: anywhere;
    }
    .mr-fl-item-actions { display: flex; gap: 6px; flex-wrap: wrap; }
    .mr-fl-meta {
      margin-top: 5px; font-size: 0.78rem; color: var(--text-secondary);
      display: flex; gap: 6px 14px; flex-wrap: wrap; line-height: 1.45;
    }
    .mr-fl-meta code, .mr-fl-mono {
      font-family: var(--font-mono); font-size: 0.76rem; overflow-wrap: anywhere;
    }
    .mr-fl-line { margin-top: 6px; font-size: 0.79rem; line-height: 1.45; overflow-wrap: anywhere; }
    .mr-fl-line.err { color: var(--danger-fg); }
    .mr-fl-line.warn { color: var(--warning-fg); }
    .mr-fl-line.muted { color: var(--text-muted); }

    .mr-fl-cloud-form {
      margin-top: 10px; display: flex; gap: 8px; flex-wrap: wrap; align-items: center;
    }
    .mr-fl-input, .mr-fl-select, .mr-fl-textarea {
      padding: 7px 11px; min-width: 0;
      background: var(--bg-input); border: 1px solid var(--border-strong);
      border-radius: 8px; color: var(--text-primary);
      font-family: inherit; font-size: 0.84rem;
    }
    .mr-fl-input.mono, .mr-fl-textarea { font-family: var(--font-mono); font-size: 0.8rem; }
    .mr-fl-textarea { width: 100%; min-height: 132px; resize: vertical; line-height: 1.5; }
    .mr-fl-textarea.short { min-height: 62px; }
    .mr-fl-textarea.args, .mr-fl-file-body.mr-fl-textarea { min-height: 104px; }
    .mr-fl-input:focus, .mr-fl-select:focus, .mr-fl-textarea:focus {
      border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-soft); outline: none;
    }
    .mr-fl-cloud-form .mr-fl-input { flex: 1 1 180px; }
    .mr-fl-check {
      display: inline-flex; align-items: center; gap: 6px;
      font-size: 0.82rem; color: var(--text-secondary); cursor: pointer; white-space: nowrap;
    }
    .mr-fl-check input { accent-color: var(--accent); width: 15px; height: 15px; margin: 0; }

    .mr-fl-grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 12px; }
    .mr-fl-field { display: flex; flex-direction: column; gap: 5px; min-width: 0; }
    .mr-fl-field.wide { grid-column: 1 / -1; }
    .mr-fl-field > label, .mr-fl-field > .mr-fl-label {
      font-size: 0.69rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.07em;
      color: var(--text-muted);
    }
    .mr-fl-field .mr-fl-input, .mr-fl-field .mr-fl-select { width: 100%; }
    .mr-fl-help { font-size: 0.76rem; color: var(--text-muted); line-height: 1.45; }
    .mr-fl-checks { display: flex; gap: 6px 14px; flex-wrap: wrap; padding-top: 3px; }
    .mr-fl-limits {
      padding: 14px 15px; border: 1px solid var(--mr-hairline); border-radius: 12px; background: var(--mr-well);
    }
    .mr-fl-limits-foot { margin-top: 12px; display: flex; gap: 12px; align-items: center; flex-wrap: wrap; }

    .mr-fl-kpis {
      display: grid; grid-template-columns: repeat(auto-fit, minmax(124px, 1fr));
      border: 1px solid var(--mr-hairline); border-radius: 12px; background: var(--mr-well);
      overflow: hidden; gap: 1px;
    }
    .mr-fl-kpi { padding: 11px 14px; min-width: 0; background: var(--mr-surface); }
    .mr-fl-kpi-label {
      font-size: 0.65rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.085em;
      color: var(--text-muted);
    }
    .mr-fl-kpi-val {
      font-size: 1.12rem; font-weight: 750; letter-spacing: -0.03em; margin-top: 2px;
      font-variant-numeric: tabular-nums; color: var(--text-strong); white-space: nowrap;
    }
    .mr-fl-kpi-sub { font-size: 0.72rem; color: var(--text-muted); margin-top: 1px; }

    .mr-fl-table-wrap {
      border: 1px solid var(--mr-hairline); border-radius: 12px; background: var(--mr-well); overflow-x: auto;
    }
    .mr-fl-table { width: 100%; border-collapse: collapse; font-size: 0.81rem; }
    .mr-fl-table th {
      text-align: left; padding: 9px 13px; white-space: nowrap;
      font-size: 0.66rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.08em;
      color: var(--text-muted); border-bottom: 1px solid var(--mr-hairline);
    }
    .mr-fl-table td {
      padding: 10px 13px; vertical-align: top; color: var(--text-secondary);
      border-top: 1px solid var(--mr-hairline);
    }
    .mr-fl-table tr:first-child td { border-top: none; }
    .mr-fl-table td.num, .mr-fl-table th.num { text-align: right; font-variant-numeric: tabular-nums; white-space: nowrap; }
    .mr-fl-table td strong { color: var(--text-strong); font-weight: 600; }
    .mr-fl-table .mr-fl-cell-sub { display: block; font-size: 0.75rem; color: var(--text-muted); margin-top: 2px; overflow-wrap: anywhere; }
    .mr-fl-detail td { background: var(--mr-well-strong); }
    .mr-fl-detail dl { display: grid; grid-template-columns: max-content 1fr; gap: 4px 14px; margin: 0 0 8px; font-size: 0.78rem; }
    .mr-fl-detail dt { color: var(--text-muted); }
    .mr-fl-detail dd { margin: 0; font-family: var(--font-mono); font-size: 0.75rem; overflow-wrap: anywhere; color: var(--text-secondary); }
    .mr-fl-log {
      margin: 0; padding: 10px 12px; max-height: 220px; overflow: auto;
      background: var(--bg-code); border-radius: 8px; border: 1px solid var(--mr-hairline);
      font-family: var(--font-mono); font-size: 0.73rem; line-height: 1.5; color: #cbd5e1;
      white-space: pre-wrap; overflow-wrap: anywhere;
    }
    .mr-fl-linkbtn {
      background: none; border: none; padding: 0; cursor: pointer; font: inherit;
      color: var(--accent-fg); font-size: 0.79rem; font-weight: 600;
    }
    .mr-fl-linkbtn:hover { text-decoration: underline; }

    /* Spend figures. One hue for magnitude; text stays in text colours. */
    .mr-fl-spend { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 12px; }
    .mr-fl-card {
      padding: 14px 15px; border: 1px solid var(--mr-hairline); border-radius: 12px;
      background: var(--mr-well); min-width: 0;
    }
    .mr-fl-card.wide { grid-column: 1 / -1; }
    .mr-fl-card-title { font-size: 0.8rem; font-weight: 650; color: var(--text-strong); margin: 0 0 10px; }
    .mr-fl-bars { display: flex; flex-direction: column; gap: 9px; }
    .mr-fl-bar-row { display: grid; grid-template-columns: minmax(70px, 34%) 1fr; gap: 10px; align-items: center; }
    .mr-fl-bar-label { font-size: 0.79rem; color: var(--text-secondary); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    .mr-fl-bar-track { display: flex; align-items: center; gap: 8px; min-width: 0; }
    .mr-fl-bar {
      height: 10px; min-width: 2px; background: var(--mr-fl-mark);
      border-radius: 0 4px 4px 0; flex: 0 0 auto;
    }
    .mr-fl-bar-row:hover .mr-fl-bar { background: var(--mr-fl-mark-hover); }
    .mr-fl-bar-val { font-size: 0.78rem; font-variant-numeric: tabular-nums; color: var(--text-strong); white-space: nowrap; }
    .mr-fl-cols {
      display: flex; align-items: flex-end; gap: 2px; height: 132px; padding-top: 18px;
      border-bottom: 1px solid var(--border-strong);
    }
    .mr-fl-col {
      flex: 1 1 0; min-width: 0; height: 100%; display: flex; flex-direction: column;
      justify-content: flex-end; align-items: center; position: relative; cursor: default;
    }
    .mr-fl-col-mark {
      width: 100%; max-width: 24px; min-height: 0; background: var(--mr-fl-mark);
      border-radius: 4px 4px 0 0;
    }
    .mr-fl-col:hover .mr-fl-col-mark, .mr-fl-col:focus-visible .mr-fl-col-mark { background: var(--mr-fl-mark-hover); }
    .mr-fl-col-cap {
      position: absolute; left: 50%; transform: translateX(-50%);
      font-size: 0.69rem; font-variant-numeric: tabular-nums; color: var(--text-strong); white-space: nowrap;
    }
    .mr-fl-col-axis { display: flex; gap: 2px; margin-top: 5px; }
    .mr-fl-col-axis span {
      flex: 1 1 0; min-width: 0; text-align: center; font-size: 0.67rem; color: var(--text-muted);
      font-variant-numeric: tabular-nums; white-space: nowrap; overflow: visible;
    }
    .mr-fl-figure-note { font-size: 0.74rem; color: var(--text-muted); margin: 8px 0 0; }
    .mr-fl-tableview { margin-top: 8px; font-size: 0.78rem; }
    .mr-fl-tableview summary { cursor: pointer; color: var(--text-muted); }
    .mr-fl-tableview .mr-fl-table-wrap { margin-top: 8px; }
    .mr-fl-tip {
      position: fixed; z-index: 1200; pointer-events: none;
      padding: 7px 10px; border-radius: 8px; max-width: 240px;
      background: var(--bg-elevated); border: 1px solid var(--border-strong);
      box-shadow: 0 6px 20px rgba(0, 0, 0, 0.28);
      font-size: 0.76rem; line-height: 1.4; color: var(--text-secondary);
    }
    .mr-fl-tip strong { display: block; color: var(--text-strong); font-size: 0.86rem; font-variant-numeric: tabular-nums; }

    .mr-fl-events { display: flex; flex-direction: column; }
    .mr-fl-event {
      display: grid; grid-template-columns: 88px 1fr; gap: 12px; padding: 7px 0;
      font-size: 0.8rem; line-height: 1.45; color: var(--text-secondary);
    }
    .mr-fl-event + .mr-fl-event { border-top: 1px solid var(--mr-hairline); }
    .mr-fl-event time { color: var(--text-muted); font-variant-numeric: tabular-nums; font-size: 0.75rem; padding-top: 1px; }
    .mr-fl-event span { overflow-wrap: anywhere; }

    .mr-fl-backdrop {
      position: fixed; inset: 0; z-index: 1100; padding: 20px;
      background: rgba(5, 7, 12, 0.62); backdrop-filter: blur(3px);
      display: flex; align-items: center; justify-content: center;
    }
    .mr-fl-modal {
      width: 100%; max-width: 700px; max-height: 90vh; display: flex; flex-direction: column;
      background: var(--mr-surface); border: 1px solid var(--mr-surface-border); border-radius: 16px;
      box-shadow: 0 24px 70px rgba(0, 0, 0, 0.45);
    }
    .mr-fl-modal-head {
      display: flex; justify-content: space-between; gap: 14px; align-items: flex-start;
      padding: 18px 22px 12px;
    }
    .mr-fl-modal-head h3 { font-size: 1.08rem; font-weight: 700; letter-spacing: -0.02em; color: var(--text-strong); margin: 0 0 3px; }
    .mr-fl-close {
      background: none; border: none; color: var(--text-muted); font-size: 1.5rem; line-height: 1;
      cursor: pointer; padding: 2px 6px; border-radius: 6px;
    }
    .mr-fl-close:hover { color: var(--text-strong); background: var(--mr-well-strong); }
    .mr-fl-modal .mr-fl-error { margin: 0 22px 10px; }
    .mr-fl-modal-body { padding: 4px 22px 16px; overflow-y: auto; display: flex; flex-direction: column; gap: 14px; }
    .mr-fl-modal-foot {
      display: flex; justify-content: flex-end; gap: 8px; flex-wrap: wrap;
      padding: 13px 22px 17px; border-top: 1px solid var(--mr-hairline);
    }
    .mr-fl-group { border: 1px solid var(--mr-hairline); border-radius: 12px; padding: 13px 14px; background: var(--mr-well); }
    .mr-fl-group > summary, .mr-fl-group-title {
      font-size: 0.8rem; font-weight: 650; color: var(--text-strong); margin: 0 0 11px;
    }
    .mr-fl-group > summary { cursor: pointer; margin: 0; }
    .mr-fl-group[open] > summary { margin-bottom: 11px; }
    .mr-fl-offers { margin-top: 11px; }
    .mr-fl-field > .btn { align-self: flex-start; }
    .mr-fl-help a { color: var(--accent); }
    .mr-fl-pre {
      margin: 0; padding: 9px 11px; border: 1px solid var(--mr-hairline); border-radius: 8px;
      background: var(--bg-input); color: var(--text-secondary);
      font-family: var(--font-mono); font-size: 0.76rem; line-height: 1.55;
      white-space: pre-wrap; overflow-wrap: anywhere;
    }
    .mr-fl-cmd { margin-top: 7px; font-size: 0.78rem; color: var(--text-muted); }
    .mr-fl-cmd > summary { cursor: pointer; width: fit-content; }
    .mr-fl-cmd[open] > summary { margin-bottom: 6px; }
    .mr-fl-files { display: flex; flex-direction: column; gap: 10px; }
    .mr-fl-files:empty { display: none; }
    .mr-fl-file { display: flex; flex-direction: column; gap: 6px; }
    .mr-fl-file-head { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
    .mr-fl-file-head .mr-fl-input { flex: 1 1 180px; width: auto; }
    .mr-fl-file-path { flex: 2 1 200px; font-family: var(--font-mono); font-size: 0.74rem; color: var(--text-muted); overflow-wrap: anywhere; }
    .mr-fl-file-actions { display: flex; gap: 8px; flex-wrap: wrap; }
    .mr-fl-more { margin-top: 9px; text-align: center; }

    @media (max-width: 640px) {
      .mr-fl-surface { padding: 16px 14px; }
      .mr-fl-backdrop { padding: 10px; align-items: flex-end; }
      .mr-fl-modal { max-height: 92vh; }
      .mr-fl-modal-head, .mr-fl-modal-body, .mr-fl-modal-foot { padding-left: 16px; padding-right: 16px; }
      .mr-fl-modal .mr-fl-error { margin-left: 16px; margin-right: 16px; }
      .mr-fl-event { grid-template-columns: 1fr; gap: 1px; }
      .mr-fl-spend { grid-template-columns: minmax(0, 1fr); }
    }
";

const FLEET_JS: &str = r#"
(function() {
  var cfg = window.__mrFleetPanelConfig || {};
  var root = document.getElementById('mr-fl-section');
  if (!root) return;

  var POLL_MS = 5000;
  var RUNTIMES = [
    ['vllm', 'vLLM'], ['sglang', 'SGLang'], ['llama_cpp', 'llama.cpp'], ['dockerfile', 'Dockerfile']
  ];
  var CLOUDS = [
    ['runpod', 'RunPod'], ['vast', 'Vast.ai'], ['lium', 'Lium'], ['salad', 'SaladCloud'], ['clore', 'Clore.ai']
  ];
  var STATE_BADGE = {
    ready: 'badge badge-active', starting: 'badge badge-accent', cold: 'badge',
    blocked: 'badge badge-cancel', disabled: 'badge badge-warn'
  };
  var INSTANCE_BADGE = {
    requested: 'badge badge-accent', provisioning: 'badge badge-accent', booting: 'badge badge-accent',
    ready: 'badge badge-active', draining: 'badge badge-warn', terminating: 'badge badge-warn',
    terminated: 'badge'
  };
  var SOURCE_HELP = {
    vllm: 'A Hugging Face repo such as Qwen/Qwen2.5-7B-Instruct (add @revision to pin one), or an http(s) URL to a directory of model files or an archive of one.',
    sglang: 'A Hugging Face repo such as Qwen/Qwen2.5-7B-Instruct (add @revision to pin one), or an http(s) URL to a directory of model files or an archive of one.',
    llama_cpp: 'A GGUF repo with a quant, such as bartowski/Qwen2.5-7B-Instruct-GGUF:Q4_K_M, a path to one file in a repo, or an http(s) URL to a .gguf file or to a directory that holds one.',
    dockerfile: 'Optional. A URL to a file, an archive or a directory is downloaded and its path given to your server as $MR_MODEL_PATH; a Hugging Face path is given as $MR_MODEL_REPO.'
  };
  // Where each runtime documents its options, an example of setting some,
  // and one that takes a file.
  var OPTIONS = {
    vllm: {
      name: 'vLLM', url: 'https://docs.vllm.ai/en/latest/cli/serve/',
      example: '--enable-auto-tool-choice --tool-call-parser hermes\n--gpu-memory-utilization 0.92',
      file: '--chat-template'
    },
    sglang: {
      name: 'SGLang', url: 'https://docs.sglang.io/docs/advanced_features/server_arguments',
      example: '--tool-call-parser qwen3_coder\n--mem-fraction-static 0.85',
      file: '--chat-template'
    },
    llama_cpp: {
      name: 'llama.cpp', url: 'https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md',
      example: '--jinja\n--flash-attn on',
      file: '--chat-template-file'
    },
    dockerfile: { name: '', url: '', example: '--workers 2', file: '--config' }
  };
  var FILES_DIR = '/tmp/mr-files';
  var DOCKERFILE_EXAMPLE = 'FROM ghcr.io/huggingface/text-embeddings-inference:1.5\nEXPOSE 8080\nCMD ["--model-id", "BAAI/bge-small-en-v1.5", "--port", "8080"]';

  var state = {
    seg: 'models', models: null, health: null, creds: null, settings: null,
    instances: null, spend: null, events: null, openInstance: null, editing: null,
    cloudsLoaded: false, busy: false, allHistory: false, openCommands: {}
  };
  var toastTimer = null;

  function $(id) { return document.getElementById(id); }
  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }
  function clear(node) { while (node.firstChild) node.removeChild(node.firstChild); return node; }
  function button(label, cls, onClick) {
    var b = el('button', cls || 'btn btn-sm btn-secondary', label);
    b.type = 'button';
    b.addEventListener('click', onClick);
    return b;
  }
  function label(map, key) {
    for (var i = 0; i < map.length; i++) if (map[i][0] === key) return map[i][1];
    return key || '—';
  }
  function money(usd) {
    var n = Number(usd) || 0;
    if (n > 0 && n < 0.01) return '<$0.01';
    return '$' + n.toFixed(2);
  }
  function rate(usd) { return '$' + (Number(usd) || 0).toFixed(Number(usd) < 1 ? 3 : 2) + '/h'; }
  function duration(secs) {
    secs = Math.max(0, Math.floor(Number(secs) || 0));
    if (secs < 60) return secs + 's';
    if (secs < 3600) return Math.floor(secs / 60) + 'm';
    if (secs < 86400) return Math.floor(secs / 3600) + 'h ' + Math.floor((secs % 3600) / 60) + 'm';
    return Math.floor(secs / 86400) + 'd ' + Math.floor((secs % 86400) / 3600) + 'h';
  }
  function nowSecs() { return Math.floor(Date.now() / 1000); }
  function ago(ts) { return ts ? duration(nowSecs() - ts) + ' ago' : 'never'; }
  function clock(ts) {
    if (!ts) return '—';
    var d = new Date(ts * 1000);
    var sameDay = new Date().toDateString() === d.toDateString();
    return sameDay
      ? d.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })
      : d.toLocaleDateString(undefined, { month: 'short', day: 'numeric' }) + ' ' +
        d.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
  }

  function showToast(msg, isError) {
    var node = $('mr-fl-toast');
    node.textContent = msg;
    node.className = 'mr-fl-toast' + (isError ? ' err' : '');
    node.hidden = false;
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(function() { node.hidden = true; }, 5000);
  }

  // ── Talking to the relay ──
  function modelPath(id) {
    return '/virtual-models/' + String(id).split('/').map(encodeURIComponent).join('/');
  }
  async function api(method, path, body) {
    var headers = {};
    var opts = { method: method, headers: headers, credentials: 'same-origin' };
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
      opts.body = JSON.stringify(body);
    }
    if (method !== 'GET' && cfg.csrfToken) headers['X-CSRF-Token'] = cfg.csrfToken;
    var base = String(cfg.apiBase || '').replace(/\/+$/, '');
    var resp = await fetch(base + path, opts);
    var text = await resp.text();
    var parsed = null;
    try { parsed = text ? JSON.parse(text) : null; } catch (_) {}
    if (!resp.ok) {
      var detail = parsed && parsed.error;
      var message = (detail && (detail.message || (typeof detail === 'string' ? detail : ''))) ||
        ('The relay answered HTTP ' + resp.status);
      var err = new Error(String(message));
      err.status = resp.status;
      throw err;
    }
    return parsed;
  }

  // ── Views ──
  function activate(seg) {
    state.seg = seg;
    Array.prototype.forEach.call(root.querySelectorAll('.mr-fl-seg'), function(b) {
      var on = b.dataset.seg === seg;
      b.classList.toggle('is-active', on);
      b.setAttribute('aria-selected', on ? 'true' : 'false');
    });
    Array.prototype.forEach.call(root.querySelectorAll('.mr-fl-view'), function(v) {
      v.hidden = v.dataset.view !== seg;
    });
    refresh(true);
  }

  function gate(container, err) {
    clear(container);
    var text;
    if (err && (err.status === 401 || err.status === 403)) {
      text = 'You are not allowed to manage virtual models here.';
    } else if (err && err.status === 404) {
      text = 'This relay does not have virtual models. Update modelrelay-server to use them.';
    } else {
      text = 'Could not reach the relay just now.';
    }
    var box = el('div', 'mr-fl-empty', text);
    if (err && err.status !== 404) box.style.color = 'var(--danger-fg)';
    container.appendChild(box);
  }

  function renderBanner() {
    var node = $('mr-fl-banner');
    var health = state.health;
    if (!health || health.enabled) { node.hidden = true; return; }
    clear(node);
    node.appendChild(el('strong', null, 'Nothing will be rented yet. '));
    node.appendChild(document.createTextNode(health.reason || 'The fleet is not enabled on this relay.'));
    node.hidden = false;
  }

  function statusLine(status) {
    var parts = [];
    parts.push(status.instances_ready + ' ready');
    if (status.instances_starting) parts.push(status.instances_starting + ' starting');
    if (status.queued_requests) parts.push(status.queued_requests + (status.waiting_for_slot ? ' waiting for an account rental slot' : ' waiting'));
    if (status.in_flight_requests) parts.push(status.in_flight_requests + ' in flight');
    parts.push('last request ' + ago(status.last_request_at));
    return parts.join(' · ');
  }

  function renderModels() {
    var container = $('mr-fl-models');
    var models = state.models || [];
    $('mr-fl-count-models').textContent = models.length ? String(models.length) : '';
    clear(container);
    if (!models.length) {
      var empty = el('div', 'mr-fl-empty', 'No virtual models yet. Register a model ID, and the relay rents a GPU for it when the first request arrives.');
      empty.appendChild(el('br'));
      empty.appendChild(button('+ New Virtual Model', 'btn btn-sm', function() { openModelForm(null); }));
      container.appendChild(empty);
      return;
    }
    var list = el('div', 'mr-fl-list');
    models.slice().sort(function(a, b) { return a.model_id < b.model_id ? -1 : 1; }).forEach(function(m) {
      var item = el('div', 'mr-fl-item');
      var top = el('div', 'mr-fl-item-top');
      var id = el('div', 'mr-fl-item-id');
      id.appendChild(el('strong', null, m.model_id));
      id.appendChild(el('span', 'badge badge-cyan', label(RUNTIMES, m.runtime)));
      var st = (m.status && m.status.state) || 'cold';
      id.appendChild(el('span', STATE_BADGE[st] || 'badge', st.charAt(0).toUpperCase() + st.slice(1)));
      top.appendChild(id);
      var actions = el('div', 'mr-fl-item-actions');
      actions.appendChild(button('Edit', null, function() { openModelForm(m); }));
      actions.appendChild(button(m.enabled ? 'Disable' : 'Enable', null, function() { toggleModel(m); }));
      actions.appendChild(button('Delete', 'btn btn-sm btn-danger', function() { deleteModel(m); }));
      top.appendChild(actions);
      item.appendChild(top);

      var meta = el('div', 'mr-fl-meta');
      if (m.source) meta.appendChild(el('code', null, m.source));
      var c = m.constraints || {};
      meta.appendChild(el('span', null, (c.gpu_count || 1) + '× GPU, ' + (c.min_vram_gb || 0) + ' GB VRAM or more'));
      var s = m.scaling || {};
      meta.appendChild(el('span', null, (s.min_instances || 0) + '–' + (s.max_instances || 1) + ' instances, idle ' + duration(s.idle_timeout_secs)));
      item.appendChild(meta);
      if (m.status) item.appendChild(el('div', 'mr-fl-line muted', statusLine(m.status)));
      if (m.status && m.status.last_error) {
        var retrying = st === 'starting';
        item.appendChild(el('div', retrying ? 'mr-fl-line muted' : 'mr-fl-line err',
          (retrying ? 'Previous attempt — ' : '') + m.status.last_error));
      }
      (m.warnings || []).forEach(function(w) { item.appendChild(el('div', 'mr-fl-line warn', w)); });
      if (m.command) {
        // The list is redrawn as it refreshes; an opened command stays open.
        var key = (m.account_id || '') + ' ' + m.model_id;
        var cmd = el('details', 'mr-fl-cmd');
        cmd.open = !!state.openCommands[key];
        cmd.addEventListener('toggle', function() { state.openCommands[key] = cmd.open; });
        cmd.appendChild(el('summary', null, 'Server command'));
        cmd.appendChild(el('pre', 'mr-fl-pre', m.command));
        item.appendChild(cmd);
      }
      list.appendChild(item);
    });
    container.appendChild(list);
  }

  async function toggleModel(m) {
    var spec = specOf(m);
    spec.enabled = !m.enabled;
    await act(function() { return api('PUT', modelPath(m.model_id), spec); },
      (spec.enabled ? 'Enabled ' : 'Disabled ') + m.model_id + '.');
  }
  async function deleteModel(m) {
    if (!confirm('Delete virtual model "' + m.model_id + '"? Any instance rented for it is ended.')) return;
    await act(function() { return api('DELETE', modelPath(m.model_id)); }, 'Deleted ' + m.model_id + '.');
  }
  async function act(call, done) {
    try {
      await call();
      if (done) showToast(done, false);
      state.cloudsLoaded = false;
      await refresh(true);
      return true;
    } catch (e) {
      showToast(e.message, true);
      return false;
    }
  }

  // The stored spec, without what the relay adds when it reports on a model.
  function specOf(m) {
    var spec = {};
    Object.keys(m).forEach(function(k) {
      if (['status', 'warnings', 'command', 'account_id', 'owner_scope', 'created_at', 'updated_at'].indexOf(k) < 0) spec[k] = m[k];
    });
    return JSON.parse(JSON.stringify(spec));
  }

  // ── The model form ──
  function field(labelText, control, help, wide) {
    var wrap = el('div', 'mr-fl-field' + (wide ? ' wide' : ''));
    var lab = el('label', null, labelText);
    if (control.id) lab.htmlFor = control.id;
    wrap.appendChild(lab);
    wrap.appendChild(control);
    if (help) {
      var h = el('div', 'mr-fl-help', help);
      if (control.id) h.id = control.id + '-help';
      wrap.appendChild(h);
    }
    return wrap;
  }
  function input(id, value, opts) {
    opts = opts || {};
    var node = el('input', 'mr-fl-input' + (opts.mono ? ' mono' : ''));
    node.id = id;
    node.type = opts.type || 'text';
    if (opts.min !== undefined) node.min = opts.min;
    if (opts.step !== undefined) node.step = opts.step;
    if (opts.placeholder) node.placeholder = opts.placeholder;
    node.value = value === undefined || value === null ? '' : value;
    node.autocomplete = 'off';
    node.spellcheck = false;
    return node;
  }
  function textarea(id, value, placeholder, short) {
    var node = el('textarea', 'mr-fl-textarea' + (short ? ' short' : ''));
    node.id = id;
    node.value = value || '';
    node.spellcheck = false;
    if (placeholder) node.placeholder = placeholder;
    return node;
  }
  function group(title) {
    var g = el('div', 'mr-fl-group');
    g.appendChild(el('div', 'mr-fl-group-title', title));
    var grid = el('div', 'mr-fl-grid');
    g.appendChild(grid);
    return { node: g, grid: grid };
  }
  // One word of a command line, quoted when a shell would read it as
  // anything but itself. The relay splits what is typed the same way.
  function quoteWord(word) {
    if (/^[A-Za-z0-9_@%+=:,.\/-]+$/.test(word)) return word;
    return "'" + word.split("'").join("'\\''") + "'";
  }
  // Arguments as text to edit: each option starts a line of its own.
  function argsText(args) {
    var text = '';
    (args || []).forEach(function(word, i) {
      text += (i === 0 ? '' : (word.charAt(0) === '-' ? '\n' : ' ')) + quoteWord(word);
    });
    return text;
  }
  function addFileRow(list, name, content) {
    var row = el('div', 'mr-fl-file');
    var head = el('div', 'mr-fl-file-head');
    var nameInput = el('input', 'mr-fl-input mono mr-fl-file-name');
    nameInput.type = 'text';
    nameInput.placeholder = 'chat-template.jinja';
    nameInput.value = name || '';
    nameInput.autocomplete = 'off';
    nameInput.spellcheck = false;
    nameInput.setAttribute('aria-label', 'File name');
    var path = el('code', 'mr-fl-file-path');
    function sync() {
      var typed = nameInput.value.trim();
      path.textContent = typed ? FILES_DIR + '/' + typed : '';
    }
    nameInput.addEventListener('input', sync);
    head.appendChild(nameInput);
    head.appendChild(path);
    head.appendChild(button('Remove', null, function() { row.remove(); }));
    var body = el('textarea', 'mr-fl-textarea short mr-fl-file-body');
    body.spellcheck = false;
    body.value = content || '';
    body.placeholder = 'The contents of the file';
    body.setAttribute('aria-label', 'File contents');
    row.appendChild(head);
    row.appendChild(body);
    list.appendChild(row);
    sync();
    return nameInput;
  }
  function readFiles() {
    var files = {};
    var rows = document.querySelectorAll('#mr-fl-f-files .mr-fl-file');
    for (var i = 0; i < rows.length; i++) {
      var name = rows[i].querySelector('.mr-fl-file-name').value.trim();
      var content = rows[i].querySelector('.mr-fl-file-body').value;
      if (!name && !content) continue;
      if (!name) throw new Error('Give each file a name.');
      if (Object.prototype.hasOwnProperty.call(files, name)) throw new Error('Two files are named ' + name + '.');
      files[name] = content;
    }
    return files;
  }
  function num(id) {
    var raw = $(id).value.trim();
    if (raw === '') return null;
    var n = Number(raw);
    return isFinite(n) ? n : NaN;
  }

  function openModelForm(model) {
    state.editing = model;
    var m = model || {};
    var c = m.constraints || {};
    var s = m.scaling || {};
    $('mr-fl-modal-title').textContent = model ? 'Edit ' + model.model_id : 'New Virtual Model';
    $('mr-fl-modal-sub').textContent = model
      ? 'Instances already running keep the settings they started with until they are replaced.'
      : 'Nothing is rented until a request for this model arrives.';
    $('mr-fl-modal-error').hidden = true;
    var body = clear($('mr-fl-modal-body'));

    var basics = group('Model');
    var idInput = input('mr-fl-f-id', m.model_id, { mono: true, placeholder: 'acme/chat-v3' });
    idInput.disabled = !!model;
    basics.grid.appendChild(field('Model ID', idInput, 'The name clients put in the "model" field. Anything you like.'));
    var type = el('select', 'mr-fl-select');
    type.id = 'mr-fl-f-type';
    RUNTIMES.forEach(function(r) {
      var o = el('option', null, r[1]);
      o.value = r[0];
      type.appendChild(o);
    });
    type.value = m.runtime || 'vllm';
    basics.grid.appendChild(field('Type', type, 'What serves it on the rented machine.'));
    var source = input('mr-fl-f-source', m.source, { mono: true, placeholder: 'org/repo or https://…' });
    var sourceField = field('Source', source, SOURCE_HELP[type.value], true);
    basics.grid.appendChild(sourceField);
    var docker = textarea('mr-fl-f-dockerfile', m.dockerfile, DOCKERFILE_EXAMPLE);
    var dockerField = field('Dockerfile', docker, 'The relay takes the image from FROM and replays ENV, WORKDIR, RUN, EXPOSE and the start command on the rented machine. Nothing is built, so COPY from a build context and multi-stage builds are not supported.', true);
    basics.grid.appendChild(dockerField);
    body.appendChild(basics.node);
    var so = group('Server options');
    var argsBox = textarea('mr-fl-f-args', argsText(m.args), '', true);
    argsBox.className += ' args';
    so.grid.appendChild(field('Arguments', argsBox, ' ', true));
    if (m.command) {
      var saved = el('div', 'mr-fl-field wide');
      saved.appendChild(el('div', 'mr-fl-label', 'Command as saved'));
      saved.appendChild(el('pre', 'mr-fl-pre', m.command));
      so.grid.appendChild(saved);
    }
    var envText = Object.keys(m.env || {}).map(function(k) { return k + '=' + m.env[k]; }).join('\n');
    so.grid.appendChild(field('Environment', textarea('mr-fl-f-env', envText, 'NAME=value', true), 'One NAME=value per line, set for the server process.', true));
    var filesField = el('div', 'mr-fl-field wide');
    filesField.appendChild(el('div', 'mr-fl-label', 'Files'));
    var filesList = el('div', 'mr-fl-files');
    filesList.id = 'mr-fl-f-files';
    Object.keys(m.files || {}).forEach(function(name) { addFileRow(filesList, name, m.files[name]); });
    filesField.appendChild(filesList);
    var picker = el('input');
    picker.type = 'file';
    picker.multiple = true;
    picker.hidden = true;
    picker.addEventListener('change', function() {
      Array.prototype.forEach.call(picker.files, function(file) {
        var reader = new FileReader();
        reader.onload = function() {
          var name = file.name.replace(/[^A-Za-z0-9._-]/g, '_').replace(/^\.+/, '');
          addFileRow(filesList, name, String(reader.result));
        };
        reader.readAsText(file);
      });
      picker.value = '';
    });
    var fileActions = el('div', 'mr-fl-file-actions');
    fileActions.appendChild(button('+ Add File', null, function() { addFileRow(filesList, '', '').focus(); }));
    fileActions.appendChild(button('Add From Disk…', null, function() { picker.click(); }));
    fileActions.appendChild(picker);
    filesField.appendChild(fileActions);
    var filesHelp = el('div', 'mr-fl-help');
    filesField.appendChild(filesHelp);
    so.grid.appendChild(filesField);
    body.appendChild(so.node);
    function syncType() {
      var o = OPTIONS[type.value] || OPTIONS.dockerfile;
      $('mr-fl-f-source-help').textContent = SOURCE_HELP[type.value] || '';
      dockerField.hidden = type.value !== 'dockerfile';
      $('mr-fl-f-args').placeholder = o.example;
      var help = clear($('mr-fl-f-args-help'));
      if (o.name) {
        help.appendChild(document.createTextNode('Any '));
        var link = el('a', null, o.name + ' option');
        link.href = o.url;
        link.target = '_blank';
        link.rel = 'noopener';
        help.appendChild(link);
        help.appendChild(document.createTextNode(', typed as on a command line; quotes work as in a shell. One the relay sets itself, such as the port or the context length, is left to you when you set it here.'));
      } else {
        help.appendChild(document.createTextNode('Added to the end of the Dockerfile\u2019s start command, typed as on a command line; quotes work as in a shell.'));
      }
      filesHelp.textContent = 'Text files for options that take one, written to ' + FILES_DIR + ' on the machine before the server starts. Point an option at one by its path, as in ' + o.file + ' ' + FILES_DIR + '/NAME';
    }
    type.addEventListener('change', syncType);

    var hw = group('Machine');
    hw.grid.appendChild(field('GPUs', input('mr-fl-f-gpus', c.gpu_count || 1, { type: 'number', min: 1 })));
    hw.grid.appendChild(field('VRAM per GPU (GB)', input('mr-fl-f-vram', c.min_vram_gb === undefined ? 24 : c.min_vram_gb, { type: 'number', min: 0 })));
    hw.grid.appendChild(field('CPU cores', input('mr-fl-f-cpu', c.min_cpu_cores === undefined ? 4 : c.min_cpu_cores, { type: 'number', min: 0 })));
    hw.grid.appendChild(field('RAM (GB)', input('mr-fl-f-ram', c.min_ram_gb === undefined ? 16 : c.min_ram_gb, { type: 'number', min: 0 })));
    hw.grid.appendChild(field('Disk (GB)', input('mr-fl-f-disk', c.disk_gb === undefined ? 80 : c.disk_gb, { type: 'number', min: 1 })));
    hw.grid.appendChild(field('Max price ($/h)', input('mr-fl-f-price', c.max_hourly_usd, { type: 'number', min: 0, step: '0.01', placeholder: 'account limit' })));
    hw.grid.appendChild(field('GPU models', input('mr-fl-f-gpu-models', (c.gpu_models || []).join(', '), { placeholder: 'any — or RTX 4090, A6000' }), 'Leave empty to take any GPU with enough VRAM.', true));
    var cloudChecks = el('div', 'mr-fl-checks');
    CLOUDS.forEach(function(cl) {
      var lab = el('label', 'mr-fl-check');
      var box = el('input');
      box.type = 'checkbox';
      box.value = cl[0];
      box.className = 'mr-fl-f-cloud';
      box.checked = (c.clouds || []).indexOf(cl[0]) >= 0;
      lab.appendChild(box);
      lab.appendChild(document.createTextNode(cl[1]));
      cloudChecks.appendChild(lab);
    });
    var cloudsField = el('div', 'mr-fl-field wide');
    cloudsField.appendChild(el('div', 'mr-fl-label', 'Clouds'));
    cloudsField.appendChild(cloudChecks);
    cloudsField.appendChild(el('div', 'mr-fl-help', 'Tick none to rent from any cloud with a working key.'));
    hw.grid.appendChild(cloudsField);
    var offers = el('div', 'mr-fl-offers');
    offers.id = 'mr-fl-f-offers';
    var preview = button('Preview machines', null, previewOffers);
    var previewWrap = el('div', 'mr-fl-field wide');
    previewWrap.appendChild(preview);
    previewWrap.appendChild(offers);
    hw.grid.appendChild(previewWrap);
    body.appendChild(hw.node);

    var sc = group('Scaling');
    sc.grid.appendChild(field('Min instances', input('mr-fl-f-min', s.min_instances || 0, { type: 'number', min: 0 }), 'Above 0 keeps machines rented with no requests.'));
    sc.grid.appendChild(field('Max instances', input('mr-fl-f-max', s.max_instances === undefined ? 1 : s.max_instances, { type: 'number', min: 1 })));
    sc.grid.appendChild(field('Idle timeout (s)', input('mr-fl-f-idle', s.idle_timeout_secs === undefined ? 600 : s.idle_timeout_secs, { type: 'number', min: 0 }), 'How long a machine with nothing to do is kept.'));
    sc.grid.appendChild(field('Requests per instance', input('mr-fl-f-conc', s.max_concurrency, { type: 'number', min: 1, placeholder: 'default for type' })));
    sc.grid.appendChild(field('Cold-start wait (s)', input('mr-fl-f-cold', s.cold_start_timeout_secs === undefined ? 900 : s.cold_start_timeout_secs, { type: 'number', min: 30 }), 'How long a request waits for a machine to boot.'));
    sc.grid.appendChild(field('Second machine after (s)', input('mr-fl-f-hedge', s.hedge_after_secs === undefined ? 420 : s.hedge_after_secs, { type: 'number', min: 0 }), 'A machine that has not called home by then gets a second rented beside it, on another host. The first to serve is kept. 0 never rents a second.'));
    body.appendChild(sc.node);

    var adv = el('details', 'mr-fl-group');
    adv.appendChild(el('summary', null, 'Advanced'));
    var advGrid = el('div', 'mr-fl-grid');
    advGrid.appendChild(field('Image', input('mr-fl-f-image', m.image, { mono: true, placeholder: 'default for type' }), 'Overrides the container image.'));
    advGrid.appendChild(field('Context length', input('mr-fl-f-ctx', m.context_length, { type: 'number', min: 1, placeholder: 'model default' }), 'Empty: the model default. vLLM then serves as much of it as fits the GPU.'));
    advGrid.appendChild(field('Port', input('mr-fl-f-port', m.port, { type: 'number', min: 1, placeholder: 'default' })));
    advGrid.appendChild(field('Health path', input('mr-fl-f-health', m.health_path, { mono: true, placeholder: 'default' })));
    var listed = m.metadata && Object.keys(m.metadata).length ? JSON.stringify(m.metadata, null, 2) : '';
    advGrid.appendChild(field('Model list fields', textarea('mr-fl-f-meta', listed, '{"reasoning": true, "input_modalities": ["text", "image"]}', true), 'A JSON object of fields for this model\'s entry in /v1/models, for what its server cannot say for itself: that it reasons, that it takes images. Clients such as Pi set themselves up from the list. The context length is listed already. Changing these restarts nothing.', true));
    adv.appendChild(advGrid);
    if (m.image || m.context_length || m.port || m.health_path || listed) adv.open = true;
    body.appendChild(adv);

    var foot = clear($('mr-fl-modal-foot'));
    foot.appendChild(button('Cancel', null, closeModal));
    var save = button(model ? 'Save Changes' : 'Register Model', 'btn btn-sm', saveModel);
    save.id = 'mr-fl-f-save';
    foot.appendChild(save);

    syncType();
    $('mr-fl-backdrop').hidden = false;
    (model ? source : idInput).focus();
  }

  function closeModal() {
    $('mr-fl-backdrop').hidden = true;
    state.editing = null;
  }
  function formError(message) {
    var node = $('mr-fl-modal-error');
    node.textContent = message;
    node.hidden = false;
    node.scrollIntoView({ block: 'nearest' });
  }

  function readConstraints() {
    var constraints = {
      gpu_count: num('mr-fl-f-gpus'), min_vram_gb: num('mr-fl-f-vram'),
      min_cpu_cores: num('mr-fl-f-cpu'), min_ram_gb: num('mr-fl-f-ram'), disk_gb: num('mr-fl-f-disk'),
      gpu_models: $('mr-fl-f-gpu-models').value.split(',').map(function(x) { return x.trim(); }).filter(Boolean),
      clouds: Array.prototype.filter.call(root.querySelectorAll('.mr-fl-f-cloud'), function(b) { return b.checked; })
        .map(function(b) { return b.value; })
    };
    var price = num('mr-fl-f-price');
    if (price !== null) constraints.max_hourly_usd = price;
    Object.keys(constraints).forEach(function(k) {
      if (constraints[k] === null) delete constraints[k];
    });
    return constraints;
  }
  function hasBadNumber(obj) {
    return Object.keys(obj).some(function(k) { return typeof obj[k] === 'number' && isNaN(obj[k]); });
  }

  function readSpec() {
    var prior = state.editing ? specOf(state.editing) : {};
    var runtime = $('mr-fl-f-type').value;
    var spec = {
      model_id: $('mr-fl-f-id').value.trim(),
      runtime: runtime,
      source: $('mr-fl-f-source').value.trim(),
      constraints: readConstraints(),
      scaling: Object.assign({}, prior.scaling || {}, {
        min_instances: num('mr-fl-f-min'), max_instances: num('mr-fl-f-max'),
        idle_timeout_secs: num('mr-fl-f-idle'), cold_start_timeout_secs: num('mr-fl-f-cold'),
        hedge_after_secs: num('mr-fl-f-hedge')
      }),
      enabled: prior.enabled === undefined ? true : prior.enabled
    };
    var conc = num('mr-fl-f-conc');
    if (conc === null) delete spec.scaling.max_concurrency; else spec.scaling.max_concurrency = conc;
    Object.keys(spec.scaling).forEach(function(k) { if (spec.scaling[k] === null) delete spec.scaling[k]; });
    if (runtime === 'dockerfile') spec.dockerfile = $('mr-fl-f-dockerfile').value;
    var image = $('mr-fl-f-image').value.trim();
    if (image) spec.image = image;
    var ctx = num('mr-fl-f-ctx');
    if (ctx !== null) spec.context_length = ctx;
    var port = num('mr-fl-f-port');
    if (port !== null) spec.port = port;
    var health = $('mr-fl-f-health').value.trim();
    if (health) spec.health_path = health;
    var listed = $('mr-fl-f-meta').value.trim();
    if (listed) {
      var fields;
      try { fields = JSON.parse(listed); } catch (e) { throw new Error('The model list fields are not JSON: ' + e.message); }
      if (!fields || typeof fields !== 'object' || Array.isArray(fields)) {
        throw new Error('The model list fields must be a JSON object, such as {"reasoning": true}.');
      }
      if (Object.keys(fields).length) spec.metadata = fields;
    }
    // Sent as typed; the relay splits it into words and says so if a quote
    // is left open.
    var args = $('mr-fl-f-args').value;
    if (args.trim()) spec.args = args;
    var files = readFiles();
    if (Object.keys(files).length) spec.files = files;
    var env = {};
    var badEnv = null;
    $('mr-fl-f-env').value.split('\n').forEach(function(line) {
      line = line.trim();
      if (!line) return;
      var at = line.indexOf('=');
      if (at < 1) { badEnv = line; return; }
      env[line.slice(0, at).trim()] = line.slice(at + 1);
    });
    if (badEnv) throw new Error('"' + badEnv + '" is not NAME=value.');
    if (Object.keys(env).length) spec.env = env;
    if (!spec.model_id) throw new Error('Give the model an ID.');
    if (hasBadNumber(spec.constraints) || hasBadNumber(spec.scaling) || (ctx !== null && isNaN(ctx)) || (port !== null && isNaN(port))) {
      throw new Error('One of the numbers is not a number.');
    }
    return spec;
  }

  async function saveModel() {
    var spec;
    try { spec = readSpec(); } catch (e) { formError(e.message); return; }
    var save = $('mr-fl-f-save');
    save.disabled = true;
    try {
      if (state.editing) await api('PUT', modelPath(spec.model_id), spec);
      else await api('POST', '/virtual-models', spec);
      var verb = state.editing ? 'Saved ' : 'Registered ';
      closeModal();
      showToast(verb + spec.model_id + '.', false);
      refresh(true);
    } catch (e) {
      formError(e.message);
    } finally {
      save.disabled = false;
    }
  }

  async function previewOffers() {
    var box = clear($('mr-fl-f-offers'));
    var constraints = readConstraints();
    if (hasBadNumber(constraints)) { box.appendChild(el('div', 'mr-fl-line err', 'One of the numbers is not a number.')); return; }
    box.appendChild(el('div', 'mr-fl-line muted', 'Asking the clouds…'));
    try {
      var found = await api('POST', '/fleet/offers', constraints);
      clear(box);
      var offers = (found && found.data) || [];
      if (!offers.length) {
        box.appendChild(el('div', 'mr-fl-line warn', 'No cloud has a machine like this right now.'));
      } else {
        var rows = offers.slice(0, 6).map(function(o) {
          return [
            label(CLOUDS, o.cloud),
            (o.gpu_count > 1 ? o.gpu_count + '× ' : '') + o.gpu + ' · ' + o.vram_gb + ' GB',
            [o.region, o.trust].filter(Boolean).join(' · ') || '—',
            rate(o.hourly_usd) + (o.fixed_usd ? ' + ' + money(o.fixed_usd) : '')
          ];
        });
        box.appendChild(table(['Cloud', 'GPU', 'Where', 'Price'], rows, [3]));
        box.appendChild(el('div', 'mr-fl-line muted', 'Cheapest first. The first that can actually be rented is taken.'));
      }
      ((found && found.skipped) || []).forEach(function(skip) {
        box.appendChild(el('div', 'mr-fl-line muted', label(CLOUDS, skip.cloud) + ': ' + skip.reason));
      });
    } catch (e) {
      clear(box).appendChild(el('div', 'mr-fl-line err', e.message));
    }
  }

  // ── GPU clouds ──
  function renderClouds() {
    var container = clear($('mr-fl-clouds'));
    var creds = state.creds || [];
    var working = creds.filter(function(c) { return c.configured && c.enabled && c.provider !== 'huggingface'; }).length;
    $('mr-fl-count-clouds').textContent = working ? String(working) : '';
    var list = el('div', 'mr-fl-list');
    creds.forEach(function(c) {
      var item = el('div', 'mr-fl-item');
      var top = el('div', 'mr-fl-item-top');
      var id = el('div', 'mr-fl-item-id');
      id.appendChild(el('strong', null, c.title));
      if (!c.configured) id.appendChild(el('span', 'badge', 'No key'));
      else if (!c.enabled) id.appendChild(el('span', 'badge badge-warn', 'Disabled'));
      else if (c.last_check && !c.last_check.ok) id.appendChild(el('span', 'badge badge-cancel', 'Key rejected'));
      else if (c.last_check) id.appendChild(el('span', 'badge badge-active', 'Verified'));
      else id.appendChild(el('span', 'badge badge-accent', 'Saved'));
      if (c.key_hint) id.appendChild(el('span', 'mr-fl-mono', c.key_hint));
      top.appendChild(id);
      item.appendChild(top);
      if (c.note) item.appendChild(el('div', 'mr-fl-line muted', c.note));
      if (c.last_check) {
        var check = c.last_check;
        var text = check.message + (check.balance_usd !== undefined && check.balance_usd !== null ? ' · balance ' + money(check.balance_usd) : '') + ' · checked ' + ago(check.checked_at);
        item.appendChild(el('div', 'mr-fl-line ' + (check.ok ? 'muted' : 'err'), text));
      }

      var form = el('div', 'mr-fl-cloud-form');
      var key = input('mr-fl-key-' + c.provider, '', { type: 'password', mono: true, placeholder: c.configured ? 'Replace the stored key' : 'API key' });
      key.setAttribute('aria-label', c.title + ' API key');
      form.appendChild(key);
      var org = null, project = null;
      if (c.provider === 'salad') {
        org = input('mr-fl-org-' + c.provider, c.organization, { placeholder: 'Organization' });
        org.setAttribute('aria-label', 'SaladCloud organization');
        project = input('mr-fl-project-' + c.provider, c.project, { placeholder: 'Project' });
        project.setAttribute('aria-label', 'SaladCloud project');
        form.appendChild(org);
        form.appendChild(project);
      }
      var enabledWrap = el('label', 'mr-fl-check');
      var enabled = el('input');
      enabled.type = 'checkbox';
      enabled.checked = c.configured ? c.enabled : true;
      enabledWrap.appendChild(enabled);
      enabledWrap.appendChild(document.createTextNode('Enabled'));
      form.appendChild(enabledWrap);
      form.appendChild(button('Save', 'btn btn-sm', function() {
        var payload = { enabled: enabled.checked };
        if (key.value.trim()) payload.api_key = key.value.trim();
        if (org) payload.organization = org.value.trim();
        if (project) payload.project = project.value.trim();
        if (!c.configured && !payload.api_key) { showToast('Paste the ' + c.title + ' key first.', true); return; }
        act(function() {
          return api('PUT', '/fleet/credentials/' + c.provider, payload).then(function() {
            return api('POST', '/fleet/credentials/' + c.provider + '/verify').catch(function() {});
          });
        }, 'Saved the ' + c.title + ' key.');
      }));
      if (c.configured) {
        form.appendChild(button('Verify', null, function() {
          act(function() { return api('POST', '/fleet/credentials/' + c.provider + '/verify'); }, null);
        }));
        form.appendChild(button('Remove', 'btn btn-sm btn-danger', function() {
          if (!confirm('Remove the stored ' + c.title + ' key?')) return;
          act(function() { return api('DELETE', '/fleet/credentials/' + c.provider); }, 'Removed the ' + c.title + ' key.');
        }));
      }
      item.appendChild(form);
      list.appendChild(item);
    });
    container.appendChild(list);
    renderLimits();
  }

  function renderLimits() {
    var container = clear($('mr-fl-limits'));
    var s = state.settings;
    if (!s) return;
    var box = el('div', 'mr-fl-limits');
    var grid = el('div', 'mr-fl-grid');
    grid.appendChild(field('Instances at once', input('mr-fl-l-max', s.max_instances, { type: 'number', min: 0 })));
    grid.appendChild(field('Total $/h', input('mr-fl-l-hourly', s.max_hourly_usd, { type: 'number', min: 0, step: '0.01' })));
    grid.appendChild(field('$/h per instance', input('mr-fl-l-each', s.max_instance_hourly_usd, { type: 'number', min: 0, step: '0.01' })));
    grid.appendChild(field('Budget per day ($)', input('mr-fl-l-daily', s.daily_budget_usd, { type: 'number', min: 0, step: '0.01', placeholder: 'no limit' })));
    box.appendChild(grid);
    var foot = el('div', 'mr-fl-limits-foot');
    var onWrap = el('label', 'mr-fl-check');
    var on = el('input');
    on.type = 'checkbox';
    on.checked = !!s.enabled;
    onWrap.appendChild(on);
    onWrap.appendChild(document.createTextNode('Rent machines for virtual models'));
    foot.appendChild(onWrap);
    foot.appendChild(button('Save Limits', 'btn btn-sm', function() {
      var next = {
        enabled: on.checked, max_instances: num('mr-fl-l-max'), max_hourly_usd: num('mr-fl-l-hourly'),
        max_instance_hourly_usd: num('mr-fl-l-each')
      };
      var daily = num('mr-fl-l-daily');
      if (daily !== null) next.daily_budget_usd = daily;
      if (hasBadNumber(next) || next.max_instances === null || next.max_hourly_usd === null || next.max_instance_hourly_usd === null) {
        showToast('Fill in the three limits with numbers.', true);
        return;
      }
      if (!on.checked && s.enabled && !confirm('Turn renting off? Every machine rented for this account is ended and requests for its virtual models are refused.')) return;
      act(function() { return api('PUT', '/fleet/settings', next); }, 'Saved the spending limits.');
    }));
    box.appendChild(foot);
    box.appendChild(el('div', 'mr-fl-help', 'Unticking the box is the off switch: nothing new is rented and what is running is given back.'));
    container.appendChild(box);
  }

  // ── Fleet and spend ──
  function table(headers, rows, numericCols) {
    var wrap = el('div', 'mr-fl-table-wrap');
    var t = el('table', 'mr-fl-table');
    var head = el('tr');
    headers.forEach(function(h, i) {
      var th = el('th', (numericCols || []).indexOf(i) >= 0 ? 'num' : null, h);
      th.scope = 'col';
      head.appendChild(th);
    });
    var thead = el('thead');
    thead.appendChild(head);
    t.appendChild(thead);
    var tbody = el('tbody');
    rows.forEach(function(cells) {
      var tr = el('tr');
      cells.forEach(function(cell, i) {
        var td = el('td', (numericCols || []).indexOf(i) >= 0 ? 'num' : null);
        if (cell instanceof Node) td.appendChild(cell); else td.textContent = cell === null || cell === undefined ? '—' : String(cell);
        tr.appendChild(td);
      });
      tbody.appendChild(tr);
    });
    t.appendChild(tbody);
    wrap.appendChild(t);
    return wrap;
  }
  function cell(main, sub) {
    var frag = document.createDocumentFragment();
    frag.appendChild(el('strong', null, main));
    if (sub) frag.appendChild(el('span', 'mr-fl-cell-sub', sub));
    return frag;
  }
  function gpuText(i) {
    if (!i.gpu) return 'not rented yet';
    return (i.gpu_count > 1 ? i.gpu_count + '× ' : '') + i.gpu + (i.vram_gb ? ' · ' + i.vram_gb + ' GB' : '');
  }

  function renderKpis() {
    var box = clear($('mr-fl-kpis'));
    var s = state.spend;
    if (!s) return;
    $('mr-fl-count-fleet').textContent = s.active_instances ? String(s.active_instances) : '';
    [
      ['Rented now', String(s.active_instances), s.active_instances === 1 ? 'instance' : 'instances'],
      ['Burning', rate(s.current_hourly_usd), 'right now'],
      ['Today', money(s.today_usd), 'since midnight UTC'],
      ['7 days', money(s.last_7d_usd), ''],
      ['30 days', money(s.last_30d_usd), ''],
      ['All time', money(s.total_usd), s.total_launches + ' launches' + (s.failed_launches ? ', ' + s.failed_launches + ' failed' : '')]
    ].forEach(function(k) {
      var tile = el('div', 'mr-fl-kpi');
      tile.appendChild(el('div', 'mr-fl-kpi-label', k[0]));
      tile.appendChild(el('div', 'mr-fl-kpi-val', k[1]));
      if (k[2]) tile.appendChild(el('div', 'mr-fl-kpi-sub', k[2]));
      box.appendChild(tile);
    });
  }

  function instanceDetail(i) {
    var wrap = el('div');
    var dl = el('dl');
    [
      ['Instance', i.id], ['Name', i.name], ['Cloud ID', i.cloud_instance_id], ['Region', i.region],
      ['Worker', i.worker_id], ['Requested', clock(i.created_at)], ['Ready', i.ready_at ? clock(i.ready_at) : null],
      ['Ended', i.ended_at ? clock(i.ended_at) + (i.end_reason ? ' — ' + i.end_reason : '') : null]
    ].forEach(function(row) {
      if (!row[1]) return;
      dl.appendChild(el('dt', null, row[0]));
      dl.appendChild(el('dd', null, row[1]));
    });
    wrap.appendChild(dl);
    if (i.log_tail) wrap.appendChild(el('pre', 'mr-fl-log', i.log_tail));
    return wrap;
  }

  function instanceTable(list, live) {
    var wrap = el('div', 'mr-fl-table-wrap');
    var t = el('table', 'mr-fl-table');
    var head = el('tr');
    var headers = live
      ? ['Model', 'Machine', 'State', 'Up', 'Rate', 'Cost', '']
      : ['Model', 'Machine', 'Ended', 'Ran', 'Rate', 'Cost', ''];
    headers.forEach(function(h, idx) {
      var th = el('th', idx >= 3 && idx <= 5 ? 'num' : null, h);
      th.scope = 'col';
      head.appendChild(th);
    });
    var thead = el('thead');
    thead.appendChild(head);
    t.appendChild(thead);
    var tbody = el('tbody');
    list.forEach(function(i) {
      var tr = el('tr');
      var model = el('td');
      model.appendChild(cell(i.model_id, label(RUNTIMES, i.runtime)));
      tr.appendChild(model);
      var machine = el('td');
      machine.appendChild(cell(i.cloud ? label(CLOUDS, i.cloud) : '—', gpuText(i)));
      tr.appendChild(machine);
      var st = el('td');
      if (live) {
        st.appendChild(el('span', INSTANCE_BADGE[i.state] || 'badge', i.state));
        var sub = [i.phase, i.detail].filter(Boolean).join(': ');
        if (i.state === 'ready') sub = i.in_flight + ' in flight' + (i.outdated ? ' · the model as it was, until its replacement serves' : '');
        if (sub) st.appendChild(el('span', 'mr-fl-cell-sub', sub));
      } else {
        st.appendChild(el('span', i.failed ? 'badge badge-cancel' : 'badge', i.failed ? 'Failed' : 'Ended'));
        st.appendChild(el('span', 'mr-fl-cell-sub', clock(i.ended_at) + (i.end_reason ? ' · ' + i.end_reason : '')));
      }
      tr.appendChild(st);
      var start = i.rented_at || i.created_at;
      tr.appendChild(el('td', 'num', duration((i.ended_at || nowSecs()) - start)));
      tr.appendChild(el('td', 'num', rate(i.hourly_usd)));
      tr.appendChild(el('td', 'num', money(i.cost_usd)));
      var actions = el('td', 'num');
      var open = state.openInstance === i.id;
      var more = el('button', 'mr-fl-linkbtn', open ? 'Hide' : 'Details');
      more.type = 'button';
      more.setAttribute('aria-expanded', open ? 'true' : 'false');
      more.addEventListener('click', function() {
        state.openInstance = open ? null : i.id;
        renderFleet();
      });
      actions.appendChild(more);
      if (live && i.state !== 'terminating') {
        actions.appendChild(document.createTextNode(' · '));
        var end = el('button', 'mr-fl-linkbtn', 'End');
        end.type = 'button';
        end.style.color = 'var(--danger-fg)';
        end.addEventListener('click', function() {
          if (!confirm('End this ' + i.model_id + ' instance now? Requests it is serving are sent elsewhere or fail.')) return;
          act(function() { return api('DELETE', '/fleet/instances/' + encodeURIComponent(i.id)); }, 'Ending the instance.');
        });
        actions.appendChild(end);
      }
      tr.appendChild(actions);
      tbody.appendChild(tr);
      if (open) {
        var detail = el('tr', 'mr-fl-detail');
        var td = el('td');
        td.colSpan = headers.length;
        td.appendChild(instanceDetail(i));
        detail.appendChild(td);
        tbody.appendChild(detail);
      }
    });
    t.appendChild(tbody);
    wrap.appendChild(t);
    return wrap;
  }

  var tip = $('mr-fl-tip');
  function showTip(target, value, lines) {
    clear(tip);
    tip.appendChild(el('strong', null, value));
    lines.forEach(function(line) { tip.appendChild(el('div', null, line)); });
    tip.hidden = false;
    var box = target.getBoundingClientRect();
    var mine = tip.getBoundingClientRect();
    var left = Math.min(Math.max(8, box.left + box.width / 2 - mine.width / 2), window.innerWidth - mine.width - 8);
    var top = box.top - mine.height - 8;
    if (top < 8) top = box.bottom + 8;
    tip.style.left = left + 'px';
    tip.style.top = top + 'px';
  }
  function hideTip() { tip.hidden = true; }

  function barList(title, buckets, names) {
    var card = el('div', 'mr-fl-card');
    card.appendChild(el('div', 'mr-fl-card-title', title));
    var rows = (buckets || []).filter(function(b) { return b.usd > 0 || b.launches > 0; })
      .sort(function(a, b) { return b.usd - a.usd; }).slice(0, 8);
    if (!rows.length) { card.appendChild(el('div', 'mr-fl-line muted', 'Nothing spent yet.')); return card; }
    var max = Math.max.apply(null, rows.map(function(b) { return b.usd; })) || 1;
    var bars = el('div', 'mr-fl-bars');
    rows.forEach(function(b) {
      var name = names ? label(names, b.key) : b.key;
      var row = el('div', 'mr-fl-bar-row');
      row.tabIndex = 0;
      var detail = [b.launches + (b.launches === 1 ? ' launch' : ' launches'), b.instance_hours.toFixed(1) + ' instance-hours'];
      row.setAttribute('role', 'img');
      row.setAttribute('aria-label', name + ': ' + money(b.usd) + ', ' + detail.join(', '));
      var lab = el('div', 'mr-fl-bar-label', name);
      lab.title = name;
      row.appendChild(lab);
      var track = el('div', 'mr-fl-bar-track');
      var bar = el('div', 'mr-fl-bar');
      // Room is kept for the number that sits at the bar's tip.
      bar.style.width = 'calc((100% - 64px) * ' + (b.usd / max).toFixed(4) + ')';
      track.appendChild(bar);
      track.appendChild(el('span', 'mr-fl-bar-val', money(b.usd)));
      row.appendChild(track);
      function show() { showTip(bar, money(b.usd), [name].concat(detail)); }
      row.addEventListener('pointerenter', show);
      row.addEventListener('focus', show);
      row.addEventListener('pointerleave', hideTip);
      row.addEventListener('blur', hideTip);
      bars.appendChild(row);
    });
    card.appendChild(bars);
    return card;
  }

  function dailyFigure(days) {
    var card = el('div', 'mr-fl-card wide');
    card.appendChild(el('div', 'mr-fl-card-title', 'Spend per day, last ' + days.length + ' days'));
    var max = Math.max.apply(null, days.map(function(d) { return d.usd; }));
    if (!(max > 0)) { card.appendChild(el('div', 'mr-fl-line muted', 'Nothing spent in this period.')); return card; }
    var cols = el('div', 'mr-fl-cols');
    var axis = el('div', 'mr-fl-col-axis');
    var peak = days.reduce(function(best, d, i) { return d.usd > days[best].usd ? i : best; }, 0);
    days.forEach(function(d, i) {
      var col = el('div', 'mr-fl-col');
      col.tabIndex = 0;
      col.setAttribute('role', 'img');
      var when = new Date(d.key + 'T00:00:00Z').toLocaleDateString(undefined, { month: 'short', day: 'numeric', timeZone: 'UTC' });
      var detail = [d.launches + (d.launches === 1 ? ' launch' : ' launches'), d.instance_hours.toFixed(1) + ' instance-hours'];
      col.setAttribute('aria-label', when + ': ' + money(d.usd) + ', ' + detail.join(', '));
      var pct = (d.usd / max) * 100;
      var mark = el('div', 'mr-fl-col-mark');
      mark.style.height = (d.usd > 0 ? Math.max(pct, 1.5) : 0) + '%';
      // Only the peak and the latest day carry a number; the rest are a hover away.
      if (d.usd > 0 && (i === peak || i === days.length - 1)) {
        var cap = el('span', 'mr-fl-col-cap', money(d.usd));
        cap.style.bottom = 'calc(' + Math.max(pct, 1.5) + '% + 3px)';
        col.appendChild(cap);
      }
      col.appendChild(mark);
      function show() { showTip(mark.offsetHeight ? mark : col, money(d.usd), [when].concat(detail)); }
      col.addEventListener('pointerenter', show);
      col.addEventListener('focus', show);
      col.addEventListener('pointerleave', hideTip);
      col.addEventListener('blur', hideTip);
      cols.appendChild(col);
      axis.appendChild(el('span', null, i % 2 === (days.length - 1) % 2 ? String(Number(d.key.slice(8))) : ''));
    });
    card.appendChild(cols);
    card.appendChild(axis);
    card.appendChild(el('p', 'mr-fl-figure-note', 'Days are UTC. Cost is each instance’s hourly price for the time it was rented, plus any fixed fee; the cloud’s own bill is the final word.'));
    var view = el('details', 'mr-fl-tableview');
    view.appendChild(el('summary', null, 'Show as a table'));
    view.appendChild(table(['Day', 'Spend', 'Launches', 'Instance-hours'], days.slice().reverse().map(function(d) {
      return [d.key, money(d.usd), d.launches, d.instance_hours.toFixed(1)];
    }), [1, 2, 3]));
    card.appendChild(view);
    return card;
  }

  function renderFleet() {
    renderKpis();
    hideTip();
    var all = state.instances || [];
    var live = all.filter(function(i) { return i.state !== 'terminated'; });
    var ended = all.filter(function(i) { return i.state === 'terminated'; })
      .sort(function(a, b) { return (b.ended_at || 0) - (a.ended_at || 0); });
    var liveBox = clear($('mr-fl-live'));
    if (live.length) liveBox.appendChild(instanceTable(live, true));
    else liveBox.appendChild(el('div', 'mr-fl-empty', 'Nothing is rented right now, so nothing is being spent.'));
    var historyBox = clear($('mr-fl-history'));
    var SHORT = 8;
    if (ended.length) {
      historyBox.appendChild(instanceTable(state.allHistory ? ended : ended.slice(0, SHORT), false));
      if (ended.length > SHORT) {
        var more = el('div', 'mr-fl-more');
        var toggle = el('button', 'mr-fl-linkbtn', state.allHistory ? 'Show fewer' : 'Show all ' + ended.length);
        toggle.type = 'button';
        toggle.addEventListener('click', function() { state.allHistory = !state.allHistory; renderFleet(); });
        more.appendChild(toggle);
        historyBox.appendChild(more);
      }
    } else {
      historyBox.appendChild(el('div', 'mr-fl-empty', 'No instance has been launched yet.'));
    }

    var spendBox = clear($('mr-fl-spend'));
    if (state.spend) {
      var grid = el('div', 'mr-fl-spend');
      grid.appendChild(dailyFigure(state.spend.daily || []));
      grid.appendChild(barList('By cloud', state.spend.by_cloud, CLOUDS));
      grid.appendChild(barList('By model', state.spend.by_model, null));
      spendBox.appendChild(grid);
    }

    var eventsBox = clear($('mr-fl-events'));
    var events = (state.events || []).slice().sort(function(a, b) { return b.id - a.id; }).slice(0, 80);
    if (!events.length) {
      eventsBox.appendChild(el('div', 'mr-fl-empty', 'Nothing has happened yet.'));
    } else {
      var listEl = el('div', 'mr-fl-events');
      events.forEach(function(ev) {
        var row = el('div', 'mr-fl-event');
        var t = el('time', null, clock(ev.at));
        t.dateTime = new Date(ev.at * 1000).toISOString();
        row.appendChild(t);
        var named = ev.model_id && ev.message.indexOf(ev.model_id) < 0;
        row.appendChild(el('span', null, (named ? ev.model_id + ' — ' : '') + ev.message));
        listEl.appendChild(row);
      });
      eventsBox.appendChild(listEl);
    }
  }

  // ── Loading ──
  async function loadModels() {
    var got = await api('GET', '/virtual-models');
    state.models = (got && got.data) || [];
    state.health = (got && got.fleet) || null;
    renderBanner();
    renderModels();
  }
  async function loadClouds() {
    var got = await Promise.all([api('GET', '/fleet/credentials'), api('GET', '/fleet/settings')]);
    state.creds = (got[0] && got[0].data) || [];
    state.settings = got[1];
    state.cloudsLoaded = true;
    renderClouds();
  }
  async function loadFleet() {
    var got = await Promise.all([
      api('GET', '/fleet/instances?include_ended=true&limit=300'),
      api('GET', '/fleet/spend'),
      api('GET', '/fleet/events?limit=120')
    ]);
    state.instances = (got[0] && got[0].data) || [];
    state.spend = got[1];
    state.events = (got[2] && got[2].data) || [];
    renderFleet();
  }

  function viewBox() {
    return state.seg === 'models' ? $('mr-fl-models') : state.seg === 'clouds' ? $('mr-fl-clouds') : $('mr-fl-live');
  }
  async function refresh(force) {
    if (state.busy || root.offsetParent === null) return;
    if (!force && (document.hidden || !$('mr-fl-backdrop').hidden)) return;
    state.busy = true;
    try {
      if (state.seg === 'models') await loadModels();
      // The key forms are not redrawn under someone typing in them.
      else if (state.seg === 'clouds') { if (force || !state.cloudsLoaded) await loadClouds(); }
      else await loadFleet();
    } catch (e) {
      var blank = state.seg === 'models' ? !state.models : state.seg === 'clouds' ? !state.creds : !state.instances;
      if (blank || e.status === 401 || e.status === 403) gate(viewBox(), e);
    } finally {
      state.busy = false;
    }
  }

  Array.prototype.forEach.call(root.querySelectorAll('.mr-fl-seg'), function(b) {
    b.addEventListener('click', function() { activate(b.dataset.seg); });
  });
  $('mr-fl-new-model').addEventListener('click', function() { openModelForm(null); });
  $('mr-fl-modal-close').addEventListener('click', closeModal);
  $('mr-fl-backdrop').addEventListener('mousedown', function(e) { if (e.target === this) closeModal(); });
  document.addEventListener('keydown', function(e) {
    if (e.key === 'Escape' && !$('mr-fl-backdrop').hidden) closeModal();
  });
  window.addEventListener('scroll', hideTip, true);

  window.__mrPollFleet = function() { return refresh(false); };
  refresh(true);
  setInterval(function() { refresh(false); }, POLL_MS);
  // A panel inside a hidden tab loads when its tab is first shown.
  if (typeof IntersectionObserver === 'function') {
    new IntersectionObserver(function(entries) {
      if (entries.some(function(e) { return e.isIntersecting; })) refresh(false);
    }).observe(root);
  }
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> FleetPanelConfig {
        FleetPanelConfig {
            api_base: "/dashboard/fleet".to_string(),
            csrf_token: Some("tok</script><script>alert(1)".to_string()),
        }
    }

    #[test]
    fn the_panel_carries_its_three_views_and_its_config() {
        let panel = render_fleet_panel(&config());
        for needle in [
            "Virtual Models",
            "GPU Clouds",
            "Fleet &amp; Spend",
            "mr-fl-models",
            "mr-fl-clouds",
            "mr-fl-kpis",
        ] {
            assert!(panel.html.contains(needle), "missing {needle}");
        }
        assert!(panel.js.contains(r#""apiBase":"/dashboard/fleet""#));
        assert!(!panel.js.contains("allScopes"));
        // One account, and never a choice of which: a signed-in user sees
        // their own.
        for gone in [
            "scope=all",
            "account_id=",
            "/accounts",
            "<select id=\"mr-fl-account\"",
        ] {
            assert!(
                !FLEET_JS.contains(gone) && !FLEET_HTML.contains(gone),
                "{gone}"
            );
        }
        assert!(panel.css.contains(".mr-fl-surface"));
    }

    #[test]
    fn the_panel_asks_only_its_api_base_with_the_session_cookie() {
        assert!(FLEET_JS.contains("credentials: 'same-origin'"));
        assert!(FLEET_JS.contains("headers['X-CSRF-Token'] = cfg.csrfToken"));
        // Nothing a person types into the page is a credential, and the
        // relay is never called directly.
        for gone in ["localStorage", "Authorization", "Bearer", "/admin"] {
            assert!(!FLEET_JS.contains(gone), "{gone}");
        }
    }

    #[test]
    fn config_cannot_close_the_script_element() {
        let panel = render_fleet_panel(&config());
        let config_script = panel.js.split("</script>").next().expect("first script");
        assert!(config_script.contains(r"tok<\/script>"));
        assert_eq!(panel.js.matches("</script>").count(), 2);
    }

    #[test]
    fn every_runtime_and_cloud_is_offered() {
        for needle in [
            "'vllm'",
            "'sglang'",
            "'llama_cpp'",
            "'dockerfile'",
            "'runpod'",
            "'vast'",
            "'lium'",
            "'salad'",
            "'clore'",
        ] {
            assert!(FLEET_JS.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn server_text_is_never_written_as_markup() {
        assert!(!FLEET_JS.contains("innerHTML"));
        assert!(!FLEET_JS.contains("insertAdjacentHTML"));
        assert!(!FLEET_JS.contains("document.write"));
    }
}
