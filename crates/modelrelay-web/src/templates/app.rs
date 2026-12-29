//! The dashboard's app shell.
//!
//! The dashboard is one document with a page per section. Each section has
//! an address of its own (`/dashboard/models`, `/dashboard/spend`, …), so a
//! reload, the back button and a link all land where they should; moving
//! between sections swaps the page in place and keeps what it has loaded.
//!
//! The shell is the navigation around those pages: a sidebar on a wide
//! screen, a row of icons on a narrow one, a tab bar on a phone. It carries
//! none of the public site's navigation or footer.

use std::fmt::Write;

use super::{BASE_CSS, THEME_INIT_JS, html_escape};

const APP_CSS: &str = include_str!("app/app.css");
const CORE_JS: &str = include_str!("app/core.js");
/// What the pages share, then each page. A page whose section the account
/// does not have finds nothing to draw into and does nothing.
const PAGE_JS: [&str; 10] = [
    include_str!("app/lib.js"),
    include_str!("app/routing.js"),
    include_str!("app/modelform.js"),
    include_str!("app/overview.js"),
    include_str!("app/models.js"),
    include_str!("app/machines.js"),
    include_str!("app/spend.js"),
    include_str!("app/orchestrator.js"),
    include_str!("app/clouds.js"),
    include_str!("app/accounts.js"),
];

/// A section of the dashboard, with a page and an address of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppView {
    Overview,
    Models,
    Machines,
    Spend,
    Orchestrator,
    Keys,
    Clouds,
    Settings,
    Accounts,
}

impl AppView {
    /// Every section, in the order the navigation lists them.
    pub const ALL: [Self; 9] = [
        Self::Overview,
        Self::Models,
        Self::Machines,
        Self::Spend,
        Self::Orchestrator,
        Self::Keys,
        Self::Clouds,
        Self::Settings,
        Self::Accounts,
    ];

    /// The name the page's markup and scripts know the section by.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Models => "models",
            Self::Machines => "machines",
            Self::Spend => "spend",
            Self::Orchestrator => "orchestrator",
            Self::Keys => "keys",
            Self::Clouds => "clouds",
            Self::Settings => "settings",
            Self::Accounts => "accounts",
        }
    }

    /// Where the section lives.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Overview => "/dashboard",
            Self::Models => "/dashboard/models",
            Self::Machines => "/dashboard/machines",
            Self::Spend => "/dashboard/spend",
            Self::Orchestrator => "/dashboard/orchestrator",
            Self::Keys => "/dashboard/keys",
            Self::Clouds => "/dashboard/clouds",
            Self::Settings => "/dashboard/settings",
            Self::Accounts => "/dashboard/accounts",
        }
    }

    /// The section's name in the navigation and the browser tab.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Models => "Models",
            Self::Machines => "Machines",
            Self::Spend => "Spend",
            Self::Orchestrator => "Orchestrator",
            Self::Keys => "API Keys",
            Self::Clouds => "GPU Clouds",
            Self::Settings => "Settings",
            Self::Accounts => "Accounts",
        }
    }

    /// The section at `path`, if it is one.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        let path = match path.trim_end_matches('/') {
            "" => "/",
            trimmed => trimmed,
        };
        Self::ALL.into_iter().find(|view| view.path() == path)
    }

    /// A shorter name, for the tab bar on a phone.
    const fn short_label(self) -> &'static str {
        match self {
            Self::Orchestrator => "Agent",
            Self::Keys => "Keys",
            Self::Clouds => "Clouds",
            other => other.label(),
        }
    }

    /// Sections are listed in groups, with a rule between them.
    const fn group(self) -> u8 {
        match self {
            Self::Overview | Self::Models | Self::Machines | Self::Spend | Self::Orchestrator => 0,
            Self::Keys | Self::Clouds => 1,
            Self::Settings | Self::Accounts => 2,
        }
    }

    const fn icon(self) -> &'static str {
        match self {
            Self::Overview => {
                r#"<rect x="2" y="2" width="5" height="5" rx="1.2"/><rect x="9" y="2" width="5" height="5" rx="1.2"/><rect x="2" y="9" width="5" height="5" rx="1.2"/><rect x="9" y="9" width="5" height="5" rx="1.2"/>"#
            }
            Self::Models => {
                r#"<path d="M8 2 2 5l6 3 6-3-6-3Z"/><path d="m2 8 6 3 6-3"/><path d="m2 11 6 3 6-3"/>"#
            }
            Self::Machines => {
                r#"<rect x="2" y="2.5" width="12" height="4.5" rx="1.2"/><rect x="2" y="9" width="12" height="4.5" rx="1.2"/><path d="M4.7 4.75h.01M4.7 11.25h.01"/>"#
            }
            Self::Spend => {
                r#"<path d="M2.5 13.5h11"/><path d="M4.5 11V8.5"/><path d="M8 11V4.5"/><path d="M11.5 11V6.5"/>"#
            }
            Self::Orchestrator => {
                r#"<circle cx="8" cy="8" r="2.2"/><path d="M8 2.2v2.1M8 11.7v2.1M2.2 8h2.1M11.7 8h2.1M3.9 3.9l1.5 1.5M10.6 10.6l1.5 1.5M12.1 3.9l-1.5 1.5M5.4 10.6l-1.5 1.5"/>"#
            }
            Self::Keys => {
                r#"<circle cx="5.5" cy="8" r="3"/><path d="M8.5 8H14M12 8v2.2M14 8v1.6"/>"#
            }
            Self::Clouds => {
                r#"<path d="M4.5 12.5h7a3 3 0 0 0 .4-5.97 4 4 0 0 0-7.7-.9A3.5 3.5 0 0 0 4.5 12.5Z"/>"#
            }
            Self::Settings => {
                r#"<path d="M2.5 4.5h5.5M11.5 4.5h2M2.5 11.5h2M8 11.5h5.5"/><circle cx="9.75" cy="4.5" r="1.75"/><circle cx="6.25" cy="11.5" r="1.75"/>"#
            }
            Self::Accounts => {
                r#"<circle cx="6" cy="5.5" r="2.2"/><path d="M1.8 13c.5-2.1 2.2-3.3 4.2-3.3s3.7 1.2 4.2 3.3"/><circle cx="11.6" cy="6.2" r="1.7"/><path d="M11.4 9.8c1.5.1 2.6 1.1 2.9 2.7"/>"#
            }
        }
    }
}

