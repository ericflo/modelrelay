// What every page should get right: a language, a title and a description of
// its own, one h1, headings in order, a name on every link, button and input,
// alt text, no id used twice. Exits 1 if a page misses any.
//   node basics.js
const { launch, context, DASH, HOSTED } = require('./lib');
const { mockFleet } = require('./mocks');
const basics = () => {
  const out = [];
  const vis = (n) => { const r = n.getBoundingClientRect(); const cs = getComputedStyle(n); return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && !n.closest('[hidden]'); };
  const name = (n) => {
    const by = n.getAttribute('aria-labelledby');
    if (by) return by.split(/\s+/).map((id) => (document.getElementById(id) || {}).textContent || '').join(' ').trim();
    return (n.getAttribute('aria-label') || n.textContent || n.getAttribute('title') || (n.querySelector('img[alt]') || { alt: '' }).alt || '').trim();
  };
  if (!document.documentElement.lang) out.push('no lang on <html>');
  if (!document.title.trim()) out.push('no <title>');
  if (!document.querySelector('meta[name="viewport"]')) out.push('no viewport meta');
  const h1 = [...document.querySelectorAll('h1')].filter(vis);
  if (h1.length !== 1) out.push(h1.length + ' visible <h1>: ' + h1.map((h) => h.textContent.trim().slice(0, 24)).join(' | '));
  let last = 0;
  [...document.querySelectorAll('h1, h2, h3, h4, h5')].filter(vis).forEach((h) => {
    const lv = Number(h.tagName[1]);
    if (last && lv > last + 1) out.push('heading jumps h' + last + '→h' + lv + ': "' + h.textContent.trim().slice(0, 30) + '"');
    last = lv;
  });
  [...document.querySelectorAll('img')].filter(vis).forEach((i) => { if (!i.hasAttribute('alt')) out.push('img without alt: ' + (i.getAttribute('src') || '').slice(-30)); });
  [...document.querySelectorAll('a[href], button, [role="button"], summary')].filter(vis).forEach((n) => { if (!name(n)) out.push(n.tagName + ' without a name: .' + n.className + ' ' + (n.getAttribute('href') || '')); });
  [...document.querySelectorAll('input:not([type=hidden]):not([type=submit]):not([type=button]), select, textarea')].filter(vis).forEach((n) => {
    const labelled = n.getAttribute('aria-label') || n.getAttribute('aria-labelledby') || (n.id && document.querySelector('label[for="' + CSS.escape(n.id) + '"]')) || n.closest('label') || n.getAttribute('title');
    if (!labelled) out.push(n.tagName + ' without a label: #' + n.id + ' .' + n.className + ' ' + (n.placeholder || n.name || ''));
  });
  const ids = {};
  document.querySelectorAll('[id]').forEach((n) => { ids[n.id] = (ids[n.id] || 0) + 1; });
  Object.keys(ids).filter((k) => ids[k] > 1).slice(0, 4).forEach((k) => out.push('id used ' + ids[k] + ' times: #' + k));
  [...document.querySelectorAll('a[target="_blank"]')].forEach((a) => { if (!/noopener|noreferrer/.test(a.rel || '')) out.push('target=_blank without rel=noopener: ' + a.getAttribute('href')); });
  return [...new Set(out)].slice(0, 8);
};
(async () => {
  const browser = await launch();
  let pages = 0, flagged = 0;
  const say = (where, res, extra) => { pages++; const all = res.concat(extra || []); if (all.length) { flagged++; console.log(where, JSON.stringify(all, null, 1)); } };
  const pctx = await browser.newContext({ viewport: { width: 1280, height: 900 }, deviceScaleFactor: 1, colorScheme: 'dark' });
  const q = await pctx.newPage();
  const descs = {};
  for (const path of ['/', '/pricing', '/docs', '/docs/api', '/docs/virtual-models', '/docs/workers', '/docs/self-hosting', '/docs/pi', '/docs/architecture', '/setup', '/integrate', '/downloads', '/login', '/signup', '/terms', '/privacy', '/nope']) {
    await q.goto(HOSTED + path);
    await q.waitForTimeout(250);
    const meta = await q.evaluate(() => ({ title: document.title, desc: (document.querySelector('meta[name="description"]') || {}).content || '' }));
    const extra = [];
    if (!meta.desc && path !== '/nope') extra.push('no meta description');
    if (meta.desc && descs[meta.desc] && path !== '/nope') extra.push('same meta description as ' + descs[meta.desc]);
    if (meta.desc && path !== '/nope') descs[meta.desc] = path;
    say('PUB ' + path + ' — "' + meta.title + '"', await q.evaluate(basics), extra);
  }
  const ctx = await context(browser, { viewport: 'desktop', theme: 'dark' });
  const p = await ctx.newPage();
  await mockFleet(p, 'full');
  for (const v of ['', '/models', '/machines', '/spend', '/keys', '/clouds', '/settings', '/accounts']) {
    await p.goto(DASH + '/dashboard' + v);
    await p.waitForTimeout(700);
    say('DASH ' + (v || '/overview') + ' — "' + (await p.title()) + '"', await p.evaluate(basics));
  }
  await p.goto(DASH + '/dashboard/models#new');
  await p.waitForSelector('.model-form');
  await p.evaluate(() => document.querySelectorAll('.dlg details').forEach((x) => { x.open = true; }));
  say('DASH model form', await p.evaluate(basics));
  console.log(pages + ' pages; ' + flagged + ' with something to fix');
  await browser.close();
  process.exit(flagged ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(1); });
