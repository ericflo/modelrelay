//! The dashboard's pages, as markup.
//!
//! Each section of the dashboard is a page with an address of its own; the
//! app shell in `modelrelay-web` puts the navigation around them. What is
//! here is what each page starts with. The parts that change while the page
//! is open are drawn by the scripts, from what the relay says.

use std::fmt::Write;

use modelrelay_protocol::admin_api::ApiKeyMetadata;
use modelrelay_web::templates::{AppView, FleetPanelAssets};

use super::{ApiKeyRow, SubscriptionRow, html_escape, percent_encode_query_value};

/// The account's subscription, on a site that sells them.
pub(super) struct BillingView<'a> {
    pub sub: Option<&'a SubscriptionRow>,
    pub has_stripe_customer: bool,
}

/// Everything the dashboard shows. It is the same for every account: what
/// differs is what the account holds, and that an administrator's also has
/// the accounts.
pub(super) struct DashboardView<'a> {
    pub relay_url: &'a str,
    /// Whether the account may hold keys and use the relay.
    pub entitled: bool,
    pub keys: &'a [ApiKeyRow],
    /// Keys the relay has for the account that were not made here.
    pub other_keys: &'a [ApiKeyMetadata],
    /// `None` where nothing is charged.
    pub billing: Option<BillingView<'a>>,
    pub csrf_field: &'a str,
    /// The routing controls, for an account that may use the relay.
    pub routing_panel_html: &'a str,
    /// The fleet pages, for an account that may use the relay.
    pub fleet: Option<&'a FleetPanelAssets>,
    pub password_card_html: &'a str,
    /// The accounts, for an administrator.
    pub accounts_panel_html: Option<&'a str>,
}

/// The sections the account has, in the order the navigation lists them,
/// each with its page.
pub(super) fn dashboard_views(view: &DashboardView<'_>) -> Vec<(AppView, String)> {
    let mut views = vec![(AppView::Overview, overview_page(view))];
    if let Some(fleet) = view.fleet {
        views.push((AppView::Models, models_page(view, fleet)));
        views.push((AppView::Machines, machines_page(fleet)));
        views.push((AppView::Spend, spend_page(fleet)));
    }
    views.push((AppView::Keys, keys_page(view)));
    if let Some(fleet) = view.fleet {
        views.push((AppView::Clouds, clouds_page(fleet)));
    }
    views.push((AppView::Settings, settings_page(view)));
    if let Some(accounts) = view.accounts_panel_html {
        views.push((AppView::Accounts, accounts_page(accounts)));
    }
    views
}

fn page_head(title: &str, sub: &str, actions: &str) -> String {
    let sub = if sub.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="page-sub">{sub}</p>"#)
    };
    let actions = if actions.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="page-actions">{actions}</div>"#)
    };
    format!(
        r#"<header class="page-head"><div class="page-head-text"><h1 class="page-title">{title}</h1>{sub}</div>{actions}</header>"#
    )
}

const CONNECT_MACHINE: &str =
    r#"<a href="/setup" class="btn btn-sm btn-secondary">Connect a machine</a>"#;

fn status_badge(status: &str) -> &'static str {
    match status {
        "active" => "<span class=\"badge badge-active\">Active</span>",
        "past_due" => "<span class=\"badge badge-warn\">Past Due</span>",
        "canceled" => "<span class=\"badge badge-cancel\">Canceled</span>",
        "incomplete" => "<span class=\"badge\">Incomplete</span>",
        _ => "<span class=\"badge\">Unknown</span>",
    }
}

fn mask_key(raw: &str) -> String {
    if raw.len() <= 14 {
        return "••••••••••••".to_string();
    }
    let prefix = &raw[..10];
    let suffix = &raw[raw.len() - 4..];
    format!("{prefix}••••••••{suffix}")
}

fn mask_key_short(raw: &str) -> String {
    if raw.len() <= 14 {
        return "••••••".to_string();
    }
    let prefix = &raw[..10];
    let suffix = &raw[raw.len() - 4..];
    format!("{prefix}••{suffix}")
}

// ── Overview ────────────────────────────────────────────────────────────────

fn overview_page(view: &DashboardView<'_>) -> String {
    let mut out = page_head("Overview", "", CONNECT_MACHINE);
    out.push_str(
        r#"<div class="fleet-strip">
            <div class="fleet-cell">
              <div class="fleet-cell-left">
                <span class="fleet-label">Machines</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-workers">&mdash;</span>
                  <span class="fleet-meta" id="kpi-workers-sub">checking</span>
                </div>
              </div>
            </div>
            <div class="fleet-cell fleet-cell--meter">
              <div class="fleet-cell-left">
                <span class="fleet-label">GPU Slots</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-slots">&mdash;</span>
                  <span class="fleet-meta" id="kpi-slots-sub">loading</span>
                </div>
              </div>
              <div class="fleet-meter" aria-hidden="true"><span class="fleet-meter-fill" id="kpi-slots-fill"></span></div>
            </div>
            <div class="fleet-cell">
              <div class="fleet-cell-left">
                <span class="fleet-label">Queue</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-queue">&mdash;</span>
                </div>
              </div>
              <span class="fleet-pill" id="kpi-queue-tag">Checking</span>
            </div>
            <div class="fleet-cell">
              <div class="fleet-cell-left">
                <span class="fleet-label">Live Models</span>
                <div class="fleet-val-row">
                  <span class="fleet-val" id="kpi-models">&mdash;</span>
                  <span class="fleet-meta" id="kpi-models-sub">discovering</span>
                </div>
              </div>
            </div>
          </div>

          <div class="panel">
            <div class="panel-head">
              <h2 class="panel-title">Connected machines <span class="count" id="dash-machines-count"></span></h2>
              <a href="/dashboard/machines" class="panel-link">All machines &rarr;</a>
            </div>
            <div class="panel-body">
              <div id="dash-machines" class="js-machines">
                <div class="skel w70"></div>
                <div class="skel w45"></div>
              </div>
            </div>
          </div>"#,
    );
    if !view.entitled {
        out.push_str(
            "<div class=\"panel\"><div class=\"empty\">\
               <div class=\"empty-title\">Start routing inference requests</div>\
               <p>Subscribe for a hosted relay key to connect unlimited GPU workers, or self-host ModelRelay for free.</p>\
               <div class=\"empty-actions\">\
                 <a href=\"/pricing\" class=\"btn btn-sm\">View pricing</a>\
                 <a href=\"/docs/self-hosting\" class=\"btn btn-sm btn-secondary\">Self-hosting guide</a>\
               </div>\
             </div></div>",
        );
    }
    out
}

