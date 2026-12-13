//! The dashboard's pages, as markup.
//!
//! Each section of the dashboard is a page with an address of its own; the
//! app shell in `modelrelay-web` puts the navigation around them. What is
//! here is what each page starts with. The parts that change while the page
//! is open are drawn by the scripts, from what the relay says.

use std::fmt::Write;

use modelrelay_protocol::admin_api::ApiKeyMetadata;
use modelrelay_web::templates::AppView;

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
    /// Whose dashboard this is.
    pub email: &'a str,
    pub account_id: uuid::Uuid,
    pub is_admin: bool,
    pub password_panel_html: &'a str,
    /// The accounts, for an administrator.
    pub accounts_panel_html: Option<&'a str>,
}

/// The sections the account has, in the order the navigation lists them,
/// each with its page.
pub(super) fn dashboard_views(view: &DashboardView<'_>) -> Vec<(AppView, String)> {
    let mut views = vec![(AppView::Overview, overview_page(view))];
    // What an account does with the relay, for an account that may use it.
    if view.entitled {
        views.push((AppView::Models, models_page()));
        views.push((AppView::Machines, machines_page()));
        views.push((AppView::Spend, spend_page()));
        views.push((AppView::Orchestrator, orchestrator_page()));
    }
    views.push((AppView::Keys, keys_page(view)));
    if view.entitled {
        views.push((AppView::Clouds, clouds_page()));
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

/// Where a page's script draws. Until it has, the page shows that
/// something is coming.
fn mount(view: AppView, attrs: &str) -> String {
    format!(
        r#"<div class="stack" id="pg-{id}"{attrs}><div class="panel"><div class="panel-body"><div class="skel w70"></div><div class="skel w45"></div><div class="skel w30"></div></div></div></div>"#,
        id = view.id(),
    )
}

fn overview_page(view: &DashboardView<'_>) -> String {
    if !view.entitled {
        let mut out = page_head("Overview", "", "");
        out.push_str(
            "<div class=\"panel\"><div class=\"empty\">\
               <div class=\"empty-title\">This account has no subscription yet</div>\
               <p>With one you can connect machines, make virtual models and call them all through the hosted relay. The relay is also free to run yourself.</p>\
               <div class=\"empty-actions\">\
                 <a href=\"/pricing\" class=\"btn btn-sm\">View pricing</a>\
                 <a href=\"/docs/self-hosting\" class=\"btn btn-sm btn-secondary\">Self-hosting guide</a>\
               </div>\
             </div></div>",
        );
        return out;
    }
    let mut out = page_head("Overview", "", CONNECT_MACHINE);
    let keys = view.keys.len() + view.other_keys.len();
    out.push_str(&mount(
        AppView::Overview,
        &format!(r#" data-keys="{keys}""#),
    ));
    out
}

// ── Models, machines, spend, GPU clouds ─────────────────────────────────────

fn models_page() -> String {
    let mut out = page_head(
        "Models",
        "Everything your API keys can call: models on your own machines, and virtual models the relay rents a GPU for when a request arrives.",
        r#"<button type="button" class="btn btn-sm" data-action="new-model">New virtual model</button>"#,
    );
    out.push_str(&mount(AppView::Models, ""));
    out
}

fn machines_page() -> String {
    let mut out = page_head(
        "Machines",
        "Your own machines that are connected, and the GPUs rented for virtual models.",
        CONNECT_MACHINE,
    );
    out.push_str(&mount(AppView::Machines, ""));
    out
}

fn spend_page() -> String {
    let mut out = page_head(
        "Spend",
        "What the GPUs rented for virtual models cost. Your own machines cost nothing here.",
        // The off switch for renting is put here by the page's script.
        r#"<span id="spend-actions"></span>"#,
    );
    out.push_str(&mount(AppView::Spend, ""));
    out
}

fn orchestrator_page() -> String {
    let mut out = page_head(
        "Orchestrator",
        "Choose between the built-in deterministic scaler and an optional everlasting pi-durable agent powered by your own ModelRelay-hosted model.",
        r#"<span id="orchestrator-actions"></span>"#,
    );
    out.push_str(&mount(AppView::Orchestrator, ""));
    out
}

fn clouds_page() -> String {
    let mut out = page_head(
        "GPU Clouds",
        "The accounts virtual models rent GPUs from. A key is stored on the relay and never shown again.",
        "",
    );
    out.push_str(&mount(AppView::Clouds, ""));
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
            <a href="/integrate">Set up Pi, Claude Code or Codex &rarr;</a> &nbsp;&middot;&nbsp; <a href="/setup">Connect a machine &rarr;</a>
          </div>
        </div>"#
    )
}

// ── Settings and accounts ───────────────────────────────────────────────────

fn settings_page(view: &DashboardView<'_>) -> String {
    let csrf_field = view.csrf_field;
    let email = html_escape(view.email);
    let id = view.account_id;
    let role = if view.is_admin {
        "<dt>Role</dt><dd>Administrator: can make and remove accounts.</dd>"
    } else {
        ""
    };
    let mut out = page_head("Settings", "", "");
    let _ = write!(
        out,
        r#"<div class="grid-even">
          <div class="stack">
            <section class="panel">
              <div class="panel-head">
                <div class="panel-titles"><h2 class="panel-title">Account</h2></div>
              </div>
              <dl class="kv pad">
                <dt>Email</dt><dd>{email}</dd>
                <dt>Account ID</dt>
                <dd><code class="mono" id="settings-account-id">{id}</code>
                  <button type="button" class="link-btn" data-copy-text="{id}" data-copy-what="Copied the account ID">Copy</button></dd>
                {role}
              </dl>
              <div class="panel-foot">
                <form method="POST" action="/logout">
                  {csrf_field}
                  <button type="submit" class="btn btn-sm btn-secondary">Sign out</button>
                </form>
              </div>
            </section>
            <section class="panel">
              <div class="rows">
                <div class="row">
                  <div class="row-main">
                    <span class="row-title" id="settings-theme-label">Appearance</span>
                    <span class="row-sub">Kept in this browser.</span>
                  </div>
                  <div class="row-side">
                    <div class="seg" role="group" aria-labelledby="settings-theme-label">
                      <button type="button" class="seg-btn" data-theme-set="system">System</button>
                      <button type="button" class="seg-btn" data-theme-set="light">Light</button>
                      <button type="button" class="seg-btn" data-theme-set="dark">Dark</button>
                    </div>
                  </div>
                </div>
              </div>
            </section>
          </div>
          <div class="stack">"#
    );
    out.push_str(view.password_panel_html);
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
            |s| format!("Updated {}", s.updated_at.format("%b %-d, %Y")),
        );
        let sub_pill = billing
            .sub
            .map_or("<span class=\"badge\">No Plan</span>", |s| {
                status_badge(&s.status)
            });
        let _ = write!(
            out,
            r#"<section class="panel">
              <div class="panel-head">
                <div class="panel-titles">
                  <h2 class="panel-title">Subscription and billing</h2>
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
            </section>"#
        );
    }
    out.push_str("</div></div>");
    out
}

