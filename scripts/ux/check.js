// Behaviour checks for the dashboard: navigation, forms, menus, dialogs, the
// keyboard, a relay that is down. Exits 1 if any fails.
//   node check.js
const { launch, context, DASH, EMAIL } = require('./lib');
const { mockFleet } = require('./mocks');
const results = [];
const ok = (name, cond, extra) => { results.push([cond ? 'PASS' : 'FAIL', name, extra || '']); };

(async () => {
  const browser = await launch();
  const ctx = await context(browser, { viewport: 'desktop' });
  const page = await ctx.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  page.on('console', (m) => { if (m.type() === 'error' && !/status of 404/.test(m.text())) errors.push(m.text()); });
  await mockFleet(page, 'full');
  const view = () => page.evaluate(() => document.body.getAttribute('data-view'));
  const visible = () => page.evaluate(() => [...document.querySelectorAll('.view')].filter((v) => !v.hidden).map((v) => v.dataset.view).join(','));

  await page.goto(DASH + '/dashboard/spend');
  ok('spend has its own address', (await view()) === 'spend' && (await visible()) === 'spend');
  await page.reload();
  ok('a reload stays on spend', (await view()) === 'spend' && page.url().endsWith('/dashboard/spend'));
  ok('title names the section', (await page.title()).startsWith('Spend'));

  await page.evaluate(() => { window.__mark = 1; });
  await page.click('.app-side [data-view-link="machines"]');
  ok('nav click changes the address', page.url().endsWith('/dashboard/machines') && (await visible()) === 'machines');
  ok('nav click does not reload the document', (await page.evaluate(() => window.__mark)) === 1);
  await page.goBack();
  ok('back returns to spend', page.url().endsWith('/dashboard/spend') && (await visible()) === 'spend');
  await page.goForward();
  ok('forward returns to machines', (await visible()) === 'machines');

  for (const [hash, want] of [['#virtual-models', 'models'], ['#keys', 'keys'], ['#account', 'settings'], ['#accounts', 'accounts'], ['#connect', 'keys']]) {
    await page.goto(DASH + '/dashboard' + hash);
    await page.waitForTimeout(150);
    ok('old address ' + hash + ' leads to ' + want, (await view()) === want && new URL(page.url()).pathname === '/dashboard/' + want, page.url());
  }
  for (const v of ['models', 'machines', 'spend', 'keys', 'clouds', 'settings', 'accounts']) {
    const resp = await page.goto(DASH + '/dashboard/' + v);
    ok('GET /dashboard/' + v, resp.status() === 200 && (await visible()) === v);
  }
  const nf = await page.goto(DASH + '/dashboard/nope');
  ok('unknown section is a 404', nf.status() === 404);

  // Keys: create, reveal, revoke with a confirm dialog.
  await page.goto(DASH + '/dashboard/keys');
  const before = await page.locator('.key-row').count();
  await page.fill('.key-make-form input[name=name]', 'check-' + Date.now());
  await Promise.all([page.waitForNavigation(), page.click('.key-make-form button[type=submit]')]);
  ok('creating a key lands back on keys', page.url().endsWith('/dashboard/keys') && (await page.locator('.key-row').count()) === before + 1, page.url());
  const row = page.locator('.key-row').first();
  await row.locator('[data-toggle-key]').click();
  ok('reveal shows the key', (await row.locator('.key-token').textContent()).startsWith('mr_') && !(await row.locator('.key-token').textContent()).includes('•'));
  await row.locator('form button[type=submit]').click();
  await page.waitForSelector('.dlg');
  ok('revoke asks first', (await page.locator('.dlg-title').textContent()).includes('Revoke'));
  await page.keyboard.press('Escape');
  await page.waitForTimeout(100);
  ok('escape cancels', (await page.locator('.dlg').count()) === 0 && (await page.locator('.key-row').count()) === before + 1);
  await row.locator('form button[type=submit]').click();
  await page.waitForSelector('.dlg');
  await Promise.all([page.waitForNavigation(), page.click('.dlg-foot [data-primary]')]);
  ok('confirm revokes and lands back on keys', page.url().endsWith('/dashboard/keys') && (await page.locator('.key-row').count()) === before, page.url());

  // ── The rebuilt pages ──
  const calls = [];
  const fctx = await context(browser, { viewport: 'desktop' });
  const f = await fctx.newPage();
  f.on('pageerror', (e) => errors.push('pages: ' + String(e)));
  await mockFleet(f, 'full', calls);
  await f.goto(DASH + '/dashboard');
  await f.waitForSelector('.attn-row');
  ok('overview lists what needs attention', (await f.locator('.attn-row').count()) === 2);
  ok('overview has five figures', (await f.locator('#pg-overview .stat').count()) === 5);
  ok('overview lists every model once', (await f.locator('#pg-overview .panel').nth(1).locator('.row').count()) === 8);
  ok('nav counts are filled', (await f.locator('#nav-count-spend').textContent()) === '$1.84/h' && (await f.locator('#nav-count-machines').textContent()) === '5');
  await f.click('#pg-overview .attn-row >> nth=1');
  ok('an attention row leads to its page', f.url().endsWith('/dashboard/clouds'));

  await f.waitForSelector('#pg-clouds .cloud-row');
  await f.locator('#pg-clouds .cloud-row', { hasText: 'SaladCloud' }).locator('button', { hasText: 'Connect' }).click();
  await f.waitForSelector('.dlg');
  ok('connecting SaladCloud asks for three things', (await f.locator('.dlg input').count()) === 3);
  await f.click('.dlg-foot [data-primary]');
  ok('no key: says so, sends nothing', (await f.locator('.dlg-error').isVisible()) && calls.length === 0);
  await f.fill('#cloud-key', 'sk-test-123');
  await f.fill('#cloud-org', 'acme');
  await f.fill('#cloud-project', 'prod');
  await f.keyboard.press('Enter');
  await f.waitForSelector('.dlg', { state: 'detached' });
  ok('saving sends the key then checks it', calls.length === 2 && calls[0].method === 'PUT' && calls[0].path === '/fleet/credentials/salad' &&
    calls[0].body.api_key === 'sk-test-123' && calls[0].body.organization === 'acme' && calls[1].path === '/fleet/credentials/salad/verify', JSON.stringify(calls));
  calls.length = 0;
  await f.locator('#pg-clouds .cloud-row', { hasText: 'RunPod' }).locator('.kebab').click();
  await f.locator('.menu-item', { hasText: 'Pause renting here' }).click();
  await f.waitForTimeout(300);
  ok('pausing a cloud keeps its key', calls.length === 1 && calls[0].body.enabled === false && !('api_key' in calls[0].body), JSON.stringify(calls));

  calls.length = 0;
  // The navigation's counts are the same whichever page is open.
  const navCounts = async () => {
    await f.waitForFunction(() => (document.getElementById('nav-count-models') || {}).textContent !== '', null, { timeout: 8000 }).catch(() => {});
    await f.waitForTimeout(400);
    return f.evaluate(() => ['models', 'machines', 'spend', 'clouds'].map((v) => (document.getElementById('nav-count-' + v) || {}).textContent).join(' | '));
  };
  await f.goto(DASH + '/dashboard');
  await f.waitForSelector('.attn-row');
  const countsHome = await navCounts();
  for (const where of ['spend', 'keys', 'settings']) {
    await f.goto(DASH + '/dashboard/' + where);
    const here = await navCounts();
    ok('nav counts on ' + where + ' match Overview (' + here + ')', here === countsHome && /^\d+ \| \d+ \| /.test(here));
  }
  await f.goto(DASH + '/dashboard/spend');
  await f.waitForSelector('#lim-hourly');
  ok('limits: nothing to save until something changes', await f.locator('#pg-spend button[type=submit]').isDisabled());
  await f.fill('#lim-hourly', '12.5');
  await f.fill('#lim-day', '');
  await f.waitForTimeout(6000); // a refresh must not undo what is being typed
  ok('limits: typing survives a refresh', (await f.inputValue('#lim-hourly')) === '12.5');
  await f.click('#pg-spend button[type=submit]');
  await f.waitForTimeout(300);
  ok('limits: saved as typed, with no daily budget', calls.length === 1 && calls[0].path === '/fleet/settings' && calls[0].body.max_hourly_usd === 12.5 &&
    calls[0].body.max_instances === 8 && !('daily_budget_usd' in calls[0].body) && calls[0].body.enabled === true, JSON.stringify(calls));
  calls.length = 0;
  await f.locator('#spend-actions .switch').click();
  await f.waitForSelector('.dlg');
  ok('turning renting off asks first', (await f.locator('.dlg-title').textContent()).includes('Turn renting off') && calls.length === 0);
  await f.keyboard.press('Escape');
  await f.waitForTimeout(150);
  ok('cancelling leaves renting on', (await f.locator('#spend-actions input').isChecked()) && calls.length === 0);
  await f.locator('#spend-actions .switch').click();
  await f.click('.dlg-foot [data-primary]');
  await f.waitForTimeout(300);
  ok('confirming turns renting off', calls.length === 1 && calls[0].body.enabled === false, JSON.stringify(calls));
  await f.locator('#pg-spend .seg-btn', { hasText: 'Table' }).click();
  ok('spend per day has a table view', (await f.locator('#pg-spend .dtable tbody tr').count()) === 14);
  await f.locator('#pg-spend .seg-btn', { hasText: 'Chart' }).click();
  await f.locator('.chart-col').nth(5).hover();
  ok('a day shows its figures on hover', await f.locator('.tip').isVisible());

  calls.length = 0;
  await f.goto(DASH + '/dashboard/machines');
  await f.waitForSelector('#pg-machines .kebab');
  ok('machines: yours and rented are apart', (await f.locator('#pg-machines .panel').nth(0).locator('tbody tr').count()) === 3 &&
    (await f.locator('#pg-machines .panel').nth(1).locator('tbody tr').count()) === 4);
  await f.locator('#pg-machines .kebab').first().click();
  await f.locator('.menu-item', { hasText: 'Details and log' }).click();
  ok('a rented machine shows its log', await f.locator('.dlg .log').isVisible());
  await f.locator('.dlg-foot button', { hasText: 'End machine' }).click();
  await f.waitForSelector('.dlg-title:has-text("End this machine?")');
  await f.click('.dlg-foot [data-primary]');
  await f.waitForTimeout(300);
  ok('ending a machine asks, then does it', calls.length === 1 && calls[0].method === 'DELETE' && calls[0].path.startsWith('/fleet/instances/'), JSON.stringify(calls));
  await f.locator('#pg-machines .seg-btn', { hasText: 'Failed' }).click();
  ok('history can be narrowed to failures', (await f.locator('#pg-machines .panel', { hasText: 'Rental history' }).locator('tbody tr').count()) === 2);
  await fctx.close();

  // Nothing yet: the overview says how to begin.
  const ectx = await context(browser, { viewport: 'desktop' });
  const e = await ectx.newPage();
  await mockFleet(e, 'empty');
  await e.goto(DASH + '/dashboard');
  await e.waitForSelector('.steps');
  ok('an empty account is shown how to begin', (await e.locator('.step').count()) === 3 && !(await e.locator('#pg-overview .stats').isVisible()));
  await ectx.close();

  // ── Models: one list, the form, routing ──
  {
    const calls = [];
    const mc = await context(browser, { viewport: 'desktop' });
    const p = await mc.newPage();
    p.on('pageerror', (e) => errors.push('models: ' + String(e)));
    p.on('console', (m) => { if (m.type() === 'error' && !/status of 40[04]/.test(m.text())) errors.push('models: ' + m.text()); });
    await mockFleet(p, 'full', calls);
    await p.goto(DASH + '/dashboard/models');
    await p.waitForSelector('.mrow');
    // Put back anything an earlier, interrupted run left in the relay.
    await p.evaluate(async () => {
      const state = await window.MR.api('GET', '/dashboard/routing');
      const cfg = state.config;
      cfg.groups = (cfg.groups || []).filter((g) => g.name !== 'Check group');
      cfg.model_overrides = {};
      cfg.expose_debug_headers = false;
      cfg.default_policy.strategy = 'prefix_aware';
      await window.MR.api('POST', '/dashboard/routing', { config: cfg });
      await window.MR.refresh('routing');
    });
    await p.waitForTimeout(300);
    calls.length = 0;
    ok('models: virtual and own-machine models share one list', (await p.locator('.mrow').count()) === 8, 'rows ' + (await p.locator('.mrow').count()));
    ok('models: what needs attention is first', (await p.locator('.mrow .mono').first().textContent()) === 'research/mistral-large-ft');
    await p.click('.seg-btn:has-text("Virtual")');
    ok('models: filter to virtual', (await p.locator('.mrow').count()) === 5);
    await p.click('.seg-btn:has-text("Your machines")');
    ok('models: filter to own machines', (await p.locator('.mrow').count()) === 3);
    await p.click('#pg-models .seg-btn:has-text("All")');
    await p.fill('#pg-models .search', 'qwen');
    ok('models: search narrows the list', (await p.locator('.mrow').count()) === 2);
    await p.fill('#pg-models .search', '');

    // Opening a model shows where it runs.
    await p.locator('.mrow', { hasText: 'acme/qwen3-coder' }).locator('.mrow-toggle').click();
    const open = p.locator('.mrow.is-open');
    ok('models: an open model lists its machines', (await open.locator('.dtable tbody tr').count()) === 2 && (await open.locator('.fact').count()) >= 5);
    ok('models: scale-down shows how many machines can be released while traffic continues',
      (await open.textContent()).includes('1 eligible for scale-down') && (await open.textContent()).includes('release 1 machine and keep 1 ready'));
    const firstMachine = await open.locator('.dtable tbody tr').first().textContent();
    ok('models: a rented machine says what it is', /RTX A6000.*RunPod/.test(firstMachine), firstMachine);
    await p.waitForTimeout(5600);
    ok('models: a refresh keeps it open', (await p.locator('.mrow.is-open').count()) === 1);

    // A link from Overview opens the model it names.
    await p.goto(DASH + '/dashboard');
    await p.waitForSelector('#pg-overview .stats');
    await p.locator('#pg-overview a', { hasText: 'acme/llama-70b-q4' }).first().click();
    await p.waitForSelector('.mrow.is-open');
    ok('models: a link to a model opens it', p.url().includes('/dashboard/models') && (await p.locator('.mrow.is-open .mono').first().textContent()) === 'acme/llama-70b-q4');

    // New virtual model: what is typed is what is sent.
    await p.click('[data-action="new-model"]');
    await p.waitForSelector('#vm-id');
    ok('form: the few things every model needs are showing', (await p.locator('#vm-vram').isVisible()) && (await p.locator('#vm-max').isVisible()) && !(await p.locator('#vm-args').isVisible()) && !(await p.locator('#vm-port').isVisible()));
    await p.click('.dlg-foot [data-primary]');
    ok('form: a model needs an ID', /ID/.test(await p.locator('.dlg-error').textContent()));
    await p.fill('#vm-id', 'acme/new-chat');
    await p.click('#vm-runtime .seg-btn:has-text("Basalt")');
    ok('form: Basalt suggests a pack and defaults to one request on Blackwell',
      (await p.locator('#vm-source').getAttribute('placeholder')).endsWith('.basalt') &&
      (await p.locator('#vm-conc').getAttribute('placeholder')).startsWith('1 ') &&
      (await p.locator('#vm-gpu-models').getAttribute('placeholder')).includes('Blackwell'));
    await p.click('text=See what this would rent');
    await p.waitForSelector('.model-form .offers .row');
    const basaltOffer = calls.find((c) => c.path === '/fleet/offers');
    ok('form: Basalt previews only RTX Blackwell with CUDA 13',
      basaltOffer && basaltOffer.body.min_cuda_version === '13.0' &&
      basaltOffer.body.gpu_models.includes('RTX 5090') && !basaltOffer.body.gpu_models.includes('RTX 4090'));
    calls.length = 0;
    await p.click('#vm-runtime .seg-btn:has-text("TensorRT-LLM")');
    ok('form: TensorRT-LLM suggests a repo and permits batching',
      (await p.locator('#vm-source').getAttribute('placeholder')).includes('Qwen/') &&
      (await p.locator('#vm-conc').getAttribute('placeholder')).startsWith('16 ') &&
      (await p.locator('#vm-min-cuda').getAttribute('placeholder')).startsWith('13.0'));
    await p.click('#vm-runtime .seg-btn:has-text("llama.cpp")');
    ok('form: the hint follows the server', (await p.locator('#vm-source').getAttribute('placeholder')).includes('GGUF'));
    await p.fill('#vm-source', 'bartowski/Qwen2.5-7B-Instruct-GGUF:Q4_K_M');
    await p.fill('#vm-vram', '16');
    await p.fill('#vm-price', '0.5');
    await p.fill('#vm-idle', '2');
    await p.locator('#vm-idle').locator('xpath=..').locator('select').selectOption({ label: 'hours' });
    await p.click('summary:has-text("CPU, memory, disk")');
    await p.locator('.pick', { hasText: 'Vast.ai' }).click();
    await p.fill('#vm-gpu-models', 'RTX 4090, A6000');
    await p.fill('#vm-regions', 'US, CA');
    await p.click('text=See what this would rent');
    await p.waitForSelector('.model-form .offers .row');
    const offer = calls.find((c) => c.path === '/fleet/offers');
    ok('form: the preview uses the region list', offer && offer.body.regions.join() === 'US,CA');
    ok('form: the preview asks with what is typed', offer && offer.body.min_vram_gb === 16 && offer.body.max_hourly_usd === 0.5 && offer.body.clouds.join() === 'vast' && offer.body.gpu_models.join() === 'RTX 4090,A6000', JSON.stringify(offer && offer.body));
    ok('form: the preview lists machines and what was left out', (await p.locator('.model-form .offers .row').count()) === 4 && (await p.locator('.model-form', { hasText: 'Lium was left out' }).count()) === 1);
    await p.click('summary:has-text("Server options")');
    await p.fill('#vm-args', "--jinja\n--chat-template-file /tmp/mr-files/t.jinja --alias 'my model'");
    await p.fill('#vm-env', 'HF_HUB_OFFLINE=1\nFOO=a=b');
    await p.click('button:has-text("Add a file")');
    await p.fill('.file-name', 't.jinja');
    await p.fill('.file-body', '{{ messages }}');
    ok('form: a file says where it will be', (await p.locator('.file-path').textContent()) === '/tmp/mr-files/t.jinja');
    await p.click('summary:has-text("Advanced")');
    await p.fill('#vm-meta', '{"reasoning": tru');
    await p.click('.dlg-foot [data-primary]');
    ok('form: bad JSON is said, and nothing is sent', /JSON/.test(await p.locator('.dlg-error').textContent()) && !calls.some((c) => c.path === '/virtual-models'));
    await p.fill('#vm-meta', '{"reasoning": true}');
    await p.fill('#vm-ctx', '32768');
    await p.click('.dlg-foot [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    const made = calls.find((c) => c.method === 'POST' && c.path === '/virtual-models');
    const b = made && made.body;
    ok('form: saves the same region list as the preview', b && b.constraints.regions.join() === 'US,CA');
    ok('form: registers with every field as typed', b && b.model_id === 'acme/new-chat' && b.runtime === 'llama_cpp' && b.source.endsWith(':Q4_K_M')
      && b.args === "--jinja\n--chat-template-file /tmp/mr-files/t.jinja --alias 'my model'" && b.env.FOO === 'a=b' && b.env.HF_HUB_OFFLINE === '1'
      && b.files['t.jinja'] === '{{ messages }}' && b.metadata.reasoning === true && b.context_length === 32768 && b.enabled === true, JSON.stringify(b));
    ok('form: constraints and scaling carry the units', b && b.constraints.gpu_count === 1 && b.constraints.min_vram_gb === 16 && b.constraints.max_hourly_usd === 0.5
      && b.constraints.disk_gb === 80 && b.scaling.idle_timeout_secs === 7200 && b.scaling.max_instances === 1 && b.scaling.hedge_after_secs === 420
      && b.scaling.max_concurrency === undefined && b.scaling.scale_up_at_concurrency === undefined && b.scaling.scale_up_sustain_secs === undefined && b.dockerfile === undefined, JSON.stringify(b && [b.constraints, b.scaling]));

    calls.length = 0;
    await p.click('[data-action="new-model"]');
    await p.fill('#vm-price', '0.47');
    await p.click('#vm-runtime .seg-btn:has-text("NInfer")');
    ok('form: NInfer offers a native file or a Muse recipe',
      (await p.locator('#vm-source').getAttribute('placeholder')).includes('.ninfer') &&
      (await p.locator('#vm-conc').getAttribute('placeholder')).startsWith('1 '));
    await p.click('button:has-text("Use Muse Glimmer")');
    ok('form: applying the preset does not create a model', !calls.some(c => c.path === '/virtual-models'));
    await p.click('text=See what this would rent');
    await p.waitForSelector('.model-form .offers .row');
    const preview4090 = calls.find(c => c.path === '/fleet/offers').body;
    ok('form: Muse previews a single 4090 and preserves the price ceiling',
      preview4090.gpu_count === 1 && preview4090.gpu_models.join() === 'RTX 4090' && preview4090.min_cuda_version === '13.0' &&
      preview4090.min_ram_gb === 32 && preview4090.disk_gb === 64 && preview4090.max_hourly_usd === 0.47);
    await p.click('.dlg-foot [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    const muse = calls.find(c => c.method === 'POST' && c.path === '/virtual-models').body;
    ok('form: Muse uses the pinned Unsloth input, four shared slots and vision',
      muse.runtime === 'ninfer' && muse.source.endsWith('UD-IQ4_XS.gguf@3fd47b689ebdc2e160b537717cae869a85e1811a') &&
      muse.args.includes('--kv-page-budget 3640') && muse.args.includes('--vision-residency overlay --vision') &&
      muse.args.includes('--spec dflash2 --draft-tokens 7') && muse.metadata.reasoning &&
      muse.context_length === 262144 && muse.scaling.max_concurrency === 4 && muse.scaling.min_instances === 0 &&
      muse.scaling.max_instances === 1 && muse.scaling.cold_start_timeout_secs === 2400 &&
      muse.scaling.hedge_after_secs === 0 && muse.scaling.boot_hedge_after_secs === 0, JSON.stringify(muse));

    // Editing keeps what the form does not show.
    calls.length = 0;
    await p.locator('.mrow', { hasText: 'acme/qwen3-coder' }).locator('.kebab').click();
    await p.click('.menu-item:has-text("Edit")');
    await p.waitForSelector('#vm-id');
    ok('edit: the ID is fixed and the options are open', (await p.locator('#vm-id').isDisabled()) && (await p.locator('#vm-args').inputValue()) === '--enable-auto-tool-choice\n--tool-call-parser hermes');
    ok('edit: 15 minutes reads as 15 minutes', (await p.locator('#vm-idle').inputValue()) === '15');
    await p.fill('#vm-max', '5');
    ok('edit: early scaling is shown separately from the limit', (await p.inputValue('#vm-conc')) === '8' && (await p.inputValue('#vm-scale-up')) === '6');
    await p.fill('#vm-scale-up', '9');
    await p.click('.dlg-foot [data-primary]');
    ok('edit: a threshold above the limit is rejected', /1 to 8/.test(await p.locator('.dlg-error').textContent()) && calls.length === 0);
    await p.fill('#vm-scale-up', '5');
    await p.fill('#vm-sustain', '60');
    await p.click('.dlg-foot [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    const put = calls.find((c) => c.method === 'PUT');
    ok('edit: saves to the model, keeping the rest', put && put.path === '/virtual-models/acme/qwen3-coder' && put.body.scaling.max_instances === 5
      && put.body.scaling.max_concurrency === 8 && put.body.scaling.scale_up_at_concurrency === 5 && put.body.scaling.scale_up_sustain_secs === 60
      && put.body.scaling.boot_timeout_secs === 2400 && put.body.scaling.idle_timeout_secs === 900 && put.body.constraints.max_hourly_usd === 1.2
      && put.body.status === undefined && put.body.command === undefined, JSON.stringify(put));

    // Turning off asks first; deleting asks first.
    calls.length = 0;
    await p.locator('.mrow', { hasText: 'acme/qwen3-coder' }).locator('.kebab').click();
    await p.click('.menu-item:has-text("Turn off")');
    await p.click('.dlg button:has-text("Cancel")');
    ok('turn off: cancelling sends nothing', calls.length === 0);
    await p.locator('.mrow', { hasText: 'acme/qwen3-coder' }).locator('.kebab').click();
    await p.click('.menu-item:has-text("Turn off")');
    await p.click('.dlg [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    ok('turn off: confirmed, sends enabled false', calls.length === 1 && calls[0].method === 'PUT' && calls[0].body.enabled === false && calls[0].body.model_id === 'acme/qwen3-coder');
    calls.length = 0;
    await p.locator('.mrow', { hasText: 'acme/whisper-large' }).locator('.kebab').click();
    await p.click('.menu-item:has-text("Delete")');
    await p.click('.dlg [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    ok('delete: confirmed, deletes that model', calls.length === 1 && calls[0].method === 'DELETE' && calls[0].path === '/virtual-models/acme/whisper-large');

    // Routing, saved to the real relay and put back afterwards.
    calls.length = 0;
    const routingPanel = p.locator('#pg-models .panel', { hasText: 'Default policy' });
    await routingPanel.locator('button:has-text("Change")').click();
    await p.locator('.card-opt', { hasText: 'Least busy' }).click();
    ok('routing: options follow the strategy', (await p.locator('.dlg', { hasText: 'When the warm machine is busy' }).count()) === 0);
    await p.click('.dlg-foot [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    ok('routing: the default is saved', calls.length === 1 && calls[0].body.config.default_policy.strategy === 'least_loaded');
    await p.waitForFunction(() => /Least busy/.test(document.querySelector('#pg-models').textContent));
    ok('routing: the page says what is now in force', true);
    await routingPanel.locator('button:has-text("Change")').click();
    await p.locator('.card-opt', { hasText: 'Keep conversations warm' }).click();
    await p.click('.dlg-foot [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });

    // One model gets a policy of its own, then gives it up.
    calls.length = 0;
    await p.locator('.mrow', { hasText: 'llama3.3:70b' }).locator('.kebab').click();
    await p.click('.menu-item:has-text("Routing")');
    await p.locator('.card-opt', { hasText: 'Preferred machines first' }).click();
    ok('routing: the order starts with the machines that serve it', (await p.locator('.order-item').count()) === 2);
    await p.locator('.order-item').nth(1).locator('button[aria-label^="Move"][aria-label$="up"]').click();
    const first = await p.locator('.order-item .truncate').first().textContent();
    await p.click('.dlg-foot [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    const own = calls[0] && calls[0].body.config.model_overrides['llama3.3:70b'];
    ok('routing: a model gets a policy of its own', own && own.strategy === 'priority_failover' && own.worker_priority[0] === first, JSON.stringify(own));
    await p.locator('.mrow', { hasText: 'llama3.3:70b' }).locator('.mrow-toggle').click();
    await p.waitForFunction(() => [...document.querySelectorAll('.mrow.is-open')].some((n) => /llama3\.3:70b/.test(n.textContent) && /its own/.test(n.textContent)));
    ok('routing: the model says it has its own', true);
    await p.locator('.mrow.is-open', { hasText: 'llama3.3:70b' }).locator('.fact .link-btn').click();
    await p.click('.dlg button:has-text("Use the default instead")');
    await p.waitForSelector('.dlg', { state: 'detached' });
    ok('routing: and can give it up', calls.length === 2 && calls[1].body.config.model_overrides['llama3.3:70b'] === undefined);

    // Groups.
    calls.length = 0;
    await p.click('button:has-text("Tie models together")');
    await p.click('.dlg-foot [data-primary]');
    ok('group: needs a name', /name/.test(await p.locator('.dlg-error').textContent()));
    await p.locator('.dlg .field', { hasText: 'Name' }).first().locator('input').fill('Check group');
    await p.click('.dlg-foot [data-primary]');
    ok('group: needs a model', /model/.test(await p.locator('.dlg-error').textContent()));
    await p.locator('.card-opt', { hasText: 'One model ID' }).click();
    ok('group: a pool lists models by machine', (await p.locator('.check-group').count()) >= 3);
    await p.locator('.check-list .check').first().click();
    await p.locator('.dlg .field', { hasText: 'Model ID clients use' }).locator('input').fill('check-pool');
    await p.click('.dlg-foot [data-primary]');
    await p.waitForSelector('.dlg', { state: 'detached' });
    const g = calls[0] && calls[0].body.config.groups.find((x) => x.name === 'Check group');
    ok('group: created as a pool', g && g.mode === 'unified_pool' && g.pool_model_id === 'check-pool' && g.targets.length === 1 && !!g.targets[0].worker_name, JSON.stringify(g));
    const row = p.locator('#pg-models .row', { hasText: 'Check group' });
    await row.waitFor();
    ok('group: listed with what it is served as', /Served as check-pool/.test(await row.textContent()));
    await p.waitForFunction(() => [...document.querySelectorAll('.mrow .mono')].some((n) => n.textContent === 'check-pool'));
    ok('group: its ID joins the models', true);
    await row.locator('.kebab').click();
    await p.click('.menu-item:has-text("Delete")');
    await p.click('.dlg [data-primary]');
    await row.waitFor({ state: 'detached' });
    ok('group: deleted after asking', calls.length === 2 && !calls[1].body.config.groups.some((x) => x.name === 'Check group'));

    // The debug headers switch.
    calls.length = 0;
    await p.locator('#pg-models .switch').click();
    await p.waitForFunction(() => document.querySelector('#pg-models .switch input').checked);
    await p.waitForTimeout(500);
    ok('routing: the switch saves', calls.length === 1 && calls[0].body.config.expose_debug_headers === true, JSON.stringify(calls.map((c) => c.body.config.expose_debug_headers)));
    await p.locator('#pg-models .switch').click();
    await p.waitForTimeout(700);
    ok('routing: and turns off again', calls.length === 2 && calls[1].body.config.expose_debug_headers === false);
    await mc.close();

    // Nothing yet.
    const ec2 = await context(browser, { viewport: 'desktop' });
    const e2 = await ec2.newPage();
    await mockFleet(e2, 'empty');
    await e2.goto(DASH + '/dashboard/models');
    await e2.waitForSelector('#pg-models .empty');
    ok('models: an empty account is told what a model is', /No models yet/.test(await e2.locator('#pg-models .empty').first().textContent()) && (await e2.locator('#pg-models .empty button:has-text("New virtual model")').count()) === 1);
    await ec2.close();
  }

  // ── A rental's rate: its own column where there is room, under the cost where there is not ──
  for (const [vp, want] of [['desktop', [true, false]], ['tablet', [false, true]], ['mobile', [true, false]]]) {
    const fc = await context(browser, { viewport: vp });
    const f = await fc.newPage();
    await mockFleet(f, 'full');
    await f.goto(DASH + '/dashboard/machines');
    await f.waitForSelector('#pg-machines .dtable td.fold', { state: 'attached' });
    const got = await f.evaluate(() => {
      const shown = (n) => getComputedStyle(n).display !== 'none';
      return [shown(document.querySelector('#pg-machines .dtable td.fold')), shown(document.querySelector('#pg-machines .dtable .folded'))];
    });
    ok('machines (' + vp + '): the rate is shown once', got[0] === want[0] && got[1] === want[1]);
    await fc.close();
  }

  // ── The icon rail: every icon has a name, and a warning stays in sight ──
  {
    const rc = await context(browser, { viewport: 'tablet' });
    const r = await rc.newPage();
    await mockFleet(r, 'full');
    await r.goto(DASH + '/dashboard');
    await r.waitForFunction(() => /failing/.test((document.getElementById('nav-count-clouds') || {}).textContent || ''));
    const names = await r.evaluate(() => [...document.querySelectorAll('.app-side .app-nav-item')].map((a) => a.innerText.trim()));
    ok('rail: every section link has a name to read out', names.length >= 8 && names.every((n) => n.length > 2));
    const dot = await r.evaluate(() => {
      const b = document.getElementById('nav-count-clouds').getBoundingClientRect();
      return [Math.round(b.width), Math.round(b.height)];
    });
    ok('rail: a failing cloud key shows as a dot on its icon', dot[0] === 8 && dot[1] === 8);
    await r.hover('.app-side [data-view-link="clouds"]');
    await r.waitForSelector('.tip:not([hidden])');
    ok('rail: pointing at an icon names it and says what it counts', /GPU Clouds\s+1 failing/.test(await r.locator('.tip').innerText()));
    await r.mouse.move(500, 500);
    await r.waitForSelector('.tip', { state: 'hidden' });
    ok('rail: the name goes when the pointer leaves', true);
    await rc.close();
  }

  // ── A row's menu with the keyboard, across a redraw of its list ──
  {
    const kc = await context(browser, { viewport: 'desktop' });
    const k = await kc.newPage();
    await mockFleet(k, 'full');
    await k.goto(DASH + '/dashboard/models');
    await k.waitForSelector('#pg-models .kebab');
    const focused = () => k.evaluate(() => (document.activeElement.className + '|' + (document.activeElement.getAttribute('aria-label') || document.activeElement.innerText || '')).trim());
    await k.locator('#pg-models .kebab').first().focus();
    const opener = await focused();
    await k.keyboard.press('Enter');
    await k.waitForSelector('.menu .menu-item');
    const first = await focused();
    await k.keyboard.press('End');
    const last = await focused();
    await k.keyboard.press('Home');
    ok('menu: Home and End go to its first and last item', (await focused()) === first && last !== first);
    // The list under it is drawn again; the button that opened it is replaced.
    await k.evaluate(() => { const b = document.querySelector('#pg-models .kebab'); b.parentNode.replaceChild(b.cloneNode(true), b); });
    await k.keyboard.press('Escape');
    await k.waitForSelector('.menu', { state: 'detached' });
    ok('menu: closing it after its list was redrawn leaves the keyboard on its button', (await focused()) === opener);
    await kc.close();
  }

  // ── A refused value: which field, marked, with the keyboard in it ──
  {
    const vc = await context(browser, { viewport: 'desktop' });
    const v = await vc.newPage();
    const writes = [];
    await mockFleet(v, 'full', writes);
    const sent = () => writes.filter((c) => c.method !== 'GET').length;
    await v.goto(DASH + '/dashboard/spend');
    await v.waitForSelector('#lim-hourly');
    await v.fill('#lim-hourly', '-5');
    await v.click('.view[data-view="spend"] button:has-text("Save limits")');
    await v.waitForSelector('#lim-hourly[aria-invalid="true"]');
    ok('limits: a refused value names its field and nothing is sent',
      /Total per hour/.test(await v.locator('.view[data-view="spend"] .form-note.err').textContent()) && sent() === 0
      && (await v.evaluate(() => document.activeElement.id)) === 'lim-hourly');
    await v.fill('#lim-hourly', '12');
    ok('limits: typing again clears the mark', !(await v.locator('#lim-hourly[aria-invalid]').count()) && !(await v.locator('.view[data-view="spend"] .form-note.err').count()));

    await v.goto(DASH + '/dashboard/models#new');
    await v.waitForSelector('.model-form');
    await v.click('.dlg-foot button:last-child');
    await v.waitForSelector('#vm-id[aria-invalid="true"]');
    ok('model form: no ID marks the ID field', /Give the model an ID/.test(await v.locator('.dlg-error').textContent()));
    await v.fill('#vm-id', 'acme/check');
    ok('model form: typing the ID clears the complaint', await v.locator('.dlg-error').isHidden());
    await v.evaluate(() => { document.getElementById('vm-cpu').value = '-3'; });
    await v.click('.dlg-foot button:last-child');
    await v.waitForSelector('#vm-cpu[aria-invalid="true"]');
    ok('model form: a wrong number in a closed section opens it and is named',
      /CPU/.test(await v.locator('.dlg-error').textContent()) && (await v.locator('#vm-cpu').isVisible())
      && (await v.evaluate(() => document.activeElement.id)) === 'vm-cpu' && sent() === 0);
    await v.evaluate(() => { document.getElementById('vm-cpu').value = ''; });
    await v.focus('#vm-gpus');
    await v.keyboard.press('Control+A');
    await v.keyboard.type('e');
    await v.click('.dlg-foot button:last-child');
    await v.waitForSelector('#vm-gpus[aria-invalid="true"]');
    ok('model form: letters in a number box are refused, not read as empty', /GPUs/.test(await v.locator('.dlg-error').textContent()) && sent() === 0);
    await vc.close();
  }

  // ── The relay not answering is not an empty account ──
  {
    const dc = await context(browser, { viewport: 'desktop' });
    const d = await dc.newPage();
    d.on('pageerror', (e) => errors.push('down: ' + e.message));
    let down = true;
    const fail = async (route) => {
      if (!down) return route.fallback();
      return route.fulfill({ status: 502, contentType: 'application/json', body: JSON.stringify({ error: 'The relay is not answering.' }) });
    };
    await d.route('**/dashboard/workers', fail);
    await d.route('**/dashboard/stats', fail);
    await d.route('**/dashboard/routing', fail);
    await d.route('**/dashboard/fleet/**', fail);
    await d.goto(DASH + '/dashboard');
    await d.waitForSelector('.app-down:not([hidden])');
    ok('down: overview says the relay is not answering, not how to begin',
      /not answering/.test(await d.locator('.app-down').textContent()) && !(await d.locator('.start').count()));
    await d.click('.app-side [data-view-link="models"]');
    await d.waitForTimeout(600);
    ok('down: models does not say there are none', !(await d.locator('#pg-models', { hasText: 'No models yet' }).count()) && (await d.locator('.app-down').isVisible()));
    down = false;
    await d.waitForSelector('.app-down', { state: 'hidden', timeout: 30000 });
    await d.waitForSelector('#pg-models .mrow');
    ok('down: when the relay answers again the notice goes and the models come back', (await d.locator('#pg-models .mrow').count()) > 0);
    await dc.close();
  }

  // ── Machines of your own and nothing ever rented (the relay as it really is) ──
  {
    const oc = await context(browser, { viewport: 'desktop' });
    const o = await oc.newPage();
    o.on('pageerror', (e) => errors.push('own-only: ' + e.message));
    await o.goto(DASH + '/dashboard');
    await o.waitForSelector('.rent-intro');
    ok('overview: an account that never rented is told what renting is',
      (await o.locator('.rent-intro').isVisible())
      && !(await o.locator('#pg-overview .panel', { hasText: 'Rented now' }).first().isVisible())
      && (await o.locator('#pg-overview .stats .stat').count()) === 3,
      'tiles ' + (await o.locator('#pg-overview .stats .stat').count()));
    await o.click('.rent-intro a:has-text("New virtual model")');
    await o.waitForSelector('.model-form');
    ok('overview: its button opens the form on Models', o.url().endsWith('/dashboard/models'), o.url());
    await oc.close();
  }

  // ── Forms say what they did, on the page they are on ──
  {
    const fc = await context(browser, { viewport: 'desktop' });
    const p = await fc.newPage();
    p.on('pageerror', (e) => errors.push('forms: ' + String(e)));
    await mockFleet(p, 'full');
    const toast = async () => (await p.locator('.toast').last().textContent().catch(() => '')) || '';

    // Settings.
    await p.goto(DASH + '/dashboard/settings');
    ok('settings: says whose account this is', (await p.locator('#settings-account-id').textContent()).length === 36 && (await p.locator('.kv').textContent()).includes(EMAIL));
    await p.fill('#acct-current', 'not-the-password');
    await p.fill('#acct-new', 'another-password-1');
    await p.check('[data-show-passwords]');
    ok('settings: passwords can be shown while typing', (await p.locator('#acct-new').getAttribute('type')) === 'text');
    await Promise.all([p.waitForNavigation(), p.click('button:has-text("Change password")')]);
    await p.waitForSelector('.toast.err');
    ok('settings: a wrong password is said on the settings page', p.url().endsWith('/dashboard/settings') && /current password is not right/.test(await toast()));
    await p.reload();
    ok('settings: and is said once', (await p.locator('.toast').count()) === 0);
    await p.click('[data-theme-set="light"]');
    ok('settings: light can be chosen', (await p.evaluate(() => document.documentElement.getAttribute('data-theme'))) === 'light');
    await p.reload();
    ok('settings: and is kept', (await p.evaluate(() => document.documentElement.getAttribute('data-theme'))) === 'light' && (await p.locator('[data-theme-set="light"]').getAttribute('aria-pressed')) === 'true');
    await p.click('[data-theme-set="system"]');
    ok('settings: or left to the system', (await p.evaluate(() => document.documentElement.getAttribute('data-theme'))) === null);

    // Keys.
    await p.goto(DASH + '/dashboard/keys');
    await p.fill('.key-make-form input[name="name"]', 'notice check');
    await Promise.all([p.waitForNavigation(), p.click('.key-make-form button[type="submit"]')]);
    await p.waitForSelector('.toast');
    ok('keys: making one is said', /Made the key .notice check./.test(await toast()), await toast());
    const row = p.locator('.key-row', { hasText: 'notice check' });
    await row.locator('button:has-text("Revoke")').click();
    await Promise.all([p.waitForNavigation(), p.click('.dlg [data-primary]')]);
    await p.waitForSelector('.toast');
    ok('keys: revoking one is said', /Revoked the key .notice check./.test(await toast()) && (await p.locator('.key-row', { hasText: 'notice check' }).count()) === 0, await toast());

    // Accounts.
    await p.goto(DASH + '/dashboard/accounts');
    const rows = () => p.locator('#accounts-list [data-account]').count();
    const before = await rows();
    await p.click('[data-action="new-account"]');
    await p.click('.dlg-foot [data-primary]');
    ok('accounts: an account needs an email', /email/.test(await p.locator('.dlg-error').textContent()));
    await p.locator('.dlg input[type="email"]').fill('check-person@example.com');
    await p.locator('.dlg .input.mono').fill('short');
    await p.click('.dlg-foot [data-primary]');
    ok('accounts: and a password long enough', /at least 8/.test(await p.locator('.dlg-error').textContent()));
    await p.click('.dlg button:has-text("Make one")');
    ok('accounts: a password can be made for it', (await p.locator('.dlg .input.mono').inputValue()).length === 20);
    await Promise.all([p.waitForNavigation(), p.click('.dlg-foot [data-primary]')]);
    await p.waitForSelector('.toast');
    ok('accounts: making one is said, and it is listed', /Made an account for check-person@example\.com/.test(await toast()) && (await rows()) === before + 1, await toast());
    await p.click('[data-action="new-account"]');
    await p.locator('.dlg input[type="email"]').fill('check-person@example.com');
    await p.click('.dlg button:has-text("Make one")');
    await Promise.all([p.waitForNavigation(), p.click('.dlg-foot [data-primary]')]);
    await p.waitForSelector('.toast.err');
    ok('accounts: a taken email is said, on the accounts page', p.url().endsWith('/dashboard/accounts') && /already has an account/.test(await toast()));

    const person = p.locator('#accounts-list [data-account]', { hasText: 'check-person@example.com' });
    await person.locator('.kebab').click();
    await p.click('.menu-item:has-text("Make administrator")');
    await Promise.all([p.waitForNavigation(), p.click('.dlg [data-primary]')]);
    await p.waitForSelector('.toast');
    ok('accounts: an administrator is made after asking', /is now an administrator/.test(await toast()) && (await person.locator('.tag', { hasText: 'Admin' }).count()) === 1);
    await person.locator('.kebab').click();
    await p.click('.menu-item:has-text("Set a password")');
    await p.click('.dlg button:has-text("Make one")');
    await Promise.all([p.waitForNavigation(), p.click('.dlg-foot [data-primary]')]);
    await p.waitForSelector('.toast');
    ok('accounts: a password is set', /has a new password/.test(await toast()), await toast());
    ok('accounts: your own account cannot be removed from its menu', await (async () => {
      await p.locator('#accounts-list [data-account][data-me="true"] .kebab').click();
      const n = await p.locator('.menu-item:has-text("Remove account")').count();
      await p.keyboard.press('Escape');
      return n === 0;
    })());
    await person.locator('.kebab').click();
    await p.click('.menu-item:has-text("Remove account")');
    await Promise.all([p.waitForNavigation(), p.click('.dlg [data-primary]')]);
    await p.waitForSelector('.toast');
    ok('accounts: one is removed after asking', /Removed check-person@example\.com/.test(await toast()) && (await rows()) === before, await toast());

    // Registration: opening asks first, closing does not.
    const sw = p.locator('.switch-btn');
    ok('registration: starts closed', (await sw.getAttribute('aria-checked')) === 'false');
    await sw.click();
    await p.click('.dlg button:has-text("Cancel")');
    ok('registration: cancelling leaves it closed', (await sw.getAttribute('aria-checked')) === 'false' && p.url().endsWith('/dashboard/accounts'));
    await sw.click();
    await Promise.all([p.waitForNavigation(), p.click('.dlg [data-primary]')]);
    await p.waitForSelector('.toast');
    ok('registration: opened after asking', (await p.locator('.switch-btn').getAttribute('aria-checked')) === 'true' && /Registration is open/.test(await toast()));
    await Promise.all([p.waitForNavigation(), p.locator('.switch-btn').click()]);
    await p.waitForSelector('.toast');
    ok('registration: closed at once', (await p.locator('.switch-btn').getAttribute('aria-checked')) === 'false' && /Registration is closed/.test(await toast()));
    await fc.close();
  }

  // Phone: tab bar and the More sheet.
  const mctx = await context(browser, { viewport: 'mobile' });
  const m = await mctx.newPage();
  m.on('pageerror', (e) => errors.push('mobile: ' + String(e)));
  await mockFleet(m, 'full');
  await m.goto(DASH + '/dashboard');
  ok('phone: sidebar hidden, tab bar shown', !(await m.locator('.app-side').isVisible()) && (await m.locator('.app-tabbar').isVisible()));
  await m.click('.app-tabbar [data-view-link="spend"]');
  ok('phone: tab changes the section', m.url().endsWith('/dashboard/spend'));
  await m.click('#app-more-tab');
  ok('phone: More opens a sheet with labels', await m.locator('#app-more .app-nav-label', { hasText: 'GPU Clouds' }).isVisible());
  await m.click('#app-more [data-view-link="clouds"]');
  ok('phone: sheet link goes there and closes', m.url().endsWith('/dashboard/clouds') && !(await m.locator('#app-more').isVisible()));
  const overflow = await m.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
  ok('phone: no sideways scroll on clouds', overflow <= 0, 'overflow ' + overflow);
  for (const v of ['', '/models', '/machines', '/spend', '/keys', '/settings', '/accounts']) {
    await m.goto(DASH + '/dashboard' + v);
    await m.waitForTimeout(900);
    const o = await m.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
    ok('phone: no sideways scroll on ' + (v || '/overview'), o <= 0, 'overflow ' + o);
  }

  ok('no page errors', errors.length === 0, [...new Set(errors)].slice(0, 5).join(' | '));
  await browser.close();
  let failed = 0;
  for (const [s, n, e] of results) { if (s === 'FAIL') failed++; console.log(s, n, s === 'FAIL' ? e : ''); }
  console.log(failed ? `${failed} FAILED` : 'all passed', `(${results.length})`);
  process.exit(failed ? 1 : 0);
})().catch((e) => { console.error(e); process.exit(1); });
