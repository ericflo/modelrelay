// The virtual model form. What nearly every model needs is at the top: its
// ID, what serves it, where its weights are, how big a GPU, and how many.
// Everything else is one fold away, and every option of the server itself
// is typed as it would be on a command line.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var el = MR.el, fmt = MR.fmt;

  var RUNTIMES = ['vllm', 'sglang', 'llama_cpp', 'ninfer', 'basalt', 'tensorrt_llm', 'dockerfile'];
  // Preview the same machines that runtime::apply_machine_defaults will select.
  var BASALT_GPUS = ['RTX 5090', 'RTX 5080', 'RTX 5070', 'RTX 5060', 'RTX 5050',
    'RTX PRO 6000 Blackwell', 'RTX PRO 5000 Blackwell', 'RTX PRO 4500 Blackwell', 'RTX PRO 4000 Blackwell'];
  var CLOUDS = ['runpod', 'vast', 'lium', 'salad', 'clore'];
  var MUSE_GGUF = 'unsloth/Muse-Glimmer-1.5-30B-GGUF/Muse-Glimmer-1.5-30B-UD-IQ4_XS.gguf@3fd47b689ebdc2e160b537717cae869a85e1811a';
  var SOURCE_HELP = {
    ninfer: 'A single .ninfer artifact on Hugging Face or at a direct URL. The stock image needs CUDA 13. Set NINFER_SHA256 in Environment to check a prebuilt file.',
    basalt: 'A single .basalt pack in a Hugging Face repo or at a direct URL. Requires an RTX Blackwell GPU and CUDA 13. GGUF files cannot be used here.',
    tensorrt_llm: 'A supported Hugging Face repository (optionally pinned with @revision), or a URL to a model directory or archive. The default image uses CUDA 13.',
    vllm: 'A Hugging Face repo such as Qwen/Qwen2.5-7B-Instruct (add @revision to pin one), or an http(s) URL to a directory of model files or an archive of one.',
    sglang: 'A Hugging Face repo such as Qwen/Qwen2.5-7B-Instruct (add @revision to pin one), or an http(s) URL to a directory of model files or an archive of one.',
    llama_cpp: 'A GGUF repo with a quant, such as bartowski/Qwen2.5-7B-Instruct-GGUF:Q4_K_M, a path to one file in a repo, or an http(s) URL to a .gguf file or to a directory that holds one.',
    dockerfile: 'Optional. A URL to a file, an archive or a directory is downloaded and its path given to your server as $MR_MODEL_PATH; a Hugging Face path is given as $MR_MODEL_REPO.'
  };
  var SOURCE_HINT = {
    ninfer: 'org/repo/model.ninfer@revision',
    basalt: 'jesdga/Qwen4-35B-A3B-Basalt/Qwen4-35B-A3B-NVFP4.basalt',
    tensorrt_llm: 'Qwen/Qwen3-8B',
    vllm: 'Qwen/Qwen2.5-7B-Instruct', sglang: 'Qwen/Qwen2.5-7B-Instruct',
    llama_cpp: 'bartowski/Qwen2.5-7B-Instruct-GGUF:Q4_K_M', dockerfile: 'Optional'
  };
  // Where each server documents its options, an example of setting some,
  // and one that takes a file.
  var OPTIONS = {
    ninfer: { url: 'https://github.com/iamwavecut/ninfer-all/blob/3e1c3bce02b592423dfd287536be1f324d9f87e2/docs/server-options.md', example: '--prefill-chunk 512 --kv-dtype int8' },
    basalt: { url: 'https://github.com/jesdga95/basalt/blob/main/docs/configuration/index.md', example: '--kv-pool full' },
    tensorrt_llm: { url: 'https://nvidia.github.io/TensorRT-LLM/commands/trtllm-serve/trtllm-serve.html', example: '--max_num_tokens 8192', file: '--config' },
    vllm: { url: 'https://docs.vllm.ai/en/latest/cli/serve/', example: '--enable-auto-tool-choice --tool-call-parser hermes\n--gpu-memory-utilization 0.92', file: '--chat-template' },
    sglang: { url: 'https://docs.sglang.io/docs/advanced_features/server_arguments', example: '--tool-call-parser qwen3_coder\n--mem-fraction-static 0.85', file: '--chat-template' },
    llama_cpp: { url: 'https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md', example: '--jinja\n--flash-attn on', file: '--chat-template-file' },
    dockerfile: { url: '', example: '--workers 2', file: '--config' }
  };
  var FILES_DIR = '/tmp/mr-files';
  var DOCKERFILE_EXAMPLE = 'FROM ghcr.io/huggingface/text-embeddings-inference:1.5\nEXPOSE 8080\nCMD ["--model-id", "BAAI/bge-small-en-v1.5", "--port", "8080"]';
  // What the relay adds when it reports on a model; not part of what is stored.
  var REPORTED = ['status', 'warnings', 'command', 'account_id', 'owner_scope', 'created_at', 'updated_at'];
  // What this form sets or leaves out. Anything else a stored model carries
  // is sent back as it was.
  var MANAGED = ['dockerfile', 'image', 'context_length', 'port', 'health_path', 'metadata', 'args', 'files', 'env', 'lora_modules', 'additional_models'];

  L.modelPath = function(id) {
    return '/virtual-models/' + String(id).split('/').map(encodeURIComponent).join('/');
  };
  L.modelSpec = function(model) {
    var spec = {};
    Object.keys(model).forEach(function(k) { if (REPORTED.indexOf(k) < 0) spec[k] = model[k]; });
    return JSON.parse(JSON.stringify(spec));
  };

  // One word of a command line, quoted when a shell would read it as
  // anything but itself. The relay splits what is typed the same way.
  function quoteWord(word) {
    if (/^[A-Za-z0-9_@%+=:,.\/-]+$/.test(word)) return word;
    return "'" + word.split("'").join("'\\''") + "'";
  }
  // Arguments as text to edit: each option starts a line of its own.
  function argsText(args) {
    var text = '';
    (args || []).forEach(function(word, i) {
      text += (i === 0 ? '' : (word.charAt(0) === '-' ? '\n' : ' ')) + quoteWord(word);
    });
    return text;
  }
  function or(value, fallback) { return value === undefined || value === null ? fallback : value; }

  L.modelForm = function(model) {
    var m = model || {};
    var c = m.constraints || {};
    var s = m.scaling || {};
    var runtime = m.runtime || 'vllm';
    var body = el('form', 'model-form');
    body.noValidate = true;
    var dlg;

    function section(title, note) {
      var node = el('div', 'form-section');
      var h = el('h3', null, title);
      if (note) h.appendChild(el('small', null, note));
      node.appendChild(h);
      body.appendChild(node);
      return node;
    }
    function grid(parent) {
      var g = el('div', 'form-grid');
      parent.appendChild(g);
      return g;
    }

    // ── The model ──
    var basics = section('Model');
    var id = L.input(m.model_id, { mono: true, placeholder: 'acme/chat-v3', id: 'vm-id' });
    id.disabled = !!model;
    basics.appendChild(L.field('Model ID', id, model ? 'A model keeps its ID. Register another to use a different one.'
      : 'What clients put in "model". Any name you like.'));

    var served = el('div', 'field');
    served.appendChild(el('div', 'field-label', 'Served by'));
    var seg = el('div', 'seg');
    seg.id = 'vm-runtime';
    RUNTIMES.forEach(function(r) {
      var b = MR.button(L.runtime(r), 'seg-btn', function() { runtime = r; MR.clear(offers); syncRuntime(); });
      b.__v = r;
      seg.appendChild(b);
    });
    served.appendChild(seg);
    var servedHelp = el('div', 'field-help');
    served.appendChild(servedHelp);
    basics.appendChild(served);

    var source = L.input(m.source, { mono: true, id: 'vm-source' });
    var sourceHelp = el('div', 'field-help');
    var sourceField = L.field('Weights', source, sourceHelp);
    basics.appendChild(sourceField);
    var muse = el('div', 'field');
    var preset = MR.button('Use Muse Glimmer 1.5 · RTX 4090', 'btn btn-sm btn-secondary', applyMuse);
    muse.appendChild(preset);
    muse.appendChild(el('div', 'field-help', 'Builds a verified pack from Unsloth UD-IQ4_XS with vision and DFlash2 on the rented host. The first start takes longer. Four slots share 3,640 MiB of int8 KV cache. Each request can reach 262,144 tokens, but long prompts may queue.'));
    basics.appendChild(muse);
    function syncMuse() {
      var selected = runtime === 'ninfer' && source.value.trim() === MUSE_GGUF;
      preset.hidden = !!model || selected;
      muse.hidden = runtime !== 'ninfer' || (!!model && !selected);
    }
    source.addEventListener('input', syncMuse);
    function applyMuse() {
      if (!id.value.trim()) id.value = 'muse-glimmer-1.5-30b-4090';
      source.value = MUSE_GGUF;
      image.value = port.value = health.value = '';
      ctx.value = '262144';
      args.value = '--prefill-chunk 512 --kv-dtype int8 --embedding-residency host\n' +
        '--kv-page-budget 3640 --vision-residency overlay --vision\n' +
        '--spec dflash2 --draft-tokens 7 --lookup-ngram 8 --lookup-draft-tokens 15';
      meta.value = JSON.stringify({ reasoning: true, supported_reasoning_efforts: ['low', 'medium', 'high', 'xhigh'],
        input_modalities: ['text', 'image', 'video'], max_output_tokens: 262144 }, null, 2);
      gpus.value = '1';
      gpuModels.value = 'RTX 4090';
      vram.value = '24';
      cpu.value = '4';
      ram.value = '32';
      disk.value = '64';
      minCuda.value = '13.0';
      min.value = hedge.value = bootHedge.value = '0';
      max.value = '1';
      conc.value = '4';
      scaleUp.value = sustain.value = '';
      cold.__wrap.querySelector('select').value = '1';
      cold.value = '40';
      hwMore.node.open = scMore.node.open = so.node.open = adv.node.open = true;
      MR.clear(offers);
      syncRuntime();
    }
    var docker = L.textarea(m.dockerfile, { rows: 6, placeholder: DOCKERFILE_EXAMPLE, id: 'vm-dockerfile' });
    var dockerField = L.field('Dockerfile', docker, 'The relay takes the image from FROM and replays ENV, WORKDIR, RUN, EXPOSE and the start command on the rented machine. Nothing is built, so COPY from a build context and multi-stage builds are not supported.');
    basics.appendChild(dockerField);
    var loraLines = L.loraEntries(m).map(function(p) { return p[0] + '=' + p[1]; }).join('\n');
    var extraList = L.extraModels(m).join('\n');
    var multi = L.fold('LoRA adapters and additional model IDs', null, !!(loraLines || extraList), true);
    basics.appendChild(multi.node);
    var loras = L.textarea(loraLines, { rows: 3, placeholder: 'adapter-id=https://example.com/adapter.tar.gz\nother-adapter=org/repo', id: 'vm-loras' });
    var lorasField = L.field('LoRA adapters', loras,
      'vLLM only. One model_id=source on a line (an http(s) archive/directory URL or a Hugging Face repo). Each adapter is downloaded, loaded onto the same GPU, and routed under its own model ID.');
    multi.body.appendChild(lorasField);
    var aliases = L.textarea(extraList, { rows: 2, placeholder: 'alias-model-a\nalias-model-b', id: 'vm-additional-models' });
    multi.body.appendChild(L.field('Additional model IDs', aliases,
      'Optional extra model IDs served by this same instance, one per line or separated by commas. Requests for any listed ID wake and route to this model.'));

    // ── The machine ──
    var hw = section('Machine to rent', 'the cheapest that fits is taken');
    var hwGrid = grid(hw);
    var gpus = L.input(or(c.gpu_count, 1), { type: 'number', min: 1, id: 'vm-gpus' });
    var vram = L.input(or(c.min_vram_gb, 24), { type: 'number', unit: 'GB', id: 'vm-vram' });
    var price = L.input(c.max_hourly_usd, { type: 'number', step: '0.01', pre: '$', unit: '/h', placeholder: 'Account limit', id: 'vm-price' });
    hwGrid.appendChild(L.field('GPUs', gpus));
    hwGrid.appendChild(L.field('Memory on each GPU', vram, 'At least this much VRAM.'));
    hwGrid.appendChild(L.field('Pay at most', price, 'Empty uses the account’s limit for one machine.'));
    var hwMore = L.fold('CPU, memory, disk, CUDA, GPU models, regions, clouds', null,
      (c.gpu_models || []).length || (c.clouds || []).length || (c.regions || []).length || !!c.min_cuda_version, true);
    hw.appendChild(hwMore.node);
    var moreGrid = grid(hwMore.body);
    var cpu = L.input(or(c.min_cpu_cores, 4), { type: 'number', unit: 'cores', id: 'vm-cpu' });
    var ram = L.input(or(c.min_ram_gb, 16), { type: 'number', unit: 'GB', id: 'vm-ram' });
    var disk = L.input(or(c.disk_gb, 80), { type: 'number', min: 1, unit: 'GB', id: 'vm-disk' });
    var minCuda = L.input(c.min_cuda_version, { mono: true, placeholder: 'Any — or 12.8', id: 'vm-min-cuda' });
    moreGrid.appendChild(L.field('CPU', cpu));
    moreGrid.appendChild(L.field('System memory', ram));
    moreGrid.appendChild(L.field('Disk', disk, 'Room for the weights and the image.'));
    moreGrid.appendChild(L.field('Minimum CUDA', minCuda, 'Optional host driver floor such as 12.8 or 13.0. Older hosts are skipped before weights download.'));
    var gpuModels = L.input((c.gpu_models || []).join(', '), { placeholder: 'Any — or RTX 4090, A6000', id: 'vm-gpu-models' });
    hwMore.body.appendChild(L.field('Only these GPUs', gpuModels, 'Names separated by commas. Leave blank to use the server’s GPU defaults.'));
    var regions = L.input((c.regions || []).join(', '), { placeholder: 'Any region', id: 'vm-regions' });
    hwMore.body.appendChild(L.field('Only these regions', regions, 'Exact cloud region labels separated by commas, such as US, CA. A region filter excludes machines with unknown locations.'));
    var cloudsField = el('div', 'field');
    cloudsField.appendChild(el('div', 'field-label', 'Only these clouds'));
    var picks = el('div', 'picks');
    var cloudBoxes = CLOUDS.map(function(key) {
      var lab = el('label', 'pick');
      var box = el('input');
      box.type = 'checkbox';
      box.value = key;
      box.checked = (c.clouds || []).indexOf(key) >= 0;
      lab.appendChild(box);
      lab.appendChild(document.createTextNode(L.cloud(key)));
      picks.appendChild(lab);
      return box;
    });
    cloudsField.appendChild(picks);
    cloudsField.appendChild(el('div', 'field-help', 'Pick none to rent from any cloud with a working key.'));
    hwMore.body.appendChild(cloudsField);
    var offers = el('div', 'stack-sm');
    var preview = el('div', 'btn-row');
    preview.appendChild(MR.button('See what this would rent', 'btn btn-sm btn-secondary', previewOffers));
    hw.appendChild(preview);
    hw.appendChild(offers);

    // ── Scaling ──
    var sc = section('Scaling', 'machines are rented when requests arrive');
    var scGrid = grid(sc);
    var min = L.input(or(s.min_instances, 0), { type: 'number', unit: 'machines', id: 'vm-min' });
    var max = L.input(or(s.max_instances, 1), { type: 'number', min: 1, unit: 'machines', id: 'vm-max' });
    var idle = L.duration(or(s.idle_timeout_secs, 600), 'vm-idle');
    scGrid.appendChild(L.field('Always keep', min, 'Above 0, that many stay rented with no requests.'));
    scGrid.appendChild(L.field('Rent at most', max));
    scGrid.appendChild(L.field('Give back after idle for', idle, 'How long a machine with nothing to do is kept.'));
    var scMore = L.fold('Concurrency, early scaling, cold starts, and boot hedging', null,
      s.max_concurrency || s.scale_up_at_concurrency || s.scale_up_sustain_secs || (s.boot_hedge_after_secs || 0) > 0, true);
    sc.appendChild(scMore.node);
    var limits = grid(scMore.body);
    var conc = L.input(s.max_concurrency, { type: 'number', min: 1, id: 'vm-conc' });
    var scaleUp = L.input(s.scale_up_at_concurrency, { type: 'number', min: 1, placeholder: 'Wait for overflow', id: 'vm-scale-up' });
    var sustain = L.input(s.scale_up_sustain_secs, { type: 'number', min: 0, max: 7200, placeholder: '0', id: 'vm-sustain' });
    var scaleHelp = el('div', 'field-help');
    limits.appendChild(L.field('Requests at once per machine', conc, 'Each machine can serve up to this many requests, even while another starts.'));
    limits.appendChild(L.field('Start another machine at', scaleUp, scaleHelp));
    limits.appendChild(L.field('Sustain demand for (seconds)', sustain, 'Demand must stay high this long before each extra machine starts. A dip resets the timer. Leave blank for immediate scaling.'));
    function defaultConcurrency() {
      if (runtime === 'basalt' || runtime === 'ninfer') return 1;
      return runtime === 'vllm' || runtime === 'sglang' || runtime === 'tensorrt_llm' ? 16 : 4;
    }
    function syncScaling() {
      var limit = or(L.num(conc), defaultConcurrency());
      var at = L.num(scaleUp);
      var floor = Math.max(1, L.num(min));
      conc.placeholder = defaultConcurrency() + ' (server default)';
      scaleUp.max = String(limit);
      var hint = 'Leave blank to wait until demand exceeds capacity.';
      if (L.num(max) <= floor) {
        hint = 'Set “Rent at most” above ' + floor + ' to scale up.';
      } else if (Number.isInteger(at) && at > 0 && at <= limit) {
        hint = 'Machine ' + (floor + 1) + ' needs ' + (floor * at) + ' total' +
          (L.num(max) > floor + 1 ? ', machine ' + (floor + 2) + ' at ' + ((floor + 1) * at) : '') + '.';
      }
      scaleHelp.textContent = 'Average requests per machine, including queued requests. ' + hint;
    }
    [conc, scaleUp, min, max].forEach(function(input) { input.addEventListener('input', syncScaling); });
    var scMoreGrid = grid(scMore.body);
    var cold = L.duration(or(s.cold_start_timeout_secs, 900), 'vm-cold');
    var hedge = L.duration(or(s.hedge_after_secs, 420), 'vm-hedge');
    var bootHedge = L.duration(or(s.boot_hedge_after_secs, 0), 'vm-boot-hedge');
    scMoreGrid.appendChild(L.field('A request waits for a start for', cold, 'Then it fails rather than wait longer.'));
    scMoreGrid.appendChild(L.field('Rent a second machine after', hedge, 'If the first has not called home by then, a second is rented on another host and the first to serve is kept. 0 never rents a second.'));
    scMoreGrid.appendChild(L.field('Race a second machine if boot takes', bootHedge, 'After a machine calls home, if downloading or loading takes longer than this (60s–1h), a second host is raced and the first ready wins. 0 disables boot hedging.'));

    // ── Server options ──
    var hasOptions = (m.args || []).length || Object.keys(m.env || {}).length || Object.keys(m.files || {}).length;
    var so = L.fold('Server options', 'arguments, environment, files', hasOptions);
    body.appendChild(so.node);
    var args = L.textarea(argsText(m.args), { rows: 4, id: 'vm-args' });
    var argsHelp = el('div', 'field-help');
    so.body.appendChild(L.field('Arguments', args, argsHelp));
    if (m.command) {
      var saved = L.fold('The command as saved', null, false, true);
      saved.body.appendChild(el('pre', 'code-block', m.command));
      so.body.appendChild(saved.node);
    }
    var envText = Object.keys(m.env || {}).map(function(k) { return k + '=' + m.env[k]; }).join('\n');
    var env = L.textarea(envText, { rows: 2, placeholder: 'NAME=value', id: 'vm-env' });
    so.body.appendChild(L.field('Environment', env, 'One NAME=value on a line, set for the server.'));
    var filesField = el('div', 'field');
    filesField.appendChild(el('div', 'field-label', 'Files'));
    var filesList = el('div', 'stack-sm');
    filesField.appendChild(filesList);
    function addFile(name, content) {
      var row = el('div', 'file-row');
      var head = el('div', 'file-head');
      var nameInput = L.input(name, { mono: true, placeholder: 'chat-template.jinja' });
      nameInput.className += ' file-name';
      nameInput.setAttribute('aria-label', 'File name');
      var path = el('code', 'file-path');
      function sync() {
        var typed = nameInput.value.trim();
        path.textContent = typed ? FILES_DIR + '/' + typed : '';
      }
      nameInput.addEventListener('input', sync);
      head.appendChild(nameInput);
      head.appendChild(MR.button('Remove', 'btn btn-sm btn-ghost', function() { row.remove(); }));
      var text = L.textarea(content, { rows: 3, placeholder: 'The contents of the file' });
      text.className += ' file-body';
      text.setAttribute('aria-label', 'File contents');
      row.appendChild(head);
      row.appendChild(path);
      row.appendChild(text);
      filesList.appendChild(row);
      sync();
      return nameInput;
    }
    Object.keys(m.files || {}).forEach(function(name) { addFile(name, m.files[name]); });
    var picker = el('input');
    picker.type = 'file';
    picker.multiple = true;
    picker.hidden = true;
    picker.addEventListener('change', function() {
      Array.prototype.forEach.call(picker.files, function(file) {
        var reader = new FileReader();
        reader.onload = function() {
          addFile(file.name.replace(/[^A-Za-z0-9._-]/g, '_').replace(/^\.+/, ''), String(reader.result));
        };
        reader.readAsText(file);
      });
      picker.value = '';
    });
    var fileActions = el('div', 'btn-row');
    fileActions.appendChild(MR.button('Add a file', 'btn btn-sm btn-secondary', function() { addFile('', '').focus(); }));
    fileActions.appendChild(MR.button('Add from disk…', 'btn btn-sm btn-secondary', function() { picker.click(); }));
    fileActions.appendChild(picker);
    filesField.appendChild(fileActions);
    var filesHelp = el('div', 'field-help');
    filesField.appendChild(filesHelp);
    so.body.appendChild(filesField);

    // ── Advanced ──
    var listed = m.metadata && Object.keys(m.metadata).length ? JSON.stringify(m.metadata, null, 2) : '';
    var adv = L.fold('Advanced', 'image, context length, port, model list', m.image || m.context_length || m.port || m.health_path || listed);
    body.appendChild(adv.node);
    var image = L.input(m.image, { mono: true, placeholder: 'Default for the server', id: 'vm-image' });
    var ctx = L.input(m.context_length, { type: 'number', min: 1, unit: 'tokens', placeholder: 'Model default', id: 'vm-ctx' });
    var port = L.input(m.port, { type: 'number', min: 1, placeholder: 'Default', id: 'vm-port' });
    var health = L.input(m.health_path, { mono: true, placeholder: 'Default', id: 'vm-health' });
    adv.body.appendChild(L.field('Container image', image, 'Replaces the server’s usual image.'));
    var advGrid = grid(adv.body);
    advGrid.appendChild(L.field('Context length', ctx, 'Empty uses the model’s own. vLLM then serves as much of it as fits the GPU.'));
    advGrid.appendChild(L.field('Port', port));
    advGrid.appendChild(L.field('Health path', health));
    var meta = L.textarea(listed, { rows: 3, placeholder: '{"reasoning": true, "input_modalities": ["text", "image"]}', id: 'vm-meta' });
    adv.body.appendChild(L.field('Fields in the model list', meta, 'A JSON object added to this model’s entry in /v1/models, for what its server cannot say for itself: that it reasons, that it takes images. Clients such as Pi set themselves up from the list. Changing these restarts nothing.'));

    function defaultCuda() {
      return runtime === 'basalt' || ((runtime === 'tensorrt_llm' || runtime === 'ninfer') && !image.value.trim()) ? '13.0' : '';
    }
    function syncCudaHint() {
      minCuda.placeholder = defaultCuda() ? '13.0 (server default)' : 'Any — or 12.8';
    }
    image.addEventListener('input', syncCudaHint);
    function syncRuntime() {
      syncMuse();
      syncScaling();
      syncCudaHint();
      gpuModels.placeholder = runtime === 'basalt' ? 'RTX Blackwell (server default)' : 'Any — or RTX 4090, A6000';
      var o = OPTIONS[runtime] || OPTIONS.dockerfile;
      Array.prototype.forEach.call(seg.children, function(b) { b.setAttribute('aria-pressed', b.__v === runtime ? 'true' : 'false'); });
      servedHelp.textContent = runtime === 'dockerfile'
        ? 'Any server of your own that speaks the OpenAI API, described by a Dockerfile.'
        : L.runtime(runtime) + ' is started on the rented machine and pointed at the weights.';
      sourceHelp.textContent = SOURCE_HELP[runtime] || '';
      source.placeholder = SOURCE_HINT[runtime] || '';
      dockerField.hidden = runtime !== 'dockerfile';
      lorasField.hidden = runtime !== 'vllm';
      args.placeholder = o.example;
      MR.clear(argsHelp);
      if (o.url) {
        argsHelp.appendChild(document.createTextNode('Any '));
        var link = L.link(o.url, L.runtime(runtime) + ' option');
        link.target = '_blank';
        link.rel = 'noopener';
        argsHelp.appendChild(link);
        argsHelp.appendChild(document.createTextNode(runtime === 'ninfer'
          ? ', typed as on a command line. Set the model, port and concurrency in their own fields. Above eight slots, set --spec none or --spec mtp.'
          : ', typed as on a command line; quotes work as in a shell. One the relay sets itself, such as the port or the context length, is left to you when you set it here.'));
      } else {
        argsHelp.appendChild(document.createTextNode('Added to the end of the Dockerfile’s start command, typed as on a command line; quotes work as in a shell.'));
      }
      filesHelp.textContent = 'Text files for options that take one, written to ' + FILES_DIR + ' on the machine before the server starts.' +
        (o.file ? ' Point an option at one by its path, as in ' + o.file + ' ' + FILES_DIR + '/NAME' : '');
    }
    syncRuntime();

    // ── Reading it back ──
    function bad(obj) {
      return Object.keys(obj).some(function(k) { return typeof obj[k] === 'number' && isNaN(obj[k]); });
    }
    // What is wrong, and the field it is wrong in.
    function fault(field, message) {
      var e = new Error(message);
      e.field = field;
      return e;
    }
    // The first number box holding something that is not a number of zero
    // or more. Letters in a number box read back as empty, so the box is
    // asked as well as its value.
    function wrongNumber(among) {
      var found = Array.prototype.filter.call(among || body.querySelectorAll('input[type="number"]'), function(n) {
        return n.validity.badInput || isNaN(L.num(n));
      })[0];
      if (!found) return null;
      var lab = found.id ? body.querySelector('label[for="' + found.id + '"]') : null;
      return fault(found, (lab ? '“' + lab.textContent + '” needs' : 'That needs') + ' a number of zero or more.');
    }
    function readConstraints() {
      var out = Object.assign({}, c, {
        gpu_count: L.num(gpus), min_vram_gb: L.num(vram), min_cpu_cores: L.num(cpu), min_ram_gb: L.num(ram), disk_gb: L.num(disk),
        gpu_models: gpuModels.value.split(',').map(function(x) { return x.trim(); }).filter(Boolean),
        regions: regions.value.split(',').map(function(x) { return x.trim(); }).filter(Boolean),
        clouds: cloudBoxes.filter(function(b) { return b.checked; }).map(function(b) { return b.value; })
      });
      var cap = L.num(price);
      if (cap === null) delete out.max_hourly_usd; else out.max_hourly_usd = cap;
      if (runtime === 'basalt' && !out.gpu_models.length) out.gpu_models = BASALT_GPUS.slice();
      var cuda = minCuda.value.trim() || defaultCuda();
      if (cuda) {
        var cm = /^(\d+)(?:\.(\d{1,2}))?$/.exec(cuda);
        var maj = cm ? Number(cm[1]) : 0;
        var minVer = cm && cm[2] !== undefined ? Number(cm[2]) : 0;
        if (!cm || maj < 10 || maj > 25 || minVer > 9) {
          throw fault(minCuda, '“' + cuda + '” is not a valid minimum CUDA version (use e.g. 12.8 or 13.0).');
        }
        if (runtime === 'basalt' && maj < 13) throw fault(minCuda, 'Basalt needs CUDA 13.0 or newer.');
        if (runtime === 'ninfer' && !image.value.trim() && maj < 13) throw fault(minCuda, 'The stock NInfer image needs CUDA 13.0 or newer.');
        out.min_cuda_version = cuda;
      } else {
        delete out.min_cuda_version;
      }
      Object.keys(out).forEach(function(k) { if (out[k] === null) delete out[k]; });
      return out;
    }
    function readFiles() {
      var files = {};
      Array.prototype.forEach.call(filesList.children, function(row) {
        var name = row.querySelector('.file-name').value.trim();
        var content = row.querySelector('.file-body').value;
        if (!name && !content) return;
        if (!name) throw fault(row.querySelector('.file-name'), 'Give each file a name.');
        if (Object.prototype.hasOwnProperty.call(files, name)) throw fault(row.querySelector('.file-name'), 'Two files are named ' + name + '.');
        files[name] = content;
      });
      return files;
    }
    function readSpec() {
      var spec = model ? L.modelSpec(model) : {};
      MANAGED.forEach(function(k) { delete spec[k]; });
      spec.model_id = id.value.trim();
      spec.runtime = runtime;
      spec.source = source.value.trim();
      spec.constraints = readConstraints();
      spec.scaling = Object.assign({}, s, {
        min_instances: L.num(min), max_instances: L.num(max), idle_timeout_secs: idle.__secs(),
        cold_start_timeout_secs: cold.__secs(), hedge_after_secs: hedge.__secs(),
        boot_hedge_after_secs: bootHedge.__secs()
      });
      var each = L.num(conc);
      var cap = runtime === 'basalt' || runtime === 'ninfer' ? 64 : 4096;
      if (each !== null && (!Number.isInteger(each) || each < 1 || each > cap)) {
        throw fault(conc, 'Requests at once per machine must be a whole number from 1 to ' + cap + '.');
      }
      if (each === null) delete spec.scaling.max_concurrency; else spec.scaling.max_concurrency = each;
      var threshold = L.num(scaleUp);
      var limit = or(each, defaultConcurrency());
      if (threshold !== null && (!Number.isInteger(threshold) || threshold < 1 || threshold > limit)) {
        throw fault(scaleUp, 'Start another machine at a whole number of requests from 1 to ' + limit + '.');
      }
      if (threshold === null) delete spec.scaling.scale_up_at_concurrency; else spec.scaling.scale_up_at_concurrency = threshold;
      var seconds = L.num(sustain);
      if (seconds !== null && (!Number.isInteger(seconds) || seconds < 0 || seconds > 7200)) {
        throw fault(sustain, 'Enter a whole number of seconds from 0 to 7200.');
      }
      if (seconds) spec.scaling.scale_up_sustain_secs = seconds; else delete spec.scaling.scale_up_sustain_secs;
      Object.keys(spec.scaling).forEach(function(k) { if (spec.scaling[k] === null) delete spec.scaling[k]; });
      if (spec.scaling.boot_hedge_after_secs && (spec.scaling.boot_hedge_after_secs < 60 || spec.scaling.boot_hedge_after_secs > 3600)) {
        throw fault(bootHedge, 'Boot hedge must be 0 (off) or between 60 seconds and 1 hour.');
      }
      if (spec.enabled === undefined) spec.enabled = true;
      if (runtime === 'dockerfile') spec.dockerfile = docker.value;
      var extras = [];
      aliases.value.split(/[\n,]+/).forEach(function(raw) {
        var item = raw.trim();
        if (!item) return;
        if (extras.indexOf(item) >= 0) throw fault(aliases, 'Additional model ID “' + item + '” is listed twice.');
        extras.push(item);
      });
      if (extras.length) spec.additional_models = extras;
      if (runtime === 'vllm') {
        var loraMap = {};
        loras.value.split('\n').forEach(function(line) {
          line = line.trim();
          if (!line) return;
          var at = line.indexOf('=');
          if (at < 1) throw fault(loras, '“' + line + '” is not model_id=source.');
          var name = line.slice(0, at).trim();
          var src = line.slice(at + 1).trim();
          if (!name || !src) throw fault(loras, '“' + line + '” needs both a model ID and a source.');
          if (Object.prototype.hasOwnProperty.call(loraMap, name)) {
            throw fault(loras, 'Two LoRA adapters are named ' + name + '.');
          }
          loraMap[name] = src;
        });
        if (Object.keys(loraMap).length) spec.lora_modules = loraMap;
      }
      if (image.value.trim()) spec.image = image.value.trim();
      var context = L.num(ctx);
      if (context !== null) spec.context_length = context;
      var portNo = L.num(port);
      if (portNo !== null) spec.port = portNo;
      if (health.value.trim()) spec.health_path = health.value.trim();
      var fields = meta.value.trim();
      if (fields) {
        var parsed;
        try { parsed = JSON.parse(fields); } catch (e) { throw fault(meta, 'The fields for the model list are not JSON: ' + e.message); }
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
          throw fault(meta, 'The fields for the model list must be a JSON object, such as {"reasoning": true}.');
        }
        if (Object.keys(parsed).length) spec.metadata = parsed;
      }
      // Sent as typed; the relay splits it into words and says so if a
      // quote is left open.
      if (args.value.trim()) spec.args = args.value;
      var files = readFiles();
      if (Object.keys(files).length) spec.files = files;
      var vars = {};
      env.value.split('\n').forEach(function(line) {
        line = line.trim();
        if (!line) return;
        var at = line.indexOf('=');
        if (at < 1) throw fault(env, '"' + line + '" is not NAME=value.');
        vars[line.slice(0, at).trim()] = line.slice(at + 1);
      });
      if (Object.keys(vars).length) spec.env = vars;
      if (!spec.model_id) throw fault(id, 'Give the model an ID.');
      var wrong = wrongNumber();
      if (wrong) throw wrong;
      if (bad(spec.constraints) || bad(spec.scaling) || (context !== null && isNaN(context)) || (portNo !== null && isNaN(portNo))) {
        throw new Error('One of the numbers is not a number of zero or more.');
      }
      return spec;
    }

    function previewOffers() {
      MR.clear(offers);
      var want;
      try { want = readConstraints(); } catch (e) { dlg.error(e.message, e.field); return; }
      var wrong = wrongNumber([gpus, vram, cpu, ram, disk, price]);
      if (wrong) { dlg.error(wrong.message, wrong.field); return; }
      dlg.error('');
      if (bad(want)) { offers.appendChild(el('div', 'line err', 'One of the numbers is not a number of zero or more.')); return; }
      offers.appendChild(el('div', 'line', 'Asking the clouds…'));
      MR.fleet('POST', '/fleet/offers', want).then(function(found) {
        MR.clear(offers);
        var list = (found && found.data) || [];
        if (!list.length) {
          offers.appendChild(L.callout('warn', 'No cloud has a machine like this right now.', 'Ask for less, or raise what you will pay.'));
        } else {
          // Two lines an offer: the machine and its price, then where it is.
          var box = el('div', 'inset rows offers');
          list.slice(0, 6).forEach(function(o) {
            var row = el('div', 'row');
            var main = el('div', 'row-main');
            main.appendChild(el('div', 'row-title', (o.gpu_count > 1 ? o.gpu_count + '× ' : '') + o.gpu + ' ' + o.vram_gb + ' GB'));
            main.appendChild(el('div', 'row-sub', [L.cloud(o.cloud), o.region, o.trust].filter(Boolean).join(' · ')));
            row.appendChild(main);
            var side = el('div', 'row-side');
            side.appendChild(el('span', 'offer-price', fmt.rate(o.hourly_usd) + (o.fixed_usd ? ' + ' + fmt.money(o.fixed_usd) : '')));
            row.appendChild(side);
            box.appendChild(row);
          });
          offers.appendChild(box);
          offers.appendChild(el('div', 'field-help', 'Cheapest first, as of now. The first that can actually be rented is taken.'));
        }
        ((found && found.skipped) || []).forEach(function(skip) {
          offers.appendChild(el('div', 'field-help', L.cloud(skip.cloud) + ' was left out: ' + skip.reason));
        });
      }, function(e) {
        MR.clear(offers).appendChild(el('div', 'line err', e.message));
      });
    }

    function save(button) {
      var spec;
      try { spec = readSpec(); } catch (e) { dlg.error(e.message, e.field); return; }
      dlg.error('');
      var label = button.textContent;
      button.disabled = true;
      button.textContent = 'Saving…';
      (model ? MR.fleet('PUT', L.modelPath(spec.model_id), spec) : MR.fleet('POST', '/virtual-models', spec)).then(function() {
        dlg.close();
        MR.toast((model ? 'Saved ' : 'Registered ') + spec.model_id + '.', false);
        MR.refresh(['models']);
      }, function(e) {
        dlg.error(e.message);
        button.disabled = false;
        button.textContent = label;
      });
    }
    body.addEventListener('submit', function(e) { e.preventDefault(); });

    dlg = MR.dialog({
      title: model ? 'Edit ' + model.model_id : 'New virtual model',
      sub: model ? 'Machines already running keep the settings they started with until they are replaced.'
        : 'Nothing is rented until a request for this model arrives.',
      size: 'lg', body: body, focus: model ? source : id,
      actions: [
        { label: 'Cancel' },
        { label: model ? 'Save changes' : 'Register model', primary: true, onClick: function(d, button) { save(button); } }
      ]
    });
    return dlg;
  };
})();
