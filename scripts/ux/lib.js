// Shared helpers for driving the local stack (stack.sh) with Playwright.
const { chromium } = require('playwright-core');
const fs = require('fs');
const path = require('path');

// Where the stack keeps its state and where screenshots go. Both are ignored
// by git.
const RUN = process.env.UX_RUN_DIR || path.join(__dirname, 'run');
const SHOTS = process.env.UX_SHOTS_DIR || path.join(__dirname, 'shots');

// The stack's addresses. DASH is the dashboard as a self-hosted install;
// HOSTED is the same binary with no public addresses set, which is how the
// hosted site runs, so its public pages are the ones to look at.
const RELAY = 'http://127.0.0.1:18080';
const DASH = 'http://127.0.0.1:18081';
const HOSTED = 'http://localhost:18082';

// The one account on the stack. It exists only in the stack's own database.
const EMAIL = 'dev@example.com';
const PASSWORD = 'uxdev-local-only';
const STATE = path.join(RUN, 'auth.json');

const VIEWPORTS = {
  desktop: { width: 1440, height: 900 },
  laptop: { width: 1180, height: 760 },
  tablet: { width: 820, height: 1100 },
  mobile: { width: 390, height: 844 },
};

// CHROMIUM names a browser to use. Without it, the first one found on this
// machine, and failing that the one `npx playwright-core install chromium`
// downloads.
function browserPath() {
  if (process.env.CHROMIUM) return process.env.CHROMIUM;
  const usual = [
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
    '/usr/bin/google-chrome',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  ];
  return usual.find((p) => fs.existsSync(p));
}

async function launch() {
  return chromium.launch({ executablePath: browserPath(), args: ['--no-sandbox'] });
}

// A browser context at one of VIEWPORTS, signed in unless `auth: false`.
async function context(browser, opts = {}) {
  const name = opts.viewport || 'desktop';
  return browser.newContext({
    viewport: VIEWPORTS[name],
    deviceScaleFactor: opts.scale || (name === 'mobile' ? 2 : 1),
    colorScheme: opts.theme || 'dark',
    isMobile: name === 'mobile',
    hasTouch: name === 'mobile',
    storageState: opts.auth === false ? undefined : (fs.existsSync(STATE) ? STATE : undefined),
  });
}

// Sign in, making the account first if the stack is new, and keep the session.
async function ensureAccount(browser) {
  const ctx = await browser.newContext();
  const page = await ctx.newPage();
  await page.goto(DASH + '/login');
  await page.fill('input[name=email]', EMAIL);
  await page.fill('input[name=password]', PASSWORD);
  await Promise.all([page.waitForLoadState('networkidle'), page.click('button[type=submit]')]);
  if (!page.url().includes('/dashboard')) {
    await page.goto(DASH + '/signup');
    await page.fill('input[name=email]', EMAIL);
    await page.fill('input[name=password]', PASSWORD);
    await Promise.all([page.waitForLoadState('networkidle'), page.click('button[type=submit]')]);
  }
  if (!page.url().includes('/dashboard')) throw new Error('could not sign in: ' + page.url());
  fs.mkdirSync(RUN, { recursive: true });
  await ctx.storageState({ path: STATE });
  await ctx.close();
}

async function shot(page, name, opts = {}) {
  fs.mkdirSync(path.dirname(path.join(SHOTS, name)), { recursive: true });
  await page.screenshot({ path: path.join(SHOTS, name + '.png'), fullPage: opts.fullPage !== false });
}

module.exports = { launch, context, ensureAccount, shot, RUN, SHOTS, RELAY, DASH, HOSTED, EMAIL, PASSWORD, STATE, VIEWPORTS };
