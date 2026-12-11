use std::sync::Arc;

use axum::extract::State;
use axum::response::{Html, IntoResponse, Redirect, Response};
use tower_sessions::Session;

use crate::state::CloudState;

use super::csrf;

const PRICING_CSS: &str = r"
  .plans-note { max-width: 860px; margin: 22px auto 72px; text-align: center; font-size: 0.9rem; color: var(--text-secondary); line-height: 1.6; }
  .pricing-hero {
    text-align: center; padding: 64px 0 40px; position: relative; overflow: hidden;
  }
  .pricing-hero::before {
    content: ''; position: absolute; top: -140px; left: 50%; transform: translateX(-50%);
    width: 760px; height: 400px; pointer-events: none;
    background: radial-gradient(ellipse at center, rgba(99, 102, 241, 0.14) 0%, transparent 70%);
  }
  .pricing-hero .container { position: relative; z-index: 1; }
  .pricing-hero h1 { font-size: 2.5rem; font-weight: 800; letter-spacing: -0.03em; color: var(--text-strong); margin-bottom: 10px; }
  .pricing-hero p { color: var(--text-secondary); font-size: 1.05rem; }

  .plans-grid {
    display: grid; grid-template-columns: 1fr 1fr; gap: 22px;
    max-width: 860px; margin: 0 auto 64px;
  }
  .plan-card {
    background: var(--bg-surface); border: 1px solid var(--border);
    border-radius: var(--radius-xl); padding: 34px; display: flex; flex-direction: column;
    box-shadow: var(--shadow-card); position: relative; overflow: hidden;
  }
  .plan-card.featured { border-color: var(--accent-border); }
  .plan-card.featured::before {
    content: ''; position: absolute; top: 0; left: 0; right: 0; height: 3px;
    background: linear-gradient(90deg, var(--accent), var(--cyan));
  }
  .plan-amount { font-size: 2.8rem; font-weight: 800; color: var(--text-strong); margin: 12px 0 4px; letter-spacing: -0.03em; }
  .plan-amount span { font-size: 1rem; font-weight: 500; color: var(--text-muted); }
  .plan-desc { color: var(--text-secondary); font-size: 0.92rem; margin-bottom: 22px; }
  .plan-list { list-style: none; margin: 0 0 28px; display: flex; flex-direction: column; gap: 10px; flex: 1; }
  .plan-list li { position: relative; padding-left: 22px; color: var(--text-primary); font-size: 0.9rem; line-height: 1.5; }
  .plan-list li::before { content: '\2713'; position: absolute; left: 0; top: 0; color: var(--success); font-weight: 700; }

  @media (max-width: 760px) {
    .plans-grid { grid-template-columns: 1fr; }
    .pricing-hero h1 { font-size: 1.9rem; }
  }
";

pub async fn page(session: Session, State(state): State<Arc<CloudState>>) -> Response {
    // What the hosted relay costs. A relay someone runs for themselves
    // sells nothing, and has no such page.
    if !state.has_front_page() {
        return Redirect::to("/dashboard").into_response();
    }

    let logged_in = session
        .get::<String>("user_id")
        .await
        .ok()
        .flatten()
        .is_some();
    let csrf_field = csrf::hidden_field(&session).await;

    let main_html = format!(
        r#"
  <section class="pricing-hero">
    <div class="container">
      <h1>Pricing</h1>
      <p>The relay is free to run yourself. The hosted one is a flat monthly rate, however many machines, models and requests.</p>
    </div>
  </section>

  <section class="container">
    <div class="plans-grid">
      <div class="plan-card featured">
        <div><span class="badge badge-accent">Hosted</span></div>
        <div class="plan-amount">$20<span>/month</span></div>
        <p class="plan-desc">We run the relay at <code>api.modelrelay.io</code>. You connect machines and call models.</p>
        <ul class="plan-list">
          <li>Any number of machines, models and requests</li>
          <li>Virtual models that rent GPUs from your own cloud accounts</li>
          <li>Dashboard for models, machines, spend and API keys</li>
          <li>No fee per request or per token</li>
          <li>Cancel whenever you like from the billing page</li>
        </ul>
        <form action="/checkout" method="post">
          {csrf_field}
          <button type="submit" class="btn" style="width:100%;">Subscribe &rarr;</button>
        </form>
      </div>

      <div class="plan-card">
        <div><span class="badge">Self-hosted</span></div>
        <div class="plan-amount">$0<span>/forever</span></div>
        <p class="plan-desc">Run <code>modelrelay-server</code> and this dashboard on a machine of your own. MIT licensed.</p>
        <ul class="plan-list">
          <li>Everything the hosted relay does, the same code</li>
          <li>Accounts of your own, with registration open or closed</li>
          <li>Docker Compose stack and TLS examples</li>
          <li>Desktop app and worker binaries for every platform</li>
        </ul>
        <a href="/docs/self-hosting" class="btn btn-secondary" style="width:100%;">Self-hosting guide &rarr;</a>
      </div>
    </div>
    <p class="plans-note">A GPU rented for a virtual model is billed by the cloud it is rented from, to your account there. ModelRelay adds nothing to it, and never holds your payment details for a cloud.</p>
  </section>"#
    );

    let extra_head = format!("<style>{PRICING_CSS}</style>");
    Html(modelrelay_web::templates::page_shell_full(
        "Pricing",
        "/pricing",
        &main_html,
        logged_in,
        &extra_head,
        "",
    ))
    .into_response()
}
