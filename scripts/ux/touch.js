// On a phone: things to tap that are smaller than 32px in either direction.
// A report to read, not a pass or fail: marks in a chart and a few inline
// links are small on purpose.
//   node touch.js
const { launch, context, DASH, HOSTED } = require('./lib');
const { mockFleet } = require('./mocks');
const small = () => {
  const out = {};
  document.querySelectorAll('a[href], button, input:not([type=hidden]), select, textarea, summary, [role="button"], [tabindex="0"]').forEach((n) => {
    if (n.disabled || n.offsetParent === null) return;
    let r = n.getBoundingClientRect();
    // A checkbox or radio is hit through its label.
    if ((n.type === 'checkbox' || n.type === 'radio') && n.closest('label')) r = n.closest('label').getBoundingClientRect();
    if (r.width === 0 || r.height === 0) return;
    if (r.width >= 32 && r.height >= 32) return;
    // Links inside a sentence are text, not targets.
    const cs = getComputedStyle(n);
    if (n.tagName === 'A' && cs.display === 'inline' && n.parentElement && /^(P|LI|SPAN|TD|DIV|SMALL|STRONG|EM)$/.test(n.parentElement.tagName) && n.parentElement.textContent.trim().length > n.textContent.trim().length + 12) return;
    const key = (n.tagName + '.' + String(n.className).split(' ').slice(0, 2).join('.')).slice(0, 40);
    const label = (n.getAttribute('aria-label') || n.textContent || n.placeholder || '').trim().replace(/\s+/g, ' ').slice(0, 26);
    if (!out[key]) out[key] = { n: 0, size: Math.round(r.width) + '×' + Math.round(r.height), eg: label };
    out[key].n++;
  });
  return out;
};
(async () => {
  const browser = await launch();
  const ctx = await context(browser, { viewport: 'mobile', theme: 'dark' });
  const p = await ctx.newPage();
  await mockFleet(p, 'full');
  for (const v of ['', '/models', '/machines', '/spend', '/keys', '/clouds', '/settings', '/accounts']) {
    await p.goto(DASH + '/dashboard' + v);
    await p.waitForTimeout(700);
    const s = await p.evaluate(small);
    console.log('DASH ' + (v || '/overview'), Object.keys(s).length ? JSON.stringify(s) : 'ok');
  }
  await p.goto(DASH + '/dashboard/models#new');
  await p.waitForSelector('.model-form');
  await p.evaluate(() => document.querySelectorAll('.dlg details').forEach((x) => { x.open = true; }));
  console.log('DASH model form', JSON.stringify(await p.evaluate(small)));
  const pctx = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, isMobile: true, hasTouch: true, colorScheme: 'dark' });
  const q = await pctx.newPage();
  for (const path of ['/', '/pricing', '/docs', '/setup', '/integrate', '/downloads', '/login']) {
    await q.goto(HOSTED + path);
    await q.waitForTimeout(300);
    const s = await q.evaluate(small);
    console.log('PUB ' + path, Object.keys(s).length ? JSON.stringify(s) : 'ok');
  }
  await browser.close();
})().catch((e) => { console.error(e); process.exit(1); });
