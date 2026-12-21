// Fleet data for a populated dashboard. The stack's relay has no GPU cloud
// keys, so the virtual-model endpoints are answered here instead:
//   mockFleet(page, 'full' | 'empty', calls?)
// `calls`, an array, collects what the page sends, for a check to read.
const now = Math.floor(Date.now() / 1000);
const H = 3600, D = 86400;

const spec = (o) => Object.assign({
  runtime: 'vllm', source: '', args: [], constraints: { gpu_count: 1, min_vram_gb: 24, min_cpu_cores: 4, min_ram_gb: 16, disk_gb: 80 },
  scaling: { min_instances: 0, max_instances: 1, idle_timeout_secs: 600, cold_start_timeout_secs: 900, boot_timeout_secs: 2400, hedge_after_secs: 420 },
  enabled: true, account_id: 'acct', created_at: now - 20 * D, updated_at: now - 2 * D,
}, o);

const models = [
  spec({
    model_id: 'acme/qwen3-coder', runtime: 'vllm', source: 'Qwen/Qwen3-Coder-30B-A3B-Instruct',
    args: ['--enable-auto-tool-choice', '--tool-call-parser', 'hermes'],
    constraints: { gpu_count: 1, min_vram_gb: 48, min_cpu_cores: 8, min_ram_gb: 32, disk_gb: 120, max_hourly_usd: 1.2 },
    scaling: { min_instances: 0, max_instances: 3, max_concurrency: 8, scale_up_at_concurrency: 6, idle_timeout_secs: 900, cold_start_timeout_secs: 900, boot_timeout_secs: 2400, hedge_after_secs: 420 },
    status: { state: 'ready', instances_ready: 2, instances_starting: 0, queued_requests: 0, in_flight_requests: 5, last_request_at: now - 4,
      scale_down: { keep_ready: 1, eligible: 1 } },
    command: 'vllm serve Qwen/Qwen3-Coder-30B-A3B-Instruct --served-model-name acme/qwen3-coder --port 8000 --enable-auto-tool-choice --tool-call-parser hermes',
  }),
  spec({
    model_id: 'acme/embed-small', runtime: 'dockerfile', source: '',
    dockerfile: 'FROM ghcr.io/huggingface/text-embeddings-inference:1.5\nEXPOSE 8080\nCMD ["--model-id", "BAAI/bge-small-en-v1.5", "--port", "8080"]',
    constraints: { gpu_count: 1, min_vram_gb: 8, min_cpu_cores: 4, min_ram_gb: 16, disk_gb: 40 },
    status: { state: 'cold', instances_ready: 0, instances_starting: 0, queued_requests: 0, in_flight_requests: 0, last_request_at: now - 7 * H },
    command: 'text-embeddings-router --model-id BAAI/bge-small-en-v1.5 --port 8080',
  }),
  spec({
    model_id: 'acme/llama-70b-q4', runtime: 'llama_cpp', source: 'bartowski/Llama-3.3-70B-Instruct-GGUF:Q4_K_M',
    constraints: { gpu_count: 2, min_vram_gb: 24, min_cpu_cores: 8, min_ram_gb: 64, disk_gb: 100, clouds: ['vast', 'runpod'] },
    scaling: { min_instances: 0, max_instances: 2, idle_timeout_secs: 600, cold_start_timeout_secs: 900, boot_timeout_secs: 2400, hedge_after_secs: 420 },
    status: { state: 'starting', instances_ready: 0, instances_starting: 1, queued_requests: 3, in_flight_requests: 0, last_request_at: now - 40,
      last_error: 'Vast host 81231 never reported a GPU; rented another machine' },
    command: 'llama-server -hf bartowski/Llama-3.3-70B-Instruct-GGUF:Q4_K_M --port 8000 --jinja -ngl 999',
  }),
  spec({
    model_id: 'research/mistral-large-ft', runtime: 'sglang', source: 'acme-research/mistral-large-ft@a1b2c3d',
    constraints: { gpu_count: 4, min_vram_gb: 48, min_cpu_cores: 16, min_ram_gb: 128, disk_gb: 300 },
    status: { state: 'blocked', instances_ready: 0, instances_starting: 0, queued_requests: 0, in_flight_requests: 0, last_request_at: now - 3 * D,
      last_error: 'No cloud has 4× 48 GB under the $4.00/h per-instance limit. Raise the limit or ask for less.' },
    warnings: ['This model asks for 4 GPUs; SaladCloud rents one GPU per instance and is skipped.'],
    command: 'python -m sglang.launch_server --model-path acme-research/mistral-large-ft --port 8000',
  }),
  spec({
    model_id: 'acme/whisper-large', runtime: 'dockerfile', enabled: false,
    dockerfile: 'FROM fedirz/faster-whisper-server:latest-cuda\nEXPOSE 8000',
    constraints: { gpu_count: 1, min_vram_gb: 12, min_cpu_cores: 4, min_ram_gb: 16, disk_gb: 40 },
    status: { state: 'disabled', instances_ready: 0, instances_starting: 0, queued_requests: 0, in_flight_requests: 0 },
  }),
];

