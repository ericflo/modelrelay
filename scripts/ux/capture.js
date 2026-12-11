// Capture the dashboard and the site.
//   node capture.js <label> [filter] [--light] [--pub] [--laptop] [--screens]
//   label     — subdirectory of shots/ (e.g. "r1")
//   filter    — substrings of shot names, comma-separated, to limit what is
//               captured, e.g. "desktop-dark/dash-spend,mobile-dark/dash-keys"
//   --light   — the light theme as well as the dark one
//   --pub     — the public pages as well as the dashboard
//   --laptop  — a 1180px-wide window as well
//   --screens — one shot per screenful on desktop too, not one of the whole page
// Dashboard pages: one full-page shot on desktop; on a phone, one shot per
// screenful (name-1, name-2, …), since a whole page is too tall to read.
const { launch, context, shot, DASH, HOSTED } = require('./lib');
const { mockFleet } = require('./mocks');

const args = process.argv.slice(2);
const flags = args.filter((a) => a.startsWith('--'));
const [label = 'base', filter = ''] = args.filter((a) => !a.startsWith('--'));
const want = (name) => !filter || filter.split(',').some((f) => name.includes(f));

async function settle(page, ms = 900) {
  await page.waitForLoadState('networkidle').catch(() => {});
  await page.waitForTimeout(ms);
}

// Walk down the page so images that load when they come into view have loaded.
async function wake(page) {
  const h = page.viewportSize().height;
  const total = await page.evaluate(() => document.documentElement.scrollHeight);
  for (let y = 0; y < total; y += h) {
    await page.evaluate((to) => window.scrollTo(0, to), y);
    await page.waitForTimeout(90);
  }
  await page.evaluate(() => window.scrollTo(0, 0));
  await page.waitForTimeout(250);
}

async function snap(page, name, viewport, screens = 3) {
  if (name.includes('/pub-')) await wake(page);
  if (viewport !== 'mobile' && !flags.includes('--screens')) return shot(page, name);
  const h = page.viewportSize().height;
  const total = await page.evaluate(() => document.documentElement.scrollHeight);
  const n = Math.min(flags.includes('--screens') ? 9 : screens, Math.max(1, Math.ceil((total - 40) / (h - 120))));
  for (let i = 0; i < n; i++) {
    await page.evaluate((y) => window.scrollTo(0, y), i * (h - 120));
    await page.waitForTimeout(120);
    await shot(page, `${name}-${i + 1}`, { fullPage: false });
  }
  await page.evaluate(() => window.scrollTo(0, 0));
}

const VIEWS = ['', 'models', 'machines', 'spend', 'keys', 'clouds', 'settings', 'accounts'];