const ICON_DOCS: &str = r#"<path d="M3 3.2c1.7-.5 3.4-.3 5 .8 1.6-1.1 3.3-1.3 5-.8v9c-1.7-.5-3.4-.3-5 .8-1.6-1.1-3.3-1.3-5-.8v-9Z"/><path d="M8 4v9.8"/>"#;
const ICON_DOWNLOAD: &str = r#"<path d="M8 2.5v7.5M5 7.5l3 3 3-3M3 13.5h10"/>"#;
const ICON_MORE: &str = r#"<path d="M2.5 4.5h11M2.5 8h11M2.5 11.5h11"/>"#;
const ICON_COPY: &str = r#"<path d="M5.5 5.5h6.5a1.5 1.5 0 0 1 1.5 1.5v5a1.5 1.5 0 0 1-1.5 1.5H7A1.5 1.5 0 0 1 5.5 12V5.5Z"/><path d="M10.5 5.5V4A1.5 1.5 0 0 0 9 2.5H4A1.5 1.5 0 0 0 2.5 4v5A1.5 1.5 0 0 0 4 10.5h1.5"/>"#;
const ICON_LOGOUT: &str = r#"<path d="M6.5 2.5H4A1.5 1.5 0 0 0 2.5 4v8A1.5 1.5 0 0 0 4 13.5h2.5M10.5 11l3-3-3-3M13.5 8h-7"/>"#;
const ICON_EXT: &str = r#"<path d="M6 3.5h6.5V10M12.5 3.5 4 12"/>"#;

fn svg(class: &str, paths: &str) -> String {
    format!(
        r#"<svg class="{class}" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{paths}</svg>"#
    )
}

const THEME_TOGGLE: &str = r#"<button type="button" class="app-icon-btn js-theme-toggle" aria-label="Switch between light and dark" title="Light / dark"><svg class="icon-sun" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg><svg class="icon-moon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg></button>"#;

/// One line a page says once: what a form did, or why it could not.
#[derive(Debug, Clone, Copy)]
pub struct AppNotice<'a> {
    pub text: &'a str,
    /// Whether it says something could not be done.
    pub error: bool,
}