const credentials = [
  { provider: 'runpod', title: 'RunPod', configured: true, enabled: true, key_hint: '…9f2a', updated_at: now - 12 * D,
    last_check: { ok: true, message: 'Key accepted', balance_usd: 142.18, checked_at: now - 9 * 60 } },
  { provider: 'vast', title: 'Vast.ai', configured: true, enabled: true, key_hint: '…c41d', updated_at: now - 30 * D,
    last_check: { ok: true, message: 'Key accepted', balance_usd: 37.5, checked_at: now - 9 * 60 } },
  { provider: 'lium', title: 'Lium', configured: true, enabled: true, key_hint: '…0b7e', updated_at: now - 3 * D,
    last_check: { ok: false, message: 'Lium refused the key (401 Unauthorized)', checked_at: now - 2 * H },
    note: 'Lium ends every rental after 24 hours at most; a model kept warm is replaced then.' },
  { provider: 'salad', title: 'SaladCloud', configured: false, enabled: false,
    note: 'Needs an organization and a project. Rents one GPU per instance, on machines that can be reclaimed.' },
  { provider: 'clore', title: 'Clore.ai', configured: false, enabled: false,
    note: 'Charges about $0.10 per rental on top of the hourly rate, and ends every rental after 24 hours at most.' },
  { provider: 'huggingface', title: 'Hugging Face', configured: true, enabled: true, key_hint: '…Zq8w', updated_at: now - 40 * D,
    note: 'Given to instances as HF_TOKEN, for gated and private models. Not a GPU cloud.' },
];

const settings = { enabled: true, orchestrator_mode: 'agentic', max_instances: 8, max_hourly_usd: 10, max_instance_hourly_usd: 4, daily_budget_usd: 60 };

let n = 0;
const inst = (o) => Object.assign({
  id: 'inst_' + (++n).toString(16).padStart(6, '0'), account_id: 'acct', runtime: 'vllm', name: 'mr-' + n,
  gpu_count: 1, fixed_usd: 0, failed: false, in_flight: 0,
}, o);