// ── Models, machines, spend, GPU clouds ─────────────────────────────────────

fn models_page(view: &DashboardView<'_>, fleet: &FleetPanelAssets) -> String {
    let mut out = page_head(
        "Models",
        "Everything your API keys can call: models on your own machines, and virtual models the relay rents a GPU for when a request arrives.",
        "",
    );
    out.push_str(&fleet.models);
    out.push_str(view.routing_panel_html);
    out
}

fn machines_page(fleet: &FleetPanelAssets) -> String {
    let mut out = page_head(
        "Machines",
        "The machines of your own that are connected, and the ones rented for virtual models.",
        CONNECT_MACHINE,
    );
    out.push_str(
        r#"<div class="panel">
            <div class="panel-head">
              <h2 class="panel-title">Connected now <span class="count" id="dash-machines-all-count"></span></h2>
            </div>
            <div class="panel-body">
              <div id="dash-machines-all" class="js-machines">
                <div class="skel w70"></div>
                <div class="skel w45"></div>
              </div>
            </div>
          </div>"#,
    );
    out.push_str(&fleet.machines);
    out
}

fn spend_page(fleet: &FleetPanelAssets) -> String {
    let mut out = page_head(
        "Spend",
        "What the machines rented for virtual models cost, and the limits on it.",
        "",
    );
    out.push_str(&fleet.spend);
    out
}

fn clouds_page(fleet: &FleetPanelAssets) -> String {
    let mut out = page_head(
        "GPU Clouds",
        "The keys virtual models rent machines with. They are stored on the relay and never shown again; the relay takes the cheapest machine that fits, across every cloud with a working key.",
        "",
    );
    out.push_str(&fleet.clouds);
    out
}