/// What the shell is told about the account and the pages it holds.
pub struct AppShell<'a> {
    /// The section to show first: the one the address names.
    pub active: AppView,
    pub email: &'a str,
    pub is_admin: bool,
    /// The public relay URL, shown in the sidebar and copied on a click.
    pub relay_url: &'a str,
    /// Sent as `X-CSRF-Token` on every write the pages make.
    pub csrf_token: &'a str,
    /// Where the pages send virtual model and fleet calls.
    pub fleet_base: &'a str,
    /// The sections this account has, in order, with each one's markup.
    pub views: &'a [(AppView, String)],
    /// What the relay is asked for whichever page is showing, for the
    /// counts beside the navigation.
    pub always: &'a [&'a str],
    /// What the form that led to this page did, to be said once.
    pub notice: Option<AppNotice<'a>>,
    /// Extra markup for `<head>`: the pages' styles.
    pub head: &'a str,
    /// Extra markup before `</body>`: the pages' scripts.
    pub scripts: &'a str,
}

fn nav_link(view: AppView, active: AppView) -> String {
    let (class, current) = if view == active {
        (" is-active", r#" aria-current="page""#)
    } else {
        ("", "")
    };
    format!(
        r#"<a href="{path}" class="app-nav-item{class}" data-view-link="{id}"{current}>{icon}<span class="app-nav-label">{label}</span><span class="app-nav-count" id="nav-count-{id}"></span></a>"#,
        path = view.path(),
        id = view.id(),
        icon = svg("app-nav-icon", view.icon()),
        label = view.label(),
    )
}

/// The relay URL without its scheme, to fit a narrow column.
fn host_of(url: &str) -> &str {
    let url = url.trim().trim_end_matches('/');
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
}

/// The whole dashboard document.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn app_shell(shell: &AppShell<'_>) -> String {
    let active = shell.active;
    let email = html_escape(shell.email);
    let initial = html_escape(
        &shell
            .email
            .chars()
            .next()
            .map_or_else(|| "?".to_string(), |c| c.to_string()),
    );
    let relay = html_escape(shell.relay_url.trim().trim_end_matches('/'));
    let relay_host = html_escape(host_of(shell.relay_url));
    let role = if shell.is_admin {
        r#"<span class="badge badge-active">Admin</span>"#
    } else {
        ""
    };

    // What the scripts are told. `</` cannot close the script element.
    let views_json: serde_json::Map<String, serde_json::Value> = shell
        .views
        .iter()
        .map(|(view, _)| {
            (
                view.id().to_string(),
                serde_json::json!({ "path": view.path(), "label": view.label() }),
            )
        })
        .collect();
    let config = serde_json::json!({
        "csrfToken": shell.csrf_token,
        "fleetBase": shell.fleet_base,
        "relayUrl": shell.relay_url.trim().trim_end_matches('/'),
        "views": views_json,
        "always": shell.always,
        "notice": shell
            .notice
            .map(|notice| serde_json::json!({ "text": notice.text, "error": notice.error })),
    })
    .to_string()
    .replace("</", "<\\/");

    let mut side_nav = String::new();
    let mut group = None;
    for (view, _) in shell.views {
        if group.is_some_and(|g| g != view.group()) {
            side_nav.push_str(r#"<div class="app-nav-sep" role="separator"></div>"#);
        }
        group = Some(view.group());
        side_nav.push_str(&nav_link(*view, active));
    }

    // A phone's tab bar holds the first four sections; the rest are a tap
    // away, in a sheet with what the sidebar's foot holds.
    let mut tabs = String::new();
    let mut sheet = String::new();
    let mut in_sheet = false;
    for (idx, (view, _)) in shell.views.iter().enumerate() {
        if idx < 4 {
            let class = if *view == active { " is-active" } else { "" };
            let _ = write!(
                tabs,
                r#"<a href="{path}" class="app-tab{class}" data-view-link="{id}">{icon}<span>{label}</span></a>"#,
                path = view.path(),
                id = view.id(),
                icon = svg("", view.icon()),
                label = view.short_label(),
            );
        } else {
            in_sheet |= *view == active;
            sheet.push_str(&nav_link(*view, active).replace("nav-count-", "sheet-count-"));
        }
    }
    let more_class = if in_sheet { " is-active" } else { "" };

    let mut sections = String::new();
    for (view, html) in shell.views {
        let hidden = if *view == active { "" } else { " hidden" };
        let _ = write!(
            sections,
            r#"<section class="view" data-view="{id}" aria-label="{label}"{hidden}>{html}</section>"#,
            id = view.id(),
            label = view.label(),
        );
    }

    let docs_icon = svg("app-nav-icon", ICON_DOCS);
    let download_icon = svg("app-nav-icon", ICON_DOWNLOAD);
    let ext_icon = svg("app-nav-ext", ICON_EXT);
    let copy_icon = svg("", ICON_COPY);
    let logout_icon = svg("", ICON_LOGOUT);
    let more_icon = svg("", ICON_MORE);
    let head = shell.head;
    let scripts = shell.scripts;
    let page_scripts = PAGE_JS
        .iter()
        .map(|js| format!("<script>{js}</script>"))
        .collect::<Vec<_>>()
        .join("\n  ");
    let title = active.label();
    let view_id = active.id();

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
  <title>{title} — ModelRelay</title>
  <meta name="description" content="Your ModelRelay dashboard: models, machines, spend, API keys.">
  <meta name="robots" content="noindex">
  <link rel="icon" type="image/png" sizes="32x32" href="/favicon-32.png">
  <link rel="icon" type="image/png" sizes="512x512" href="/icon-512.png">
  <link rel="apple-touch-icon" sizes="180x180" href="/apple-touch-icon.png">
  <link rel="shortcut icon" href="/favicon.ico">
  <script>{THEME_INIT_JS}</script>
  <style>{BASE_CSS}</style>
  <style>{APP_CSS}</style>
  {head}
</head>
<body class="app" data-view="{view_id}">
  <a href="#app-content" class="skip-nav">Skip to content</a>
  <div class="app-layout">
    <aside class="app-side" aria-label="Dashboard">
      <a href="/dashboard" class="app-brand">
        <img src="/favicon-32.png" alt="" width="26" height="26">
        <span>Model<span class="brand-accent">Relay</span></span>
      </a>
      <nav class="app-nav" aria-label="Sections">
        {side_nav}
      </nav>
      <div class="app-side-foot">
        <nav class="app-nav" aria-label="Help">
          <a href="/docs" class="app-nav-item" target="_blank" rel="noopener">{docs_icon}<span class="app-nav-label">Docs</span>{ext_icon}</a>
          <a href="/downloads" class="app-nav-item" target="_blank" rel="noopener">{download_icon}<span class="app-nav-label">Downloads</span>{ext_icon}</a>
        </nav>
        <button type="button" class="app-endpoint" data-copy-text="{relay}" data-copy-what="Copied the relay URL" title="Copy the relay URL: {relay}">
          <span class="app-endpoint-k">Relay URL</span>
          <span class="app-endpoint-v">{relay_host}</span>
          {copy_icon}
        </button>
        <div class="app-account">
          <span class="app-avatar" aria-hidden="true">{initial}</span>
          <span class="app-account-who">
            <span class="app-account-email" title="{email}">{email}</span>
            {role}
          </span>
          {THEME_TOGGLE}
          <form method="POST" action="/logout" class="app-logout-form">
            <button type="submit" class="app-icon-btn" aria-label="Log out" title="Log out">{logout_icon}</button>
          </form>
        </div>
      </div>
    </aside>
    <div class="app-main">
      <main id="app-content" class="app-content">
        {sections}
      </main>
    </div>
  </div>

  <nav class="app-tabbar" aria-label="Sections">
    {tabs}
    <button type="button" class="app-tab{more_class}" id="app-more-tab" aria-haspopup="dialog" aria-expanded="false" aria-controls="app-more">{more_icon}<span>More</span></button>
  </nav>
  <div class="app-sheet-backdrop" id="app-more" hidden>
    <div class="app-sheet" role="dialog" aria-label="More">
      <div class="app-sheet-grip" aria-hidden="true"></div>
      <nav class="app-nav" aria-label="More sections">
        {sheet}
        <div class="app-nav-sep" role="separator"></div>
        <a href="/docs" class="app-nav-item" target="_blank" rel="noopener">{docs_icon}<span class="app-nav-label">Docs</span>{ext_icon}</a>
        <a href="/downloads" class="app-nav-item" target="_blank" rel="noopener">{download_icon}<span class="app-nav-label">Downloads</span>{ext_icon}</a>
        <button type="button" class="app-nav-item" data-copy-text="{relay}" data-copy-what="Copied the relay URL">{copy_icon_nav}<span class="app-nav-label">Copy relay URL</span></button>
      </nav>
      <div class="app-sheet-account">
        <span class="app-avatar" aria-hidden="true">{initial}</span>
        <span class="app-account-who">
          <span class="app-account-email">{email}</span>
          {role}
        </span>
        {THEME_TOGGLE}
        <form method="POST" action="/logout" class="app-logout-form">
          <button type="submit" class="btn btn-sm btn-secondary">Log out</button>
        </form>
      </div>
    </div>
  </div>

  <div class="toasts" id="app-toasts" aria-live="polite"></div>
  <script>window.__mrApp = {config};</script>
  <script>{CORE_JS}</script>
  {page_scripts}
  {scripts}
</body>
</html>"##,
        copy_icon_nav = svg("app-nav-icon", ICON_COPY),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_with(views: &[(AppView, String)], active: AppView) -> String {
        app_shell(&AppShell {
            active,
            email: "ada@example.com",
            is_admin: false,
            relay_url: "https://api.modelrelay.io/",
            csrf_token: "tok</script><script>alert(1)",
            fleet_base: "/dashboard/fleet",
            views,
            always: &["workers"],
            notice: None,
            head: "",
            scripts: "",
        })
    }

    fn all() -> Vec<(AppView, String)> {
        AppView::ALL
            .into_iter()
            .map(|view| (view, format!("<p>page-of-{}</p>", view.id())))
            .collect()
    }

    #[test]
    fn every_section_has_an_address_of_its_own() {
        let mut paths: Vec<&str> = AppView::ALL.iter().map(|view| view.path()).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), AppView::ALL.len());
        for view in AppView::ALL {
            assert_eq!(AppView::from_path(view.path()), Some(view));
            assert_eq!(AppView::from_path(&format!("{}/", view.path())), Some(view));
        }
        assert_eq!(AppView::from_path("/dashboard/workers"), None);
        assert_eq!(AppView::from_path("/"), None);
    }

    #[test]
    fn the_section_the_address_names_is_the_one_showing() {
        let html = shell_with(&all(), AppView::Spend);
        assert!(html.contains(r#"<body class="app" data-view="spend">"#));
        assert!(html.contains("<title>Spend — ModelRelay</title>"));
        // Every page is in the document, and only the named one is not hidden.
        assert!(html.contains(
            r#"<section class="view" data-view="spend" aria-label="Spend"><p>page-of-spend</p>"#
        ));
        assert_eq!(html.matches(r#"<section class="view""#).count(), 9);
        assert_eq!(html.matches(r#"" hidden><p>page-of-"#).count(), 8);
        assert!(html.contains(
            r#"<a href="/dashboard/spend" class="app-nav-item is-active" data-view-link="spend" aria-current="page">"#
        ));
    }

    #[test]
    fn the_navigation_lists_the_sections_the_account_has() {
        let some = [
            (AppView::Overview, String::new()),
            (AppView::Keys, String::new()),
            (AppView::Settings, String::new()),
        ];
        let html = shell_with(&some, AppView::Overview);
        for view in [AppView::Overview, AppView::Keys, AppView::Settings] {
            assert!(html.contains(&format!(r#"href="{}""#, view.path())));
        }
        for view in [AppView::Models, AppView::Machines, AppView::Spend] {
            assert!(!html.contains(&format!(r#"href="{}""#, view.path())));
        }
        assert!(!html.contains(">Admin<"));
    }

    #[test]
    fn the_shell_is_the_dashboards_own_and_carries_no_site_navigation() {
        let html = shell_with(&all(), AppView::Overview);
        for gone in [
            r#"class="site-nav""#,
            r#"class="site-footer""#,
            r#"id="nav-hamburger""#,
            r#"href="/setup" class="nav-item"#,
        ] {
            assert!(!html.contains(gone), "{gone}");
        }
        assert!(html.contains("prefers-color-scheme: light"));
        assert!(html.contains("js-theme-toggle"));
        assert!(html.contains("mr_theme"));
        assert!(html.contains(r#"action="/logout""#));
        assert!(html.contains(r#"data-copy-text="https://api.modelrelay.io""#));
    }

    #[test]
    fn config_cannot_close_the_script_element() {
        let html = shell_with(&all(), AppView::Overview);
        assert!(html.contains(r"tok<\/script><script>alert(1)"));
        assert!(!html.contains("tok</script>"));
    }

    #[test]
    fn the_scripts_write_no_markup_and_keep_no_credential() {
        let scripts = || std::iter::once(CORE_JS).chain(PAGE_JS);
        for js in scripts() {
            for gone in [
                "innerHTML",
                "insertAdjacentHTML",
                "document.write",
                "Authorization",
                "Bearer",
                "/admin",
            ] {
                assert!(!js.contains(gone), "{gone}");
            }
            // The one thing kept in the browser is the theme.
            for line in js.lines().filter(|line| line.contains("localStorage")) {
                assert!(line.contains("mr_theme"), "{line}");
            }
        }
        assert!(CORE_JS.contains("credentials: 'same-origin'"));
        assert!(CORE_JS.contains("headers['X-CSRF-Token'] = cfg.csrfToken"));
        // The pages talk to the relay through the shell, which is what sends
        // the session's token with a write.
        for js in PAGE_JS {
            assert!(!js.contains("fetch("), "a page asks the relay itself");
        }
    }

    #[test]
    fn a_notice_is_told_to_the_scripts_and_cannot_close_the_script() {
        let views = all();
        let with = |notice| {
            app_shell(&AppShell {
                active: AppView::Keys,
                email: "ada@example.com",
                is_admin: false,
                relay_url: "https://relay.example",
                csrf_token: "tok",
                fleet_base: "/dashboard/fleet",
                views: &views,
                always: &[],
                notice,
                head: "",
                scripts: "",
            })
        };
        assert!(with(None).contains(r#""notice":null"#));
        let said = with(Some(AppNotice {
            text: "Made the key </script><b>",
            error: true,
        }));
        assert!(said.contains(r#""notice":{"error":true,"text":"Made the key <\/script><b>"}"#));
        assert!(CORE_JS.contains("cfg.notice"));
    }

    #[test]
    fn the_model_form_sets_every_field_of_a_virtual_model() {
        let form = include_str!("app/modelform.js");
        // Each server and each cloud can be chosen.
        for offered in [
            "'vllm'",
            "'sglang'",
            "'llama_cpp'",
            "'ninfer'",
            "'basalt'",
            "'tensorrt_llm'",
            "'dockerfile'",
            "'runpod'",
            "'vast'",
            "'lium'",
            "'salad'",
            "'clore'",
        ] {
            assert!(form.contains(offered), "missing {offered}");
        }
        // Nothing a virtual model can be given is left out of the form.
        for field in [
            "model_id",
            "runtime",
            "source",
            "dockerfile",
            "image",
            "args",
            "env",
            "files",
            "port",
            "health_path",
            "context_length",
            "metadata",
            "additional_models",
            "lora_modules",
            "enabled",
            "gpu_count",
            "min_vram_gb",
            "min_cuda_version",
            "gpu_models",
            "min_cpu_cores",
            "min_ram_gb",
            "disk_gb",
            "max_hourly_usd",
            "clouds",
            "min_instances",
            "max_instances",
            "idle_timeout_secs",
            "max_concurrency",
            "scale_up_at_concurrency",
            "cold_start_timeout_secs",
            "hedge_after_secs",
            "boot_hedge_after_secs",
        ] {
            assert!(form.contains(field), "the form does not set {field}");
        }
        // The server's own options go as they are typed, for the relay to
        // split: any option at all, not a list of known ones.
        assert!(form.contains("spec.args = args.value"));
    }

    #[test]
    fn the_dashboard_surfaces_loras_aliases_cuda_boot_hedge_and_warm_leases() {
        let core = include_str!("app/core.js");
        let lib = include_str!("app/lib.js");
        let models = include_str!("app/models.js");
        let machines = include_str!("app/machines.js");
        assert!(core.contains("/fleet/leases"));
        for needle in [
            "lora_modules",
            "additional_models",
            "leasesForModel",
            "reported_cuda_version",
        ] {
            assert!(lib.contains(needle), "lib.js missing {needle}");
        }
        for needle in [
            "LoRA adapters",
            "Additional model IDs",
            "min_cuda_version",
            "boot_hedge_after_secs",
            "Active warm leases",
        ] {
            assert!(models.contains(needle), "models.js missing {needle}");
        }
        for needle in [
            "Active warm leases",
            "releaseLease",
            "reported_cuda_version",
        ] {
            assert!(machines.contains(needle), "machines.js missing {needle}");
        }
    }

    #[test]
    fn the_pages_are_for_one_account_and_never_offer_a_choice_of_which() {
        for js in PAGE_JS {
            for gone in ["scope=all", "account_id=", "/accounts", "allScopes"] {
                assert!(!js.contains(gone), "{gone}");
            }
        }
        // The administrators' page is about who has an account, and asks
        // the relay for nothing any account holds.
        let administrators = include_str!("app/accounts.js");
        for gone in ["MR.fleet", "MR.api", "MR.data"] {
            assert!(!administrators.contains(gone), "{gone}");
        }
    }

    #[test]
    fn every_page_script_is_in_the_document() {
        let html = shell_with(&all(), AppView::Overview);
        for js in PAGE_JS {
            assert!(html.contains(js.lines().next().unwrap_or_default()));
        }
    }
}