const instances = [
  inst({ model_id: 'acme/qwen3-coder', cloud: 'runpod', cloud_instance_id: 'pod-8fj2k1', state: 'ready', gpu: 'RTX A6000', vram_gb: 48, region: 'US-TX',
    hourly_usd: 0.49, cost_usd: 1.31, created_at: now - 2.7 * H, rented_at: now - 2.68 * H, ready_at: now - 2.55 * H, worker_id: 'worker-fleet-1', name: 'mr-1', in_flight: 3,
    log_tail: 'INFO 12-11 05:12:01 api_server.py:712] vLLM API server version 0.8.4\nINFO 12-11 05:13:44 launcher.py:31] Route: /v1/chat/completions, Methods: POST\nINFO:     Application startup complete.' }),
  inst({ model_id: 'acme/qwen3-coder', cloud: 'vast', cloud_instance_id: '19384421', state: 'ready', gpu: 'RTX 6000 Ada', vram_gb: 48, region: 'Quebec, CA',
    hourly_usd: 0.612, cost_usd: 0.42, created_at: now - 0.72 * H, rented_at: now - 0.7 * H, ready_at: now - 0.55 * H, worker_id: 'worker-fleet-2', name: 'mr-2', in_flight: 2 }),
  inst({ model_id: 'acme/llama-70b-q4', runtime: 'llama_cpp', cloud: 'vast', cloud_instance_id: '19384502', state: 'booting', phase: 'Downloading the model', detail: '31.2 of 42.5 GB',
    gpu: 'RTX 4090', gpu_count: 2, vram_gb: 24, region: 'Oslo, NO', hourly_usd: 0.74, cost_usd: 0.05, created_at: now - 260, rented_at: now - 240 }),
  inst({ model_id: 'acme/llama-70b-q4', runtime: 'llama_cpp', state: 'requested', phase: 'Looking for a machine', hourly_usd: 0, cost_usd: 0, created_at: now - 12 }),
];
const ends = ['idle for 10m', 'idle for 15m', 'idle for 10m', 'replaced by a newer configuration', 'never called home', 'idle for 10m', 'the cloud reclaimed the machine', 'ended from the dashboard', 'idle for 15m', 'boot timed out', 'idle for 10m', 'idle for 10m'];
const gpus = [['runpod', 'RTX A6000', 48, 0.49, 'US-TX'], ['vast', 'RTX 4090', 24, 0.34, 'Oslo, NO'], ['vast', 'RTX 6000 Ada', 48, 0.61, 'Quebec, CA'], ['runpod', 'L40S', 48, 0.79, 'EU-RO'], ['lium', 'RTX 4090', 24, 0.29, 'US-CA']];
for (let i = 0; i < 12; i++) {
  const g = gpus[i % gpus.length];
  const ran = [0.4, 1.9, 3.2, 0.2, 0.1, 5.5, 2.4, 1.1, 7.8, 0.3, 2.2, 0.9][i] * H;
  const ended = now - (i + 1) * 5.3 * H;
  const failed = /never|timed out/.test(ends[i]);
  instances.push(inst({
    model_id: i % 4 === 1 ? 'acme/llama-70b-q4' : i % 5 === 3 ? 'acme/embed-small' : 'acme/qwen3-coder',
    runtime: i % 4 === 1 ? 'llama_cpp' : i % 5 === 3 ? 'dockerfile' : 'vllm',
    cloud: g[0], cloud_instance_id: 'c' + (900000 + i * 7919), state: 'terminated', gpu: g[1], vram_gb: g[2], region: g[4],
    hourly_usd: g[3], cost_usd: +(g[3] * ran / H).toFixed(4), created_at: ended - ran - 90, rented_at: ended - ran, ready_at: failed ? undefined : ended - ran + 400,
    ended_at: ended, end_reason: ends[i], failed,
  }));
}