async function run() {
  const browser = await launch();
  const combos = [['desktop', 'dark'], ['mobile', 'dark']];
  if (flags.includes('--light')) combos.push(['desktop', 'light'], ['mobile', 'light']);
  if (flags.includes('--laptop')) combos.push(['laptop', 'dark']);
  for (const [viewport, theme] of combos) {
    const tag = viewport + '-' + theme;

    // ── Signed-in dashboard, with a populated fleet ──
    const ctx = await context(browser, { viewport, theme });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(String(e)));
    page.on('console', (m) => { if (m.type() === 'error') errors.push(m.text()); });
    await mockFleet(page, 'full', null, { groups: true });
    for (const view of VIEWS) {
      const n = `${label}/${tag}/dash-${view || 'overview'}`;
      if (!want(n)) continue;
      await page.goto(DASH + '/dashboard' + (view ? '/' + view : ''));
      await settle(page, 1500);
      await snap(page, n, viewport, view === 'spend' || view === 'machines' || view === 'models' ? 4 : 3);
    }
    // ── The Models page in use: a model opened, the form, the routing dialogs ──
    const models = async () => { await page.goto(DASH + '/dashboard/models'); await settle(page, 1200); };
    if (want(`${label}/${tag}/dash-model-open`)) {
      await models();
      await page.locator('.mrow-toggle').first().click();
      await page.waitForTimeout(300);
      await snap(page, `${label}/${tag}/dash-model-open`, viewport, 2);
    }
    if (want(`${label}/${tag}/dash-vm-form`)) {
      await models();
      await page.click('[data-action="new-model"]');
      await page.waitForTimeout(400);
      await shot(page, `${label}/${tag}/dash-vm-form`, { fullPage: false });
      await page.click('text=See what this would rent');
      await page.waitForTimeout(400);
      await page.locator('.dialog-body, .dlg-body').first().evaluate((n) => n.scrollTo(0, 520)).catch(() => {});
      await page.waitForTimeout(200);
      await shot(page, `${label}/${tag}/dash-vm-form-2`, { fullPage: false });
      for (const s of await page.locator('.model-form > details > summary').all()) await s.click();
      await page.locator('.dialog-body, .dlg-body').first().evaluate((n) => n.scrollTo(0, n.scrollHeight)).catch(() => {});
      await page.waitForTimeout(200);
      await shot(page, `${label}/${tag}/dash-vm-form-3`, { fullPage: false });
    }
    if (want(`${label}/${tag}/dash-vm-edit`)) {
      await models();
      await page.locator('.mrow-head .kebab').first().click();
      await page.click('.menu-item:has-text("Edit")');
      await page.waitForTimeout(400);
      await shot(page, `${label}/${tag}/dash-vm-edit`, { fullPage: false });
    }
    if (want(`${label}/${tag}/dash-routing-dialog`)) {
      await models();
      await page.locator('#pg-models .panel').nth(1).locator('button:has-text("Change")').click();
      await page.waitForTimeout(400);
      await shot(page, `${label}/${tag}/dash-routing-dialog`, { fullPage: false });
    }
    if (want(`${label}/${tag}/dash-group-dialog`)) {
      await models();
      await page.click('button:has-text("Tie models together")');
      await page.waitForTimeout(400);
      await shot(page, `${label}/${tag}/dash-group-dialog`, { fullPage: false });
    }
    if (want(`${label}/${tag}/dash-more`) && viewport === 'mobile') {
      await page.goto(DASH + '/dashboard');
      await settle(page, 600);
      await page.click('#app-more-tab');
      await page.waitForTimeout(300);
      await shot(page, `${label}/${tag}/dash-more`, { fullPage: false });
    }
    if (errors.length) console.log(`[${tag}] page errors:`, [...new Set(errors)].slice(0, 8));
    await ctx.close();

    // ── Nothing yet: no machines, no virtual models, no cloud keys ──
    if (want(`${label}/${tag}/empty`)) {
      const ectx = await context(browser, { viewport, theme });
      const ep = await ectx.newPage();
      await mockFleet(ep, 'empty');
      for (const view of ['', 'models', 'machines', 'spend', 'clouds']) {
        const n = `${label}/${tag}/empty-${view || 'overview'}`;
        if (!want(n)) continue;
        await ep.goto(DASH + '/dashboard' + (view ? '/' + view : ''));
        await settle(ep, 1300);
        await snap(ep, n, viewport, 2);
      }
      await ectx.close();
    }

    // ── Public pages (hosted flavour), signed out ──
    if (!flags.includes('--pub')) continue;
    const pctx = await context(browser, { viewport, theme, auth: false });
    const pub = await pctx.newPage();
    const pages = [
      ['landing', '/'], ['pricing', '/pricing'], ['downloads', '/downloads'], ['docs', '/docs'],
      ['docs-api', '/docs/api'], ['docs-vm', '/docs/virtual-models'], ['setup-out', '/setup'], ['integrate-out', '/integrate'],
      ['login', '/login'], ['signup', '/signup'], ['terms', '/terms'], ['404', '/nope'],
    ];
    for (const [name, url] of pages) {
      const n = `${label}/${tag}/pub-${name}`;
      if (!want(n)) continue;
      await pub.goto(HOSTED + url);
      await settle(pub, 400);
      await snap(pub, n, viewport, 4);
    }
    await pctx.close();
  }
  await browser.close();
}

run().catch((e) => { console.error(e); process.exit(1); });