fn accounts_page(accounts_panel_html: &str) -> String {
    let mut out = page_head(
        "Accounts",
        "Each account has its own keys, machines and models, and sees no other account’s.",
        r#"<button type="button" class="btn btn-sm" data-action="new-account">New account</button>"#,
    );
    out.push_str(accounts_panel_html);
    out
}

// ── Styles and scripts of the pages ─────────────────────────────────────────

#[allow(clippy::too_many_lines)]
pub(super) fn dashboard_css() -> &'static str {
    r"<style>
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
    /* On a phone a command wraps rather than running off the side. */
    @media (max-width: 767px) { .qc-pane .code-shell pre, .qc-pane .code-shell code { white-space: pre-wrap; overflow-wrap: anywhere; } }
    .qc-note { margin: 0; font-size: 12px; color: var(--muted); }
    .empty-msg { color: var(--muted); font-size: 13px; margin: 0; }

    @media (max-width: 960px) {
      .dash-keys-grid { grid-template-columns: 1fr; }
    }
    @media (max-width: 767px) {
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
})();
</script>"
}

#[cfg(test)]
mod tests {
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
            email: "ada@example.com",
            account_id: uuid::Uuid::nil(),
            is_admin: false,
            password_panel_html: "",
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
        let account = dashboard_views(&view());
        let administrator = dashboard_views(&DashboardView {
            accounts_panel_html: Some("<p>accounts-panel-marker</p>"),
            ..view()
        });

        let shared = [
            AppView::Overview,
            AppView::Models,
            AppView::Machines,
            AppView::Spend,
            AppView::Orchestrator,
            AppView::Keys,
            AppView::Clouds,
            AppView::Settings,
        ];
        assert_eq!(sections(&account), shared);
        assert_eq!(sections(&administrator)[..8], shared);
        assert_eq!(sections(&administrator)[8..], [AppView::Accounts]);

        for views in [&account, &administrator] {
            // The pages that show what the relay is doing are drawn by
            // their scripts, each into a place of its own.
            for view in [
                AppView::Overview,
                AppView::Models,
                AppView::Machines,
                AppView::Spend,
                AppView::Orchestrator,
                AppView::Clouds,
            ] {
                let mount = format!(r#"id="pg-{}""#, view.id());
                assert!(page(views, view).contains(&mount), "{mount}");
            }
            assert!(page(views, AppView::Models).contains(r#"data-action="new-model""#));
            // The off switch for renting has its place at the top of Spend.
            assert!(page(views, AppView::Spend).contains(r#"id="spend-actions""#));
            assert!(page(views, AppView::Keys).contains(r#"action="/dashboard/keys/generate""#));
        }

        assert!(page(&administrator, AppView::Accounts).contains("accounts-panel-marker"));
        assert!(!whole(&account).contains("accounts-panel-marker"));
    }

    #[test]
    fn every_stylesheet_of_the_page_is_a_style_element() {
        // What goes in the page's head is markup: styles outside a style
        // element are printed on the page as text.
        let css = dashboard_css();
        assert!(css.trim_start().starts_with("<style>"));
        assert!(css.trim_end().ends_with("</style>"));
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
        assert!(settings.contains("Subscription and billing"));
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