const daily = [];
for (let i = 13; i >= 0; i--) {
  const d = new Date((now - i * D) * 1000).toISOString().slice(0, 10);
  const base = [0, 1.2, 3.4, 2.8, 0, 0.6, 4.9, 7.2, 5.1, 2.2, 0.4, 0, 3.3, 6.8, 9.4, 8.1, 4.4, 1.9, 0.2, 2.7, 5.6, 11.3, 7.7, 3.1, 0.9, 4.2, 6.1, 8.8, 5.4, 2.36][16 + 13 - i];
  daily.push({ key: d, usd: base, instance_hours: +(base / 0.55).toFixed(1), launches: Math.round(base * 1.4) });
}
const sum = (a) => +a.reduce((t, b) => t + b.usd, 0).toFixed(2);
const spend = {
  today_usd: daily[13].usd, last_7d_usd: sum(daily.slice(-7)), last_30d_usd: 120.06, total_usd: 332.46,
  current_hourly_usd: 1.842, active_instances: 3, total_launches: 412, failed_launches: 23,
  by_cloud: [
    { key: 'runpod', usd: 74.2, instance_hours: 141.3, launches: 96 },
    { key: 'vast', usd: 48.9, instance_hours: 122.8, launches: 141 },
    { key: 'lium', usd: 7.56, instance_hours: 26.1, launches: 22 },
  ],
  by_model: [
    { key: 'acme/qwen3-coder', usd: 88.4, instance_hours: 171.2, launches: 162 },
    { key: 'acme/llama-70b-q4', usd: 36.1, instance_hours: 98.7, launches: 71 },
    { key: 'acme/embed-small', usd: 6.16, instance_hours: 20.3, launches: 26 },
  ],
  daily,
};

const msgs = [
  ['instance_ready', 'acme/qwen3-coder', 'RTX 6000 Ada on Vast.ai is serving after 9m 12s'],
  ['instance_rented', 'acme/llama-70b-q4', 'rented 2× RTX 4090 on Vast.ai (Oslo, NO) at $0.740/h'],
  ['instance_failed', 'acme/llama-70b-q4', 'Vast host 81231 never reported a GPU; ended it and rented another machine'],
  ['scale_up', 'acme/llama-70b-q4', '3 requests are waiting; renting a machine'],
  ['instance_ended', 'acme/qwen3-coder', 'ended L40S on RunPod: idle for 15m ($1.74)'],
  ['instance_ready', 'acme/qwen3-coder', 'RTX A6000 on RunPod is serving after 7m 40s'],
  ['credential_check', null, 'Lium refused the stored key (401 Unauthorized)'],
  ['instance_ended', 'acme/embed-small', 'ended RTX 4090 on Lium: idle for 10m ($0.06)'],
  ['model_updated', 'acme/qwen3-coder', 'updated virtual model acme/qwen3-coder (vLLM)'],
  ['budget', null, 'Daily budget is 80% spent ($48.10 of $60.00)'],
  ['instance_ended', 'acme/qwen3-coder', 'ended RTX A6000 on RunPod: replaced by a newer configuration ($0.10)'],
  ['model_registered', 'research/mistral-large-ft', 'registered virtual model research/mistral-large-ft (SGLang)'],
];
const events = msgs.map((m, i) => ({ id: 500 - i, at: now - [40, 240, 300, 320, 2100, 9300, 7200, 19000, 2 * D, 2.2 * D, 2 * D + 60, 3 * D][i], account_id: 'acct', kind: m[0], model_id: m[1] || undefined, message: m[2] }));

const offers = {
  data: [
    { cloud: 'vast', gpu: 'RTX A6000', gpu_count: 1, vram_gb: 48, hourly_usd: 0.412, fixed_usd: 0, region: 'Oslo, NO', trust: 'verified' },
    { cloud: 'runpod', gpu: 'RTX A6000', gpu_count: 1, vram_gb: 48, hourly_usd: 0.49, fixed_usd: 0, region: 'US-TX', trust: 'secure cloud' },
    { cloud: 'vast', gpu: 'RTX 6000 Ada', gpu_count: 1, vram_gb: 48, hourly_usd: 0.612, fixed_usd: 0, region: 'Quebec, CA', trust: 'verified' },
    { cloud: 'runpod', gpu: 'L40S', gpu_count: 1, vram_gb: 48, hourly_usd: 0.79, fixed_usd: 0, region: 'EU-RO' },
  ],
  skipped: [{ cloud: 'lium', reason: 'the stored key was refused' }],
};

