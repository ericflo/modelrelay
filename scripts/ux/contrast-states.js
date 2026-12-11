// Text contrast in the states contrast.js does not reach: an empty account,
// a relay that is down, open menus, form errors, tooltips, a toast, the phone's
// More sheet. Exits 1 if any text is under WCAG AA.
//   node contrast-states.js
const { launch, context, DASH } = require('./lib');
const { mockFleet } = require('./mocks');
const audit = require('./contrast-audit');
(async () => {
  const browser = await launch();
  const all = {};
  const note = (theme, where, res) => { Object.keys(res).forEach((k) => { const id = theme + ' ' + k; if (!all[id] || all[id].got > res[k].got) all[id] = Object.assign({ where }, res[k]); }); };
  for (const theme of ['dark', 'light']) {
    const ctx = await context(browser, { viewport: 'desktop', theme });
    // Empty account.
    let p = await ctx.newPage();
    await mockFleet(p, 'empty');
    for (const v of ['', '/models', '/machines', '/spend', '/clouds']) {
      await p.goto(DASH + '/dashboard' + v);
      await p.waitForTimeout(700);
      note(theme, 'empty' + (v || '/overview'), await p.evaluate(audit));
    }
    await p.close();
    // Machines of your own, nothing rented (live data).
    p = await ctx.newPage();
    for (const v of ['', '/spend', '/machines']) {
      await p.goto(DASH + '/dashboard' + v);
      await p.waitForTimeout(900);
      note(theme, 'own' + (v || '/overview'), await p.evaluate(audit));
    }
    await p.close();
    // Relay down.
    p = await ctx.newPage();
    for (const u of ['**/dashboard/workers', '**/dashboard/stats', '**/dashboard/routing', '**/dashboard/fleet/**']) {
      await p.route(u, (r) => r.fulfill({ status: 502, contentType: 'application/json', body: '{"error":"The relay is not answering."}' }));
    }
    await p.goto(DASH + '/dashboard');
    await p.waitForSelector('.app-down:not([hidden])');
    note(theme, 'relay down', await p.evaluate(audit));
    await p.close();
    // Menus, tooltips, errors, a toast.
    p = await ctx.newPage();
    await mockFleet(p, 'full');
    await p.goto(DASH + '/dashboard/models');
    await p.waitForSelector('#pg-models .kebab');
    await p.locator('#pg-models .kebab').first().click();
    await p.waitForSelector('.menu');
    note(theme, 'row menu', await p.evaluate(audit));
    await p.keyboard.press('Escape');
    await p.goto(DASH + '/dashboard/models#new');
    await p.waitForSelector('.model-form');
    await p.click('.dlg-foot button:last-child');
    await p.waitForSelector('.dlg-error:not([hidden])');
    await p.click('.dlg button:has-text("See what this would rent")');
    await p.waitForTimeout(500);
    note(theme, 'form error+offers', await p.evaluate(audit));
    await p.keyboard.press('Escape');
    await p.goto(DASH + '/dashboard/spend');
    await p.waitForSelector('#lim-hourly');
    await p.fill('#lim-hourly', '-5');
    await p.click('.view[data-view="spend"] button:has-text("Save limits")');
    await p.hover('.chart-col >> nth=5');
    await p.waitForTimeout(200);
    note(theme, 'limits error+tip', await p.evaluate(audit));
    await p.click('.view[data-view="spend"] .seg-btn:has-text("Table")');
    await p.waitForTimeout(200);
    note(theme, 'spend table', await p.evaluate(audit));
    await p.goto(DASH + '/dashboard/keys');
    await p.waitForSelector('.view[data-view="keys"] button:has-text("Copy")');
    await p.locator('.view[data-view="keys"] button:has-text("Copy")').first().click().catch(() => {});
    await p.waitForTimeout(250);
    note(theme, 'keys + toast', await p.evaluate(audit));
    await ctx.close();
    // Phone: tab bar and the More sheet.
    const mctx = await context(browser, { viewport: 'mobile', theme });
    const m = await mctx.newPage();
    await mockFleet(m, 'full');
    await m.goto(DASH + '/dashboard');
    await m.waitForTimeout(700);
    note(theme, 'phone overview', await m.evaluate(audit));
    await m.locator('.app-tabbar button, .app-tabbar a', { hasText: 'More' }).click();
    await m.waitForTimeout(300);
    note(theme, 'phone more sheet', await m.evaluate(audit));
    await mctx.close();
  }
  const rows = Object.keys(all).map((k) => Object.assign({ k }, all[k])).sort((a, b) => a.got / a.need - b.got / b.need);
  console.log(rows.length + ' kinds of text under AA');
  rows.slice(0, 30).forEach((r) => console.log(String(r.got).padEnd(5), '/', r.need, '|', r.size + 'px', '|', r.k.padEnd(44), '|', r.where.padEnd(18), '|', JSON.stringify(r.eg)));
  await browser.close();
  process.exit(rows.length ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(1); });
