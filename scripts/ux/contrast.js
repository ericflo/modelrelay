// Text contrast (WCAG AA) on every page in both themes. Exits 1 if any text
// is under it.
//   node contrast.js
const { launch, context, DASH, HOSTED } = require('./lib');
const { mockFleet } = require('./mocks');
const audit = require('./contrast-audit');
(async () => {
  const browser = await launch();
  const all = {};
  const note = (theme, where, res) => { Object.keys(res).forEach((k) => { const id = theme + ' ' + k; if (!all[id] || all[id].got > res[k].got) all[id] = Object.assign({ where }, res[k]); }); };
  for (const theme of ['dark', 'light']) {
    const ctx = await context(browser, { viewport: 'desktop', theme });
    const p = await ctx.newPage();
    await mockFleet(p, 'full');
    for (const v of ['', '/models', '/machines', '/spend', '/keys', '/clouds', '/settings', '/accounts']) {
      await p.goto(DASH + '/dashboard' + v);
      await p.waitForTimeout(700);
      if (v === '/models') { await p.locator('#pg-models .mrow-toggle').first().click(); await p.waitForTimeout(200); }
      note(theme, 'dash' + (v || '/overview'), await p.evaluate(audit));
    }
    await p.goto(DASH + '/dashboard/models#new');
    await p.waitForSelector('.model-form');
    await p.evaluate(() => document.querySelectorAll('.dlg details').forEach((x) => { x.open = true; }));
    note(theme, 'dash model form', await p.evaluate(audit));
    await ctx.close();
    const pctx = await browser.newContext({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1, colorScheme: theme });
    const q = await pctx.newPage();
    await q.addInitScript((t) => { try { localStorage.setItem('mr_theme', t); } catch (_) {} }, theme);
    for (const path of ['/', '/pricing', '/docs', '/docs/api', '/setup', '/integrate', '/downloads', '/login', '/terms']) {
      await q.goto(HOSTED + path);
      await q.waitForTimeout(300);
      note(theme, 'pub ' + path, await q.evaluate(audit));
    }
    await pctx.close();
  }
  const rows = Object.keys(all).map((k) => Object.assign({ k }, all[k])).sort((a, b) => a.got / a.need - b.got / b.need);
  console.log(rows.length + ' kinds of text under AA');
  rows.slice(0, 45).forEach((r) => console.log(String(r.got).padEnd(5), '/', r.need, '|', r.size + 'px', '|', r.k.padEnd(44), '|', r.where.padEnd(18), '|', JSON.stringify(r.eg)));
  await browser.close();
  process.exit(rows.length ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(1); });