const empty = {
  models: [], credentials: credentials.map((c) => ({ provider: c.provider, title: c.title, configured: false, enabled: false, note: c.note })),
  settings: { enabled: true, max_instances: 8, max_hourly_usd: 10, max_instance_hourly_usd: 4 }, instances: [],
  spend: { today_usd: 0, last_7d_usd: 0, last_30d_usd: 0, total_usd: 0, current_hourly_usd: 0, active_instances: 0, total_launches: 0, failed_launches: 0, by_cloud: [], by_model: [], daily: daily.map((d) => ({ key: d.key, usd: 0, instance_hours: 0, launches: 0 })) },
  events: [],
};

// The two machines rented for acme/qwen3-coder, as the relay's worker and
// routing endpoints would list them beside the account's own machines.
const policy = { strategy: 'prefix_aware', spillover_mode: 'spill_on_busy', min_prefix_bytes: 512, prefix_ttl_secs: 900, prefix_aware_queue: true, respect_context_window: true, prefer_loaded_models: true, allow_client_overrides: true, worker_priority: [], sticky_after_overflow: true };
const rentedWorkers = [
  { worker_id: 'worker-fleet-1', worker_name: 'mr-1', provider: 'local', models: ['acme/qwen3-coder', '*'], in_flight_count: 3, max_concurrent: 8, is_draining: false, reported_load: 0 },
  { worker_id: 'worker-fleet-2', worker_name: 'mr-2', provider: 'local', models: ['acme/qwen3-coder', '*'], in_flight_count: 2, max_concurrent: 8, is_draining: false, reported_load: 0 },
];
const rentedLive = {
  model_id: 'acme/qwen3-coder', is_unified_pool: false, has_custom_override: false, effective_policy: policy,
  workers: rentedWorkers.map((w, i) => ({ worker_id: w.worker_id, worker_name: w.worker_name, provider: 'local', native_model_id: 'acme/qwen3-coder',
    in_flight: w.in_flight_count, max_concurrent: 8, is_draining: false, loaded_state: 'loaded', context_window: 131072,
    ewma_ttft_ms: [412, 655][i], consecutive_errors: 0, total_dispatches: [1840, 221][i], cached_prompt_tokens_total: [912000, 80100][i], prompt_tokens_total: [1310000, 190400][i] })),
};

