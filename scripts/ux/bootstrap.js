// Make the stack's account, make it an API key, and keep the key for the
// workers. stack.sh up runs this; it is safe to run again.
const fs = require('fs');
const path = require('path');
const { launch, context, ensureAccount, DASH, RUN } = require('./lib');

(async () => {
  const browser = await launch();
  await ensureAccount(browser);
  const ctx = await context(browser);
  const page = await ctx.newPage();
  await page.goto(DASH + '/dashboard');
  let key = await page.evaluate(() => {
    const el = document.querySelector('[data-full]');
    return el ? el.getAttribute('data-full') : null;
  });
  if (!key) {
    await page.evaluate(() => {
      const f = document.querySelector('form[action="/dashboard/keys/generate"]');
      f.querySelector('input[name=name]').value = 'workstation';
      f.submit();
    });
    await page.waitForLoadState('networkidle');
    key = await page.evaluate(() => {
      const el = document.querySelector('[data-full]');
      return el ? el.getAttribute('data-full') : null;
    });
  }
  if (!key) throw new Error('no api key on the dashboard');
  fs.mkdirSync(RUN, { recursive: true });
  fs.writeFileSync(path.join(RUN, 'api_key'), key, { mode: 0o600 });
  console.log('api key saved (' + key.length + ' chars)');
  await browser.close();
})().catch((e) => { console.error(e); process.exit(1); });