// ── API keys ────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_lines)]
fn keys_page(view: &DashboardView<'_>) -> String {
    let csrf_field = view.csrf_field;
    let key_count = view.keys.len() + view.other_keys.len();
    let first_key = view.keys.first().map(|k| k.raw_key.as_str());

    let mut out = page_head(
        "API Keys",
        "One kind of key does both jobs: it connects your machines to the relay, and it authenticates the clients that call your models.",
        "",
    );

    let generate_form = if view.entitled {
        format!(
            r#"<form method="POST" action="/dashboard/keys/generate" class="key-make-form">
              {csrf_field}
              <input type="text" class="input" name="name" maxlength="64" placeholder="Name, such as laptop" aria-label="Name for the new key">
              <button type="submit" class="btn btn-sm">Create key</button>
            </form>"#
        )
    } else {
        String::new()
    };
    let _ = write!(
        out,
        r#"<div class="panel">
          <div class="panel-head">
            <h2 class="panel-title">Keys <span class="count" id="dash-key-count">{key_count}</span></h2>
            {generate_form}
          </div>"#
    );

    if key_count == 0 {
        if view.entitled {
            out.push_str(
                "<div class=\"empty\">\
                   <div class=\"empty-title\">No active API keys</div>\
                   <p>Create a key to connect a machine or to call a model.</p>\
                 </div>",
            );
        } else {
            out.push_str(
                "<div class=\"empty\">\
                   <div class=\"empty-title\">Get Your API Key</div>\
                   <p>An active subscription is required for hosted API key access.</p>\
                   <div class=\"empty-actions\"><a href=\"/pricing\" class=\"btn btn-sm\">View pricing</a></div>\
                 </div>",
            );
        }
    }
    if key_count > 0 {
        out.push_str(r#"<div class="rows key-rows">"#);
    }
    for (idx, key) in view.keys.iter().enumerate() {
        let name_escaped = html_escape(&key.name);
        let key_escaped = html_escape(&key.raw_key);
        let masked = html_escape(&mask_key(&key.raw_key));
        let created = key.created_at.format("%b %d, %Y").to_string();
        let _ = write!(
            out,
            r#"<div class="row key-row">
              <div class="row-main key-row-name">
                <span class="row-title">{name_escaped}</span>
                <span class="row-sub">Created {created}</span>
              </div>
              <code class="key-token" id="dash-key-{idx}" data-masked="{masked}" data-full="{key_escaped}" data-revealed="false">{masked}</code>
              <div class="row-side key-row-actions">
                <button type="button" class="btn btn-sm btn-ghost" data-toggle-key="dash-key-{idx}" aria-label="Reveal the key {name_escaped}">Reveal</button>
                <button type="button" class="btn btn-sm btn-secondary" data-copy-text="{key_escaped}" aria-label="Copy the key {name_escaped}">Copy</button>
                <form method="POST" action="/dashboard/keys/{id}/revoke"
                  data-confirm="Machines and clients using {name_escaped} stop working at once. This cannot be undone."
                  data-confirm-title="Revoke this key?" data-confirm-label="Revoke key">
                  {csrf_field}
                  <button type="submit" class="btn btn-sm btn-quiet-danger" aria-label="Revoke the key {name_escaped}">Revoke</button>
                </form>
              </div>
            </div>"#,
            id = key.id,
        );
    }
    for key in view.other_keys {
        let name_escaped = html_escape(&key.name);
        let created = i64::try_from(key.created_at)
            .ok()
            .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
            .map_or_else(String::new, |at| at.format("%b %d, %Y").to_string());
        let prefix_escaped = html_escape(&key.prefix);
        let id_escaped = html_escape(&percent_encode_query_value(&key.id));
        let _ = write!(
            out,
            r#"<div class="row key-row">
              <div class="row-main key-row-name">
                <span class="row-title">{name_escaped} <span class="tag" title="This key works for the account but was not made on this page, so the key itself is not kept here.">Made elsewhere</span></span>
                <span class="row-sub">Created {created}</span>
              </div>
              <code class="key-token">{prefix_escaped}&hellip;</code>
              <div class="row-side key-row-actions">
                <form method="POST" action="/dashboard/keys/relay/{id_escaped}/revoke"
                  data-confirm="Machines and clients using {name_escaped} stop working at once. This cannot be undone."
                  data-confirm-title="Revoke this key?" data-confirm-label="Revoke key">
                  {csrf_field}
                  <button type="submit" class="btn btn-sm btn-quiet-danger" aria-label="Revoke the key {name_escaped}">Revoke</button>
                </form>
              </div>
            </div>"#
        );
    }
    if key_count > 0 {
        out.push_str("</div>");
    }
    if !view.other_keys.is_empty() {
        out.push_str(
            "<div class=\"panel-foot\">A key marked &ldquo;Made elsewhere&rdquo; works for this account but was not made on this page, \
             so only the start of it is known here. A relay that was running before it had accounts hands its keys to the first account.</div>",
        );
    }
    out.push_str("</div>");

    out.push_str(&render_quick_connect_panel(view.relay_url, first_key));
    out
}

#[allow(clippy::too_many_lines)]
fn render_quick_connect_panel(relay_url: &str, first_key: Option<&str>) -> String {
    let relay_clean = relay_url.trim_end_matches('/');
    let relay_escaped = html_escape(relay_clean);
    let site_url = "https://modelrelay.io";

    // What is shown has the key masked; what is copied has it whole.
    let shown_key = first_key.map(mask_key_short);
    let snippets = |key: &str, env: bool| {
        let (curl_key, py_key, py_import) = if env {
            (
                "$MODELRELAY_API_KEY".to_string(),
                "os.environ[\"MODELRELAY_API_KEY\"]".to_string(),
                "from openai import OpenAI\nimport os\n",
            )
        } else {
            (
                key.to_string(),
                format!("\"{key}\""),
                "from openai import OpenAI\n",
            )
        };
        let claude_key = if env {
            "\"$MODELRELAY_API_KEY\"".to_string()
        } else {
            key.to_string()
        };
        (
            html_escape(&format!(
                "curl {relay_clean}/v1/models \\\n  -H \"Authorization: Bearer {curl_key}\""
            )),
            html_escape(&format!(
                "{py_import}\nclient = OpenAI(\n    base_url=\"{relay_clean}/v1\",\n    api_key={py_key},\n)\n\nmodels = client.models.list()\nprint([m.id for m in models.data])"
            )),
            html_escape(&format!(
                "ANTHROPIC_BASE_URL={relay_clean} \\\n  ANTHROPIC_AUTH_TOKEN={claude_key} \\\n  claude"
            )),
        )
    };
    let (shown, copied) = match (first_key, &shown_key) {
        (Some(key), Some(masked)) => (snippets(masked, false), snippets(key, false)),
        _ => (snippets("", true), snippets("", true)),
    };
    let (curl_display, openai_display, claude_display) = shown;
    let (curl_copy, openai_copy, claude_copy) = copied;

    let (test_note, test_btn) = match (first_key, &shown_key) {
        (Some(key), Some(masked)) => (
            format!("Uses your key {}", html_escape(masked)),
            format!(
                r#"<button type="button" class="btn btn-sm btn-secondary" id="dash-live-ping-btn" data-relay-url="{relay_escaped}" data-api-key="{}">Test connection</button>"#,
                html_escape(key)
            ),
        ),
        _ => (
            "Create a key above to test the connection from here.".to_string(),
            String::new(),
        ),
    };

    let pi_cmd = html_escape(&format!(
        "curl -fsSL {site_url}/pi/modelrelay.ts \\\n  --create-dirs -o ~/.pi/agent/extensions/modelrelay.ts\n\n# Then sign in inside Pi; no key to paste:\npi\n/login modelrelay"
    ));

    format!(
        r#"<div class="panel" id="connect">
          <div class="panel-head">
            <div>
              <h2 class="panel-title">Call your models</h2>
              <p class="panel-sub">OpenAI, Anthropic and Responses API clients work as they are: point them at the relay and give them a key.</p>
            </div>
          </div>
          <div class="panel-body stack">
            <div class="diag-bar">
              <div class="diag-endpoint">
                <span class="field-label">Base URL</span>
                <div class="diag-endpoint-line">
                  <code class="diag-endpoint-url">{relay_escaped}/v1</code>
                  <button type="button" class="link-btn" data-copy-text="{relay_escaped}/v1">Copy</button>
                </div>
              </div>
              <div class="diag-test">
                {test_btn}
                <span id="dash-live-ping-status" class="diag-status">{test_note}</span>
              </div>
            </div>
            <div id="dash-live-ping-models" class="diag-models" hidden></div>

            <div class="qc">
              <div class="seg qc-tabs" role="tablist" aria-label="Client">
                <button type="button" class="seg-btn is-active js-qc-tab" role="tab" aria-selected="true" data-qc-tab="curl">curl</button>
                <button type="button" class="seg-btn js-qc-tab" role="tab" aria-selected="false" data-qc-tab="openai">Python</button>
                <button type="button" class="seg-btn js-qc-tab" role="tab" aria-selected="false" data-qc-tab="claude">Claude Code</button>
                <button type="button" class="seg-btn js-qc-tab" role="tab" aria-selected="false" data-qc-tab="pi">Pi</button>
              </div>

              <div class="qc-pane active" data-qc-pane="curl">
                <div class="code-shell">
                  <div class="code-shell-header">
                    <span>List your models</span>
                    <button type="button" class="copy-btn" data-copy-text="{curl_copy}">Copy</button>
                  </div>
                  <pre><code>{curl_display}</code></pre>
                </div>
              </div>

              <div class="qc-pane" data-qc-pane="openai">
                <div class="code-shell">
                  <div class="code-shell-header">
                    <span>python &middot; openai&gt;=1.0</span>
                    <button type="button" class="copy-btn" data-copy-text="{openai_copy}">Copy</button>
                  </div>
                  <pre><code>{openai_display}</code></pre>
                </div>
              </div>

              <div class="qc-pane" data-qc-pane="claude">
                <div class="code-shell">
                  <div class="code-shell-header">
                    <span>Anthropic Messages API</span>
                    <button type="button" class="copy-btn" data-copy-text="{claude_copy}">Copy</button>
                  </div>
                  <pre><code>{claude_display}</code></pre>
                </div>
              </div>

              <div class="qc-pane" data-qc-pane="pi">
                <div class="code-shell">
                  <div class="code-shell-header">
                    <span>~/.pi/agent/extensions/modelrelay.ts</span>
                    <button type="button" class="copy-btn" data-copy-text="{pi_cmd}">Copy</button>
                  </div>
                  <pre><code>{pi_cmd}</code></pre>
                </div>
              </div>
              <p class="qc-note">A key is shown masked and copied whole.</p>
            </div>
          </div>
          <div class="panel-foot">
            <a href="/integrate">Client setup guide &rarr;</a> &nbsp;&middot;&nbsp; <a href="/setup">Connect a machine &rarr;</a>
          </div>
        </div>"#
    )
}

// ── Settings and accounts ───────────────────────────────────────────────────

fn settings_page(view: &DashboardView<'_>) -> String {
    let csrf_field = view.csrf_field;
    let mut out = page_head("Settings", "", "");
    out.push_str(r#"<div class="grid-even">"#);
    out.push_str(view.password_card_html);
    if let Some(billing) = &view.billing {
        let billing_action = if billing.has_stripe_customer {
            format!(
                "<form method=\"POST\" action=\"/dashboard/billing-portal\">\
                   {csrf_field}\
                   <button type=\"submit\" class=\"btn btn-sm btn-secondary\">Manage billing and invoices</button>\
                 </form>"
            )
        } else {
            "<a href=\"/pricing\" class=\"btn btn-sm\">View plans</a>".to_string()
        };
        let sub_updated = billing.sub.map_or_else(
            || "Not subscribed".to_string(),
            |s| format!("Updated {}", s.updated_at.format("%b %d, %Y")),
        );
        let sub_pill = billing
            .sub
            .map_or("<span class=\"badge\">No Plan</span>", |s| {
                status_badge(&s.status)
            });
        let _ = write!(
            out,
            r#"<div class="panel">
              <div class="panel-head">
                <div>
                  <h2 class="panel-title">Subscription &amp; Billing</h2>
                  <p class="panel-sub">A flat rate: unlimited machines and no per-request fees.</p>
                </div>
              </div>
              <div class="rows">
                <div class="row">
                  <div class="row-main">
                    <span class="row-title">Hosted relay</span>
                    <span class="row-sub">{sub_updated}</span>
                  </div>
                  <div class="row-side">{sub_pill}</div>
                </div>
              </div>
              <div class="panel-foot">{billing_action}</div>
            </div>"#
        );
    }
    out.push_str("</div>");
    out
}

fn accounts_page(accounts_panel_html: &str) -> String {
    let mut out = page_head(
        "Accounts",
        "Each account has its own keys, machines and models, and sees no other account's.",
        "",
    );
    out.push_str(accounts_panel_html);
    out
}

// ── Styles and scripts of the pages ─────────────────────────────────────────

#[allow(clippy::too_many_lines)]
pub(super) fn dashboard_css() -> &'static str {
    r"<style>
    /* What the older panels call their surfaces, in the shell's terms. */
    body.app {
      --dash-surface: var(--panel);
      --dash-surface-border: var(--hairline);
      --dash-surface-sheen: 0 0 #0000;
      --dash-well: var(--well);
      --dash-well-hover: var(--well-2);
      --dash-hairline: var(--hairline);
      --dash-shadow: 0 0 #0000;
    }

    /* ── Compact Single-Row Fleet Status Strip ── */
    .fleet-strip {
      display: grid; grid-template-columns: repeat(4, minmax(0, 1fr));
      background: var(--dash-surface); border: 1px solid var(--dash-surface-border);
      border-radius: 12px; overflow: hidden;
    }
    .fleet-cell {
      padding: 11px 16px; min-width: 0;
      display: flex; align-items: center; justify-content: space-between; gap: 10px;
    }
    .fleet-cell + .fleet-cell { border-left: 1px solid var(--dash-hairline); }
    .fleet-cell-left { display: flex; flex-direction: column; gap: 2px; min-width: 0; }
    .fleet-label { font-size: 12px; font-weight: 550; color: var(--text-secondary); white-space: nowrap; }
    .fleet-val-row { display: flex; align-items: baseline; gap: 7px; flex-wrap: nowrap; min-width: 0; }
    .fleet-val {
      font-size: 20px; font-weight: 700; letter-spacing: -0.03em; line-height: 1.15;
      color: var(--text-strong); font-variant-numeric: tabular-nums; white-space: nowrap;
    }
    .fleet-meta {
      font-size: 12px; color: var(--muted); font-variant-numeric: tabular-nums;
      white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
    }
    .fleet-meter {
      width: 48px; height: 5px; border-radius: 999px;
      background: var(--track); overflow: hidden; flex-shrink: 0;
    }
    .fleet-meter-fill {
      display: block; height: 100%; border-radius: 999px; width: 0%;
      background: var(--mark); transition: width 0.35s ease;
    }
    .fleet-meter-fill.warn { background: var(--warning); }
    .fleet-pill {
      font-size: 11.5px; font-weight: 650; padding: 2px 7px; border-radius: 999px;
      background: var(--success-soft); color: var(--success-fg);
      border: 1px solid rgba(5, 150, 105, 0.28); white-space: nowrap; flex-shrink: 0;
    }
    .fleet-pill.warn {
      background: var(--warning-soft); color: var(--warning-fg);
      border-color: rgba(217, 119, 6, 0.28);
    }

    /* ── Surfaces of the older panels ── */
    .dash-surface {
      background: var(--dash-surface); border: 1px solid var(--dash-surface-border);
      border-radius: 12px; padding: 16px;
      min-width: 0; display: flex; flex-direction: column;
    }
    .dash-surface-head {
      display: flex; justify-content: space-between; align-items: flex-start;
      gap: 14px; flex-wrap: wrap; margin-bottom: 14px;
    }
    .dash-surface-head h2 {
      margin: 0 0 2px; font-size: 14px; font-weight: 650;
      color: var(--text-strong); display: inline-flex; align-items: center; gap: 9px;
    }
    .dash-surface-sub { font-size: 12.5px; color: var(--text-secondary); margin: 0; }
    .dash-count-pill {
      display: inline-flex; align-items: center; justify-content: center;
      min-width: 20px; height: 19px; padding: 0 6px; border-radius: 999px;
      background: var(--well-2); font-size: 11.5px; font-weight: 650; color: var(--text-secondary);
      font-variant-numeric: tabular-nums;
    }
    .dash-keys-grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 16px; align-items: start; }
    .dash-keys-grid > * { min-width: 0; }

    /* ── API keys ── */
    .key-make-form { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
    .key-make-form .input { width: 200px; padding: 5px 10px; }
    .key-row { display: grid; grid-template-columns: minmax(140px, 1fr) minmax(0, 1.6fr) auto; gap: 8px 16px; }
    .key-token {
      font-family: var(--font-mono); font-size: 12.5px; color: var(--text-primary);
      padding: 5px 10px; border-radius: 7px; min-width: 0;
      background: var(--bg-input); border: 1px solid var(--hairline);
      overflow-wrap: anywhere;
    }
    .key-row-actions { gap: 4px; }
    .key-row-actions form { display: inline-flex; }

    /* ── Calling the relay ── */
    .diag-bar {
      display: flex; align-items: center; justify-content: space-between; gap: 12px 20px; flex-wrap: wrap;
    }
    .diag-endpoint { display: flex; flex-direction: column; gap: 3px; min-width: 0; }
    .diag-endpoint-line { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; min-width: 0; }
    .diag-endpoint-url {
      font-family: var(--font-mono); font-size: 13.5px; font-weight: 600;
      color: var(--text-strong); overflow-wrap: anywhere;
      background: none; border: 0; padding: 0;
    }
    .diag-test { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
    .diag-status { font-size: 12.5px; color: var(--muted); }
    .diag-status.ok { color: var(--success-fg); }
    .diag-status.err { color: var(--danger-fg); }
    .diag-models { display: flex; gap: 6px; flex-wrap: wrap; }
    .diag-model-chip {
      display: inline-flex; align-items: center; gap: 6px;
      padding: 3px 9px; border-radius: 999px;
      background: var(--well); border: 1px solid var(--hairline);
      font-family: var(--font-mono); font-size: 12px; font-weight: 600;
      color: var(--text-primary); cursor: pointer;
    }
    .diag-model-chip:hover { border-color: var(--accent-border); color: var(--accent-fg); background: var(--accent-soft); }
    .diag-model-chip.copied { border-color: rgba(5, 150, 105, 0.35); color: var(--success-fg); background: var(--success-soft); }
    .qc { display: flex; flex-direction: column; gap: 10px; min-width: 0; }
    .qc-tabs { align-self: flex-start; }
    .qc-pane { display: none; }
    .qc-pane.active { display: block; }
    .qc-pane .code-shell { margin: 0; }
    .qc-pane .code-shell-header > span { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    .qc-pane .code-shell pre { font-size: 12.5px; padding: 14px 16px; line-height: 1.6; }
    .qc-note { margin: 0; font-size: 12px; color: var(--muted); }
    .empty-msg { color: var(--muted); font-size: 13px; margin: 0; }

    @media (max-width: 960px) {
      .fleet-strip { grid-template-columns: repeat(2, minmax(0, 1fr)); }
      .fleet-cell + .fleet-cell { border-left: none; }
      .fleet-cell:nth-child(2n) { border-left: 1px solid var(--dash-hairline); }
      .fleet-cell:nth-child(n+3) { border-top: 1px solid var(--dash-hairline); }
      .dash-keys-grid { grid-template-columns: 1fr; }
    }
    @media (max-width: 767px) {
      .fleet-cell { padding: 10px 12px; }
      .fleet-cell--meter { flex-direction: column; align-items: stretch; gap: 6px; }
      .fleet-cell--meter .fleet-meter { width: 100%; }
      .key-make-form { width: 100%; }
      .key-make-form .input { flex: 1 1 140px; width: auto; padding: 8px 10px; }
      .key-row { grid-template-columns: minmax(0, 1fr); }
      .key-row-actions { justify-content: flex-start; margin-left: -8px; }
      .qc-tabs { align-self: stretch; }
      .qc-tabs .seg-btn { flex: 1 1 0; padding: 7px 6px; }
    }
    </style>"
}

#[allow(clippy::too_many_lines)]
pub(super) fn dashboard_shared_js() -> &'static str {
    r"<script>
(function() {
  var MR = window.MR;
  if (!MR) return;

  // Showing and hiding a key
  document.addEventListener('click', function(e) {
    var toggle = e.target.closest('[data-toggle-key]');
    if (!toggle) return;
    var target = document.getElementById(toggle.getAttribute('data-toggle-key'));
    if (!target) return;
    var revealed = target.getAttribute('data-revealed') === 'true';
    target.textContent = revealed ? target.getAttribute('data-masked') : target.getAttribute('data-full');
    target.setAttribute('data-revealed', revealed ? 'false' : 'true');
    toggle.textContent = revealed ? 'Reveal' : 'Hide';
  });

  // Which client's snippet is showing
  document.querySelectorAll('.js-qc-tab').forEach(function(btn) {
    btn.addEventListener('click', function() {
      var target = btn.getAttribute('data-qc-tab');
      var wrap = btn.closest('.qc') || document;
      wrap.querySelectorAll('.js-qc-tab').forEach(function(b) {
        var on = b === btn;
        b.classList.toggle('is-active', on);
        b.setAttribute('aria-selected', on ? 'true' : 'false');
      });
      wrap.querySelectorAll('.qc-pane').forEach(function(p) {
        p.classList.toggle('active', p.getAttribute('data-qc-pane') === target);
      });
    });
  });

  // Asking the relay for its models with the account's key, from the browser
  var pingBtn = document.getElementById('dash-live-ping-btn');
  if (pingBtn) {
    pingBtn.addEventListener('click', function() {
      var statusEl = document.getElementById('dash-live-ping-status');
      var modelsEl = document.getElementById('dash-live-ping-models');
      var url = pingBtn.getAttribute('data-relay-url');
      var key = pingBtn.getAttribute('data-api-key');
      if (!url || !key || !statusEl) return;
      pingBtn.disabled = true;
      statusEl.className = 'diag-status';
      statusEl.textContent = 'Asking for /v1/models…';
      if (modelsEl) { modelsEl.hidden = true; modelsEl.textContent = ''; }
      var t0 = performance.now();
      fetch(url.replace(/\/+$/, '') + '/v1/models', { headers: { 'Authorization': 'Bearer ' + key } })
        .then(function(r) {
          var ms = Math.round(performance.now() - t0);
          if (!r.ok) throw new Error('The relay answered HTTP ' + r.status + ' in ' + ms + ' ms');
          return r.json().then(function(d) { return { ms: ms, models: d.data || [] }; });
        })
        .then(function(res) {
          var n = res.models.length;
          statusEl.className = 'diag-status ok';
          statusEl.textContent = 'Connected in ' + res.ms + ' ms · ' + (n === 0 ? 'no models yet' : n + (n === 1 ? ' model' : ' models'));
          if (modelsEl && n > 0) {
            modelsEl.textContent = '';
            res.models.forEach(function(m) {
              var id = m && m.id ? String(m.id) : '';
              if (!id) return;
              var chip = document.createElement('button');
              chip.type = 'button';
              chip.className = 'diag-model-chip';
              chip.title = 'Copy the model ID';
              chip.textContent = id;
              chip.setAttribute('data-copy-text', id);
              modelsEl.appendChild(chip);
            });
            modelsEl.hidden = false;
          }
        })
        .catch(function(err) {
          statusEl.className = 'diag-status err';
          statusEl.textContent = err && err.message ? err.message : 'Could not reach the relay';
        })
        .finally(function() { pingBtn.disabled = false; });
    });
  }

  // The status strip
  function updateFleetPulse(workers, liveModels) {
    var ws = workers || [];
    var used = 0, cap = 0;
    ws.forEach(function(w) {
      used += Number(w.in_flight_count) || 0;
      cap += Number(w.max_concurrent) || 0;
    });
    var pct = cap > 0 ? Math.min(100, Math.round((used / cap) * 100)) : 0;

    var wKpi = document.getElementById('kpi-workers');
    if (wKpi) wKpi.textContent = String(ws.length);
    var wSub = document.getElementById('kpi-workers-sub');
    if (wSub) wSub.textContent = ws.length > 0 ? 'online' : 'none connected';

    var slotsVal = document.getElementById('kpi-slots');
    if (slotsVal) slotsVal.textContent = cap > 0 ? (used + ' / ' + cap) : '0';
    var slotsSub = document.getElementById('kpi-slots-sub');
    if (slotsSub) slotsSub.textContent = cap > 0 ? (pct + '% busy') : 'idle';
    var slotsFill = document.getElementById('kpi-slots-fill');
    if (slotsFill) {
      slotsFill.style.width = pct + '%';
      slotsFill.className = 'fleet-meter-fill' + (pct >= 85 ? ' warn' : '');
    }

    if (liveModels) {
      var mKpi = document.getElementById('kpi-models');
      var mSub = document.getElementById('kpi-models-sub');
      var pools = liveModels.filter(function(m) { return m.is_unified_pool; }).length;
      if (mKpi) mKpi.textContent = String(liveModels.length);
      if (mSub) {
        if (pools > 0) mSub.textContent = pools + ' pool' + (pools === 1 ? '' : 's');
        else if (liveModels.length > 0) mSub.textContent = 'ready';
        else mSub.textContent = 'none live';
      }
    }
  }

  function updateQueuePulse(d) {
    var qd = (d && d.queue_depth) || {};
    var total = 0;
    Object.keys(qd).forEach(function(k) { total += Number(qd[k]) || 0; });
    var kq = document.getElementById('kpi-queue');
    var kqTag = document.getElementById('kpi-queue-tag');
    if (kq) kq.textContent = String(total);
    if (kqTag) {
      kqTag.textContent = total > 0 ? 'Queued' : 'Instant';
      kqTag.className = total > 0 ? 'fleet-pill warn' : 'fleet-pill';
    }
  }

  // The account's connected machines, with what routing knows of each
  var boxes = Array.prototype.slice.call(document.querySelectorAll('.js-machines'));
  var routingState = window.__mrLastRoutingState || null;

  function renderMachines() {
    var raw = MR.data('workers');
    var rtWorkers = (routingState && routingState.workers) || [];
    var rtMap = {};
    rtWorkers.forEach(function(rw) { rtMap[rw.worker_id] = rw; });

    var merged;
    if (raw) {
      merged = raw.map(function(w) {
        var rw = rtMap[w.worker_id];
        return Object.assign({}, w, rw ? {
          avg_ttft_ms: rw.avg_ttft_ms,
          warm_prefix_count: rw.warm_prefix_count,
          provider: w.provider || rw.provider
        } : {});
      });
    } else if (rtWorkers.length) {
      merged = rtWorkers;
    } else if (MR.failure('workers')) {
      boxes.forEach(function(box) {
        box.textContent = '';
        var p = document.createElement('p');
        p.className = 'empty-msg';
        p.textContent = 'Could not load connected machines right now.';
        box.appendChild(p);
      });
      return;
    } else {
      return;
    }

    ['dash-machines-count', 'dash-machines-all-count', 'nav-count-machines', 'sheet-count-machines'].forEach(function(id) {
      var node = document.getElementById(id);
      if (node) node.textContent = merged.length ? String(merged.length) : '';
    });
    updateFleetPulse(merged, routingState ? routingState.live_models : null);

    if (typeof window.__mrRenderWorkerCards === 'function') {
      boxes.forEach(function(box) {
        window.__mrRenderWorkerCards(box, merged, {
          emptyText: 'No machines are connected right now. Start ModelRelay Desktop or modelrelay-worker on a machine with a GPU.',
          emptyCtaHref: '/setup',
          emptyCtaLabel: 'Connect a machine →'
        });
      });
    }
  }

  window.addEventListener('mr:routing-updated', function(ev) {
    routingState = ev.detail || null;
    renderMachines();
  });
  MR.on('workers', renderMachines);
  MR.on('stats', function(d) { updateQueuePulse(d); });
})();
</script>"
}

#[cfg(test)]
mod tests {
    use modelrelay_web::templates::{
        FleetPanelConfig, RoutingPanelConfig, render_fleet_panel, render_routing_panel,
    };

    use super::super::{FLEET_PROXY_BASE, accounts};
    use super::*;

    /// A page for an account that may use the relay and holds nothing yet.
    fn view<'a>() -> DashboardView<'a> {
        DashboardView {
            relay_url: "https://api.modelrelay.io",
            entitled: true,
            keys: &[],
            other_keys: &[],
            billing: None,
            csrf_field: "",
            routing_panel_html: "",
            fleet: None,
            password_card_html: "",
            accounts_panel_html: None,
        }
    }

    fn key(name: &str, raw_key: &str) -> ApiKeyRow {
        ApiKeyRow {
            id: uuid::Uuid::nil(),
            key_id: "key_1".to_string(),
            raw_key: raw_key.to_string(),
            name: name.to_string(),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-11-26T09:14:22Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        }
    }

    fn sections(views: &[(AppView, String)]) -> Vec<AppView> {
        views.iter().map(|(view, _)| *view).collect()
    }

    fn page(views: &[(AppView, String)], wanted: AppView) -> &str {
        views
            .iter()
            .find(|(view, _)| *view == wanted)
            .map_or("", |(_, html)| html.as_str())
    }

    fn whole(views: &[(AppView, String)]) -> String {
        views.iter().map(|(_, html)| html.as_str()).collect()
    }

    #[test]
    fn status_badge_renders_correctly() {
        assert!(status_badge("active").contains("badge-active"));
        assert!(status_badge("past_due").contains("badge-warn"));
        assert!(status_badge("canceled").contains("badge-cancel"));
        assert!(status_badge("unknown_status").contains("Unknown"));
    }

    #[test]
    fn mask_key_hides_middle_bytes() {
        let masked = mask_key("mr_live_1234567890abcdef");
        assert!(masked.starts_with("mr_live_12"));
        assert!(masked.ends_with("cdef"));
        assert!(!masked.contains("567890ab"));
    }

    #[test]
    fn every_account_gets_the_same_pages_and_an_administrator_also_gets_the_accounts() {
        let routing = render_routing_panel(&RoutingPanelConfig {
            get_url: "/dashboard/routing".to_string(),
            save_url: "/dashboard/routing".to_string(),
            save_method: "POST".to_string(),
            csrf_token: Some("tok-test".to_string()),
            show_workers_table: false,
            sync_worker_kpi_id: None,
        });
        let fleet = render_fleet_panel(&FleetPanelConfig {
            api_base: FLEET_PROXY_BASE.to_string(),
            csrf_token: Some("tok-test".to_string()),
        });
        let account = dashboard_views(&DashboardView {
            routing_panel_html: &routing.html,
            fleet: Some(&fleet),
            ..view()
        });
        let administrator = dashboard_views(&DashboardView {
            routing_panel_html: &routing.html,
            fleet: Some(&fleet),
            accounts_panel_html: Some("<p>accounts-panel-marker</p>"),
            ..view()
        });

        let shared = [
            AppView::Overview,
            AppView::Models,
            AppView::Machines,
            AppView::Spend,
            AppView::Keys,
            AppView::Clouds,
            AppView::Settings,
        ];
        assert_eq!(sections(&account), shared);
        assert_eq!(sections(&administrator)[..7], shared);
        assert_eq!(sections(&administrator)[7..], [AppView::Accounts]);

        for views in [&account, &administrator] {
            // Routing and the virtual models are on the Models page.
            let models = page(views, AppView::Models);
            assert!(models.contains("Smart Multi-Worker Routing"));
            assert!(models.contains("+ Tie Models Together"));
            assert!(models.contains("mr-rt-telemetry"));
            assert!(models.contains(r#"id="mr-fl-models""#));
            // What is rented and what it cost each have a page of their
            // own, not a tab inside another.
            assert!(page(views, AppView::Machines).contains(r#"id="mr-fl-live""#));
            assert!(page(views, AppView::Machines).contains(r#"id="dash-machines-all""#));
            assert!(page(views, AppView::Spend).contains(r#"id="mr-fl-kpis""#));
            assert!(page(views, AppView::Spend).contains(r#"id="mr-fl-limits""#));
            assert!(page(views, AppView::Clouds).contains(r#"id="mr-fl-clouds""#));
            assert!(page(views, AppView::Overview).contains(r#"id="dash-machines""#));
            assert!(page(views, AppView::Keys).contains(r#"action="/dashboard/keys/generate""#));
        }
        assert!(fleet.js.contains(r#""apiBase":"/dashboard/fleet""#));

        assert!(page(&administrator, AppView::Accounts).contains("accounts-panel-marker"));
        assert!(!whole(&account).contains("accounts-panel-marker"));
    }

    #[test]
    fn every_stylesheet_of_the_page_is_a_style_element() {
        // What goes in the page's head is markup: styles outside a style
        // element are printed on the page as text.
        for css in [dashboard_css(), accounts::accounts_css()] {
            assert!(css.trim_start().starts_with("<style>"));
            assert!(css.trim_end().ends_with("</style>"));
        }
    }

    #[test]
    fn where_nothing_is_charged_the_pages_say_nothing_of_plans() {
        let html = whole(&dashboard_views(&view()));
        for word in ["/pricing", "billing-portal", "Subscription", "No Plan"] {
            assert!(!html.contains(word), "{word}");
        }
        assert!(html.contains("No active API keys"));
    }

    #[test]
    fn where_subscriptions_are_sold_an_account_without_one_is_shown_how_to_get_keys() {
        let views = dashboard_views(&DashboardView {
            entitled: false,
            billing: Some(BillingView {
                sub: None,
                has_stripe_customer: false,
            }),
            ..view()
        });
        // No keys to make, no models, machines or spend to manage.
        assert_eq!(
            sections(&views),
            [AppView::Overview, AppView::Keys, AppView::Settings]
        );
        let keys = page(&views, AppView::Keys);
        assert!(keys.contains("Get Your API Key"));
        assert!(keys.contains(r#"href="/pricing""#));
        assert!(!keys.contains(r#"action="/dashboard/keys/generate""#));
        let settings = page(&views, AppView::Settings);
        assert!(settings.contains("No Plan"));
        assert!(settings.contains("Subscription &amp; Billing"));
        assert!(settings.contains(r#"href="/pricing""#));
    }

    #[test]
    fn an_account_sees_every_key_it_holds_and_can_revoke_each() {
        let keys = [
            key("laptop", "mr_live_1234567890abcdef9876543210"),
            key("server", "mr_live_abcdef1234567890abcdef1234"),
        ];
        let others = [ApiKeyMetadata {
            id: "0b0e7d0c-0000-4000-8000-00000000000a".to_string(),
            name: "from <before>".to_string(),
            prefix: "mr_live_oldprefix".to_string(),
            created_at: 1_764_000_000,
            last_used_at: None,
            revoked: false,
            account_id: "acct".to_string(),
        }];
        let views = dashboard_views(&DashboardView {
            keys: &keys,
            other_keys: &others,
            ..view()
        });
        let html = page(&views, AppView::Keys);
        assert!(html.contains(r#"<span class="count" id="dash-key-count">3</span>"#));
        assert!(html.contains("laptop"));
        assert!(html.contains("server"));
        assert_eq!(html.matches("data-toggle-key=").count(), 2);
        // Revoking asks first, and says what it does.
        assert_eq!(
            html.matches(r#"data-confirm-title="Revoke this key?""#)
                .count(),
            3
        );
        // A key that was not made here is listed by name and prefix, with
        // nothing to reveal, and a way to revoke it.
        assert!(html.contains("from &lt;before&gt;"));
        assert!(html.contains("mr_live_oldprefix&hellip;"));
        assert!(html.contains(
            r#"action="/dashboard/keys/relay/0b0e7d0c-0000-4000-8000-00000000000a/revoke""#
        ));
    }

    #[test]
    fn the_snippets_show_a_masked_key_and_copy_the_whole_one() {
        let raw_key = "mr_live_1234567890abcdef9876543210";
        let keys = [key("primary-key", raw_key)];
        let views = dashboard_views(&DashboardView {
            keys: &keys,
            ..view()
        });
        let html = page(&views, AppView::Keys);
        assert!(html.contains("dash-live-ping-btn"));
        let masked = mask_key_short(raw_key);
        assert!(
            html.contains(&format!("Bearer {masked}&quot;</code>")),
            "the curl snippet on the page should mask the key"
        );
        assert!(
            html.contains(&format!("api_key=&quot;{masked}&quot;")),
            "the Python snippet on the page should mask the key"
        );
        assert!(html.contains(&format!("ANTHROPIC_AUTH_TOKEN={masked} ")));
        // The whole key is only in what is copied, never in what is read.
        for shown in html.split("<pre><code>").skip(1) {
            let shown = shown.split("</code></pre>").next().unwrap_or("");
            assert!(!shown.contains(raw_key), "{shown}");
        }
        assert!(html.contains(&format!("Bearer {raw_key}&quot;\">Copy</button>")));
    }

    #[test]
    fn without_a_key_the_snippets_read_one_from_the_environment() {
        let views = dashboard_views(&view());
        let html = page(&views, AppView::Keys);
        assert!(html.contains("Bearer $MODELRELAY_API_KEY"));
        assert!(html.contains("os.environ[&quot;MODELRELAY_API_KEY&quot;]"));
        assert!(!html.contains("dash-live-ping-btn"));
    }
}