/** Answer the dashboard's fleet proxy from `data` (default: the populated set). */
async function mockFleet(page, which, calls, extra = {}) {
  const d = which === 'empty'
    ? empty
    : { models, credentials, settings, instances, spend, events };
  const json = (route, body, status = 200) => route.fulfill({ status, contentType: 'application/json', body: JSON.stringify(body) });
  await page.route('**/dashboard/workers', async (route) => {
    if (which === 'empty') return json(route, { workers: [] });
    const real = await (await route.fetch()).json();
    real.workers = (real.workers || []).concat(rentedWorkers);
    return json(route, real);
  });
  await page.route('**/dashboard/routing', async (route) => {
    if (route.request().method() !== 'GET') {
      if (calls) calls.push({ method: route.request().method(), path: '/dashboard/routing', body: route.request().postDataJSON() });
      return route.continue();
    }
    const real = await (await route.fetch()).json();
    if (extra.groups && real.config && !(real.config.groups || []).length) {
      real.config.groups = [
        { id: 'g-coders', name: 'Coding machines', mode: 'unified_pool', pool_model_id: 'coder',
          targets: [{ worker_name: 'tower-4090', model_id: 'qwen3-coder:30b' }, { worker_name: 'mac-studio', model_id: 'qwen3-coder-30b-mlx' }], policy },
        { id: 'g-chat', name: 'Chat models', mode: 'shared_policy', pool_model_id: null,
          targets: [{ model_id: 'llama-3.3-70b' }, { model_id: 'gemma-3-27b' }], policy: Object.assign({}, policy, { strategy: 'least_loaded' }) },
      ];
    }
    if (which === 'empty') { real.live_models = []; real.workers = []; return json(route, real); }
    real.live_models = (real.live_models || []).concat([rentedLive]);
    real.workers = (real.workers || []).concat(rentedWorkers.map((w) => ({ worker_id: w.worker_id, worker_name: w.worker_name, provider: 'local', models: w.models, in_flight_count: w.in_flight_count, max_concurrent: 8, is_draining: false, avg_ttft_ms: 500, warm_prefix_count: 14 })));
    return json(route, real);
  });
  await page.route('**/dashboard/fleet/**', async (route) => {
    const url = new URL(route.request().url());
    const p = url.pathname.replace('/dashboard/fleet', '');
    const method = route.request().method();
    if (method !== 'GET') {
      if (calls) calls.push({ method, path: p, body: route.request().postDataJSON() });
      if (p === '/fleet/offers') return json(route, offers);
      return json(route, { ok: true });
    }
    if (p === '/virtual-models') return json(route, { data: d.models, fleet: { enabled: true } });
    if (p === '/fleet/credentials') return json(route, { data: d.credentials });
    if (p === '/fleet/settings') return json(route, d.settings);
    if (p === '/fleet/instances') return json(route, { data: d.instances });
    if (p === '/fleet/spend') return json(route, d.spend);
    if (p === '/fleet/events') return json(route, { data: d.events });
    if (p === '/workload/agent/status') {
      return json(route, {
        account_id: 'acct',
        orchestrator_mode: d.settings.orchestrator_mode || 'deterministic',
        config: d.settings.agentic || { poll_interval_secs: 150, on_demand_cooldown_secs: 15, auto_bootstrap_agent_model: true },
        connected: false,
        hosted_agent_online: true,
      });
    }
    if (p === '/workload/agent/history') {
      return json(route, {
        account_id: 'acct',
        source: 'postgres',
        total_entries: 0,
        has_more: false,
        cache_summary: { total_calls: 0, total_input_tokens: 0, total_cache_read_tokens: 0, total_output_tokens: 0, total_reasoning_tokens: 0, system_prompt_mutations: 0 },
        items: [],
      });
    }
    if (p === '/workload/snapshot') {
      return json(route, {
        account_id: 'acct',
        timestamp_unix: now,
        timestamp_ms: now * 1000,
        uptime_secs: 3600,
        fleet_health: { enabled: true },
        fleet_settings: d.settings,
        system_windows: [
          { window_secs: 150, queue_depth: { count: 150, current: 0, min: 0, avg: 0.4, max: 3, stdev: 0.7, p50: 0, p95: 2 }, wait_time_ms: { count: 4, min: 80, avg: 420, max: 1200, stdev: 380, p50: 250, p95: 1100 }, arrived: 14, dispatched_immediately: 10, queued: 4, completed: 14, timed_out: 0, failed: 0, cancelled: 0, rejected_no_workers: 0, rejected_queue_full: 0, requests_per_min: 5.6 },
        ],
        model_queues: [],
        model_catalog: (d.models || []).map((m) => ({ model_id: m.model_id, kind: 'virtual', state: m.status.state, ready_workers: m.status.instances_ready, total_slots: m.status.instances_ready * 8, in_flight: m.status.in_flight_requests })),
        workers: [],
        virtual_models: d.models || [],
        live_instances: (d.instances || []).filter((i) => i.state !== 'terminated'),
        recent_instances: (d.instances || []).filter((i) => i.state === 'terminated'),
        spend: d.spend,
        credentials: d.credentials,
        recent_events: d.events,
        host_cooldowns: [],
        cloud_strikes: [],
        model_notes: [],
        routing: { config: { default_policy: policy, model_overrides: {}, groups: [], expose_debug_headers: false }, live_models: [], workers: [], telemetry: {} },
      });
    }
    return json(route, { error: { message: 'not mocked: ' + p } }, 404);
  });
}

module.exports = { mockFleet, models, credentials, settings, instances, spend, events, offers, empty };
