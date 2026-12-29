use std::fmt::Write;

use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};

use super::OptionalSession;

const DOCS_CSS: &str = r"
  .docs-layout {
    display: grid; grid-template-columns: 240px minmax(0, 1fr); gap: 44px;
    padding: 40px 0 80px; align-items: start;
  }
  .docs-sidebar {
    position: sticky; top: 88px;
    background: var(--bg-surface); border: 1px solid var(--border);
    border-radius: var(--radius-lg); padding: 18px 14px;
    box-shadow: var(--shadow-card);
  }
  .docs-side-label {
    font-size: 0.7rem; font-weight: 700; text-transform: uppercase;
    letter-spacing: 0.08em; color: var(--text-muted); padding: 4px 10px 8px;
  }
  .docs-nav { display: flex; flex-direction: column; gap: 3px; }
  .docs-nav a {
    display: flex; align-items: center; justify-content: space-between;
    padding: 8px 10px; border-radius: 8px;
    font-size: 0.88rem; font-weight: 500; color: var(--text-secondary);
    text-decoration: none; transition: background 0.15s, color 0.15s;
  }
  .docs-nav a:hover { background: var(--bg-hover); color: var(--text-strong); text-decoration: none; }
  .docs-nav a.active { background: var(--accent-soft); color: var(--accent-fg); font-weight: 600; }
  .docs-side-ext {
    margin-top: 14px; padding-top: 12px; border-top: 1px solid var(--border);
    display: flex; flex-direction: column; gap: 4px;
  }

  .docs-article { min-width: 0; }
  /* A long URL or command in a sentence breaks where the line ends; it does
     not push the page wider than the screen. */
  .docs-article p code, .docs-article li code {
    overflow-wrap: break-word;
    -webkit-box-decoration-break: clone; box-decoration-break: clone;
  }
  .docs-eyebrow {
    font-size: 0.74rem; font-weight: 700; text-transform: uppercase;
    letter-spacing: 0.09em; color: var(--accent-bright); margin-bottom: 8px;
  }
  .docs-article h1 {
    font-size: 2.2rem; font-weight: 800; letter-spacing: -0.03em; line-height: 1.15;
    color: var(--text-strong); margin-bottom: 12px;
  }
  .docs-lead { font-size: 1.04rem; color: var(--text-secondary); margin-bottom: 28px; max-width: 720px; }
  .docs-article h2 {
    font-size: 1.35rem; font-weight: 700; letter-spacing: -0.02em; color: var(--text-strong);
    margin: 38px 0 12px; padding-top: 24px; border-top: 1px solid var(--border);
  }
  .docs-article h2:first-of-type { margin-top: 10px; }
  .docs-article h3 { font-size: 1.04rem; font-weight: 700; color: var(--text-strong); margin: 22px 0 8px; }
  .docs-article p { color: var(--text-secondary); margin-bottom: 14px; line-height: 1.72; }
  .docs-article ul, .docs-article ol { color: var(--text-secondary); margin: 0 0 16px 20px; line-height: 1.75; }
  .docs-article li { margin-bottom: 6px; }
  .docs-article strong { color: var(--text-strong); }

  .doc-table-wrap { overflow-x: auto; margin: 14px 0 22px; border: 1px solid var(--border); border-radius: var(--radius-md); }
  .doc-table { width: 100%; border-collapse: collapse; font-size: 0.87rem; background: var(--bg-surface); }
  .doc-table th {
    text-align: left; padding: 10px 14px; font-size: 0.74rem; font-weight: 700;
    text-transform: uppercase; letter-spacing: 0.06em; color: var(--text-muted);
    border-bottom: 1px solid var(--border); background: var(--bg-subtle);
  }
  .doc-table td { padding: 10px 14px; border-bottom: 1px solid var(--border); color: var(--text-secondary); vertical-align: top; }
  .doc-table tr:last-child td { border-bottom: none; }

  .callout {
    padding: 15px 18px; border-radius: var(--radius-md); margin: 18px 0;
    background: var(--accent-soft); border: 1px solid var(--accent-border);
    color: var(--callout-fg); font-size: 0.9rem; line-height: 1.65;
  }
  .callout strong { color: var(--text-strong); }
  .callout-warn {
    background: var(--warning-soft); border-color: rgba(217, 119, 6, 0.35); color: var(--warning-fg);
  }

  .doc-cards { display: grid; grid-template-columns: repeat(2, 1fr); gap: 14px; margin: 20px 0 28px; }
  .doc-card {
    display: block; padding: 18px 20px; background: var(--bg-surface);
    border: 1px solid var(--border); border-radius: var(--radius-md);
    text-decoration: none; transition: border-color 0.15s, transform 0.15s;
    box-shadow: var(--shadow-card);
  }
  .doc-card:hover { border-color: var(--accent-border); transform: translateY(-2px); text-decoration: none; }
  .doc-card-title { display: block; margin: 0 0 6px; font-size: 1rem; font-weight: 700; color: var(--text-strong); }
  .doc-card p { margin: 0; font-size: 0.85rem; color: var(--text-secondary); }

  .docs-pager {
    display: flex; justify-content: space-between; gap: 16px; flex-wrap: wrap;
    margin-top: 44px; padding-top: 24px; border-top: 1px solid var(--border);
  }
  .pager-link {
    display: flex; flex-direction: column; gap: 3px; padding: 12px 16px;
    background: var(--bg-surface); border: 1px solid var(--border); border-radius: var(--radius-md);
    min-width: 190px; text-decoration: none; transition: border-color 0.15s;
  }
  .pager-link:hover { border-color: var(--accent-border); text-decoration: none; }
  .pager-dir { font-size: 0.72rem; text-transform: uppercase; letter-spacing: 0.08em; color: var(--text-muted); }
  .pager-title { font-size: 0.92rem; font-weight: 600; color: var(--text-strong); }

  /* Narrow screens: the pages become one row of chips that scrolls sideways, so
     the article starts on the first screen. The other links are in the site's
     menu and footer. */
  @media (max-width: 860px) {
    .docs-layout { grid-template-columns: minmax(0, 1fr); gap: 20px; padding: 16px 0 56px; }
    .docs-sidebar {
      position: static; background: none; border: 0; box-shadow: none; border-radius: 0;
      padding: 0; margin: 0 -24px; min-width: 0;
    }
    .docs-side-label, .docs-side-ext { display: none; }
    .docs-nav {
      flex-direction: row; flex-wrap: nowrap; gap: 6px; overflow-x: auto;
      padding: 2px 24px; scrollbar-width: none; -webkit-overflow-scrolling: touch;
    }
    .docs-nav::-webkit-scrollbar { display: none; }
    .docs-nav a {
      flex: none; white-space: nowrap; padding: 7px 13px; border-radius: 999px;
      border: 1px solid var(--border); background: var(--bg-surface);
    }
    .docs-nav a.active { border-color: var(--accent-border); background: var(--accent-soft); }
    .docs-article h1 { font-size: 1.75rem; }
  }
  /* With the sidebar gone the article has the whole width: the cards stay
     two across until a phone. */
  @media (max-width: 640px) {
    .doc-cards { grid-template-columns: 1fr; }
  }
  @media (max-width: 560px) {
    .docs-sidebar { margin: 0 -16px; }
    .docs-nav { padding: 2px 16px; }
  }
  /* On a phone a table's rows become cards: the first cell heads the card and
     the others follow under it, each named for its column where there are
     more than two. A table three columns wide does not fit otherwise. */
  @media (max-width: 640px) {
    .doc-table-wrap { overflow: visible; border: 0; border-radius: 0; }
    .doc-table, .doc-table tbody, .doc-table tr, .doc-table td { display: block; }
    .doc-table { background: none; }
    .doc-table thead { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
    .doc-table tr {
      border: 1px solid var(--border); border-radius: var(--radius-md);
      background: var(--bg-surface); padding: 12px 14px; margin-bottom: 8px;
    }
    .doc-table td, .doc-table tr:last-child td { padding: 0; border: 0; overflow-wrap: anywhere; }
    .doc-table td + td { margin-top: 6px; }
    .doc-table td:first-child { color: var(--text-strong); font-weight: 600; }
    .doc-table td[data-label]::before {
      content: attr(data-label); display: block; margin-bottom: 1px;
      font-size: 0.68rem; font-weight: 700; text-transform: uppercase;
      letter-spacing: 0.06em; color: var(--text-muted);
    }
  }
";

/// Two things a narrow screen needs. The current page's chip is brought into
/// view in the row of pages, which may have scrolled it off the side. And each
/// cell of a table wider than two columns is told its column's name, which
/// heads it once the rows are shown as cards.
const DOCS_JS: &str = r"<script>
(function () {
  document.querySelectorAll('.doc-table').forEach(function (table) {
    var heads = Array.prototype.map.call(table.querySelectorAll('thead th'), function (th) { return th.textContent.trim(); });
    if (heads.length < 3) return;
    table.querySelectorAll('tbody tr').forEach(function (tr) {
      Array.prototype.forEach.call(tr.children, function (td, i) {
        if (i > 0 && heads[i]) td.setAttribute('data-label', heads[i]);
      });
    });
  });
  var nav = document.querySelector('.docs-nav');
  var here = nav && nav.querySelector('a.active');
  if (!here || nav.scrollWidth <= nav.clientWidth) return;
  nav.scrollLeft = Math.max(0, here.offsetLeft - nav.offsetLeft - (nav.clientWidth - here.offsetWidth) / 2);
})();
</script>";

struct DocPage {
    slug: &'static str,
    path: &'static str,
    nav_label: &'static str,
    title: &'static str,
    body: &'static str,
}

const PAGES: &[DocPage] = &[
    DocPage {
        slug: "",
        path: "/docs",
        nav_label: "Overview and quickstart",
        title: "Documentation",
        body: DOC_OVERVIEW,
    },
    DocPage {
        slug: "api",
        path: "/docs/api",
        nav_label: "api.modelrelay.io",
        title: "api.modelrelay.io Reference",
        body: DOC_API,
    },
    DocPage {
        slug: "pi",
        path: "/docs/pi",
        nav_label: "Pi coding agent",
        title: "Pi Coding Agent Setup",
        body: DOC_PI,
    },
    DocPage {
        slug: "workers",
        path: "/docs/workers",
        nav_label: "Desktop app and workers",
        title: "Desktop App & Workers",
        body: DOC_WORKERS,
    },
    DocPage {
        slug: "virtual-models",
        path: "/docs/virtual-models",
        nav_label: "Virtual models",
        title: "Virtual Models",
        body: DOC_VIRTUAL,
    },
    DocPage {
        slug: "self-hosting",
        path: "/docs/self-hosting",
        nav_label: "Self-hosting",
        title: "Self-Hosting ModelRelay",
        body: DOC_SELF_HOST,
    },
    DocPage {
        slug: "architecture",
        path: "/docs/architecture",
        nav_label: "Architecture and protocol",
        title: "Architecture & Protocol",
        body: DOC_ARCHITECTURE,
    },
];

async fn is_logged_in(session: Option<tower_sessions::Session>) -> bool {
    match session {
        Some(s) => s.get::<String>("user_id").await.ok().flatten().is_some(),
        None => false,
    }
}

fn render_doc(idx: usize, logged_in: bool) -> Html<String> {
    let page = &PAGES[idx];
    let mut sidebar_links = String::new();
    for (i, item) in PAGES.iter().enumerate() {
        let cls = if i == idx { " class=\"active\"" } else { "" };
        let _ = write!(
            sidebar_links,
            "<a href=\"{}\"{cls}>{}</a>",
            item.path, item.nav_label
        );
    }

    let prev_html = if idx > 0 {
        let prev = &PAGES[idx - 1];
        format!(
            r#"<a href="{}" class="pager-link"><span class="pager-dir">&larr; Previous</span><span class="pager-title">{}</span></a>"#,
            prev.path, prev.nav_label
        )
    } else {
        "<div></div>".to_string()
    };

    let next_html = if idx + 1 < PAGES.len() {
        let next = &PAGES[idx + 1];
        format!(
            r#"<a href="{}" class="pager-link" style="text-align:right;"><span class="pager-dir">Next &rarr;</span><span class="pager-title">{}</span></a>"#,
            next.path, next.nav_label
        )
    } else {
        "<div></div>".to_string()
    };

    let main_html = format!(
        r#"<div class="container">
  <div class="docs-layout">
    <aside class="docs-sidebar" aria-label="Documentation navigation">
      <div class="docs-side-label">Documentation</div>
      <nav class="docs-nav">
        {sidebar_links}
      </nav>
      <div class="docs-side-ext">
        <a href="/AGENTS.md" class="nav-item" style="font-size:0.84rem;padding:7px 10px;">AGENTS.md for agents&nbsp;&rarr;</a>
        <a href="/integrate" class="nav-item" style="font-size:0.84rem;padding:7px 10px;">Call your models &rarr;</a>
        <a href="/downloads" class="nav-item" style="font-size:0.84rem;padding:7px 10px;">Downloads &rarr;</a>
        <a href="https://github.com/ericflo/modelrelay" target="_blank" rel="noopener" class="nav-item" style="font-size:0.84rem;padding:7px 10px;">GitHub &nearr;</a>
      </div>
    </aside>

    <article class="docs-article">
      {body}
      <div class="docs-pager">
        {prev_html}
        {next_html}
      </div>
    </article>
  </div>
</div>"#,
        body = page.body
    );

    let extra_head = format!("<style>{DOCS_CSS}</style>");
    Html(modelrelay_web::templates::page_shell_full(
        page.title,
        page.path,
        &main_html,
        logged_in,
        &extra_head,
        DOCS_JS,
    ))
}

/// GET /docs — Documentation home / quickstart.
pub async fn index(OptionalSession(session): OptionalSession) -> Response {
    let logged_in = is_logged_in(session).await;
    render_doc(0, logged_in).into_response()
}

/// GET /docs/{slug} — Individual documentation page.
pub async fn page(OptionalSession(session): OptionalSession, Path(slug): Path<String>) -> Response {
    let logged_in = is_logged_in(session).await;
    if let Some(idx) = PAGES.iter().position(|p| p.slug == slug) {
        return render_doc(idx, logged_in).into_response();
    }

    let body = r#"<div style="text-align:center;padding:48px 16px;">
      <h1 style="font-size:3.5rem;font-weight:800;color:var(--accent-bright);margin-bottom:8px;">404</h1>
      <p style="color:var(--text-secondary);margin-bottom:24px;">That documentation page doesn&rsquo;t exist.</p>
      <a href="/docs" class="btn">Back to Documentation &rarr;</a>
    </div>"#;
    (
        StatusCode::NOT_FOUND,
        Html(modelrelay_web::templates::page_shell_custom(
            "404 — Doc Not Found",
            "/docs",
            body,
            logged_in,
            "",
            "",
        )),
    )
        .into_response()
}

const DOC_OVERVIEW: &str = r#"
<div class="docs-eyebrow">Documentation</div>
<h1>ModelRelay Overview &amp; Quickstart</h1>
<p class="docs-lead">ModelRelay puts one address, <code>https://api.modelrelay.io</code>, in front of every model you can run: on machines you own, which connect <em>out</em> to the relay so nothing of yours is exposed, and on GPUs the relay rents for you only while a model is in use.</p>

<div class="doc-cards">
  <a href="/docs/workers" class="doc-card">
    <span class="doc-card-title">Desktop app and workers &rarr;</span>
    <p>Connect a macOS, Linux or Windows machine running llama.cpp, Ollama, vLLM, SGLang or LM Studio.</p>
  </a>
  <a href="/docs/virtual-models" class="doc-card">
    <span class="doc-card-title">Virtual models &rarr;</span>
    <p>Models that rent a GPU from your own cloud account when a request arrives, and give it back when idle.</p>
  </a>
  <a href="/docs/api" class="doc-card">
    <span class="doc-card-title">The API &rarr;</span>
    <p>The endpoints, how to send a key, routing headers, streaming, and <code>curl</code> to copy.</p>
  </a>
  <a href="/docs/pi" class="doc-card">
    <span class="doc-card-title">Pi coding agent &rarr;</span>
    <p>Add ModelRelay as a provider that finds your models itself, with the key kept in <code>~/.pi/agent/auth.json</code>.</p>
  </a>
  <a href="/docs/self-hosting" class="doc-card">
    <span class="doc-card-title">Self-hosting &rarr;</span>
    <p>Run the relay and this dashboard yourself with Docker Compose, with TLS in front.</p>
  </a>
  <a href="/docs/architecture" class="doc-card">
    <span class="doc-card-title">Architecture and protocol &rarr;</span>
    <p>How a request is queued, routed, streamed and cancelled, and what the model-checked design guarantees.</p>
  </a>
</div>

<h2>Quickstart: a machine you own</h2>

<h3>1. Connect the machine</h3>
<p>Make an API key on <a href="/dashboard/keys">API Keys</a> in your dashboard and export it as <code>MODELRELAY_API_KEY</code>. Then install <a href="/downloads">ModelRelay Desktop</a>, or run <code>modelrelay-worker</code> beside your model server (<code>llama-server</code>, Ollama, vLLM, SGLang or LM Studio):</p>
<div class="code-shell">
  <div class="code-shell-header"><span>start a worker</span><button type="button" class="copy-btn" data-copy-target="doc-qs-1">Copy</button></div>
  <pre><code id="doc-qs-1">./modelrelay-worker \
  --proxy-url https://api.modelrelay.io \
  --api-key "$MODELRELAY_API_KEY" \
  --backend-url http://127.0.0.1:8000 \
  --models "*"</code></pre>
</div>
<p><a href="/setup">Connect a machine</a> has the same steps with your key filled in, for each system and model server, and can hand the whole job to your coding agent.</p>

<h3>2. Check it with <code>curl</code></h3>
<p>The machine&rsquo;s models should now be in your model list:</p>
<div class="code-shell">
  <div class="code-shell-header"><span>list models</span><button type="button" class="copy-btn" data-copy-target="doc-qs-2">Copy</button></div>
  <pre><code id="doc-qs-2">curl https://api.modelrelay.io/v1/models \
  -H "Authorization: Bearer $MODELRELAY_API_KEY"</code></pre>
</div>

<h3>3. Point a client at it</h3>
<p>Anything that speaks the OpenAI or Anthropic API works with the address and key above. <a href="/integrate">Call your models</a> sets up Pi, Claude Code and Codex with your key filled in; <a href="/docs/pi">Pi coding agent</a> explains the Pi provider.</p>

<h2>Quickstart: a GPU rented on demand</h2>
<ol>
  <li>Store a key for RunPod, Vast.ai, Lium, SaladCloud or Clore.ai on <a href="/dashboard/clouds">GPU Clouds</a>.</li>
  <li>On <a href="/dashboard/models">Models</a>, choose <strong>New virtual model</strong>: give it an ID, say what serves it and where its weights are.</li>
  <li>Send a request that names the model. The first one waits while a machine starts; after that it answers like any other.</li>
</ol>
<p><a href="/docs/virtual-models">Virtual models</a> has the details: what a waiting request sees, scaling, and the spending limits.</p>
"#;

const DOC_API: &str = r#"
<div class="docs-eyebrow">The API</div>
<h1>The API at <code>api.modelrelay.io</code></h1>
<p class="docs-lead"><code>https://api.modelrelay.io</code> answers the OpenAI and Anthropic APIs, and sends each request to a machine of yours that has the model: one you connected, or one rented for a virtual model.</p>

<h2>Your API key</h2>
<p>Every request to <code>/v1/*</code> needs an API key. Make one on <a href="/dashboard/keys">API Keys</a> in your dashboard. A request reaches only the machines and models of the key&rsquo;s account, and the key is never passed on to a machine or its model server. Send it either way:</p>
<ul>
  <li><code>Authorization: Bearer mr_live_...</code>, as OpenAI clients do.</li>
  <li><code>x-api-key: mr_live_...</code>, as Anthropic clients do.</li>
</ul>

<h2>Endpoints</h2>
<div class="doc-table-wrap">
  <table class="doc-table">
    <thead><tr><th>Endpoint</th><th>API</th><th>Notes</th></tr></thead>
    <tbody>
      <tr><td><code>GET /v1/models</code></td><td>OpenAI model list</td><td>Every model you can call, with what its server reports: context length, max tokens, reasoning efforts and modalities.</td></tr>
      <tr><td><code>POST /v1/chat/completions</code></td><td>OpenAI Chat Completions</td><td>One JSON answer, or a stream with <code>"stream": true</code>.</td></tr>
      <tr><td><code>POST /v1/responses</code></td><td>OpenAI Responses</td><td>Takes <code>input</code> as a string or as items, and streams events.</td></tr>
      <tr><td><code>POST /v1/messages</code></td><td>Anthropic Messages</td><td>Send <code>x-api-key</code> and <code>anthropic-version: 2023-06-01</code>.</td></tr>
      <tr><td><code>GET</code> <code>PUT /v1/routing</code></td><td>Routing settings</td><td>How your requests are spread across machines. The same settings as <a href="/dashboard/models">Models</a> in the dashboard.</td></tr>
      <tr><td><code>GET /v1/routing/stats</code></td><td>Routing counters</td><td>What your requests did: how many were routed, and how many reached a machine with the conversation still warm.</td></tr>
      <tr><td><code>/v1/virtual-models</code>, <code>/v1/fleet/*</code></td><td>Virtual models</td><td>Models that rent a GPU when a request arrives, your cloud keys and spending limits. See <a href="/docs/virtual-models">Virtual models</a>.</td></tr>
      <tr><td><code>GET /health</code></td><td>Relay health</td><td>Needs no key. JSON with <code>status</code>, <code>version</code>, <code>workers_connected</code>, <code>queue_depth</code>, <code>uptime_secs</code> and <code>models_provider</code>.</td></tr>
    </tbody>
  </table>
</div>

<h2>Examples with curl</h2>

<h3>List your models</h3>
<div class="code-shell">
  <div class="code-shell-header"><span>GET /v1/models</span><button type="button" class="copy-btn" data-copy-target="doc-api-models">Copy</button></div>
  <pre><code id="doc-api-models">curl https://api.modelrelay.io/v1/models \
  -H "Authorization: Bearer $MODELRELAY_API_KEY"</code></pre>
</div>

<h3>Chat Completions</h3>
<div class="code-shell">
  <div class="code-shell-header"><span>POST /v1/chat/completions</span><button type="button" class="copy-btn" data-copy-target="doc-api-chat">Copy</button></div>
  <pre><code id="doc-api-chat">curl https://api.modelrelay.io/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{
    "model": "qwen3.5-27b",
    "messages": [{"role": "user", "content": "Explain WebSockets in one sentence."}]
  }'</code></pre>
</div>

<h3>Chat Completions, streamed</h3>
<p><code>-N</code> stops curl buffering the output. Press <code>Ctrl+C</code> and the relay tells the machine to stop generating, so the GPU is not left finishing an answer nobody will read.</p>
<div class="code-shell">
  <div class="code-shell-header"><span>POST /v1/chat/completions (stream)</span><button type="button" class="copy-btn" data-copy-target="doc-api-stream">Copy</button></div>
  <pre><code id="doc-api-stream">curl -N https://api.modelrelay.io/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{
    "model": "qwen3.5-27b",
    "stream": true,
    "messages": [{"role": "user", "content": "Write a haiku about local GPUs."}]
  }'</code></pre>
</div>

<h3>OpenAI Responses</h3>
<div class="code-shell">
  <div class="code-shell-header"><span>POST /v1/responses</span><button type="button" class="copy-btn" data-copy-target="doc-api-resp">Copy</button></div>
  <pre><code id="doc-api-resp">curl https://api.modelrelay.io/v1/responses \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{
    "model": "qwen3.5-27b",
    "input": "List three advantages of local inference."
  }'</code></pre>
</div>

<h3>Anthropic Messages</h3>
<div class="code-shell">
  <div class="code-shell-header"><span>POST /v1/messages</span><button type="button" class="copy-btn" data-copy-target="doc-api-anth">Copy</button></div>
  <pre><code id="doc-api-anth">curl https://api.modelrelay.io/v1/messages \
  -H "Content-Type: application/json" \
  -H "x-api-key: $MODELRELAY_API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -d '{
    "model": "qwen3.5-27b",
    "max_tokens": 256,
    "messages": [{"role": "user", "content": "Hello!"}]
  }'</code></pre>
</div>

<h2>Choosing a model, and status codes</h2>
<p>The relay reads <code>model</code> from the JSON body, or from an <code>X-Model</code> header when the body has none. If your workers are named in groups, with <code>provider</code> in their configuration, a request can ask for one group with <code>X-Provider: home-rig</code> or <code>"provider": "home-rig"</code> in the body.</p>
<div class="doc-table-wrap">
  <table class="doc-table">
    <thead><tr><th>Status</th><th>What it means</th></tr></thead>
    <tbody>
      <tr><td><code>400 Bad Request</code></td><td>The request names no model, in the body or in <code>X-Model</code>.</td></tr>
      <tr><td><code>401 Unauthorized</code></td><td>The API key is missing, wrong or revoked.</td></tr>
      <tr><td><code>413 Payload Too Large</code></td><td>The request is larger than the relay accepts: 64 MiB unless a relay of your own is set otherwise.</td></tr>
      <tr><td><code>502 Bad Gateway</code></td><td>The machine&rsquo;s model server returned an error, or could not be reached.</td></tr>
      <tr><td><code>503 Service Unavailable</code></td><td>No machine of your account has the model, the queue is full, or the request waited in the queue too long.</td></tr>
      <tr><td><code>504 Gateway Timeout</code></td><td>The machine did not answer in time.</td></tr>
    </tbody>
  </table>
</div>

<h2 id="oauth">Signing people in from your own app</h2>
<p>An app of your own, in a browser or on a desktop, can get a person&rsquo;s API key without asking them to paste one. It sends them to ModelRelay to approve, and gets the key back. This is OAuth 2.0 with PKCE (<code>S256</code>); <a href="https://chat.neuralcolumn.com" target="_blank" rel="noopener">chat.neuralcolumn.com</a> signs in this way.</p>
<ol>
  <li>Make a random 32-byte <code>code_verifier</code>, compute <code>code_challenge = BASE64URL(SHA256(code_verifier))</code>, and send the browser to:<br>
    <code>https://modelrelay.io/oauth/authorize?callback_url=https://your.app/&amp;code_challenge=...&amp;code_challenge_method=S256&amp;state=...&amp;key_label=Your+App</code>
  </li>
  <li>When the person approves, ModelRelay sends the browser back to <code>callback_url?code=...&amp;state=...</code>, or to <code>?error=access_denied</code> if they cancel.</li>
  <li>Trade the code, which works once, for the key. <code>POST https://modelrelay.io/api/v1/auth/keys</code> (or <code>POST /oauth/token</code>) can be called straight from a browser:</li>
</ol>
<div class="code-shell">
  <div class="code-shell-header"><span>POST https://modelrelay.io/api/v1/auth/keys</span><button type="button" class="copy-btn" data-copy-target="doc-api-oauth">Copy</button></div>
  <pre><code id="doc-api-oauth">curl -X POST https://modelrelay.io/api/v1/auth/keys \
  -H "Content-Type: application/json" \
  -d '{
    "code": "mrc_...",
    "code_verifier": "...",
    "code_challenge_method": "S256"
  }'
# Returns: {"key":"mr_live_...","access_token":"mr_live_...","token_type":"Bearer","api_base_url":"https://api.modelrelay.io/v1"}</code></pre>
</div>
"#;

const DOC_PI: &str = r#"
<div class="docs-eyebrow">Coding agents</div>
<h1>Set up the Pi coding agent</h1>
<p class="docs-lead">Add ModelRelay to Pi (<code>@earendil-works/pi-coding-agent</code>) as a provider. Pi then lists your models as they are right now, and your API key stays in <code>~/.pi/agent/auth.json</code>.</p>

<div class="callout">
  <strong>Nothing about a model is typed in by hand</strong><br>
  The relay passes on what your model server says about each model in <code>/v1/models</code>: context length, max output tokens, reasoning efforts, whether it takes images, and <code>compat</code>. Pi reads them each time it refreshes its models, so there is no model list or context size to keep up to date.
</div>

<h2>1. Install Pi</h2>
<div class="code-shell">
  <div class="code-shell-header"><span>macOS / Linux</span><button type="button" class="copy-btn" data-copy-target="doc-pi-install">Copy</button></div>
  <pre><code id="doc-pi-install">curl -fsSL https://pi.dev/install.sh | sh</code></pre>
</div>
<p>In Windows PowerShell, run <code>powershell -c "irm https://pi.dev/install.ps1 | iex"</code>. With npm (Node 22.19 or newer): <code>npm install -g --ignore-scripts @earendil-works/pi-coding-agent</code>.</p>

<h2>2. Add the ModelRelay provider</h2>
<p>One command downloads the provider file (<a href="/pi/modelrelay.ts">read its source</a>). With it Pi asks the relay which models you have and what each can do, so nothing goes in <code>models.json</code>. It understands what <strong>llama.cpp</strong> (<code>/props</code> and router mode), <strong>vLLM</strong> (<code>max_model_len</code> and thinking templates), <strong>LM Studio</strong> (<code>/api/v1/models</code> and <code>/api/v0/models</code>), <strong>Ollama</strong> (<code>/api/show</code>) and other OpenAI-compatible servers report:</p>
<div class="code-shell">
  <div class="code-shell-header"><span>shell</span><button type="button" class="copy-btn" data-copy-target="doc-pi-ext">Copy</button></div>
  <pre><code id="doc-pi-ext">curl -fsSL https://modelrelay.io/pi/modelrelay.ts \
  --create-dirs -o ~/.pi/agent/extensions/modelrelay.ts</code></pre>
</div>
<p>For a relay of your own, keep the same file and set <code>export MODELRELAY_BASE_URL=https://relay.example.com/v1</code>, or <code>providers.modelrelay.baseUrl</code> in <code>~/.pi/agent/models.json</code>.</p>

<h2>3. Sign in</h2>
<p>Start Pi and run <code>/login modelrelay</code>. It opens ModelRelay in your browser, and once you approve, Pi writes the key to <code>~/.pi/agent/auth.json</code> itself. To write it by hand instead, add a <code>"modelrelay"</code> entry to that file:</p>
<div class="code-shell">
  <div class="code-shell-header"><span>~/.pi/agent/auth.json</span><button type="button" class="copy-btn" data-copy-target="doc-pi-auth">Copy</button></div>
  <pre><code id="doc-pi-auth">{
  "modelrelay": {
    "type": "api_key",
    "key": "mr_live_your_api_key"
  }
}</code></pre>
</div>
<p>Make the file readable only by you with <code>chmod 600 ~/.pi/agent/auth.json</code>. To keep the key in the macOS Keychain or a password manager rather than in the file, start <code>key</code> with <code>!</code> and a command that prints it, such as <code>"!security find-generic-password -ws 'modelrelay'"</code>.</p>

<h2>4. Start Pi and pick a model</h2>
<div class="code-shell">
  <div class="code-shell-header"><span>shell</span><button type="button" class="copy-btn" data-copy-target="doc-pi-verify">Copy</button></div>
  <pre><code id="doc-pi-verify">pi   # starts Pi, which fetches your ModelRelay models
# Once Pi has started, or /model has been opened, the saved list is there for commands too:
pi --list-models modelrelay</code></pre>
</div>
<p>In Pi, <code>/model</code> refreshes the list and picks a model, and <code>Ctrl+S</code> makes it your default. <code>/thinking</code>, or <code>Shift+Tab</code>, steps through the reasoning efforts your server offers for it. <code>pi update --models</code> updates only Pi&rsquo;s built-in providers, not this one: starting <code>pi</code> or opening <code>/model</code> is what refreshes ModelRelay.</p>

<h2 id="metadata">Where Pi gets each setting</h2>
<p>The relay passes on, whole, the JSON your model server returns for each model in <code>GET /v1/models</code>. <code>modelrelay.ts</code> reads Pi&rsquo;s settings from it:</p>
<div class="doc-table-wrap">
  <table class="doc-table">
    <thead><tr><th>Pi setting</th><th>Read from, in <code>/v1/models</code></th></tr></thead>
    <tbody>
      <tr><td><code>contextWindow</code></td><td><code>context_length</code>, <code>context_window</code>, <code>max_model_len</code>, <code>meta.n_ctx</code>, <code>n_ctx</code>, <code>top_provider.context_length</code></td></tr>
      <tr><td><code>maxTokens</code></td><td><code>max_output_tokens</code>, <code>max_completion_tokens</code>, <code>max_tokens</code>, <code>top_provider.max_completion_tokens</code></td></tr>
      <tr><td><code>reasoning</code> &amp; <code>thinkingLevelMap</code></td><td><code>thinkingLevelMap</code> / <code>thinking_level_map</code>, <code>reasoning_efforts</code> / <code>supported_reasoning_efforts</code> / <code>thinking_levels</code>, <code>reasoning</code>, <code>capabilities.reasoning</code>, or <code>supported_parameters</code></td></tr>
      <tr><td><code>input</code> (vision)</td><td><code>architecture.input_modalities</code> (<code>"image"</code>), <code>capabilities.vision</code>, or <code>meta.multimodal</code></td></tr>
      <tr><td><code>compat</code></td><td>Defaults for a local OpenAI-compatible server (<code>supportsUsageInStreaming: true</code>, <code>supportsReasoningEffort</code>, <code>thinkingFormat</code>), with whatever <code>compat</code> the server reports laid over them</td></tr>
    </tbody>
  </table>
</div>

<h2 id="overrides">Overriding a model&rsquo;s settings</h2>
<p>If a server leaves something out of <code>/v1/models</code>, or you want your own sampling or a token budget such as <code>thinkingTokenBudgetField</code>, set <code>modelOverrides</code> for that model in <code>~/.pi/agent/models.json</code>. No API key goes in that file:</p>
<div class="code-shell">
  <div class="code-shell-header"><span>~/.pi/agent/models.json (optional)</span><button type="button" class="copy-btn" data-copy-target="doc-pi-overrides">Copy</button></div>
  <pre><code id="doc-pi-overrides">{
  "$schema": "https://pi.dev/schemas/models.schema.json",
  "providers": {
    "modelrelay": {
      "modelOverrides": {
        "qwen3.5-27b": {
          "contextWindow": 131072,
          "maxTokens": 32768,
          "reasoning": true,
          "thinkingLevelMap": { "off": "none", "minimal": null, "low": "low", "medium": "medium", "high": "high" }
        }
      }
    }
  }
}</code></pre>
</div>

<h2>If something is wrong</h2>
<ul>
  <li><strong><code>/model</code> shows no ModelRelay models.</strong> Check that the relay has some: <code>curl https://api.modelrelay.io/v1/models -H "Authorization: Bearer $MODELRELAY_API_KEY"</code>. Then start <code>pi</code> and run <code>/model</code>. <code>pi update --models</code> does not refresh this provider, and <code>pi --list-models</code> reads the list last saved in <code>~/.pi/agent/models-store.json</code>.</li>
  <li><strong>A model&rsquo;s context length or reasoning efforts changed on the server.</strong> The worker picks the change up by itself. In Pi, open <code>/model</code> or run <code>/reload</code> to fetch it.</li>
</ul>
"#;

const DOC_WORKERS: &str = r#"
<div class="docs-eyebrow">Machines you own</div>
<h1>The desktop app and the worker</h1>
<p class="docs-lead">A worker runs beside your model server (<code>llama-server</code>, Ollama, vLLM, SGLang or LM Studio) and connects it to the relay. It dials out, so the machine opens no port. It joins with an API key, and its models belong to that key&rsquo;s account.</p>
<p>There are two ways to run one. Both do the same job; <a href="/setup">Connect a machine</a> walks through either with your own details filled in.</p>

<h2>The desktop app</h2>
<p>For a machine you sit at. Get it from <a href="/downloads">Downloads</a>, start it, open <strong>Settings</strong> from its menu bar or tray icon, and fill in:</p>
<ul>
  <li><strong>Backend URL:</strong> where your model server listens, such as <code>http://127.0.0.1:8000</code> (llama.cpp, vLLM), <code>http://127.0.0.1:11434</code> (Ollama) or <code>http://127.0.0.1:1234</code> (LM Studio).</li>
  <li><strong>Relay Server URL:</strong> <code>https://api.modelrelay.io</code>, or the address of your own relay.</li>
  <li><strong>API Key:</strong> one from <a href="/dashboard/keys">API Keys</a> in your dashboard.</li>
  <li><strong>Models:</strong> leave <code>*</code> to offer every model the server has.</li>
</ul>
<p>The app looks for a signed update when it starts, and when you choose <strong>Check for Updates&hellip;</strong>.</p>

<h2>The <code>modelrelay-worker</code> command</h2>
<p>For a server, or any machine without a desktop. Get the binary from <a href="/downloads#cli">Downloads</a> and write a <code>worker.toml</code>:</p>
<div class="code-shell">
  <div class="code-shell-header"><span>worker.toml</span><button type="button" class="copy-btn" data-copy-target="doc-w-toml">Copy</button></div>
  <pre><code id="doc-w-toml">proxy_url = "https://api.modelrelay.io"
api_key = "mr_live_your_api_key"
worker_name = "workstation-4090"
backend_url = "http://127.0.0.1:8000"
models = ["*"]
max_concurrency = 4</code></pre>
</div>
<div class="code-shell">
  <div class="code-shell-header"><span>start the worker</span><button type="button" class="copy-btn" data-copy-target="doc-w-run">Copy</button></div>
  <pre><code id="doc-w-run">./modelrelay-worker --config worker.toml</code></pre>
</div>

<h2>The worker&rsquo;s settings</h2>
<p>Each is an environment variable, as below. <code>worker.toml</code> takes the same settings in lower case, with <code>api_key</code> for the key and <code>provider</code> for the group name. An environment variable wins over the file.</p>
<div class="doc-table-wrap">
  <table class="doc-table">
    <thead><tr><th>Variable</th><th>Default</th><th>What it does</th></tr></thead>
    <tbody>
      <tr><td><code>PROXY_URL</code></td><td><code>http://127.0.0.1:8080</code></td><td>The relay&rsquo;s address: <code>https://api.modelrelay.io</code>, or your own.</td></tr>
      <tr><td><code>MODELRELAY_API_KEY</code></td><td><em>required</em></td><td>An API key of your account. The worker serves that account and no other.</td></tr>
      <tr><td><code>BACKEND_URL</code></td><td><code>http://127.0.0.1:8000</code></td><td>Where your model server listens.</td></tr>
      <tr><td><code>WORKER_NAME</code></td><td><code>worker</code></td><td>The machine&rsquo;s name in the dashboard and in logs.</td></tr>
      <tr><td><code>MODELS</code></td><td><code>default</code></td><td>Model IDs separated by commas, or <code>*</code> to offer whatever the server lists in <code>/v1/models</code>.</td></tr>
      <tr><td><code>PROVIDER_NAME</code></td><td><code>local</code></td><td>A group name for this worker. A request can ask for one group; see <a href="/docs/api">the API</a>.</td></tr>
      <tr><td><code>MAX_CONCURRENCY</code></td><td><code>1</code></td><td>How many requests this machine takes at once.</td></tr>
      <tr><td><code>ENDPOINT_PREFIXES</code></td><td><em>any</em></td><td>The API paths this worker answers, separated by commas, such as <code>/v1/chat,/v1/messages</code>.</td></tr>
      <tr><td><code>MODELS_POLL_INTERVAL_SECS</code></td><td><code>30</code></td><td>With <code>MODELS</code> of <code>*</code>, how many seconds pass before the server&rsquo;s model list is read again. <code>0</code> turns that off.</td></tr>
      <tr><td><code>MAX_BODY_MB</code></td><td><code>64</code></td><td>The largest request, in MiB. The WebSocket limit follows it, at <code>2 * MAX_BODY_MB + 1</code> MiB, to leave room for JSON encoding.</td></tr>
      <tr><td><code>MAX_WS_MESSAGE_MB</code></td><td><code>129</code></td><td>The largest WebSocket message, in MiB, set directly rather than worked out from <code>MAX_BODY_MB</code>.</td></tr>
      <tr><td><code>LOG_LEVEL</code></td><td><code>info</code></td><td><code>trace</code>, <code>debug</code>, <code>info</code>, <code>warn</code> or <code>error</code>.</td></tr>
    </tbody>
  </table>
</div>

<h2>Stopping a worker, and starting it at boot</h2>
<p>Stop a worker with <code>SIGTERM</code>, <code>systemctl stop</code> or <code>Stop-Service</code> and it finishes what it has first: the relay sends it nothing new, and the requests already running complete before it disconnects. <a href="/setup">Connect a machine</a> has the <code>systemd</code>, <code>launchd</code> and Windows Service files to start it at boot.</p>
"#;

const DOC_VIRTUAL: &str = r#"
<div class="docs-eyebrow">GPUs rented on demand</div>
<h1>Virtual models</h1>
<p class="docs-lead">A virtual model is a model ID with no machine behind it. When a request for it arrives, the relay rents a GPU from one of your own cloud accounts, starts the model there, and gives the machine back once it has been idle. Nothing is rented, and nothing is spent, until a request names the model.</p>

<h2>What you need</h2>
<ul>
  <li>An account with a GPU cloud: <strong>RunPod</strong>, <strong>Vast.ai</strong>, <strong>Lium</strong>, <strong>SaladCloud</strong> or <strong>Clore.ai</strong>. The cloud bills you directly, and ModelRelay adds nothing to it.</li>
  <li>That cloud&rsquo;s API key, stored on <a href="/dashboard/clouds">GPU Clouds</a> in your dashboard. The relay checks the key when you save it and never shows it again. With several clouds, each launch goes to whichever offers the cheapest machine that fits.</li>
</ul>

<h2>Make one</h2>
<p>On <a href="/dashboard/models">Models</a>, choose <strong>New virtual model</strong>. Three things are needed; everything else has a default.</p>
<div class="doc-table-wrap"><table class="doc-table">
  <thead><tr><th>Field</th><th>What it is</th></tr></thead>
  <tbody>
    <tr><td><strong>Model ID</strong></td><td>The name clients send as <code>model</code>, such as <code>acme/chat</code>.</td></tr>
    <tr><td><strong>Served&nbsp;by</strong></td><td>vLLM, SGLang, llama.cpp, NInfer, Basalt, TensorRT-LLM, or a Dockerfile of your own.</td></tr>
    <tr><td><strong>Weights</strong></td><td>A Hugging Face path (<code>org/model</code>, or <code>org/model-GGUF:Q4_K_M</code> for llama.cpp), or a URL to the files. NInfer takes one <code>.ninfer</code> file or the Muse preset below. Basalt needs a single <code>.basalt</code> pack and an RTX Blackwell GPU. TensorRT-LLM takes a supported model repository or directory. A Dockerfile need not have any.</td></tr>
  </tbody>
</table></div>
<p>For Muse Glimmer, choose <strong>NInfer</strong> and then <strong>Use Muse Glimmer 1.5 · RTX 4090</strong>. The rented machine builds a verified pack from Unsloth UD-IQ4_XS with vision and DFlash2. Four slots share 3,640 MiB of int8 KV cache. Each request can reach 262,144 tokens, though large prompts may queue. Supply a prebuilt <code>.ninfer</code> file to skip conversion on a new machine.</p>
<p><strong>See what this would rent</strong> lists the machines that match right now, cheapest first, without renting anything. <strong>Server options</strong> takes any argument, environment variable or file for the model server, exactly as you type it.</p>
<p>The same with an API key:</p>
<div class="code-shell">
  <div class="code-shell-header"><span>register a model</span><button type="button" class="copy-btn" data-copy-target="doc-vm-1">Copy</button></div>
  <pre><code id="doc-vm-1">curl -X POST https://api.modelrelay.io/v1/virtual-models \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model_id": "acme/chat",
    "type": "vllm",
    "source": "Qwen/Qwen2.5-7B-Instruct",
    "constraints": {"min_vram_gb": 24}
  }'</code></pre>
</div>

<h2>What a request sees</h2>
<p>A request for a model that is already running is an ordinary request.</p>
<p>A request for one that is cold waits in the queue, and that is what starts a machine. A cold start takes as long as the cloud needs to hand over a machine, plus downloading and loading the weights: often a few minutes, more for a large model. The request waits for up to 15 minutes unless you change that on the model.</p>
<p>Many clients give up sooner. Nothing is lost: the machine keeps starting, and stays for its idle time once it is up, so a retry is answered. When the relay itself stops waiting it answers <code>503</code> with <code>Retry-After: 30</code>.</p>
<p>A model that cannot start is refused at once, with the reason: no usable cloud key, a spending limit reached, the model or renting turned off, or three failed launches in a row. The same reason is beside the model in the dashboard.</p>
<div class="callout"><strong>Listing models rents nothing.</strong> <code>/v1/models</code> lists every virtual model that is turned on, whether or not a machine is running, so a client that polls the list never keeps a GPU rented.</div>

<h2>The machine, and how many</h2>
<p>These are the fields of the form, with what each does when left alone.</p>
<div class="doc-table-wrap"><table class="doc-table">
  <thead><tr><th>Field</th><th>Default</th><th>What it does</th></tr></thead>
  <tbody>
    <tr><td><strong>GPUs</strong></td><td>1</td><td>GPUs in the machine.</td></tr>
    <tr><td><strong>Memory on each GPU</strong></td><td>24 GB</td><td>The least VRAM each GPU must have.</td></tr>
    <tr><td><strong>Pay at most</strong></td><td>The account&rsquo;s limit</td><td>The most this model&rsquo;s machine may cost per hour.</td></tr>
    <tr><td><strong>Always keep</strong></td><td>0</td><td>Machines kept rented with no requests. Above 0 costs money around the clock.</td></tr>
    <tr><td><strong>Rent at most</strong></td><td>1</td><td>The most machines at once. Set this above 1 to allow scaling up.</td></tr>
    <tr><td><strong>Give back after idle for</strong></td><td>10 minutes</td><td>How long a machine with nothing to do is kept.</td></tr>
    <tr><td><strong>Requests at once per machine</strong></td><td>1 for NInfer and Basalt, 4 for llama.cpp and Dockerfile, 16 for vLLM, SGLang and TensorRT-LLM</td><td>How many requests one machine can serve at a time.</td></tr>
    <tr><td><strong>Start another machine at</strong></td><td>Wait for overflow</td><td>Set <code>scaling.scale_up_at_concurrency</code> to start another machine when queued and active requests reach this average per machine. With a limit of 16 and a threshold of 12, the second machine starts at 12 requests and the third at 24. Each can still serve 16 at once.</td></tr>
    <tr><td><strong>Sustain demand for (seconds)</strong></td><td>0</td><td>Set <code>scaling.scale_up_sustain_secs</code> to require this many seconds of demand before each extra machine starts. A dip below the threshold resets the timer. Cold starts and minimums stay immediate.</td></tr>
  </tbody>
</table></div>
<p>CPU, system memory, disk, particular GPU models and particular clouds can be set too. Everything is a minimum except the price.</p>

<h2>Spending limits, and the off switch</h2>
<p><a href="/dashboard/spend">Spend</a> shows what is rented now, what it costs per hour, and spend by day, by cloud and by model. Its limits apply before anything is rented:</p>
<div class="doc-table-wrap"><table class="doc-table">
  <thead><tr><th>Limit</th><th>Default</th><th>What it does</th></tr></thead>
  <tbody>
    <tr><td><strong>Machines at once</strong></td><td>8</td><td>Across every virtual model of the account.</td></tr>
    <tr><td><strong>Total per hour</strong></td><td>$10</td><td>The hourly price of everything rented, added up.</td></tr>
    <tr><td><strong>One machine</strong></td><td>$4 an hour</td><td>A dearer machine is never rented.</td></tr>
    <tr><td><strong>Per day</strong></td><td>None</td><td>Spend in a UTC day after which nothing new is rented.</td></tr>
  </tbody>
</table></div>
<div class="callout callout-warn"><strong>Turning renting off is a stop, not a pause.</strong> Nothing new is rented, requests for the affected models are refused, and machines already running are given back straight away. The same goes for turning off one model.</div>
<p>The costs shown are each machine&rsquo;s hourly price for the time it was rented, plus any fixed fee the cloud charges per rental. They are an estimate, and the cloud&rsquo;s own bill is the final word.</p>

<h2>Where to look</h2>
<ul>
  <li><a href="/dashboard/models">Models</a>: every model in one list, with its state, its machines and the command it runs.</li>
  <li><a href="/dashboard/machines">Machines</a>: what is rented now and what each machine is doing, with the end of its boot log, and what was rented before.</li>
  <li><a href="/dashboard/spend">Spend</a>: cost, limits and the off switch.</li>
  <li><a href="/dashboard/clouds">GPU Clouds</a>: the cloud keys and whether each still works.</li>
</ul>

<h2>API</h2>
<p>Everything the dashboard does can be scripted with an API key of the account.</p>
<div class="doc-table-wrap"><table class="doc-table">
  <thead><tr><th>Method</th><th>Path</th><th>What it does</th></tr></thead>
  <tbody>
    <tr><td><code>GET</code> <code>POST</code></td><td><code>/v1/virtual-models</code></td><td>List the models with their state, or register one.</td></tr>
    <tr><td><code>GET</code> <code>PUT</code> <code>DELETE</code></td><td><code>/v1/virtual-models/{id}</code></td><td>Read, create or replace, or remove one. Removing it ends its machines.</td></tr>
    <tr><td><code>GET</code></td><td><code>/v1/fleet/credentials</code></td><td>Which clouds have a key, and how the last check went.</td></tr>
    <tr><td><code>PUT</code> <code>DELETE</code></td><td><code>/v1/fleet/credentials/{cloud}</code></td><td>Store or remove a cloud key.</td></tr>
    <tr><td><code>GET</code> <code>PUT</code></td><td><code>/v1/fleet/settings</code></td><td>The limits and the off switch.</td></tr>
    <tr><td><code>GET</code></td><td><code>/v1/fleet/instances</code></td><td>Machines rented now; <code>?include_ended=true</code> adds history.</td></tr>
    <tr><td><code>DELETE</code></td><td><code>/v1/fleet/instances/{id}</code></td><td>Give one machine back now.</td></tr>
    <tr><td><code>GET</code></td><td><code>/v1/fleet/spend</code></td><td>Spend today, over 7 and 30 days and in total, by cloud, model and day.</td></tr>
    <tr><td><code>POST</code></td><td><code>/v1/fleet/offers</code></td><td>The machines available now for a set of requirements, cheapest first. Rents nothing.</td></tr>
  </tbody>
</table></div>
<p>The <a href="https://github.com/ericflo/modelrelay/blob/main/docs/virtual-models.md" target="_blank" rel="noopener">full reference on GitHub</a> covers every field, serving a model from a URL or a Dockerfile, measuring cold starts, and what each cloud is like.</p>
"#;

const DOC_SELF_HOST: &str = r#"
<div class="docs-eyebrow">Open source</div>
<h1>Self-hosting ModelRelay</h1>
<p class="docs-lead">ModelRelay is MIT-licensed. A relay you run yourself is the same two programs the hosted service runs: the relay (<code>modelrelay-server</code>) and this dashboard, plus Postgres. Docker Compose starts all three on any small VPS or internal server.</p>

<h2>Start it with Docker Compose</h2>
<div class="code-shell">
  <div class="code-shell-header"><span>start the relay, the dashboard and Postgres</span><button type="button" class="copy-btn" data-copy-target="doc-sh-docker">Copy</button></div>
  <pre><code id="doc-sh-docker">git clone https://github.com/ericflo/modelrelay.git
cd modelrelay
cp .env.example .env   # set POSTGRES_PASSWORD and MODELRELAY_INTERNAL_SECRET
docker compose up -d   # relay on :8080, dashboard on :8081</code></pre>
</div>
<p>When other machines connect, set <code>PUBLIC_RELAY_URL</code> and <code>PUBLIC_SITE_URL</code> in <code>.env</code> to the addresses they use.</p>

<h2>Make the first account</h2>
<p>Open the dashboard at <code>http://localhost:8081</code> and sign up. The first account made is the administrator. After that registration is closed. On the <strong>Accounts</strong> page an administrator opens registration, or makes accounts for people with an email and a first password. An administrator can also make another account an administrator and set an account&rsquo;s password.</p>
<p>Accounts differ only in being an administrator or not. Everything on the relay belongs to exactly one account: API keys, connected workers and their models, routing settings, and virtual models. No account sees another&rsquo;s.</p>

<h2>API keys, machines and requests</h2>
<p>Each account makes its own keys on the dashboard&rsquo;s <strong>API Keys</strong> page and can revoke any of them. One kind of key does everything for its account: a worker joins with it, and a client sends it.</p>
<div class="code-shell">
  <div class="code-shell-header"><span>start a worker, then send a request</span><button type="button" class="copy-btn" data-copy-target="doc-sh-key">Copy</button></div>
  <pre><code id="doc-sh-key">export MODELRELAY_API_KEY=mr_live_...

./modelrelay-worker \
  --proxy-url http://localhost:8080 \
  --backend-url http://127.0.0.1:8000 \
  --models "*"

curl http://localhost:8080/v1/models \
  -H "Authorization: Bearer $MODELRELAY_API_KEY"</code></pre>
</div>
<p>A request without a valid key is answered <code>401</code>, and a worker without one is refused.</p>

<h2>The relay&rsquo;s settings</h2>
<div class="doc-table-wrap">
  <table class="doc-table">
    <thead><tr><th>Variable</th><th>Default</th><th>What it does</th></tr></thead>
    <tbody>
      <tr><td><code>LISTEN_ADDR</code></td><td><code>127.0.0.1:8080</code></td><td>The address the relay listens on.</td></tr>
      <tr><td><code>DATABASE_URL</code></td><td><em>none</em></td><td>PostgreSQL URL where API keys, routing settings and virtual model state are kept. Without it keys live in memory and are lost at restart.</td></tr>
      <tr><td><code>MODELRELAY_INTERNAL_SECRET</code></td><td><em>none</em></td><td>The secret shared with the dashboard. A link between the two programs, not a login: nobody types it anywhere, and no worker or request is accepted with it.</td></tr>
      <tr><td><code>PROVIDER_NAME</code></td><td><code>local</code></td><td>Provider name used for worker routing and request dispatch.</td></tr>
      <tr><td><code>MAX_QUEUE_LEN</code></td><td><code>100</code></td><td>How many requests may wait at once. Past that a request is answered <code>503</code>. <code>0</code> sets no limit.</td></tr>
      <tr><td><code>QUEUE_TIMEOUT_SECS</code></td><td><code>30</code></td><td>How many seconds a request may wait in the queue before it is answered <code>503</code>.</td></tr>
      <tr><td><code>REQUEST_TIMEOUT_SECS</code></td><td><code>300</code></td><td>How many seconds the relay waits for a machine&rsquo;s answer, or for the next piece of a stream.</td></tr>
      <tr><td><code>MAX_BODY_MB</code></td><td><code>64</code></td><td>The largest request, in MiB. A larger one is answered <code>413</code>.</td></tr>
      <tr><td><code>MAX_WS_MESSAGE_MB</code></td><td><code>129</code></td><td>The largest WebSocket message, in MiB. Unless set it is <code>2 * MAX_BODY_MB + 1</code>, to leave room for JSON encoding.</td></tr>
      <tr><td><code>LOG_LEVEL</code></td><td><code>info</code></td><td>How much is logged. <code>RUST_LOG</code> wins if it is set.</td></tr>
      <tr><td><code>ROUTING_CONFIG_PATH</code></td><td><em>none</em></td><td>JSON file for routing settings when <code>DATABASE_URL</code> is not set.</td></tr>
      <tr><td><code>CORS_ALLOWED_ORIGINS</code></td><td><em>any origin</em></td><td>Comma-separated origins that may call <code>/v1/*</code> and <code>/health</code> from a browser, or <code>none</code>.</td></tr>
      <tr><td><code>TRUST_PROXY_HEADERS</code></td><td><code>false</code></td><td>Trust <code>X-Forwarded-For</code> / <code>Forwarded</code> when rate-limiting failed worker sign-ins. Only behind a reverse proxy you control.</td></tr>
      <tr><td><code>MODELRELAY_PUBLIC_URL</code></td><td><em>none</em></td><td>URL rented GPU machines use to reach the relay. Virtual models rent nothing without it.</td></tr>
      <tr><td><code>MODELRELAY_FLEET_STATE</code></td><td><em>none</em></td><td>JSON file for virtual model state when <code>DATABASE_URL</code> is not set.</td></tr>
      <tr><td><code>MODELRELAY_SECRETS_KEY</code></td><td><em>none</em></td><td>Passphrase that encrypts stored GPU cloud keys.</td></tr>
      <tr><td><code>MODELRELAY_FLEET_WORKER_URL</code></td><td><em>none</em></td><td>Where rented machines download <code>modelrelay-worker</code>, tried before the GitHub release.</td></tr>
      <tr><td><code>MODELRELAY_FLEET_WORKER_BINARY</code></td><td><em>none</em></td><td>A Linux x86-64 <code>modelrelay-worker</code> this relay serves to its rented machines.</td></tr>
    </tbody>
  </table>
</div>

<h2>The dashboard&rsquo;s settings</h2>
<div class="doc-table-wrap">
  <table class="doc-table">
    <thead><tr><th>Variable</th><th>Default</th><th>What it does</th></tr></thead>
    <tbody>
      <tr><td><code>DATABASE_URL</code></td><td><em>none</em></td><td>PostgreSQL URL of the dashboard&rsquo;s own database, separate from the relay&rsquo;s.</td></tr>
      <tr><td><code>MODELRELAY_RELAY_URL</code></td><td><em>none</em></td><td>Where the dashboard reaches the relay, e.g. <code>http://relay:8080</code>.</td></tr>
      <tr><td><code>MODELRELAY_INTERNAL_SECRET</code></td><td><em>none</em></td><td>The secret shared with the relay. The same value on both.</td></tr>
      <tr><td><code>PUBLIC_RELAY_URL</code></td><td><code>https://api.modelrelay.io</code></td><td>The relay address people and their machines use.</td></tr>
      <tr><td><code>PUBLIC_SITE_URL</code></td><td><code>https://modelrelay.io</code></td><td>The dashboard address people use. The sign-in cookie is marked <code>Secure</code> only when this is an <code>https://</code> address. Set it: a site left at the default takes itself for the hosted one, and shows the project&rsquo;s front page at <code>/</code> where yours leads to the dashboard.</td></tr>
      <tr><td><code>PORT</code></td><td><code>8000</code></td><td>Port to listen on.</td></tr>
      <tr><td><code>ADMIN_EMAILS</code></td><td><em>none</em></td><td>Comma-separated emails of accounts made administrators at start.</td></tr>
    </tbody>
  </table>
</div>
<p>Payments are off unless <code>STRIPE_SECRET_KEY</code> is set: nothing is charged and every account may use the relay.</p>

<h2>Upgrading from 0.1.15 or earlier</h2>
<p>Start the Compose stack with the relay pointed at its existing data and make the first account on the dashboard. That account takes over the API keys, routing settings and virtual models the relay kept before it had accounts. Then give every worker, and every client that sent no key, an API key. The <a href="https://github.com/ericflo/modelrelay#upgrading-from-0115-or-earlier" target="_blank" rel="noopener">README</a> has the steps.</p>

<h2>TLS and a reverse proxy</h2>
<p>Put a proxy that handles TLS in front of both the relay and the dashboard, and set <code>PUBLIC_RELAY_URL</code> and <code>PUBLIC_SITE_URL</code> to their <code>https://</code> addresses. The relay needs two things of the proxy: the WebSocket <code>Upgrade</code> headers passed on for <code>/v1/worker/connect</code>, with long read timeouts, and <code>proxy_buffering off</code> on <code>/v1/</code>, so that a stream arrives token by token:</p>
<div class="code-shell">
  <div class="code-shell-header"><span>nginx</span><button type="button" class="copy-btn" data-copy-target="doc-sh-nginx">Copy</button></div>
  <pre><code id="doc-sh-nginx">location /v1/worker/connect {
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_read_timeout 86400s;
    proxy_send_timeout 86400s;
}

location /v1/ {
    proxy_pass http://127.0.0.1:8080;
    client_max_body_size 64m;
    proxy_buffering off;
    proxy_cache off;
    proxy_read_timeout 300s;
}</code></pre>
</div>
<p>Caddy needs none of this: <code>reverse_proxy 127.0.0.1:8080</code> passes WebSockets through and does not buffer streams.</p>
"#;

const DOC_ARCHITECTURE: &str = r#"
<div class="docs-eyebrow">How it works</div>
<h1>Architecture and protocol</h1>
<p class="docs-lead">ModelRelay is written in Rust, on Tokio and Axum. Its protocol is also written down as a TLA+ specification, which a model checker checks for concurrency, routing, cancellation and liveness.</p>

<h2>The parts</h2>
<ul>
  <li><strong><code>modelrelay-server</code></strong> is the relay. It takes HTTP requests, queues them per provider in the order they arrive, and hands each to a worker over that worker&rsquo;s WebSocket. The routing strategy chooses the worker: <code>prefix_aware</code> by default, which looks ahead in the queue for a request that suits a machine already holding its conversation, or <code>priority_failover</code>, <code>least_loaded</code> or <code>round_robin</code>.</li>
  <li><strong><code>modelrelay-fleet</code></strong> is the part of the relay behind <a href="/docs/virtual-models">virtual models</a>. It rents a machine from one of your GPU clouds when a request needs one, starts the model server and a worker on it, and gives it back once idle, all within your spending limits.</li>
  <li><strong><code>modelrelay-cloud</code></strong> is this site and its dashboard: accounts, sign-in, API keys, and each account&rsquo;s view of its own machines, models, routing and spend. It reaches the relay with a secret the two programs share.</li>
  <li><strong><code>modelrelay-worker</code></strong> runs beside a model server. It joins with an API key, keeps one outbound WebSocket open, re-reads the server&rsquo;s model list, passes response chunks back untouched, reports its load in heartbeat pongs, and aborts its call to the server when a request is cancelled.</li>
  <li><strong><code>modelrelay-protocol</code></strong> is what the relay and a worker say to each other: flat JSON messages of about twelve kinds (<code>Register</code>, <code>RegisterAck</code>, <code>Request</code>, <code>ResponseChunk</code>, <code>ResponseComplete</code>, <code>Cancel</code>, <code>Ping</code>, <code>Pong</code>, <code>ModelsUpdate</code>, <code>ModelsRefresh</code>, <code>GracefulShutdown</code>, <code>Error</code>).</li>
  <li><strong><code>modelrelay-desktop</code></strong> is the desktop app: a Tauri v2 tray app around <code>modelrelay-worker</code>, with signed updates.</li>
</ul>

<h2>What the relay guarantees</h2>
<ul>
  <li><strong>Cancelling reaches the GPU.</strong> When a client disconnects or a request times out, the relay sends the worker a <code>Cancel</code> frame at once, and the worker aborts its call to the model server. This hangs on the HTTP response being dropped, so no code path can forget it.</li>
  <li><strong>A machine can drop without losing the request.</strong> If a worker disconnects before it has begun to stream, its requests go back in the queue for another machine, up to 3 attempts. If a model server returns an error before streaming, the request is tried once on another machine. Once a stream has begun nothing is moved, so an answer always comes from one machine.</li>
  <li><strong>Accounts are kept apart.</strong> A request goes only to workers that joined with a key of the same account. The TLA+ model includes a deliberately broken variant, <code>UnsafeCrossTenantDispatch</code>, which the checker has to catch.</li>
  <li><strong>The protocol is model-checked.</strong> Every production build checks <code>spec/ModelRelay.tla</code> and 14 deliberately broken variants of it, alongside the Rust unit, integration and contract tests.</li>
</ul>

<p>The walkthrough of the wire protocol, the behaviour contract and the TLA+ specification are in the <a href="https://github.com/ericflo/modelrelay/tree/main/docs" target="_blank" rel="noopener">GitHub repository</a>.</p>
"#;
