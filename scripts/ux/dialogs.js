// Dialogs on small phones: does anything inside one stick out of it? Exits 1
// if anything does.
//   node dialogs.js
const { launch, context, DASH } = require('./lib');
const { mockFleet } = require('./mocks');
const inside = () => {
  const d = document.querySelector('.dlg');
  if (!d) return ['NO DIALOG'];
  const box = d.getBoundingClientRect(), out = [];
  if (box.left < -1 || box.right > innerWidth + 1) out.push('dialog itself ' + Math.round(box.left) + '..' + Math.round(box.right) + ' of ' + innerWidth);
  const body = d.querySelector('.dlg-body');
  if (body && body.scrollWidth > body.clientWidth + 1) out.push('body scrolls sideways ' + body.scrollWidth + '>' + body.clientWidth);
  d.querySelectorAll('*').forEach((n) => {
    const r = n.getBoundingClientRect();
    if (r.width > 0 && (r.right > box.right + 1 || r.left < box.left - 1)) {
      let a = n.parentElement, clipped = false;
      while (a && a !== d) { const o = getComputedStyle(a); if (/auto|scroll|hidden|clip/.test(o.overflowX)) { clipped = true; break; } a = a.parentElement; }
      if (!clipped) out.push((n.tagName + '.' + String(n.className).split(' ')[0]) + ' "' + n.textContent.trim().slice(0, 24) + '" ' + Math.round(r.left) + '..' + Math.round(r.right));
    }
  });
  return out.slice(0, 3);
};
(async () => {
  const browser = await launch();
  const ctx = await context(browser, { viewport: 'mobile', theme: 'dark' });
  const p = await ctx.newPage();
  await mockFleet(p, 'full');
  let bad = 0, seen = 0;
  const report = async (width, name) => { seen++; const o = await p.evaluate(inside); if (o.length) { bad++; console.log(width, name, JSON.stringify(o)); } };
  const close = async () => { await p.keyboard.press('Escape'); await p.waitForTimeout(250); if (await p.locator('.dlg').count()) { await p.keyboard.press('Escape'); await p.waitForTimeout(250); } };
  for (const width of [320, 360, 390, 430]) {
    await p.setViewportSize({ width, height: 800 });
    // New virtual model, with everything open.
    await p.goto(DASH + '/dashboard/models#new');
    await p.waitForSelector('.model-form');
    await p.evaluate(() => document.querySelectorAll('.dlg details').forEach((x) => { x.open = true; }));
    await p.waitForTimeout(200);
    await report(width, 'new model (all open)');
    for (const rt of ['SGLang', 'llama.cpp', 'Dockerfile']) {
      await p.locator('.dlg .seg-btn, .dlg button', { hasText: new RegExp('^' + rt.replace('.', '\\.') + '$') }).first().click();
      await p.waitForTimeout(150);
      await report(width, 'new model · ' + rt);
    }
    await p.click('.dlg button:has-text("See what this would rent")');
    await p.waitForSelector('.model-form .offers .row');
    await report(width, 'new model · offers');
    await close();
    // Edit an existing model.
    await p.goto(DASH + '/dashboard/models');
    await p.waitForSelector('#pg-models .kebab');
    await p.locator('#pg-models .kebab').nth(2).click();
    await p.locator('.menu .menu-item', { hasText: /^Edit/ }).click();
    await p.waitForSelector('.model-form');
    await p.evaluate(() => document.querySelectorAll('.dlg details').forEach((x) => { x.open = true; }));
    await report(width, 'edit model (all open)');
    await close();
    // Routing: default policy, and a group.
    await p.locator('.view[data-view="models"] button', { hasText: /^Change$/ }).first().click();
    await p.waitForSelector('.dlg');
    await report(width, 'default routing policy');
    await close();
    await p.locator('.view[data-view="models"] button', { hasText: 'Tie models together' }).click();
    await p.waitForSelector('.dlg');
    await report(width, 'new group');
    await close();
    // Cloud key dialogs.
    await p.goto(DASH + '/dashboard/clouds');
    await p.waitForSelector('.view[data-view="clouds"] button:has-text("Connect")');
    for (const i of [0, 1]) {
      await p.locator('.view[data-view="clouds"] button', { hasText: /^Connect$/ }).nth(i).click();
      await p.waitForSelector('.dlg');
      await report(width, 'connect cloud ' + i);
      await close();
    }
    await p.locator('.view[data-view="clouds"] button', { hasText: 'Fix key' }).click();
    await p.waitForSelector('.dlg');
    await report(width, 'fix key');
    await close();
    // A rental's details, and ending one.
    await p.goto(DASH + '/dashboard/machines');
    await p.waitForSelector('#pg-machines .kebab');
    await p.locator('#pg-machines .kebab').first().click();
    const items = await p.locator('.menu .menu-item').allTextContents();
    await p.locator('.menu .menu-item').first().click();
    await p.waitForTimeout(350);
    if (await p.locator('.dlg').count()) { await report(width, 'rental · ' + items[0]); await close(); }
    // New account.
    await p.goto(DASH + '/dashboard/accounts');
    await p.waitForSelector('.view[data-view="accounts"] button:has-text("New account")');
    await p.click('.view[data-view="accounts"] button:has-text("New account")');
    await p.waitForSelector('.dlg');
    await report(width, 'new account');
    await close();
  }
  console.log(`swept ${seen} dialog×width combinations; ${bad} overflow`);
  await browser.close();
  process.exit(bad ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(1); });
