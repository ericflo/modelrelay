use std::sync::Arc;

use axum::extract::State;
use axum::response::{Html, IntoResponse, Redirect, Response};

use crate::state::CloudState;

use super::OptionalSession;

/// Where the explainer film is hosted. The landing page links to it and plays
/// its video file on click; the Content-Security-Policy allows media from it.
pub(crate) const EXPLAINER_ORIGIN: &str = "https://modelrelay-explainer.neuralcolumn.com";

const LANDING_CSS: &str = r"
  .hero {
    position: relative; overflow: hidden;
    padding: 76px 0 68px;
    border-bottom: 1px solid var(--border);
  }
  .hero::before {
    content: ''; position: absolute; top: -180px; left: 50%; transform: translateX(-50%);
    width: 960px; height: 540px; pointer-events: none; z-index: 0;
    background: radial-gradient(ellipse at center, rgba(99, 102, 241, 0.16) 0%, rgba(56, 189, 248, 0.06) 42%, transparent 72%);
  }
  .hero-grid {
    position: relative; z-index: 1;
    display: grid; grid-template-columns: 1.02fr 0.98fr; gap: 40px; align-items: center;
  }
  .hero-grid > *, .split-2 > *, .desktop-grid > *, .topo-grid > *, .pillars > * { min-width: 0; }
  .eyebrow-pill {
    display: inline-flex; align-items: center; gap: 8px;
    padding: 5px 12px; border-radius: 999px; margin-bottom: 20px;
    background: var(--accent-soft); border: 1px solid var(--accent-border);
    font-size: 0.78rem; font-weight: 600; color: var(--accent-fg);
  }
  .eyebrow-dot { width: 7px; height: 7px; border-radius: 50%; background: var(--success); }
  .hero h1 {
    font-size: 3.15rem; font-weight: 800; line-height: 1.07; letter-spacing: -0.035em;
    color: var(--text-strong); margin-bottom: 18px;
  }
  .hero h1 .hl {
    background: linear-gradient(120deg, var(--hero-hl-from) 0%, var(--hero-hl-to) 100%);
    -webkit-background-clip: text; background-clip: text; color: transparent;
  }
  .hero-sub {
    font-size: 1.08rem; color: var(--text-secondary); line-height: 1.65;
    margin-bottom: 26px; max-width: 540px;
  }
  .hero-cta { display: flex; gap: 12px; flex-wrap: wrap; margin-bottom: 24px; }
  .hero-meta {
    display: flex; gap: 16px; flex-wrap: wrap; align-items: center;
    font-size: 0.82rem; color: var(--text-muted);
  }
  .hero-meta span { display: inline-flex; align-items: center; gap: 6px; }

  /* Hero Terminal Card (crisp dark terminal in both light and dark themes) */
  .hero-terminal {
    background: var(--bg-code); border: 1px solid var(--code-border);
    border-radius: var(--radius-xl); overflow: hidden;
    box-shadow: var(--shadow-hero);
  }
  .term-top {
    display: flex; align-items: center; justify-content: space-between; gap: 10px;
    padding: 10px 14px; background: var(--bg-code-head);
    border-bottom: 1px solid rgba(148, 163, 184, 0.16);
  }
  .term-dots { display: flex; gap: 6px; }
  .term-dots i { width: 10px; height: 10px; border-radius: 50%; display: block; background: rgba(148, 163, 184, 0.3); }
  .term-tabs { display: flex; gap: 4px; }
  .term-tab {
    padding: 4px 10px; border-radius: 6px; border: 1px solid transparent;
    background: transparent; color: var(--code-muted); font-size: 0.78rem; font-weight: 600;
    cursor: pointer; font-family: inherit;
  }
  .term-tab:hover { color: var(--code-fg); }
  .term-tab.active {
    background: rgba(99, 102, 241, 0.22); border-color: rgba(129, 140, 248, 0.45); color: #e0e7ff;
  }
  .term-pane { display: none; background: var(--bg-code); }
  .term-pane.active { display: block; }
  .term-pane pre {
    padding: 18px; margin: 0; overflow-x: auto;
    font-size: 0.8rem; line-height: 1.65; color: var(--code-fg);
  }
  .term-foot {
    display: flex; justify-content: space-between; align-items: center; gap: 10px; flex-wrap: wrap;
    padding: 10px 16px; border-top: 1px solid rgba(148, 163, 184, 0.16);
    background: var(--bg-code-head); font-size: 0.78rem; color: var(--code-muted);
  }
  .term-foot a { color: #a5b4fc; font-weight: 600; }
  .tk-c { color: #64748b; }
  .tk-k { color: #818cf8; }
  .tk-s { color: #38bdf8; }
  .tk-g { color: #34d399; }

  /* Sections */
  .section { padding: 76px 0; border-bottom: 1px solid var(--border); }
  .section-alt { background: var(--bg-section-alt); }
  .section-head { max-width: 680px; margin-bottom: 40px; }
  .cap-grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 18px; }
  .cap-card {
    padding: 26px 26px 24px; border-radius: var(--radius-lg, 16px); border: 1px solid var(--border);
    background: var(--bg-card); display: flex; flex-direction: column; gap: 10px; min-width: 0;
  }
  .cap-tag {
    align-self: flex-start; font-size: 0.72rem; font-weight: 700; letter-spacing: 0.06em; text-transform: uppercase;
    color: var(--accent-fg, var(--accent)); background: var(--accent-soft); padding: 4px 9px; border-radius: 999px;
  }
  .cap-card h3 { font-size: 1.25rem; font-weight: 750; letter-spacing: -0.02em; color: var(--text-strong); margin: 4px 0 0; }
  .cap-card p { color: var(--text-secondary); font-size: 0.96rem; line-height: 1.6; margin: 0; }
  .cap-card ul { list-style: none; margin: 4px 0 6px; padding: 0; display: flex; flex-direction: column; gap: 7px; }
  .cap-card li { position: relative; padding-left: 20px; font-size: 0.92rem; color: var(--text); line-height: 1.5; }
  .cap-card li::before {
    content: ''; position: absolute; left: 3px; top: 0.62em; width: 6px; height: 6px; border-radius: 50%;
    background: var(--success, #34d399);
  }
  .cap-card > a { margin-top: auto; font-weight: 650; font-size: 0.94rem; }
  .section-head.center { text-align: center; margin-left: auto; margin-right: auto; }
  .eyebrow {
    font-size: 0.74rem; font-weight: 700; text-transform: uppercase;
    letter-spacing: 0.09em; color: var(--accent-bright); margin-bottom: 8px;
  }
  .section-head h2 {
    font-size: 2.05rem; font-weight: 800; letter-spacing: -0.03em; line-height: 1.15;
    margin-bottom: 12px; color: var(--text-strong);
  }
  .section-head h2 code { overflow-wrap: anywhere; }
  .section-head p { color: var(--text-secondary); font-size: 1rem; }

  /* Topology Diagram */
  .topo-card {
    background: var(--bg-surface); border: 1px solid var(--border);
    border-radius: var(--radius-xl); padding: 28px; margin-bottom: 28px;
    box-shadow: var(--shadow-card);
  }
  .topo-grid {
    display: grid; grid-template-columns: 1fr auto 1.15fr auto 1fr; gap: 14px; align-items: center;
  }
  .topo-node {
    background: var(--bg-elevated); border: 1px solid var(--border);
    border-radius: var(--radius-md); padding: 18px;
  }
  .topo-node.relay {
    border-color: var(--accent-border);
    background: var(--accent-soft);
  }
  .topo-tag {
    font-family: var(--font-mono); font-size: 0.7rem; font-weight: 700;
    text-transform: uppercase; letter-spacing: 0.07em; color: var(--text-muted); margin-bottom: 6px;
  }
  .topo-node h3 { font-size: 0.98rem; font-weight: 700; color: var(--text-strong); margin-bottom: 6px; }
  .topo-node p { font-size: 0.82rem; color: var(--text-secondary); margin: 0; line-height: 1.55; }
  .topo-arrow {
    display: flex; flex-direction: column; align-items: center; gap: 4px;
    font-family: var(--font-mono); font-size: 0.72rem; color: var(--accent-bright); text-align: center;
  }
  .topo-arrow-line { width: 54px; height: 2px; background: linear-gradient(90deg, var(--accent), var(--cyan)); border-radius: 2px; }

  .pillars { display: grid; grid-template-columns: repeat(3, 1fr); gap: 18px; }
  .pillar {
    background: var(--bg-surface); border: 1px solid var(--border);
    border-radius: var(--radius-lg); padding: 24px; box-shadow: var(--shadow-card);
  }
  .pillar-icon {
    width: 38px; height: 38px; border-radius: 9px; margin-bottom: 14px;
    background: var(--accent-soft); border: 1px solid var(--accent-border);
    display: inline-flex; align-items: center; justify-content: center; color: var(--accent-bright);
  }
  .pillar h3 { font-size: 1.02rem; font-weight: 700; margin-bottom: 8px; color: var(--text-strong); }
  .pillar p { font-size: 0.88rem; color: var(--text-secondary); margin: 0; }

  /* Two-Column Spotlight */
  .split-2 { display: grid; grid-template-columns: 1fr 1fr; gap: 22px; align-items: start; }
  .ep-list { display: flex; flex-direction: column; gap: 10px; }
  .ep-row {
    display: flex; align-items: flex-start; gap: 12px; padding: 14px 16px;
    background: var(--bg-surface); border: 1px solid var(--border); border-radius: var(--radius-md);
    box-shadow: var(--shadow-card);
  }
  .ep-row > div { min-width: 0; }
  .ep-method {
    font-family: var(--font-mono); font-size: 0.7rem; font-weight: 700;
    padding: 3px 7px; border-radius: 5px; flex-shrink: 0; margin-top: 2px;
  }
  .ep-method.get { background: var(--success-soft); color: var(--success-fg); border: 1px solid rgba(5, 150, 105, 0.3); }
  .ep-method.post { background: var(--cyan-soft); color: var(--cyan-fg); border: 1px solid rgba(2, 132, 199, 0.3); }
  .ep-row code { font-size: 0.85rem; color: var(--text-strong); background: none; border: none; padding: 0; font-weight: 600; overflow-wrap: anywhere; }
  .ep-row p { font-size: 0.83rem; color: var(--text-secondary); margin: 3px 0 0; }

  /* Interactive Curl Tabs */
  .home-tabs {
    background: var(--bg-surface); border: 1px solid var(--border);
    border-radius: var(--radius-lg); overflow: hidden; box-shadow: var(--shadow-card);
  }
  .home-tab-bar {
    display: flex; gap: 2px; overflow-x: auto; padding: 6px 8px 0;
    border-bottom: 1px solid var(--border); background: var(--bg-subtle);
  }
  .home-tab {
    padding: 8px 13px; background: transparent; border: none; border-bottom: 2px solid transparent;
    color: var(--text-muted); font-size: 0.82rem; font-weight: 600; font-family: inherit;
    cursor: pointer; white-space: nowrap;
  }
  .home-tab:hover { color: var(--text-strong); }
  .home-tab.active { color: var(--text-strong); border-bottom-color: var(--accent-bright); }
  .home-panel { display: none; position: relative; background: var(--bg-code); }
  .home-panel.active { display: block; }
  .home-panel pre { margin: 0; padding: 18px 66px 18px 18px; overflow-x: auto; font-size: 0.82rem; line-height: 1.65; color: var(--code-fg); }
  .home-panel.prompt-panel pre { padding: 20px 136px 20px 20px; white-space: pre-wrap; overflow-wrap: anywhere; overflow-x: hidden; font-size: 0.86rem; line-height: 1.68; }
  .home-panel .copy-btn { position: absolute; top: 14px; right: 14px; }

  /* Agent Bootstrap Spotlight */
  .agent-banner {
    background: var(--bg-surface); border: 1px solid var(--accent-border);
    border-radius: var(--radius-xl); padding: 28px; box-shadow: var(--shadow-card);
    position: relative; overflow: hidden;
  }
  .agent-banner::before {
    content: ''; position: absolute; top: 0; left: 0; right: 0; height: 3px;
    background: linear-gradient(90deg, var(--accent), var(--cyan));
  }
  .agent-top {
    display: flex; justify-content: space-between; align-items: flex-end; gap: 20px;
    flex-wrap: wrap; margin-bottom: 22px;
  }
  .agent-top h2 {
    font-size: 1.85rem; font-weight: 800; letter-spacing: -0.03em; line-height: 1.15;
    margin-bottom: 8px; color: var(--text-strong);
  }
  .agent-top p { color: var(--text-secondary); font-size: 0.96rem; max-width: 680px; margin: 0; }
  .agent-links { display: flex; gap: 10px; flex-wrap: wrap; align-items: center; }
  .agent-prompt-note {
    padding: 11px 18px; border-top: 1px solid rgba(148, 163, 184, 0.16);
    background: var(--bg-code-head); font-size: 0.8rem; color: var(--code-muted);
    display: flex; justify-content: space-between; align-items: center; gap: 10px; flex-wrap: wrap;
  }
  .agent-prompt-note code { color: #e0e7ff; background: rgba(99, 102, 241, 0.22); border-color: rgba(129, 140, 248, 0.35); }
  .agent-oneliners {
    padding: 14px 18px 18px;
    background: var(--bg-subtle);
    border-top: 1px solid var(--border);
  }
  .agent-oneliners-label {
    font-size: 0.72rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.08em;
    color: var(--text-muted); margin-bottom: 10px;
  }
  .oneliner-list { display: flex; flex-direction: column; gap: 8px; }
  .oneliner-row {
    display: grid; grid-template-columns: 98px minmax(0, 1fr) auto; gap: 10px; align-items: center;
    padding: 8px 10px 8px 12px;
    background: var(--bg-code); border: 1px solid var(--code-border); border-radius: var(--radius-md);
  }
  .oneliner-client {
    font-size: 0.74rem; font-weight: 700; color: #c7d2fe;
    white-space: nowrap;
  }
  .oneliner-code {
    margin: 0; min-width: 0; overflow-x: auto; white-space: nowrap;
    font-family: var(--font-mono); font-size: 0.78rem; color: var(--code-fg);
    background: none; border: none; padding: 2px 0;
  }
  .oneliner-row .copy-btn { position: static; flex-shrink: 0; }
  .agent-pillars {
    display: grid; grid-template-columns: repeat(3, 1fr); gap: 14px; margin-top: 18px;
  }
  .agent-pillar {
    background: var(--bg-subtle); border: 1px solid var(--border);
    border-radius: var(--radius-md); padding: 15px 16px;
  }
  .agent-pillar strong { display: block; font-size: 0.88rem; color: var(--text-strong); margin-bottom: 4px; }
  .agent-pillar p { font-size: 0.82rem; color: var(--text-secondary); margin: 0; line-height: 1.55; }

  /* Desktop Showcase */
  .desktop-grid { display: grid; grid-template-columns: 1.12fr 0.88fr; gap: 36px; align-items: center; }
  .window-frame {
    background: var(--bg-surface); border: 1px solid var(--border-strong);
    border-radius: var(--radius-xl); overflow: hidden;
    box-shadow: var(--shadow-hero);
  }
  .window-bar {
    display: flex; align-items: center; justify-content: space-between;
    padding: 10px 14px; background: var(--bg-subtle); border-bottom: 1px solid var(--border);
    font-size: 0.76rem; color: var(--text-muted); font-family: var(--font-mono);
  }
  .window-frame img { display: block; width: 100%; height: auto; }
  .dl-cards { display: grid; grid-template-columns: repeat(3, 1fr); gap: 10px; margin: 20px 0; }
  .dl-card {
    display: flex; flex-direction: column; gap: 4px; padding: 16px;
    background: var(--bg-surface); border: 1px solid var(--border); border-radius: var(--radius-md);
    color: var(--text-primary); text-decoration: none;
    transition: border-color 0.15s, transform 0.15s, background 0.15s;
  }
  .dl-card:hover { border-color: var(--accent-border); background: var(--bg-elevated); transform: translateY(-2px); text-decoration: none; }
  .dl-card.recommended { border-color: var(--accent); background: var(--accent-soft); }
  .dl-card strong { font-size: 0.94rem; color: var(--text-strong); }
  .dl-card span { font-size: 0.78rem; color: var(--text-muted); }

  /* Bottom CTA */
  .cta-banner {
    background: linear-gradient(135deg, var(--accent-soft), var(--cyan-soft));
    border: 1px solid var(--accent-border); border-radius: var(--radius-xl);
    padding: 44px 36px; text-align: center;
  }
  .cta-banner h2 { font-size: 1.85rem; font-weight: 800; letter-spacing: -0.025em; margin-bottom: 10px; color: var(--text-strong); }
  .cta-banner p { color: var(--text-secondary); max-width: 560px; margin: 0 auto 24px; }
  .cta-actions { display: flex; gap: 12px; justify-content: center; flex-wrap: wrap; }

  /* Explainer video: a poster until pressed, so nothing streams on page load. */
  .video-head {
    display: flex; justify-content: space-between; align-items: flex-end;
    gap: 12px 28px; flex-wrap: wrap; margin-bottom: 28px;
  }
  .video-head .section-head { margin-bottom: 0; }
  .video-more { flex: none; font-size: 0.92rem; font-weight: 600; }
  .video-frame {
    position: relative; aspect-ratio: 16 / 9; overflow: hidden;
    background: #06080d; border: 1px solid var(--code-border);
    border-radius: var(--radius-xl); box-shadow: var(--shadow-hero);
  }
  .video-frame video { display: block; width: 100%; height: 100%; background: #000; object-fit: contain; }
  .video-facade { position: relative; display: block; width: 100%; height: 100%; color: #f1f5f9; cursor: pointer; }
  .video-facade:hover { color: #f1f5f9; text-decoration: none; }
  .video-facade:focus-visible { outline: 2px solid var(--accent-bright); outline-offset: -4px; border-radius: var(--radius-xl); }
  .video-facade picture, .video-facade img { display: block; width: 100%; height: 100%; object-fit: cover; }
  .video-facade img { transition: transform 0.35s ease; }
  .video-facade:hover img, .video-facade:focus-visible img { transform: scale(1.015); }
  .video-scrim {
    position: absolute; inset: 0; pointer-events: none; transition: opacity 0.2s ease;
    background: radial-gradient(circle at center, rgba(6, 8, 13, 0.34) 0%, rgba(6, 8, 13, 0.12) 55%, rgba(6, 8, 13, 0.36) 100%);
  }
  .video-facade:hover .video-scrim, .video-facade:focus-visible .video-scrim { opacity: 0.55; }
  .video-play {
    position: absolute; left: 50%; top: 50%; transform: translate(-50%, -50%);
    width: 76px; height: 76px; border-radius: 50%;
    display: flex; align-items: center; justify-content: center;
    background: #f1f5f9; color: #0f172a;
    box-shadow: 0 0 0 8px rgba(6, 8, 13, 0.44), 0 12px 32px rgba(0, 0, 0, 0.55);
    transition: background 0.18s ease, color 0.18s ease, transform 0.18s ease, box-shadow 0.18s ease;
  }
  .video-play svg { width: 28px; height: 28px; fill: currentColor; margin-left: 3px; }
  .video-facade:hover .video-play, .video-facade:focus-visible .video-play {
    background: var(--accent); color: #fff; transform: translate(-50%, -50%) scale(1.07);
    box-shadow: 0 0 0 10px rgba(99, 102, 241, 0.28), 0 14px 36px rgba(0, 0, 0, 0.6);
  }
  .video-meta {
    position: absolute; left: 16px; top: 16px;
    font-family: var(--font-mono); font-size: 0.78rem; letter-spacing: 0.02em; color: #f1f5f9;
    background: rgba(6, 8, 13, 0.82); border: 1px solid rgba(241, 245, 249, 0.18);
    padding: 4px 10px; border-radius: var(--radius-sm);
  }
  .video-err {
    position: absolute; inset: 0; display: flex; flex-direction: column;
    align-items: center; justify-content: center; gap: 16px;
    padding: 24px; text-align: center; background: #06080d;
  }
  .video-err p { margin: 0; font-size: 1.02rem; color: #cbd5e1; max-width: 30em; }
  .video-err .btn-secondary { background: none; color: #f1f5f9; border-color: rgba(241, 245, 249, 0.35); }
  .video-err .btn-secondary:hover { background: rgba(241, 245, 249, 0.08); border-color: #f1f5f9; color: #fff; }

  @media (max-width: 960px) {
    .hero-grid, .desktop-grid, .split-2 { grid-template-columns: 1fr; }
    .topo-grid { grid-template-columns: 1fr; }
    .topo-arrow-line { width: 2px; height: 24px; }
    .pillars, .agent-pillars { grid-template-columns: 1fr; }
    .hero h1 { font-size: 2.35rem; }
  }
  @media (max-width: 600px) {
    .hero { padding: 48px 0; }
    .section { padding: 52px 0; }
    .section-head h2 { font-size: 1.55rem; }
    .cap-grid { grid-template-columns: minmax(0, 1fr); }
    .cap-card { padding: 20px; }
    .dl-cards { grid-template-columns: 1fr; }
    .agent-banner { padding: 20px 16px; }
    .agent-top h2 { font-size: 1.5rem; }
    .home-panel.prompt-panel pre { padding: 50px 16px 16px 16px; font-size: 0.82rem; }
    .oneliner-row { grid-template-columns: minmax(0, 1fr) auto; gap: 6px 10px; }
    .oneliner-client { grid-column: 1 / -1; }
    .cta-banner { padding: 32px 20px; }
    .video-head { margin-bottom: 20px; }
    .video-play { width: 58px; height: 58px; box-shadow: 0 0 0 6px rgba(6, 8, 13, 0.44), 0 8px 24px rgba(0, 0, 0, 0.55); }
    .video-play svg { width: 22px; height: 22px; }
    .video-meta { left: 10px; top: 10px; font-size: 0.72rem; padding: 3px 8px; }
  }
  @media (prefers-reduced-motion: reduce) {
    .video-facade img, .video-scrim, .video-play { transition: none; }
    .video-facade:hover img, .video-facade:focus-visible img { transform: none; }
    .video-facade:hover .video-play, .video-facade:focus-visible .video-play { transform: translate(-50%, -50%); }
  }
";

const LANDING_JSONLD: &str = r#"<script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@type": "SoftwareApplication",
    "name": "ModelRelay",
    "description": "Route inference requests to your own GPU workers over WebSocket behind api.modelrelay.io. First-class Pi coding agent provider setup and curl-ready OpenAI, Responses, and Anthropic APIs.",
    "applicationCategory": "DeveloperApplication",
    "operatingSystem": "Windows, macOS, Linux",
    "url": "https://modelrelay.io",
    "publisher": {
      "@type": "Organization",
      "name": "ModelRelay",
      "url": "https://modelrelay.io"
    }
  }
  </script>"#;

const LANDING_JS: &str = r#"
(function() {
  document.querySelectorAll('[data-tab-scope]').forEach(function(scope) {
    var btns = scope.querySelectorAll('[data-tab-btn]');
    var panes = scope.querySelectorAll('[data-tab-pane]');
    btns.forEach(function(btn) {
      btn.addEventListener('click', function() {
        var key = btn.getAttribute('data-tab-btn');
        btns.forEach(function(b) { b.classList.toggle('active', b === btn); });
        panes.forEach(function(p) { p.classList.toggle('active', p.getAttribute('data-tab-pane') === key); });
      });
    });
  });

  // Click-to-play video facades: load nothing until pressed.
  document.querySelectorAll('.video-facade[data-video]').forEach(function(link) {
    link.setAttribute('role', 'button');
  });
  function mountVideo(frame, src, poster, fallbackHref) {
    var v = document.createElement('video');
    v.src = src;
    if (poster) v.poster = poster;
    v.controls = true;
    v.playsInline = true;
    v.setAttribute('playsinline', '');
    v.preload = 'auto';
    v.autoplay = true;
    v.addEventListener('error', function() {
      if (v.currentTime > 0) return;
      var box = document.createElement('div');
      box.className = 'video-err';
      var msg = document.createElement('p');
      msg.textContent = 'The video could not be loaded here.';
      var actions = document.createElement('div');
      actions.className = 'cta-actions';
      var retry = document.createElement('button');
      retry.type = 'button';
      retry.className = 'btn';
      retry.textContent = 'Try again';
      retry.addEventListener('click', function() { mountVideo(frame, src, poster, fallbackHref); });
      var open = document.createElement('a');
      open.className = 'btn btn-secondary';
      open.href = fallbackHref;
      open.rel = 'noopener';
      open.textContent = 'Open explainer page \u2192';
      actions.appendChild(retry);
      actions.appendChild(open);
      box.appendChild(msg);
      box.appendChild(actions);
      frame.replaceChildren(box);
      retry.focus();
    });
    frame.replaceChildren(v);
    v.focus();
    var p = v.play();
    if (p && typeof p.catch === 'function') p.catch(function() {});
  }
  function activateVideo(facade) {
    var frame = facade.closest('[data-video-frame]');
    var src = facade.getAttribute('data-video');
    if (!frame || !src) return;
    var img = facade.querySelector('img');
    var poster = img ? (img.currentSrc || img.getAttribute('src') || '') : '';
    mountVideo(frame, src, poster, facade.getAttribute('href') || src);
  }
  document.addEventListener('click', function(ev) {
    if (ev.button !== 0 || ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey) return;
    var facade = ev.target.closest && ev.target.closest('.video-facade[data-video]');
    if (!facade) return;
    ev.preventDefault();
    activateVideo(facade);
  });
  document.addEventListener('keydown', function(ev) {
    if (ev.key !== ' ') return;
    var facade = ev.target.closest && ev.target.closest('.video-facade[data-video]');
    if (!facade) return;
    ev.preventDefault();
    activateVideo(facade);
  });

  var ua = navigator.userAgent.toLowerCase();
  var os = 'linux';
  var label = 'Download for Linux (.deb)';
  var href = '/download/desktop/linux';
  if (ua.indexOf('mac') !== -1) {
    os = 'macos';
    label = 'Download for macOS (Apple Silicon)';
    href = '/download/desktop/macos';
  } else if (ua.indexOf('win') !== -1) {
    os = 'windows';
    label = 'Download for Windows (.exe)';
    href = '/download/desktop/windows';
  }
  var primaryBtn = document.getElementById('dl-primary-btn');
  if (primaryBtn) { primaryBtn.textContent = label; primaryBtn.setAttribute('href', href); }
  var card = document.querySelector('.dl-card[data-os="' + os + '"]');
  if (card) card.classList.add('recommended');
})();
"#;

/// GET / — session-aware overhauled landing page.
#[allow(clippy::too_many_lines)]
pub async fn page(
    OptionalSession(session): OptionalSession,
    State(state): State<Arc<CloudState>>,
) -> Response {
    // This page is the project's and the hosted relay's. The front page of
    // a relay someone runs for themselves is its dashboard.
    if !state.has_front_page() {
        return Redirect::to("/dashboard").into_response();
    }

    let logged_in = match session {
        Some(s) => s.get::<String>("user_id").await.ok().flatten().is_some(),
        None => false,
    };

    let relay_url = state.public_relay_url.trim().trim_end_matches('/');
    let relay_host = relay_url
        .strip_prefix("https://")
        .or_else(|| relay_url.strip_prefix("http://"))
        .unwrap_or(relay_url);
    let site_url = state.public_site_url.trim().trim_end_matches('/');
    let site_host = site_url
        .strip_prefix("https://")
        .or_else(|| site_url.strip_prefix("http://"))
        .unwrap_or(site_url);

    let account_cta = if logged_in {
        r#"<h2>Your relay is ready</h2>
        <p>Your dashboard has your API key, the machines you have connected and the models they serve.</p>
        <div class="cta-actions">
          <a href="/dashboard" class="btn btn-lg">Open your dashboard &rarr;</a>
          <a href="/setup" class="btn btn-lg btn-secondary">Connect a machine</a>
        </div>"#
    } else {
        r#"<h2>Use ours, or run your own</h2>
        <p>The hosted relay is a flat monthly rate. The same code is MIT licensed and runs on a machine of yours with Docker Compose.</p>
        <div class="cta-actions">
          <a href="/pricing" class="btn btn-lg">See pricing &rarr;</a>
          <a href="/docs/self-hosting" class="btn btn-lg btn-secondary">Self-hosting guide</a>
          <a href="/login" class="btn btn-lg btn-secondary">Log in</a>
        </div>"#
    };

    let hero_primary = if logged_in {
        r#"<a href="/dashboard" class="btn btn-lg">Open your dashboard &rarr;</a>"#
    } else {
        r#"<a href="/pricing" class="btn btn-lg">Get started &rarr;</a>"#
    };
    let explainer = EXPLAINER_ORIGIN;

    let main_html = format!(
        r##"
  <section class="hero">
    <div class="container hero-grid">
      <div>
        <div class="eyebrow-pill"><span class="eyebrow-dot"></span> Open source &middot; MIT licensed</div>
        <h1>One endpoint for every GPU you <span class="hl">own or rent</span>.</h1>
        <p class="hero-sub">ModelRelay puts the models on your own machines, and models that rent a cloud GPU only while they are in use, behind one OpenAI- and Anthropic-compatible API at <code>{relay_host}</code>. Machines connect <em>out</em>, so nothing of yours is exposed.</p>
        <div class="hero-cta">
          {hero_primary}
          <a href="/setup" class="btn btn-lg btn-secondary">Connect a machine</a>
        </div>
        <div class="hero-meta">
          <span>No inbound ports</span>
          <span>&middot;</span>
          <span><a href="#agents">Let your coding agent set it up</a></span>
          <span>&middot;</span>
          <span><a href="/docs">Read the docs &rarr;</a></span>
        </div>
      </div>

      <div class="hero-terminal" data-tab-scope="hero">
        <div class="term-top">
          <div class="term-dots"><i></i><i></i><i></i></div>
          <div class="term-tabs">
            <button type="button" class="term-tab active" data-tab-btn="hero-curl">curl</button>
            <button type="button" class="term-tab" data-tab-btn="hero-pi">Pi coding agent</button>
          </div>
        </div>
        <div class="term-pane" data-tab-pane="hero-pi">
<pre><span class="tk-c"># 1. Install live /v1/models discovery for Pi (1 command)</span>
curl -fsSL {site_url}/pi/modelrelay.ts \
  --create-dirs -o ~/.pi/agent/extensions/modelrelay.ts

<span class="tk-c"># 2. Sign in via browser OAuth inside Pi (zero key pasting)</span>
pi
<span class="tk-k">/login</span> <span class="tk-s">modelrelay</span>
<span class="tk-c"># Context length &amp; reasoning efforts auto-populate from /v1/models</span></pre>
        </div>
        <div class="term-pane active" data-tab-pane="hero-curl">
<pre><span class="tk-c"># Every model you can call, on your machines or rented</span>
curl {relay_url}/v1/models \
  -H <span class="tk-s">"Authorization: Bearer $MODELRELAY_API_KEY"</span>

<span class="tk-c"># Stream a chat completion from one of them</span>
curl -N {relay_url}/v1/chat/completions \
  -H <span class="tk-s">"Content-Type: application/json"</span> \
  -H <span class="tk-s">"Authorization: Bearer $MODELRELAY_API_KEY"</span> \
  -d <span class="tk-g">'{{"model":"qwen3.5-27b","stream":true,"messages":[{{"role":"user","content":"Hi!"}}]}}'</span></pre>
        </div>
        <div class="term-foot">
          <span>OpenAI Chat Completions and Responses, Anthropic Messages</span>
          <a href="/integrate">Set up a client &rarr;</a>
        </div>
      </div>
    </div>
  </section>

  <!-- ═══ What is behind the endpoint ═══ -->
  <section class="section" id="capacity">
    <div class="container">
      <div class="section-head">
        <div class="eyebrow">What is behind it</div>
        <h2>Your machines first. Rented GPUs when you need more.</h2>
        <p>Both kinds of model are in the same <code>/v1/models</code> list, behind the same API key. A client cannot tell them apart.</p>
      </div>
      <div class="cap-grid">
        <div class="cap-card">
          <div class="cap-tag">Machines you own</div>
          <h3>Serve what is already running</h3>
          <p>Run the desktop app or the worker beside llama.cpp, Ollama, vLLM, LM Studio or SGLang. It dials out to the relay and offers whatever models that server has, as they change.</p>
          <ul>
            <li>Works behind NAT, at home or in a rack: no ports to open</li>
            <li>Several machines with one model share its requests</li>
            <li>Each conversation goes back to the machine that has it cached</li>
          </ul>
          <a href="/setup">Connect a machine &rarr;</a>
        </div>
        <div class="cap-card">
          <div class="cap-tag">GPUs rented on demand</div>
          <h3>Virtual models</h3>
          <p>Give a model an ID and say what it needs. The first request rents a GPU from your own RunPod, Vast.ai, Lium, SaladCloud or Clore.ai account, starts vLLM, SGLang, llama.cpp or your Dockerfile on it, and gives the machine back when it has been idle.</p>
          <ul>
            <li>Nothing is rented, and nothing is spent, until a request arrives</li>
            <li>The cheapest machine that fits, and more of them under load</li>
            <li>Hourly and daily spending limits, and one switch to stop renting</li>
          </ul>
          <a href="https://github.com/ericflo/modelrelay/blob/main/docs/virtual-models.md" target="_blank" rel="noopener">How virtual models work &rarr;</a>
        </div>
      </div>
    </div>
  </section>

  <!-- ═══ Agent-First Bootstrap (/AGENTS.md) ═══ -->
  <section class="section section-alt" id="agents">
    <div class="container">
      <div class="agent-banner">
        <div class="agent-top">
          <div>
            <div class="eyebrow">Agent-First Setup &middot; {site_host}/AGENTS.md</div>
            <h2>Already using Claude Code, Codex, or Pi? Let it set up ModelRelay.</h2>
            <p>Use your existing commercial provider once to wire up your local models through <code>{relay_host}</code>. Pick the machine you&rsquo;re on &mdash; <strong>Serve an LLM</strong> on your GPU box or <strong>Connect a Client</strong> on your laptop &mdash; and authenticate via browser OAuth (never paste API keys into chat).</p>
          </div>
          <div class="agent-links">
            <a href="/AGENTS.md" class="btn btn-sm">Read AGENTS.md &rarr;</a>
            <button type="button" class="btn btn-sm btn-secondary" data-copy-target="agents-md-url">Copy AGENTS.md URL</button>
            <span id="agents-md-url" style="display:none;">{site_url}/AGENTS.md</span>
          </div>
        </div>

        <div class="home-tabs" data-tab-scope="agent-bootstrap">
          <div class="home-tab-bar">
            <button type="button" class="home-tab active" data-tab-btn="ab-serve">1. Serve an LLM</button>
            <button type="button" class="home-tab" data-tab-btn="ab-connect">2. Connect a Client</button>
          </div>

          <div class="home-panel prompt-panel active" data-tab-pane="ab-serve">
            <button type="button" class="copy-btn" data-copy-target="prompt-serve">Copy prompt</button>
<pre><code id="prompt-serve">Read {site_url}/AGENTS.md and set up this machine to serve its local LLM to {relay_url}. Detect my running local LLM server (llama-server, Ollama, vLLM, LM Studio, SGLang, etc.), install modelrelay-worker with models=["*"], authenticate via ModelRelay's local loopback OAuth flow without asking me to paste an API key into chat (or direct me to {site_url}/setup if headless), offer to configure it to start permanently on boot for whatever platform this machine is running (systemd on Linux, launchd on macOS, Scheduled Task on Windows, or Docker), and verify GET /v1/models and a streaming chat completion end-to-end.</code></pre>
            <div class="agent-prompt-note">
              <span>Paste into an existing <strong>Claude Code</strong>, <strong>Codex</strong>, or <strong>Pi</strong> session on your <strong>GPU machine</strong>.</span>
              <span>Browser OAuth (no keys in chat) &middot; Startup service for Linux, macOS &amp; Windows</span>
            </div>
            <div class="agent-oneliners">
              <div class="agent-oneliners-label">Or run a CLI one-liner on your GPU machine</div>
              <div class="oneliner-list">
                <div class="oneliner-row">
                  <span class="oneliner-client">Claude Code</span>
                  <code class="oneliner-code" id="cmd-serve-claude">claude "Read {site_url}/AGENTS.md and set up this machine to serve its local LLM to {relay_url} via local OAuth (no keys pasted in chat), and offer permanent startup persistence for this platform."</code>
                  <button type="button" class="copy-btn" data-copy-target="cmd-serve-claude">Copy</button>
                </div>
                <div class="oneliner-row">
                  <span class="oneliner-client">Codex CLI</span>
                  <code class="oneliner-code" id="cmd-serve-codex">codex "Read {site_url}/AGENTS.md and set up this machine to serve its local LLM to {relay_url} via local OAuth (no keys pasted in chat), and offer permanent startup persistence for this platform."</code>
                  <button type="button" class="copy-btn" data-copy-target="cmd-serve-codex">Copy</button>
                </div>
                <div class="oneliner-row">
                  <span class="oneliner-client">Pi Agent</span>
                  <code class="oneliner-code" id="cmd-serve-pi">pi "Read {site_url}/AGENTS.md and set up this machine to serve its local LLM to {relay_url} via local OAuth (no keys pasted in chat), and offer permanent startup persistence for this platform."</code>
                  <button type="button" class="copy-btn" data-copy-target="cmd-serve-pi">Copy</button>
                </div>
              </div>
            </div>
          </div>

          <div class="home-panel prompt-panel" data-tab-pane="ab-connect">
            <button type="button" class="copy-btn" data-copy-target="prompt-connect">Copy prompt</button>
<pre><code id="prompt-connect">Read {site_url}/AGENTS.md and connect Pi on this machine to {relay_url} (if Pi isn't installed, ask whether to install Pi or which client I'd like to configure instead — don't modify Claude Code or Codex unless I ask). Do not ask me for a URL or to paste an API key into chat — use /login modelrelay for Pi or ModelRelay's local loopback OAuth flow (or pre-filled commands at {site_url}/integrate) so secrets go straight to chmod 600 files, keep existing commercial providers intact, and verify a live completion responds.</code></pre>
            <div class="agent-prompt-note">
              <span>Paste into an existing <strong>Claude Code</strong>, <strong>Codex</strong>, or <strong>Pi</strong> session on your <strong>laptop / workstation</strong>.</span>
              <span>Configures Pi by default &middot; Zero keys pasted in chat</span>
            </div>
            <div class="agent-oneliners">
              <div class="agent-oneliners-label">Or run a CLI one-liner on your dev machine</div>
              <div class="oneliner-list">
                <div class="oneliner-row">
                  <span class="oneliner-client">Claude Code</span>
                  <code class="oneliner-code" id="cmd-connect-claude">claude "Read {site_url}/AGENTS.md and connect Pi on this machine to {relay_url} via /login modelrelay or local OAuth (if Pi isn't installed, ask which client to configure; don't touch Claude Code or Codex unless asked, and never ask me to paste keys in chat)."</code>
                  <button type="button" class="copy-btn" data-copy-target="cmd-connect-claude">Copy</button>
                </div>
                <div class="oneliner-row">
                  <span class="oneliner-client">Codex CLI</span>
                  <code class="oneliner-code" id="cmd-connect-codex">codex "Read {site_url}/AGENTS.md and connect Pi on this machine to {relay_url} via /login modelrelay or local OAuth (if Pi isn't installed, ask which client to configure; don't touch Claude Code or Codex unless asked, and never ask me to paste keys in chat)."</code>
                  <button type="button" class="copy-btn" data-copy-target="cmd-connect-codex">Copy</button>
                </div>
                <div class="oneliner-row">
                  <span class="oneliner-client">Pi Agent</span>
                  <code class="oneliner-code" id="cmd-connect-pi">pi "Read {site_url}/AGENTS.md and connect Pi on this machine to {relay_url} via /login modelrelay or local OAuth without pasting keys into chat or overwriting existing providers."</code>
                  <button type="button" class="copy-btn" data-copy-target="cmd-connect-pi">Copy</button>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  </section>

  <!-- ═══ Explainer video (a poster until pressed) ═══ -->
  <section class="section" id="explainer">
    <div class="container">
      <div class="video-head">
        <div class="section-head">
          <div class="eyebrow">The long version</div>
          <h2>Watch the explainer</h2>
          <p>What one endpoint gets you, how the relay routes each conversation to the box that already has it cached, what happens when a box dies, and how the design is model-checked.</p>
        </div>
        <a class="video-more" href="{explainer}/" rel="noopener">Full page &amp; downloads &rarr;</a>
      </div>
      <div class="video-frame" data-video-frame>
        <a class="video-facade" href="{explainer}/" data-video="{explainer}/modelrelay-small.mp4" aria-label="Play the ModelRelay explainer video (22 minutes, with captions)">
          <picture>
            <source srcset="/assets/explainer-poster.webp" type="image/webp">
            <img src="/assets/explainer-poster.jpg" alt="ModelRelay explainer video thumbnail: an agent's laptop with one address, connected through the relay to worker processes on two GPU boxes" width="1600" height="900" loading="lazy" decoding="async">
          </picture>
          <span class="video-scrim" aria-hidden="true"></span>
          <span class="video-play" aria-hidden="true">
            <svg viewBox="0 0 24 24" focusable="false"><polygon points="8,5 20,12 8,19"/></svg>
          </span>
          <span class="video-meta" aria-hidden="true">21:48 &middot; captions</span>
        </a>
      </div>
    </div>
  </section>

  <!-- ═══ Architecture & Engineering Pillars ═══ -->
  <section class="section" id="how">
    <div class="container">
      <div class="section-head">
        <div class="eyebrow">How it works</div>
        <h2>Machines connect out. Requests come in.</h2>
        <p>A machine of yours, or one the relay has rented, runs a worker beside its model server and dials the relay. Every client talks to one address over TLS, and the relay finds the machine.</p>
      </div>

      <div class="topo-card">
        <div class="topo-grid">
          <div class="topo-node">
            <div class="topo-tag">Clients</div>
            <h3>Anything that speaks the API</h3>
            <p>One address and one API key for Pi, Claude Code, Codex, an SDK or <code>curl</code>. No URL per machine.</p>
          </div>
          <div class="topo-arrow">
            <span>HTTPS / SSE</span>
            <span class="topo-arrow-line"></span>
            <span>/v1/*</span>
          </div>
          <div class="topo-node relay">
            <div class="topo-tag">The relay</div>
            <h3>api.modelrelay.io</h3>
            <p>Routes each request to a machine that can take it, queues when all are busy, and streams the answer straight through.</p>
          </div>
          <div class="topo-arrow">
            <span>Outbound WSS</span>
            <span class="topo-arrow-line"></span>
            <span>No open ports</span>
          </div>
          <div class="topo-node">
            <div class="topo-tag">Your GPUs, owned or rented</div>
            <h3>Desktop app or worker</h3>
            <p>Talks to the local <code>llama-server</code>, Ollama, vLLM, SGLang or LM Studio and keeps its model list current.</p>
          </div>
        </div>
      </div>

      <div class="pillars">
        <div class="pillar">
          <div class="pillar-icon">
            <svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/><path d="M9 12l2 2 4-4"/></svg>
          </div>
          <h3>Nothing to open in a firewall</h3>
          <p>Workers initiate outbound WebSocket connections with exponential backoff, heartbeats, and graceful drain &mdash; ideal for home networks, WSL, or cloud GPUs behind NAT.</p>
        </div>
        <div class="pillar">
          <div class="pillar-icon">
            <svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="22 12 18 12 15 21 9 3 6 12 2 12"/></svg>
          </div>
          <h3>Streaming, and cancelling that reaches the GPU</h3>
          <p>SSE tokens stream straight through without buffering. Hit Escape in Pi or <code>Ctrl+C</code> in <code>curl</code> and cancellation propagates immediately to stop GPU generation.</p>
        </div>
        <div class="pillar">
          <div class="pillar-icon">
            <svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>
          </div>
          <h3>The model list keeps itself current</h3>
          <p>Workers poll your backend&rsquo;s <code>/v1/models</code> and publish changes dynamically. Swap a GGUF on your workstation and Pi picks it up automatically.</p>
        </div>
      </div>
    </div>
  </section>

  <!-- ═══ Spotlight 1: api.modelrelay.io + curl ═══ -->
  <section class="section section-alt" id="api">
    <div class="container">
      <div class="section-head">
        <div class="eyebrow">1 &middot; The Endpoint</div>
        <h2><code>https://api.modelrelay.io</code> &mdash; verify with <code>curl</code></h2>
        <p>One clean HTTPS boundary speaking OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, and <code>/v1/models</code>.</p>
      </div>

      <div class="split-2">
        <div class="ep-list">
          <div class="ep-row">
            <span class="ep-method get">GET</span>
            <div>
              <code>https://api.modelrelay.io/v1/models</code>
              <p>Lists every live model currently advertised by your authenticated workers.</p>
            </div>
          </div>
          <div class="ep-row">
            <span class="ep-method post">POST</span>
            <div>
              <code>https://api.modelrelay.io/v1/chat/completions</code>
              <p>OpenAI Chat Completions with unbuffered SSE streaming and cancellation.</p>
            </div>
          </div>
          <div class="ep-row">
            <span class="ep-method post">POST</span>
            <div>
              <code>https://api.modelrelay.io/v1/responses</code>
              <p>OpenAI Responses API routed to your workers with identical auth.</p>
            </div>
          </div>
          <div class="ep-row">
            <span class="ep-method post">POST</span>
            <div>
              <code>https://api.modelrelay.io/v1/messages</code>
              <p>Anthropic Messages API using <code>x-api-key</code> or <code>Authorization: Bearer</code>.</p>
            </div>
          </div>
          <div style="margin-top:6px;">
            <a href="/docs/api" style="font-size:0.9rem;font-weight:600;">Full API reference &amp; routing headers &rarr;</a>
          </div>
        </div>

        <div class="home-tabs" data-tab-scope="curl">
          <div class="home-tab-bar">
            <button type="button" class="home-tab active" data-tab-btn="c1">List Models</button>
            <button type="button" class="home-tab" data-tab-btn="c2">Chat</button>
            <button type="button" class="home-tab" data-tab-btn="c3">Stream</button>
            <button type="button" class="home-tab" data-tab-btn="c4">Responses</button>
            <button type="button" class="home-tab" data-tab-btn="c5">Anthropic</button>
          </div>
          <div class="home-panel active" data-tab-pane="c1">
            <button type="button" class="copy-btn" data-copy-target="home-c1">Copy</button>
<pre><code id="home-c1">curl https://api.modelrelay.io/v1/models \
  -H "Authorization: Bearer $MODELRELAY_API_KEY"</code></pre>
          </div>
          <div class="home-panel" data-tab-pane="c2">
            <button type="button" class="copy-btn" data-copy-target="home-c2">Copy</button>
<pre><code id="home-c2">curl https://api.modelrelay.io/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{{
    "model": "qwen3.5-27b",
    "messages": [{{"role": "user", "content": "Hello!"}}]
  }}'</code></pre>
          </div>
          <div class="home-panel" data-tab-pane="c3">
            <button type="button" class="copy-btn" data-copy-target="home-c3">Copy</button>
<pre><code id="home-c3">curl -N https://api.modelrelay.io/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{{
    "model": "qwen3.5-27b",
    "stream": true,
    "messages": [{{"role": "user", "content": "Stream a haiku."}}]
  }}'</code></pre>
          </div>
          <div class="home-panel" data-tab-pane="c4">
            <button type="button" class="copy-btn" data-copy-target="home-c4">Copy</button>
<pre><code id="home-c4">curl https://api.modelrelay.io/v1/responses \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $MODELRELAY_API_KEY" \
  -d '{{
    "model": "qwen3.5-27b",
    "input": "Summarize the ModelRelay WebSocket protocol."
  }}'</code></pre>
          </div>
          <div class="home-panel" data-tab-pane="c5">
            <button type="button" class="copy-btn" data-copy-target="home-c5">Copy</button>
<pre><code id="home-c5">curl https://api.modelrelay.io/v1/messages \
  -H "Content-Type: application/json" \
  -H "x-api-key: $MODELRELAY_API_KEY" \
  -H "anthropic-version: 2023-06-01" \
  -d '{{
    "model": "qwen3.5-27b",
    "max_tokens": 256,
    "messages": [{{"role": "user", "content": "Hello!"}}]
  }}'</code></pre>
          </div>
        </div>
      </div>
    </div>
  </section>

  <!-- ═══ Spotlight 2: Pi Coding Agent ═══ -->
  <section class="section" id="pi-spotlight">
    <div class="container">
      <div class="section-head">
        <div class="eyebrow">2 &middot; First-Class Pi Integration</div>
        <h2>Add ModelRelay as a Pi provider, not a static model list</h2>
        <p>Register <code>modelrelay</code> once in <code>~/.pi/agent/extensions/modelrelay.ts</code> and keep your API key cleanly in <code>~/.pi/agent/auth.json</code>. Pi discovers every live model on your GPU fleet automatically.</p>
      </div>

      <div class="split-2">
        <div class="card" style="margin-bottom:0;">
          <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:10px;">
            <h2 style="margin:0;">1. Enable Live Discovery</h2>
            <span class="badge badge-accent">1 Command</span>
          </div>
          <p style="font-size:0.88rem;margin-bottom:12px;">Pi&rsquo;s <code>models.json</code> is static, so one small hosted provider file teaches Pi to pull live models, context windows, and reasoning efforts directly from <code>/v1/models</code>.</p>
          <div class="code-shell" style="margin:0;">
            <div class="code-shell-header"><span>shell</span><button type="button" class="copy-btn" data-copy-target="home-pi-install">Copy</button></div>
            <pre><code id="home-pi-install">curl -fsSL https://modelrelay.io/pi/modelrelay.ts \
  --create-dirs -o ~/.pi/agent/extensions/modelrelay.ts</code></pre>
          </div>
        </div>

        <div class="card" style="margin-bottom:0;">
          <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:10px;">
            <h2 style="margin:0;">2. Token in <code>auth.json</code></h2>
            <span class="badge badge-active">Or /login modelrelay</span>
          </div>
          <p style="font-size:0.88rem;margin-bottom:12px;">Keep secrets out of <code>models.json</code>. Put your key in <code>~/.pi/agent/auth.json</code> (or run <code>/login modelrelay</code> inside Pi) and open <code>/model</code>.</p>
          <div class="code-shell" style="margin-bottom:14px;">
            <div class="code-shell-header"><span>~/.pi/agent/auth.json</span><button type="button" class="copy-btn" data-copy-target="home-auth-json">Copy</button></div>
            <pre><code id="home-auth-json">{{
  "modelrelay": {{
    "type": "api_key",
    "key": "mr_live_your_api_key"
  }}
}}</code></pre>
          </div>
          <div style="display:flex;gap:10px;flex-wrap:wrap;">
            <a href="/integrate#pi" class="btn btn-sm">Complete Pi Setup &rarr;</a>
            <a href="/docs/pi" class="btn btn-sm btn-secondary">Read Pi Docs</a>
          </div>
        </div>
      </div>
    </div>
  </section>

  <!-- ═══ Desktop App & Downloads (#download) ═══ -->
  <section class="section section-alt" id="download">
    <div class="container desktop-grid">
      <div class="window-frame">
        <div class="window-bar">
          <span>ModelRelay Desktop</span>
          <span style="color:var(--success);">&#9679; Connected &middot; api.modelrelay.io</span>
        </div>
        <img src="/assets/desktop-dashboard.png" alt="ModelRelay Desktop dashboard showing connected status, active relay server, and live models" width="1200" height="900" loading="lazy">
      </div>

      <div>
        <div class="eyebrow">Desktop App &amp; CLI</div>
        <h2 style="font-size:2rem;font-weight:800;letter-spacing:-0.03em;line-height:1.14;color:var(--text-strong);margin-bottom:12px;">One-click tray worker for every machine</h2>
        <p style="color:var(--text-secondary);margin-bottom:18px;">Run a native system-tray worker on macOS, Linux, or Windows &mdash; live connection status, automatic model refresh, Launch at Login, and signed in-place updates. Prefer headless servers? Grab the standalone CLI binary or Docker image.</p>

        <div style="margin-bottom:16px;">
          <a id="dl-primary-btn" href="/download/desktop/macos" class="btn btn-lg">Download Desktop App &rarr;</a>
        </div>

        <div class="dl-cards">
          <a href="/download/desktop/macos" class="dl-card" data-os="macos">
            <strong>macOS</strong>
            <span>Apple Silicon .dmg</span>
          </a>
          <a href="/download/desktop/linux" class="dl-card" data-os="linux">
            <strong>Linux</strong>
            <span>.deb &middot; .AppImage</span>
          </a>
          <a href="/download/desktop/windows" class="dl-card" data-os="windows">
            <strong>Windows</strong>
            <span>.exe &middot; .msi</span>
          </a>
        </div>

        <p style="font-size:0.86rem;color:var(--text-muted);">
          Need Intel macOS, AppImage, MSI, CLI binaries, or Docker? <a href="/downloads" style="font-weight:600;">Browse all downloads &rarr;</a>
        </p>
      </div>
    </div>
  </section>

  <!-- ═══ Bottom CTA ═══ -->
  <section class="section" style="border-bottom:none;">
    <div class="container">
      <div class="cta-banner">
        {account_cta}
      </div>
    </div>
  </section>
"##
    );

    let extra_head = format!("{LANDING_JSONLD}<style>{LANDING_CSS}</style>");
    let extra_body_end = format!("<script>{LANDING_JS}</script>");

    Html(modelrelay_web::templates::page_shell_full(
        "ModelRelay — One Endpoint for All Your GPU Boxes",
        "/",
        &main_html,
        logged_in,
        &extra_head,
        &extra_body_end,
    ))
    .into_response()
}
