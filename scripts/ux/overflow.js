// Every page at many widths: does anything push the page wider than the
// screen? Exits 1 if anything does.
//   node overflow.js
const { launch, context, DASH, HOSTED } = require('./lib');
const { mockFleet } = require('./mocks');
const WIDTHS = [320, 360, 390, 480, 600, 700, 768, 820, 900, 1024, 1100, 1280];
const PUB = ['/', '/pricing', '/docs', '/docs/api', '/docs/virtual-models', '/docs/workers', '/docs/self-hosting', '/docs/pi', '/docs/architecture', '/setup', '/integrate', '/downloads', '/login', '/signup', '/terms', '/privacy', '/nope'];
const DASHV = ['', '/models', '/machines', '/spend', '/keys', '/clouds', '/settings', '/accounts'];
const measure = () => {
  const w = document.documentElement.clientWidth, out = [];
  if (document.documentElement.scrollWidth <= w + 1) return out;
  out.push('page ' + document.documentElement.scrollWidth + '>' + w);
  document.querySelectorAll('body *').forEach((n) => {
    const r = n.getBoundingClientRect();
    if (r.width > 0 && r.right > w + 2) {
      let a = n.parentElement, clipped = false;
      while (a && a !== document.body) { const o = getComputedStyle(a); if (/auto|scroll|hidden|clip/.test(o.overflowX) || o.position === 'fixed') { clipped = true; break; } a = a.parentElement; }
      if (!clipped && getComputedStyle(n).position !== 'fixed') out.push((n.tagName + '.' + String(n.className).split(' ').slice(0, 2).join('.')).slice(0, 44) + ' "' + n.textContent.trim().slice(0, 30) + '" →' + Math.round(r.right));
    }
  });
  return out.slice(0, 3);
};
(async () => {
  const browser = await launch();
  let bad = 0, seen = 0;
  // Signed-in dashboard, full data. context() signs in; resize the page per width.
  const dctx = await context(browser, { viewport: 'desktop', theme: 'dark' });
  const d = await dctx.newPage();
  await mockFleet(d, 'full');
  for (const width of WIDTHS) {
    await d.setViewportSize({ width, height: 900 });
    for (const v of DASHV) {
      await d.goto(DASH + '/dashboard' + v);
      await d.waitForTimeout(650);
      seen++;
      const over = await d.evaluate(measure);
      if (over.length) { bad++; console.log('DASH', width, v || '/', JSON.stringify(over)); }
    }
  }
  await dctx.close();
  const pctx = await browser.newContext({ viewport: { width: 1280, height: 900 }, deviceScaleFactor: 1, colorScheme: 'dark' });
  const p = await pctx.newPage();
  for (const width of WIDTHS) {
    await p.setViewportSize({ width, height: 900 });
    for (const path of PUB) {
      await p.goto(HOSTED + path).catch(() => {});
      await p.waitForTimeout(250);
      seen++;
      const over = await p.evaluate(measure);
      if (over.length) { bad++; console.log('PUB ', width, path, JSON.stringify(over)); }
    }
  }
  console.log(`swept ${seen} page×width combinations; ${bad} scroll sideways`);
  await browser.close();
  process.exit(bad ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(1); });
