# Virtual Models

A virtual model is a model ID with no machine behind it. When a request for
it arrives, the relay rents a GPU from one of your cloud accounts, boots the
model there, and starts a `modelrelay-worker` on that machine which connects
back like any other worker. Requests then flow through the normal queue and
load balancing. When the model has had nothing to do for a while, the relay
gives the machine back.

Nothing is rented, and nothing is spent, until a request names the model.

> **Optional Agentic Workload Manager:** You can optionally swap out the
> built-in deterministic autoscaler for an everlasting `pi-durable` LLM agent
> powered by your own ModelRelay-hosted model. See
> [Agentic Workload Manager](agentic-workload-manager.md).

- [Turn it on](#turn-it-on)
- [Five-minute tour](#five-minute-tour)
- [Model types](#model-types)
- [Machine and scaling](#machine-and-scaling)
- [What a request sees](#what-a-request-sees)
- [Measuring cold starts](#measuring-cold-starts)
- [Dynamic reuse and warm standby](#dynamic-reuse-and-warm-standby)
- [Spending limits and the off switch](#spending-limits-and-the-off-switch)
- [Accounts](#accounts)
- [API](#api)
- [Dashboard](#dashboard)
- [How the fleet is kept in line](#how-the-fleet-is-kept-in-line)
- [Cloud notes](#cloud-notes)
- [Limits](#limits)

## Turn it on

Virtual models are part of `modelrelay-server`. Each account registers and
pays for its own. Three settings on the relay matter:

| Flag | Environment | What it is for |
|---|---|---|
| `--public-url` | `MODELRELAY_PUBLIC_URL` | The URL rented machines use to reach this relay, such as `https://relay.example.com`. **Nothing is rented without it.** |
| `--fleet-state` | `MODELRELAY_FLEET_STATE` | A JSON file for the fleet's state (models, cloud keys, rentals) when `DATABASE_URL` is not set. With `DATABASE_URL`, the state lives in Postgres instead. |
| `--secrets-key` | `MODELRELAY_SECRETS_KEY` | A passphrase that encrypts cloud keys at rest. Without it they are stored as given, and the relay says so at startup. Changing it makes stored keys unreadable. |

With Docker Compose, set `PUBLIC_RELAY_URL` and `MODELRELAY_SECRETS_KEY` in
`.env`; the relay there already has a database. Run by hand, the same
settings are:

```bash
DATABASE_URL=postgres://modelrelay:<password>@localhost:5432/modelrelay_relay \
modelrelay-server \
  --internal-secret "$MODELRELAY_INTERNAL_SECRET" \
  --public-url https://relay.example.com \
  --secrets-key "$FLEET_PASSPHRASE"
```

With neither `DATABASE_URL` nor `--fleet-state`, the state is kept in memory.
You can register models and look around, but the relay refuses to rent: after
a restart it would no longer know which machines it is paying for. The models
list says why under `fleet.reason`.

The public URL must be reachable from the open internet over HTTP(S) and
WebSocket, because the rented machine dials in. It makes no inbound
connections to the machine.

Two more settings choose where a rented machine gets its worker binary; see
[Limits](#limits).

## Five-minute tour

Store a cloud key, register a model, send a request. All three can be done
on the dashboard: **GPU Clouds** for the key, **Models** for the model. With an API key of your account
they look like this:

```bash
RELAY=https://relay.example.com
AUTH="Authorization: Bearer $MODELRELAY_API_KEY"

# 1. A GPU cloud key. The relay checks it and never shows it again.
curl -X PUT $RELAY/v1/fleet/credentials/runpod -H "$AUTH" \
  -H 'Content-Type: application/json' -d '{"api_key":"rpa_..."}'

# 2. A virtual model.
curl -X POST $RELAY/v1/virtual-models -H "$AUTH" \
  -H 'Content-Type: application/json' -d '{
    "model_id": "acme/chat",
    "type": "vllm",
    "source": "Qwen/Qwen2.5-7B-Instruct",
    "constraints": {"min_vram_gb": 24}
  }'

# 3. Ask for it. The first request waits while a machine boots.
curl $RELAY/v1/chat/completions -H "$AUTH" \
  -H 'Content-Type: application/json' -d '{
    "model": "acme/chat",
    "messages": [{"role": "user", "content": "Hello"}]
  }'
```

To see what would be rented before anything is, ask for offers:

```bash
curl -X POST $RELAY/v1/fleet/offers -H "$AUTH" \
  -H 'Content-Type: application/json' -d '{"min_vram_gb": 24}'
```

To try all of this without a cloud account, run the demo relay. It makes one
account and prints an API key for it, and uses a pretend cloud whose machines
are simulated in the same process:

```bash
cargo run -p modelrelay-server --example fleet_demo
```

## Model types

`type` says what serves the model on the rented machine. `source` is one
field: if it parses as an `http://` or `https://` URL it is
[a model at that URL](#a-model-at-a-url), and anything else is a Hugging Face
path. A link copied from a Hugging Face page is turned back into its path.

| `type` | Serves with | `source` |
|---|---|---|
| `vllm` | `vllm/vllm-openai:latest` | A repo, `org/model`, or `org/model@revision` to pin one; or a URL to a directory of model files or an archive of one. |
| `sglang` | `lmsysorg/sglang:latest` | The same. |
| `llama_cpp` | `ghcr.io/ggml-org/llama.cpp:server-cuda` | A GGUF repo with a quant, `org/model-GGUF:Q4_K_M`; a path to one file in a repo; or a URL to a `.gguf` file, or to a directory or archive that holds one. |
| `ninfer` | `ghcr.io/iamwavecut/ninfer-all` pinned to revision `3e1c3bce02b5` | One file such as `org/repo/model.ninfer@revision`, a direct URL ending in `.ninfer`, or the [Muse Glimmer preset](#muse-glimmer-15-30b-on-an-rtx-4090). |
| `basalt` | Basalt 0.11.0 on `nvidia/cuda:13.0.2-runtime-ubuntu24.04` | One native pack, such as `org/repo/model.basalt@revision`, or a direct URL ending in `.basalt`. |
| `tensorrt_llm` | `nvcr.io/nvidia/tensorrt-llm/release:1.3.0` | A supported Hugging Face repository, optionally pinned with `@revision`, or a URL to a model directory or an archive of one. |
| `dockerfile` | The image named by `FROM` | Optional. A URL to a file, an archive or a directory is downloaded and its path given to your server as `$MR_MODEL_PATH`; a Hugging Face path is given as `$MR_MODEL_REPO` (with `$MR_MODEL_REVISION` or `$MR_MODEL_QUANT` when present). |

The Dockerfile type is for everything else: an embeddings server, an image or
audio model, your own inference code.

```json
{
  "model_id": "acme/embed",
  "type": "dockerfile",
  "dockerfile": "FROM ghcr.io/huggingface/text-embeddings-inference:1.5\nEXPOSE 8080\nCMD [\"--model-id\", \"BAAI/bge-small-en-v1.5\", \"--port\", \"8080\"]"
}
```

GPU clouds start a container from an image and a command; none of them runs
`docker build`. So the Dockerfile is not built. Its `FROM` image is what gets
rented, and the rest is replayed at boot inside that image, in order: `ENV`
and `ARG` become exports, `WORKDIR` a `cd`, `RUN` a command, and
`CMD`/`ENTRYPOINT` the server to start. `EXPOSE` names the port the worker
talks to (8000 if absent). What needs a build context (`COPY` of local files)
or a builder (several stages) is refused when the model is registered, with a
message that says which line. Push an image and use `FROM` for those.

Whatever the type, the model server listens on localhost on the rented
machine. Only the worker talks to it.

With the default SGLang image, the server loads a pinned Hugging Face repository
using its native `--revision` flag and selects the files its loader needs.
This also works with `--tool-call-parser`, `--reasoning-parser`,
`--mem-fraction-static`, `--chunked-prefill-size`, `--context-length`,
`--max-running-requests` and `--tensor-parallel-size` (aliases `--tp-size` and
`--tp`). A full commit hash goes straight to the loader. For a branch or tag,
the boot script uses the Hub's cached path for `config.json` to resolve one
commit for both weights and tokenizer. Other arguments, a custom image or a
ModelScope setting use a full local snapshot. Tuned launches also keep the
local snapshot when the owner configures external SGLang packages, plugins
or `PYTHONPATH`.
[SGLang server arguments](https://docs.sglang.io/docs/advanced_features/server_arguments)

### NInfer

Choose **NInfer** on **Models → New virtual model** or set `"runtime": "ninfer"`.
For a prebuilt model, supply one v3 or v4 `.ninfer` file. The relay checks
the header before starting the server. To verify the whole file, set
`env.NINFER_SHA256` to its 64-digit SHA-256. Use `HF_TOKEN` for a private
Hugging Face file. Split artifacts require a different setup.

The default [NInfer-all image](https://github.com/iamwavecut/ninfer-all/tree/3e1c3bce02b592423dfd287536be1f324d9f87e2)
is pinned by digest. It needs Linux x86-64, a CUDA 13 capable driver and
compute capability 7.5, 8.0, 8.6, 8.9 or 12.0. A custom image must provide
`ninfer-serve` on PATH. The relay supplies the artifact, model ID, loopback
address, port (8080 by default) and concurrency, and waits for HTTP 200
on `/health`. Use the corresponding model fields to change those settings.
For multiple GPUs, the relay supplies `--devices 0,1,…` in order unless
you specify an order. Up to eight GPUs can form a pipeline.

`context_length` is the per-request `--max-context`. An explicit
`--max-context` in `args` takes precedence. `scaling.max_concurrency` sets
the worker and server limits together and defaults to one request. For
more than eight simultaneous requests, set `--spec none` or `--spec mtp`
on a compatible model. The overall limit is 64. Check the
[server options](https://github.com/iamwavecut/ninfer-all/blob/3e1c3bce02b592423dfd287536be1f324d9f87e2/docs/server-options.md)
for memory and speculative decoding settings.

#### Muse Glimmer 1.5 30B on an RTX 4090

Select **Use Muse Glimmer 1.5 · RTX 4090** to fill in this configuration.
Choose **See what this would rent** to check current prices before saving.

```json
{
  "model_id": "muse-glimmer-1.5-30b-4090",
  "runtime": "ninfer",
  "source": "unsloth/Muse-Glimmer-1.5-30B-GGUF/Muse-Glimmer-1.5-30B-UD-IQ4_XS.gguf@3fd47b689ebdc2e160b537717cae869a85e1811a",
  "context_length": 262144,
  "constraints": {
    "gpu_count": 1, "gpu_models": ["RTX 4090"], "min_vram_gb": 24,
    "min_cuda_version": "13.0", "min_cpu_cores": 4, "min_ram_gb": 32, "disk_gb": 64
  },
  "scaling": {
    "min_instances": 0, "max_instances": 1, "max_concurrency": 4,
    "cold_start_timeout_secs": 2400, "hedge_after_secs": 0, "boot_hedge_after_secs": 0
  },
  "args": "--prefill-chunk 512 --kv-dtype int8 --embedding-residency host --kv-page-budget 3640 --vision-residency overlay --vision --spec dflash2 --draft-tokens 7 --lookup-ngram 8 --lookup-draft-tokens 15",
  "metadata": {
    "reasoning": true, "supported_reasoning_efforts": ["low", "medium", "high", "xhigh"],
    "input_modalities": ["text", "image", "video"], "max_output_tokens": 262144
  }
}
```

Four requests share a 3,640 MiB int8 KV page budget. Each can reach
262,144 tokens including the answer. Several large prompts may queue
for free pages. Embeddings and the vision overlay use host RAM. The
preset leaves disk KV caching off.

The exact pinned GGUF above selects a special build in the stock image.
The rented host downloads the Unsloth language weights, Meta vision
shard, metadata and DFlash2 assistant, verifies their hashes, then runs
the NInfer CPU converter. It preserves the GGUF block encodings. Allow
at least 48 GB of disk during conversion. The host keeps the verified
pack and removes temporary inputs. A new rental pays for this startup
time again. To skip conversion, point the same configuration at a
prebuilt `.ninfer` file accessible to the host. Each conversion writes a new file-set UUID. ModelRelay verifies the
stable v4 model identity and every object digest, then saves the file's
own SHA-256 for reuse on that host.

### Basalt

Use a [Basalt pack](https://github.com/jesdga95/basalt) that includes the
model and tokenizer. ModelRelay verifies the file header before launching
the server. Keep GGUF weights on `llama_cpp`. The fleet does no conversion.

```json
{
  "model_id": "acme/basalt",
  "type": "basalt",
  "source": "jesdga/Qwen4-35B-A3B-Basalt/Qwen4-35B-A3B-NVFP4.basalt",
  "constraints": { "min_vram_gb": 32 },
  "context_length": 8192
}
```

The [Linux x86-64 release](https://github.com/jesdga95/basalt/blob/main/docs/platforms.md)
requires RTX Blackwell (compute capability 12.0) and CUDA 13. The relay
defaults to those GPUs, checks the reported capability at boot and installs
the checksum-pinned release and its locked Python dependencies. A custom
`image` must supply `basalt` on PATH. The server listens on port 8080
and returns HTTP 503 on `/health` until it can accept work.

One request runs by default. On packs that support batching, set
`scaling.max_concurrency` up to 64 to set `--max-running`. The default KV
pool grows with demand. For a full window reserved for each slot at startup,
set `args` to `"--kv-pool full"` and allow enough GPU memory. Multiple GPUs
default to `--gpu-mode split`. Use `source` for the pack and leave
`--model` and `--config` out of the arguments.

### TensorRT-LLM

```json
{
  "model_id": "acme/trt",
  "type": "tensorrt_llm",
  "source": "Qwen/Qwen3-8B",
  "context_length": 8192,
  "scaling": { "max_concurrency": 4 }
}
```

Choose a GPU supported by the checkpoint and allow disk space for the
NVIDIA image as well as the weights. The stock image defaults to a CUDA
13.0 driver floor. A custom image needs `trtllm-serve` on PATH.
The relay uses port 8000, passes pinned repository revisions through
`--hf_revision`, sets `--max_seq_len` per request and sets `--max_batch_size`
from the concurrency limit. On multiple GPUs, `--tp_size` defaults to the
number of GPUs. Native flags in `args` override these defaults.

### A model at a URL

A URL can point at three things, and the rented machine works out which:

- **A file.** A `.gguf` file is served as it is.
- **An archive.** A tar file, compressed or not, or a zip of a model directory
  is unpacked.
- **A directory.** The files under it are downloaded, keeping their layout:
  the checkpoint a training run wrote, served from where it was written. End
  the URL with `/`. A URL without one that has no file behind it is tried as
  a directory too.

How a directory is read depends on what its host offers. These are tried in
order:

1. A web server's index page, such as one from nginx (`autoindex`), Apache
   or `python -m http.server`. The bootstrap reads up to six directory indexes
   at a time. File downloads begin after it has checked the directory layout.
2. A site's index of all its files, as [NeuralColumn](https://neuralcolumn.com)
   serves one at the root of a site that has no `index.html` of its own. The
   site's private link works as well as its public URL:
   `https://<site>.neuralcolumn.com/checkpoints/step-4000/`.
3. An S3-style bucket listing, as Amazon S3 and Google Cloud Storage give one
   for a bucket anyone may list.
4. When the host lists nothing, the files a model directory in the Hugging
   Face layout holds are fetched by name: `config.json`, the weights
   (`model.safetensors` or the parts its index names, or `pytorch_model.bin`),
   the tokenizer and chat template files, and the Python files `auto_map`
   names. That works on any host that serves files, such as a bucket or a CDN
   with listing turned off. It finds only those names, so a `.gguf` in such a
   directory has to be pointed at by its own URL.

Listed checkpoints use up to six concurrent file transfers. When more files are
queued, the bootstrap starts safetensors, GGUF and standard PyTorch weights,
then tokenizer data, ahead of configuration and documentation files. It uses
filenames already in the listing. Unrecognized payloads keep their queue positions.

A query string on the URL, such as a signature, goes on every request. Hidden
files are skipped, and so is the optimizer state a training run leaves beside
its weights (`optimizer.pt`, `scheduler.pt`, `rng_state*.pth`,
`training_args.bin`), which is as large as the model and never read. A
directory that holds only other directories, such as a run's `checkpoint-500/`
and `checkpoint-1000/`, is refused with their names: point the source at the
one to serve. A directory that holds a single directory is taken to be that
one.

For a listed HTTP directory with a root `config.json` and an unsharded
`model.safetensors`, the default vLLM and SGLang loaders also skip DeepSpeed
ZeRO optimizer partitions under `global_step<number>/`. These files can hold
several times the size of the exported weights. This applies with the stock
image, an empty `env`, and default arguments. SGLang's serving options listed
above also qualify. Training-only layouts and indexed safetensors checkpoints
retain the partitions.

With the same stock-loader settings and a root `config.json`, the bootstrap
can also skip the root TensorFlow and Flax exports. This covers `tf_model.h5`,
`flax_model.msgpack`, their numbered shards and their index files. A standalone
`model.safetensors` or `pytorch_model.bin` qualifies immediately.
For sharded weights, the bootstrap downloads the native indexes and shards
first. Each listed native index must have a nonempty `weight_map` naming a
complete numbered set of shards. Every shard must appear in the directory
listing and contain data on disk. If verification fails, the bootstrap also
downloads the TensorFlow and Flax files. Nested component files are retained.
For an HTTP mirror of OPT-6.7B, this saves 26.6 GB of transfers per fresh
download. [OPT-6.7B checkpoint files](https://huggingface.co/facebook/opt-6.7b/tree/f561903d9afcc5668d0379db402d1ebd189dd184)

When curl reports a truncated HTTP checkpoint or a receive error after writing
data, the worker can request the remaining bytes immediately. It sends
`If-Range` when the origin supplied a strong ETag, so the origin can signal
a changed file. A refused range starts a fresh download. Failures that
transfer no data retain their retry backoff.

A source with no model behind it (nothing at the URL, a directory with no
weights, or an invalid NInfer or Basalt pack) stops the model as
`blocked` with the reason, and nothing more is rented until it is saved again.

Optional fields for any type:

| Field | Meaning |
|---|---|
| `image` | A different container image. Not for `dockerfile`, where it comes from `FROM`. |
| `args`, `env`, `files` | Options for the server itself; see [Server options](#server-options). |
| `port`, `health_path` | Where the server listens and what answers when it is ready. |
| `context_length` | Passed to the runtime as its context limit. Left unset with the default vLLM image, vLLM serves the longest context that fits in the GPU's memory (`--max-model-len auto`) instead of refusing to start when the model's whole context does not fit. |
| `metadata` | Fields for the model's entry in `/v1/models`, as a JSON object; see [What the model list says](#what-the-model-list-says). Changing them restarts nothing. |
| `enabled` | `false` takes the model out of service; see [the off switch](#spending-limits-and-the-off-switch). |

A Hugging Face token stored as the `huggingface` credential is given to
instances as `HF_TOKEN`, for gated and private repos.

## Server options

`args`, `env` and `files` reach the model server as they are given. Nothing is
checked against a list of known options, so anything
[vLLM](https://docs.vllm.ai/en/latest/cli/serve/),
[SGLang](https://docs.sglang.io/docs/advanced_features/server_arguments),
[NInfer](https://github.com/iamwavecut/ninfer-all/blob/3e1c3bce02b592423dfd287536be1f324d9f87e2/docs/server-options.md),
[Basalt](https://github.com/jesdga95/basalt/blob/main/docs/configuration/index.md),
[TensorRT-LLM](https://nvidia.github.io/TensorRT-LLM/commands/trtllm-serve/trtllm-serve.html) or
[llama.cpp](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)
accepts can be set, and a Dockerfile's own server is treated the same.

```json
{
  "model_id": "acme/agent",
  "type": "vllm",
  "source": "Qwen/Qwen2.5-7B-Instruct",
  "args": "--enable-auto-tool-choice --tool-call-parser hermes --chat-template /tmp/mr-files/chat.jinja",
  "env": { "VLLM_LOGGING_LEVEL": "DEBUG" },
  "files": { "chat.jinja": "{%- for message in messages %}..." }
}
```

| Field | Meaning |
|---|---|
| `args` | Arguments for the server command: a list of words, or one string typed as on a command line. A string is split the way a shell splits one: spaces and line breaks separate words, single and double quotes keep a word together, and a backslash at the end of a line joins it to the next, so a command pasted from a model card works as it is. Nothing else is interpreted; `$NAME`, `*` and `#` are ordinary characters. Stored and returned as a list. |
| `env` | Environment variables for the server process. Names that begin with `MR_` are the relay's. |
| `files` | Text files by name, for options that take a file: a chat template, a tool-parser plugin, a configuration file. Each is written to `/tmp/mr-files/<name>` on the machine before the server starts. Up to 16 files and 512 KiB together. |

The relay starts each type with a few options of its own: the model, the name
it is served under, a localhost address and port, and the context length and
GPU count when they apply. An option you set in `args` is left out of the
relay's part, so yours is the only one given. The relay depends on two of
them, and a model that changes either is saved with a warning: the port (set
`port` instead), and the served name, which has to include the model ID
because that is the name requests arrive under.

Every model shows the whole command: `command` in the API, *Server command* in
the dashboard.

A server that refuses its command line (an option it does not know, a parser
it does not have) stops the model. It becomes `blocked` with the server's own
message, and nothing more is rented for it until it is saved again. Changing
`args`, `env` or `files` replaces the instances that are running: each
serves on as it was started until its replacement serves (see
[How the fleet is kept in line](#how-the-fleet-is-kept-in-line)).

## Machine and scaling

`constraints` says what to rent. Everything is a minimum except the price.

| Field | Default | Meaning |
|---|---|---|
| `gpu_count` | 1 | GPUs in the machine. |
| `min_vram_gb` | 24 | VRAM per GPU. |
| `gpu_models` | any | Only these GPUs, such as `["RTX 4090", "A6000"]`. Without it, cards that are too old are left out: GTX, Titan and Quadro cards, the RTX 20 series and small Tesla cards. Naming one here rents it anyway. |
| `min_cpu_cores` | 4 | CPU cores. |
| `min_ram_gb` | 16 | System memory. |
| `disk_gb` | 80 | Disk. Model weights are downloaded onto it. |
| `max_hourly_usd` | account limit | The most this model's machine may cost per hour. |
| `clouds` | any | Only these clouds, such as `["runpod", "vast"]`. |
| `regions` | any | Only these provider region labels, such as `["US", "CA"]`. The match is exact and ignores case. Missing regions are excluded when this list is set. |

The relay checks regions before limiting the offer preview. The same limits
apply to rentals, warm standby reuse and reallocation. Use the labels shown
by each cloud. For example, `US` and `US-TX` are distinct labels. A change
to the region or GPU list applies to future placements and leaves existing
workers running.

Models configured with `min_vram_gb` of 16 or less can use the RTX 2000 Ada
and RTX 2000E Ada workstation cards across providers. Both have 16 GB of VRAM.
[NVIDIA RTX 2000 Ada specifications](https://www.nvidia.com/en-us/products/workstations/rtx-2000/),
[PNY RTX 2000E Ada specifications](https://www.pny.com/rtx-2000e-ada-generation)

The first request after a quiet period wakes the fleet immediately. Further
wakes within 250 ms share a fleet pass. The relay asks every eligible cloud
concurrently. For a regular launch it starts with the lowest quoted first-hour
bill, including one-time fees. A smaller card wins when quotes and expected
startup times are comparable. The relay learns from the last seven days of this
account's launches of the same model configuration, including the runtime. It
uses a host's observations for the offered GPU, VRAM and service tier first,
then pools other machines in that same group. A new listing for the same
hardware can reuse its host's history. Three completed boots give a median.
With five outcomes, failed boots and machines stopped when another served
first also contribute the time spent waiting as a lower bound. For an
infrastructure failure, the relay also
accounts for the time another boot typically takes before a request can run.

When two untried physical hosts tie on provider, GPU model and count, VRAM,
tier, hourly price and entry fee, the relay can use the reported download
rates to choose where to pull the image and weights. It picks the fastest
such host if its rate is at least twice the first host's rate. Both hosts
must report a speed and have no matching host-specific rental or image-contact
history in the comparison. A host with an unknown speed stays eligible.
The `virtual model placement` event records the winning host's
`reported_download_mbps` and gives `reported_host_download` as the reason
when the speed comparison changes the selection.

After five boot outcomes on a host in the past 24 hours, the relay compares
that day with the preceding six. It uses the recent observations when the
middle halves of startup times or observed paid times are separated by more
than 10% and five seconds, when the share of failures crosses half, or when
only one period has enough completed boots to estimate an upper quartile.
It also uses the recent day when the earlier period has fewer than five
outcomes. Stable and lightly used hosts keep up to seven days of evidence.
The relay makes the same comparison separately for each provider, GPU, VRAM
and tier group.

Startup estimates use rentals with a matching image reference, GPU count,
CPU, host RAM and disk request. RunPod requests that round to the same
per-GPU CPU and RAM and allocated disk share observations. A changed CUDA
driver minimum starts a separate comparison on RunPod, Vast, Clore and Lium. Backup
selection checks both rentals in each past race against the current request.
Older records without the resource request still count toward provider usage
and the model's observed serving duration.

On Vast.ai, `machine_id` identifies the machine and `host_id` identifies the
seller. When a listing omits the machine ID, the relay tracks its startup
and cooldown by listing ID. Other listings from the seller remain eligible.
When deciding whether to search another page, the relay counts named machines,
then sellers without a named machine on the page. It keeps individual quotes
for listings that identify neither. Older records stored one untyped number. They can still
match an explicit machine ID until that history expires. [Vast.ai offer fields](https://github.com/vast-ai/docs/blob/main/api-reference/openapi/yaml/search_offers.yaml)

Vast.ai can return fewer listings than the fleet requests. The fleet sends its
existing region exclusions with the search so eligible hosts can fill the
price-sorted page. It also checks the region of each returned offer. If Vast
refuses the filters on the first search, the fleet retries with the same
resource and price constraints and applies the region check locally.
The fleet remembers the GPU names it sees and asks Vast to exclude names
that cannot serve the current model. If the first search reveals more names to exclude, the fleet
can search once more. It does this when it has no eligible offer, or when a
model asks for particular GPUs and fewer than five distinct hosts matched.
If a full 200-listing page yields fewer than five eligible hosts, the fleet
also checks beyond that page. A shorter response can hide affordable stock
when the request's placement rules remove every matching offer, or remove at
least five and leave fewer than five independent choices. The fleet can use
the same two-second optional lookup window to check again.
It keeps one quote per eligible host in the query for repricing. When each
listing identifies its rental contract with the same ID, the fleet asks Vast
to skip the other observed listings by `ask_contract_id`. Other listings on
those machines stay eligible. Older responses use the `id` filter. If Vast
refuses the contract field, the fleet tries `id`, then a wider price-sorted
page if Vast refuses both.
With a usable quote in hand, optional searching ends within two seconds of
starting the lookup. Both pages contribute offers, and a repeated listing
uses its latest quote. Partial names such as `4060` can match newly listed
variants. Overlapping searches on one account share a page when their full
Vast queries match, including price, resources and excluded listings. Each
caller ranks the page for its own model and can request a different second
page. A search after completion or a rental response fetches fresh stock.
[Vast.ai offer search filters](https://github.com/vast-ai/docs/blob/main/api-reference/openapi/yaml/search_offers.yaml)

After looking up prices and before each ordinary rental attempt, the relay
checks how much time remains on the earliest live request for that account
and model. If the selected machine missed that window on at least half of
its recent observed boots, another machine can win at the same hourly rate
and entry fee with an equal or shorter estimated startup. The relay compares
the last 24 hours of boots for the model configuration, using at least five
observations per host or hardware group. An infrastructure failure before
readiness counts as a miss, even if it happened quickly. A rental that served
before an infrastructure failure keeps its observed ready time. If the relay
cancelled the rental or ended it at a boot, first-contact or reporting
timeout, the observed wait is a lower bound.
An interruption before the deadline counts as a possible on-time boot for
the selected machine. The alternative needs confirmed on-time boots. The
estimated ranges for the two on-time rates must be disjoint. Exploration
continues to sample comparable offers.
The rate estimates use [Wilson score intervals](https://www.itl.nist.gov/div898/handbook/prc/section2/prc241.htm).

A model on its first launch can borrow one timing from other models in the same
account. The relay measures from the rental request to the container's first
contact, before checkpoint preparation. It compares the same runtime, launch
image reference, GPU count, and CPU, RAM and disk request over the past 24
hours, using the host first and then the cloud, GPU, VRAM and service tier. Among identical hourly rates and
fees, a host can win when its upper-quartile contact time beats the selected
host's lower quartile by at least 30 seconds and 25%. Each side needs five
outcomes. An interrupted launch contributes the time the caller actually waited.
Fresh startup measurements for the target model take precedence. After three
completed boots, exploratory launches can gather the model's own load times on
other eligible machines.

Within the selected provider, GPU, VRAM, service tier and quote, the relay
can also recognize a physical host when its listing ID changes. Two starts
on that host at different times in the past hour can break a tie. Every
observed launch of the same image on that host in the past day must have
reached first contact, and even the slowest must beat the selected host or
hardware group's lower quartile by at least 30 seconds and 25%. Exploratory
launches continue to sample other machines.

A recent stall can stop a host from winning on its older fast times. A recent
fast contact can return a recovering host to ordinary traffic. On exploration
turns the relay can recheck slower hosts after one to six hours, with longer
intervals for larger observed delays. These comparisons use ordinary rentals.

A machine with a higher hourly rate can earn regular placements when its upper
quartile startup time beats the cheaper machine's lower quartile by at least
60 seconds and 25%. The projected bill must cover the higher rate for the
longest of one hour, the idle timeout, and recent observed serving durations.
Savings must also cover any higher entry fee even if the rental ends as soon
as the machine starts serving. Models configured to keep a machine rented
continuously keep the cheaper quote. The fleet credits the cheaper machine with
elapsed compute time only after rental confirmation and the container's first
contact with the relay. A cloud can accept a rental before its compute billing
starts. [Salad billing FAQ](https://cloud-support.salad.com/article/483-organizations-billing).

About one in five requested launches explores among comparable quotes and
under-sampled providers or cards. A nearby rate becomes eligible for a trial
after repeated slow starts on the cheaper machine. The trial must have the same
or a lower entry fee, with at most a 10% higher hourly rate. Its projected
premium must fit within a quarter of the cheaper machine's lower-quartile paid
startup time, capped at two minutes of rent. When even the faster quarter
of cheap boots takes five minutes, the relay can use successive requested
launches to test alternatives. A slow cohort can be sampled again after a day.
If an offer sells out, the relay tries the remaining offers with the same
policy. For ten minutes it skips the rejected listing for that account in
placement and in offer previews. A fresh Vast listing on the same physical
host is eligible immediately. On RunPod the rejection applies to the GPU
type, tier, GPU count, per-GPU CPU and RAM, disk, and requested CUDA minimum.
Other accounts and requests for different capacity can still use that GPU.
On Lium, a GPU-count refusal applies to that count on that executor. If Lium
requires a whole-node rental, the relay skips partial allocations and can
still try the advertised whole node. An offline executor is skipped at every
GPU count. A price change retires only the refused per-GPU ask for that account.
When the remaining machines cost more, the relay compares fresh quotes up to the
cheapest remaining hourly rate. With no fallback, the updated rate from the
rent response or the fresh listing sets the ceiling. If neither supplies a
usable rate, the relay keeps the previous ceiling. The request's spending
limit and the original entry-fee limit apply throughout.
Clore reports `price_not_matching` when a server's daily rate rises above
the submitted ask. The relay sets aside that daily ask for the account and
reads the marketplace again when comparing replacement quotes. A new lookup
after an order gets fresh inventory even if an older preview is still running.
The relay compares the fee-inclusive hourly rate and submits the chosen daily
price as the ceiling on the next order. [Clore order API](https://clore.ai/api-docs)

If Lium refuses the image or its registry credentials, the relay tries the
next provider for this launch. Other launches can still rent those Lium
hosts. If Lium says the rent may already be in progress, the relay checks
for its pod by name and waits for confirmation when the outcome is unclear. [Lium rental errors](https://docs.lium.io/developers/error-codes).
Boot failures have their own [host and cloud cooldowns](#how-the-fleet-is-kept-in-line).

When all remaining quotes cost more for any rental duration, an ordinary
cold start can check the responding marketplaces once for new stock.
After a stockout, a replacement can cost up to the lowest remaining hourly
rate and the lowest remaining entry fee, even if those come from different
offers. With no fallback, the lost quote sets both limits. The refresh includes
providers that returned an incomplete catalog. For example, RunPod Community
can supply a newly available GPU even if its Secure catalog failed on the
initial lookup. On each participating cloud, the fleet can share a matching
lookup that started after the refusal. An older preview can finish for its
original caller while the rental checks current stock.
Fresh quotes enter the normal ranking.
The check takes up to two seconds and leaves the last two seconds of a known
queue deadline for the fallback. With at least two rental attempts left,
the fleet can try new stock and still give a previously listed fallback a turn.

`scaling` says how many and for how long.

| Field | Default | Meaning |
|---|---|---|
| `min_instances` | 0 | Machines kept rented with no requests. Above 0 costs money around the clock. |
| `max_instances` | 1 | The most machines at once. A second rented beside a slow one (`hedge_after_secs`) is not counted here, nor is one that takes over from a machine started before the model changed; both are counted against the account's limits. |
| `max_concurrency` | 1 for NInfer and Basalt, 4 for llama.cpp and Dockerfile, 16 for vLLM, SGLang and TensorRT-LLM | Hard limit on simultaneous requests per machine. |
| `scale_up_at_concurrency` | Unset | Start another machine when queued and in-flight requests reach this average per machine. Accepts a whole number from 1 through `max_concurrency`. Leave it unset to wait until demand exceeds capacity. |
| `scale_up_sustain_secs` | 0 | Seconds of continuous demand required for each additional replica (0–7200). Zero starts immediately. |
| `idle_timeout_secs` | 600 | How long a machine with nothing to do is kept. |
| `cold_start_timeout_secs` | 900 | How long a request waits for a machine to boot. |
| `boot_timeout_secs` | 2400 | How long a machine may take to boot before it is ended as failed. |
| `hedge_after_secs` | 420 | How long a machine may go without calling home before a second is rented beside it, while a request waits. `0` never rents a second. |

### Start the next machine early

In the model's **Scaling** section, raise **Rent at most** above 1 and set
**Start another machine at** under **Concurrency, early scaling, cold starts, and boot hedging**.
For example, this policy lets a machine serve 16 requests while the next one
starts at 12.

```json
{
  "scaling": {
    "max_instances": 3,
    "max_concurrency": 16,
    "scale_up_at_concurrency": 12,
    "scale_up_sustain_secs": 60
  }
}
```

In this example the second machine qualifies after a minute at 12 or more
concurrent requests. The third needs a new minute at 24 or more. Each fleet
observation counts the model's queued and active requests across all aliases
and LoRA adapters. A dip below the threshold or a change in capacity resets
the timer. A machine already starting counts toward capacity.

Use **Sustain demand for (seconds)** to set this window. Without an early
threshold, the timer measures demand above the combined concurrency limit.
The first machine and the configured or leased minimum start immediately.
The existing idle timeout still applies to spare machines. Changing either
scale-up setting leaves running workers in place.

With the [agentic workload manager](agentic-workload-manager.md), crossing the
threshold signals the agent to review capacity after the window completes.
The model's `status.scale_up` shows `demand`, `required_demand`, the pending
`eligible_at` time when applicable, and whether a new replica is `eligible`.
The agent decides what to rent within the model and account limits.

### Check scale-down after a burst

In agentic mode, open **Models** and expand the model. With two ready machines
and the policy above, demand below 12 concurrent requests with an empty queue
starts the second machine's idle timer. Requests can still run on both machines.
If demand stays below 12 for the full timeout, the dashboard shows one machine
eligible for scale-down. The relay wakes the agent once when the timer
expires, even if no more requests arrive. Internal metadata probes and
the agent's own inference do not count as client demand.

The fleet keeps enough ready machines for the higher of `min_instances` and
the active warm lease minimum. Returning the last machine requires the model
to go quiet and both minimums to reach zero. A machine parked in warm standby
still incurs rental charges until the fleet reuses or ends it. Check **Machines**
for active leases, standby machines and rental history.

## What a request sees

A request for a virtual model that is already running is an ordinary request.

A request for one that is cold is queued, and that is what starts a machine.
It waits up to `cold_start_timeout_secs`. A cold start is as long as the
cloud takes to hand over a machine plus the download and load of the weights:
often a few minutes, more for large models.

When the hosted orchestrator selects a cold or starting virtual model, it
adds that model's queue timeout to its usual three-minute inference deadline.
The relay can try another host during that wait. The next turn on a ready
model uses the usual deadline.

For direct file downloads, the boot status shows how many MiB have arrived.
A connection that delivers less than 1 KiB/s for a minute times out. The
bootstrap tries the transfer up to four times, resuming a partial download
when the source supports it. These retries share the machine's boot timeout.

Many clients give up before that. Nothing is lost: the machine keeps booting,
and stays for the idle timeout once it is up, so the retry is answered. When
the relay itself gives up waiting it answers `503` with `Retry-After: 30` and
says the model is still starting.

A model that cannot start is refused at once rather than left in the queue,
with the reason:

```json
{"error": {"type": "model_unavailable", "code": "virtual_model_unavailable",
  "message": "Virtual model acme/chat is unavailable: no GPU cloud key is configured"}}
```

The reasons are the ones shown as the model's state in the dashboard: no
usable cloud key, a spending limit reached, the model or the fleet switched
off, three failed launches in a row, or a fault in the model's own settings
(see *How the fleet is kept in line*).

When another on-demand model occupies the last account instance slot, a cold
request can queue until a slot opens or its cold-start timeout expires. The
dashboard shows the slot wait. Other models keep their configured minimums and
idle timeouts. An account whose other models reserve every slot still refuses
the request immediately.

Two things do not start a machine:

- **Listing models.** `/v1/models` lists enabled virtual models whether or
  not anything is running, and says the same of each either way; see
  [What the model list says](#what-the-model-list-says).
- **Metadata probes.** `/props`, `/api/show`, `/api/v1/models` and
  `/api/v0/models` for a cold model answer `503`. Tools that poll these in
  the background would otherwise keep a GPU rented.

### What the model list says

A client sets itself up from `/v1/models`: how long a context it may send,
whether the model reasons, whether it takes images. Pi reads it through the
[hosted provider file](pi-setup.md), and most clients read it when they
start, which is most often while the model has no machine. So a virtual
model's entry says the same cold as warm. It is put together from three
things, the later over the earlier:

1. **What its server says.** A rented machine's worker reads the server's
   own model list and passes on the model's entry: from vLLM `max_model_len`
   and `owned_by`, from llama.cpp `meta`. The relay lists it while the
   machine serves, and goes on listing what was last said once the machine
   has gone, less what belonged to that one run (`created`, `permission`,
   `status`, `state`). What a server said counts only for the configuration
   it ran under: change the source, the server options or the context
   length and it is dropped until a machine has served the model as it is
   now. A machine still serving the model [as it was](#how-the-fleet-is-kept-in-line)
   is listed by what it says, since that is what a request sent now meets.
2. **The context length the model is configured with**, as `context_length`,
   when nothing above gives one: the `context_length` setting, or the
   server's own option for it in `args` (`--max-model-len`,
   `--context-length`, `--max-context`, `--max_seq_len`, or llama.cpp's
   `--ctx-size` divided among its slots)
   when that is a plain number. This is all a model has to say before its
   first machine. A model left to find its own context has none to list
   until a machine has served it, and a client then falls back on its own
   guess: set `context_length` to have it listed from the start.
3. **`metadata`.** Whatever the model's owner sets, each field as given, over
   the same field from anywhere else. It is for what no server says of
   itself:

   ```json
   "metadata": {
     "reasoning": true,
     "input_modalities": ["text", "image"],
     "max_output_tokens": 16384
   }
   ```

   Any field may be set but `id`, `object` and `virtual_model`, up to 16 KiB
   in all. The relay does not read them: they are for the client, and which
   ones a client goes by is the client's to say. [Pi's](pi-setup.md) are
   listed in its guide.

Beside what the model is, the entry says what the relay is doing for it, as
`virtual_model`, so a client can tell someone what picking the model will
meet before anything is sent:

| `virtual_model.state` | A request now |
|---|---|
| `ready` | is answered at once: a worker serves the model. |
| `starting` | waits for the rest of a cold start: a machine is rented or booting. |
| `cold` | starts a machine and waits for the whole of a cold start. |
| `blocked` | is refused with `503`. `virtual_model.reason` says why, in the words the refusal uses. |

These are the states the [API](#api) gives for a model, seen from the side of
whoever asks: a model held back while a machine still serves it is `ready`.
Only the relay sets the field, and only virtual models have it.

A worker of your own serves a virtual model too, when it lists the model: by
name among the models it advertises, or in its server's own model list. The
model is then `ready` while that worker is connected, and its requests go to
the worker. A worker that takes any model (`*`) and lists nothing by the
model's name is not given the model's requests and does not make it `ready`:
it has every other name, as it did, and the virtual model starts its own
machine.

```bash
curl -s https://api.modelrelay.io/v1/models -H "Authorization: Bearer $MODELRELAY_API_KEY"
```

```json
{"object": "list", "data": [
  {"id": "acme/chat", "object": "model", "owned_by": "vllm",
   "root": "Qwen/Qwen3-8B", "max_model_len": 32768, "reasoning": true,
   "virtual_model": {"state": "cold"}}
]}
```

## Measuring cold starts

For streaming requests to chat completions, completions, Responses and Messages,
the relay logs `cold_ttft_ms` when the first event containing generated text,
reasoning or tool output arrives. It starts the clock at request admission if
the account has no connected worker serving that model. The same event gives
`queue_ms`, `dispatch_to_token_ms`, the model, request ID and managed instance
ID when available. Use the instance ID to join the sample to its cloud, GPU,
rental price, contact and ready times in the fleet history.

During a launch, the relay logs `offer_lookup_ms` for each cloud, with the
same instance ID, the success flag, and the number of offers returned on
success. The lookups run together. Use the longest lookup to estimate how
much time the caller spent waiting for the price comparison. A search that
finds no machine also logs its results under its own ID.

Each attempted rental logs a `virtual model placement` event with the instance
ID, the first ranked quote, the runtime, selected cloud, GPU, service tier, price, and selection reason.
To replay placement locally, run
`cargo test -p modelrelay-fleet --lib mixed_price_markets -- --nocapture`.
It compares the previous policy, the cheapest first-hour quote, and the
current selector across 240 synthetic launches each for vLLM and SGLang.
It reports startup percentiles, modeled bills, and the distribution of rentals.

To replay offers with a known queue deadline, run
`cargo test -p modelrelay-fleet --lib replay_placement_with_queue_deadlines -- --nocapture`.
It compares 192 launches per runtime, including a previously slow provider
that recovers. Each policy learns only from the rentals it chooses. The replay
reports missed readiness deadlines, total startup seconds, and rentals per
provider. A live placement that changes because of the remaining queue wait
logs `observed_deadline_readiness`.

To replay first launches of previously unseen models, run
`cargo test -p modelrelay-fleet --lib new_models_across_providers -- --nocapture`.
The replay uses four equal-price providers, varying availability and one provider
that recovers during the run. It reports time to ready and provider usage for
vLLM and SGLang. The placement event records `observed_image_contact` when
another model's image timings change the selection.

To reproduce the offer lookup timings locally, run
`cargo test -p modelrelay-fleet --test offer_search -- --nocapture`. The
fixtures add 75 ms to each local API response and report the elapsed time
for both RunPod catalogs and a six-class Salad stock check.

To measure the whole relay path from a cold HTTP request to its first
generated text, run the local streaming benchmark below. It starts a fresh
relay for each of vLLM and SGLang, then starts a real worker after one mock
rental, with 100 ms of simulated model loading.
It exercises the queue, worker registration, dispatch and streaming on
loopback. When work is already queued, the relay can send the first request
in the same socket write as the worker's registration acknowledgment. The
worker receives the acknowledgment first. Requests over 16 KiB use the
regular dispatch path.

```bash
cargo test -p modelrelay-server --test virtual_models benchmark_cold_stream_first_output \
  -- --ignored --nocapture
```

Run `benchmark_cold_stream_after_four_gpu_capacity_miss` in the same harness
to time a one-GPU vLLM request immediately after the mock provider rejects
a four-GPU SGLang request for the same GPU type and tier.

Run `cold_stream_can_rent_a_16gb_rtx_2000_ada_from_the_first_page` with
`-- --nocapture` to replay both runtimes against a short Vast catalog page.
The first page offers a 16 GB RTX 2000 Ada at $0.21/hour and a legacy RTX 2080
Ti. Excluding both requires a second lookup to find a 48 GB RTX A6000 at
$0.34/hour. Each lookup takes 75 ms in the fixture.

Run `benchmark_cold_stream_after_host_ram_change` to compare vLLM and SGLang
placement after host RAM increases from 16 to 64 GB. The simulated market's
startup times reverse on a $0.20/hour Vast RTX 3090 and a $0.22/hour RunPod
RTX A6000. The fixture replays each second of startup as one millisecond,
then measures the real loopback stream through its first generated text.

Run `benchmark_cold_stream_after_provider_recovery` for the same two offers
with unchanged model and resource settings. Twenty older launches per
provider favor the A6000. Five launches per provider in the last day favor
the cheaper RTX 3090.

Run `benchmark_cold_stream_with_vast_seller_id` to replay a failed Vast
machine alongside a $0.21/hour listing with only a seller ID and a
$0.34/hour fallback. It uses the real relay and worker on loopback, with
simulated startup delays of 95 ms and 265 ms, respectively.

Run `benchmark_cold_stream_on_untried_vast_hosts` for a first launch on two
$0.21/hour RTX 3090 hosts reporting 160 and 960 Mbps. The fixture models a
12 MB transfer at the selected rate and measures the stream through its first
text. A faster-link $0.34/hour RTX A6000 is also available.

Run `benchmark_cold_stream_with_regional_vast_inventory` for the same transfer
when Vast returns at most 64 listings. There are 63 cheaper listings in
excluded regions, followed by the two equally priced RTX 3090s. The replay
checks which host serves the stream and how many market reads it takes.

Run `benchmark_cold_stream_after_vast_short_page_cooldowns` to compare vLLM
and SGLang when five listings on a recently failed machine crowd a six-listing
sample. The first page also offers a 48 GB RTX A6000. A second search can
find a 24 GB RTX 3090 at the same hourly rate with free downloads. Each
market read takes 750 ms in the fixture. The replay models a 64 MB transfer
at the selected host's advertised rate and times the client through first text.

Run `benchmark_cold_stream_when_the_last_offer_is_taken` to time both runtimes
when a Vast RTX 3090 is taken and an equally priced RunPod Community 3090
becomes available at $0.21/hour. With rental attempts left, the fleet checks
the responding markets once in parallel before entering backoff. The lookup
has up to two seconds, shortened to the caller's remaining wait when known.
Each replacement must fit both the lost quote's hourly rate and its one-time
fee. The `virtual model stock refresh` event records those limits, the number
of known fallbacks and replacement offers, and the elapsed `refresh_ms`.

Run `cold_stream_recovers_a_partial_catalog_when_the_last_offer_is_taken`
to replay a missing RunPod Secure catalog and an initially empty Community
catalog. A Community RTX 3090 becomes available for $0.19/hour when Vast
refuses its $0.21/hour listing. The fixture checks that the original launch
serves the request for both runtimes.

Run `cold_stream_refreshes_other_clouds_after_a_stockout_during_a_preview`
to replay a $0.21/hour Vast rental refusal while a RunPod Community preview
is in flight. The old preview sees no Community stock. A fresh lookup finds
a 24 GB RTX 3090 at $0.19/hour alongside a 48 GB Secure RTX A6000 at
$0.34/hour. Both cards use the same simulated service delay.

Run `benchmark_cold_stream_with_stale_premium_fallbacks` for the same
handoff with four sold-out $0.34/hour RTX A6000 listings still advertised.
Run `cold_stream_rents_new_stock_below_the_remaining_fallback_rate` for a
$0.24/hour Community RTX 3090 that appears after the $0.21/hour Vast offer
is taken. Both fixtures time vLLM and SGLang through first text and check
that each launch receives one refusal and rents one RTX 3090.

Run `benchmark_cold_stream_after_lium_gpu_count_refusal` to time a single-GPU
request after Lium refuses four GPUs on the same host. The replay offers one
RTX 3090 there for $0.20/hour, two stale Lium listings, and a RunPod RTX A6000
for $0.34/hour. Both runtimes use Lium's normal client-side rental throttle.

Run `benchmark_cold_stream_after_lium_price_change` to time both runtimes when a
Lium RTX 3090 moves from $0.18/hour to $0.20/hour. Two other Lium listings
are stale, and RunPod offers an RTX A6000 at $0.34/hour. The replay verifies
the price sent on the successful rental and counts the machines rented.

Run `benchmark_cold_stream_after_lium_image_refusal` to time vLLM and
SGLang with three Lium RTX 3090 listings sharing an inaccessible image and
a $0.21/hour RunPod RTX 3090 fallback. It counts refused rents and checks
whether the three Lium machines remain eligible for the next launch.

Run `benchmark_cold_stream_during_lium_inventory_previews` to time a cold
launch while four previews check Lium on the same account. The local fixture
serves one executor list every 100 ms. All five callers share the in-flight
read. Both runtimes compare the Lium quotes with RunPod and select a single
$0.19/hour RunPod RTX 3090. After a rent response, the next search fetches
fresh inventory even when an earlier preview is still waiting.

Run `benchmark_cold_stream_after_unrelated_pool_failure` to time a cold vLLM
stream after the mock provider accepts a SGLang rental and it fails to boot.
Both workloads use the same Community RTX 3090 offer at $0.22/hour.

Run `benchmark_cold_stream_after_vast_page_exclusions` to time cold vLLM
and SGLang streams when the first 200 Vast listings are in excluded regions or on a
machine with a recent boot failure. The next listings include a $0.21/hour
RTX 3090 and a $0.34/hour RTX A6000.

Run `benchmark_cold_stream_during_vast_search_previews` for four previews
overlapping a cold launch. The local market serves one search page every
75 ms. The benchmark checks that two reads serve all five callers and that
both runtimes rent one $0.21/hour RTX 3090 from the second page.

Run `benchmark_cold_stream_with_one_failed_runpod_catalog` to time a vLLM
request when the Secure catalog returns an invalid response and Community
offers one RTX 3090 at $0.19/hour.

Run `benchmark_cold_stream_during_runpod_catalog_previews` to time vLLM and
SGLang with four overlapping previews on the same account. The local catalog
serves two reads at a time and takes 150 ms per read. Matching callers share
one read per tier while it is in flight. Each keeps its own deadline, price
cap and GPU model filter. A later search fetches fresh prices and stock.

Run `benchmark_cold_stream_after_cancelled_market_previews` to time a cold
request after four Clore previews are cancelled while waiting for the next
API call. The fixture uses the real Clore adapter against a local HTTP server.
Overlapping searches share the current marketplace read and filter the same
response for each model. The next search after completion fetches fresh prices
and availability. Clore limits authenticated calls to one per second per
account. [Clore API rate limits](https://clore.ai/api-docs)

Run `benchmark_cold_stream_on_clore_after_driver_failure` to time vLLM and
SGLang after their serving image reported an old driver on Vast. The local
Clore market offers two $0.21/hour RTX 3090s, one reporting CUDA 12.6 and
one reporting 13.0. Each order carries a $0.10 entry fee. The replay uses the
normal failure report, retry delay and client stream to count the orders
needed for the first token.

Run `benchmark_cold_stream_after_clore_price_change` to replay a 24 GB Clore
RTX 3090 rising from $4.32 to $4.80 per day. A 48 GB Vast RTX A6000 is
available at $0.315/hour. Both quotes carry $0.10 in estimated one-time
costs. The replay uses Clore's normal order interval and models a 256 MB
download at 960 Mbps on the 3090 and 160 Mbps on the A6000.

Run `benchmark_cold_stream_after_salad_stockout` to replay a marketplace
where only the 21st cheapest eligible Salad GPU class has stock. The local
provider takes 75 ms per availability check and receives one $0.21/hour
RTX 3090 rental. The replay counts stock checks and times the client through
its first generated text for both vLLM and SGLang.

Run `benchmark_cold_stream_with_slow_salad_group_stock` to replay a
five-second delay in the combined stock check after the six cheapest classes
sell out. Individual checks take 75 ms. Both runtimes can rent the seventh
class, a $0.07/hour RTX 3090, while a $0.21/hour class is also available.

Run `cold_stream_checks_resource_limited_salad_classes_together` to replay
a cold start where the cheapest 20 classes advertise too little CPU, host
RAM, or disk for the request. One live availability check can cover that
whole group. The fixture gives each check a 75 ms round trip and measures
both runtimes through first text on the same $0.21/hour RTX 3090.

Run `benchmark_cold_stream_after_salad_class_failure` to replay a vLLM
start with a recent failed boot on a class that still reports stock. Another
class offers the same GPU for $0.21/hour, alongside a $0.24/hour alternative.

Run `cold_stream_uses_boot_history_across_equally_priced_salad_batches`
to replay a 16 GB request when the five cheapest classes are sold out. The
RTX 4080 and RTX 5070 Ti each cost $0.27/hour. Five previous starts per card
give the fleet model-specific readiness times. The fixture replays 480 s and
60 s as 480 ms and 60 ms through the same client stream. [Salad GPU pricing](https://salad.com/pricing/)

Run `benchmark_cold_stream_during_salad_stock_previews` to measure a cold
request arriving while three offer previews search the same account. The
fixture adds 75 ms to each stock check and reports the number of checks and
client TTFT for both vLLM and SGLang. Each run rents one $0.21/hour RTX 3090.

Run `benchmark_cold_stream_during_salad_catalog_preview` with
`-- --ignored --nocapture` to replay a cold launch while another caller
previews the RTX 4080. The fixture takes 200 ms to return the catalog and
rate-limits concurrent catalog reads. Both the RTX 4080 and the RTX 5070 Ti
cost $0.27/hour. The replay uses the same boot history as the equal-price
benchmark and reports the catalog request count, chosen class and client TTFT.

Run `benchmark_cold_stream_with_slow_salad_premium_stock` to time the same
GPU when a $0.24/hour class takes five seconds to report that it is sold out.
For a pending rental, Salad waits up to the caller’s deadline for outstanding
checks on cheaper and equally priced classes. Once stock is confirmed and only
pricier checks are outstanding, it can return the quotes already received
after two seconds of lookup time.
Offer previews keep collecting quotes until completion or their own deadline.

To include a checkpoint transfer in client TTFT, set
`MODELRELAY_BENCH_CHECKPOINT_URL` to the URL of a small checkpoint on a
local HTTP server. Each mock rental runs the fleet's download script in a
fresh directory before the simulated load. Run against the same origin and
set `MODELRELAY_BENCH_BASELINE` to an older `bootstrap.rs` to compare the two.

For a native Hub repository, set `MODELRELAY_BENCH_HUB_REPO` to its ID
instead. The benchmark runs the installed Python `huggingface_hub` client
against `HF_ENDPOINT`. Set `HF_HOME` to the prepared image cache's home
directory to measure reuse. Each trial gets a fresh working cache.

Several callers can wait on one boot. Use the earliest admission for each
instance when comparing the full cold wait. Compare distinct rentals for the
same model configuration, and count timed-out requests
and failed rentals alongside successes. An interrupted stream with no output
produces no TTFT sample. The relay examines up to 64 KiB of each cold stream's
opening events. Role announcements, keepalives and HTTP headers leave the clock
running.

To compare checkpoint preparation locally, the fleet benchmark runs the actual
boot script against a loopback HTTP server with fresh directories for each
trial. It reports elapsed time and GET counts for listed shards, an
eight-component checkpoint with nested indexes, a host with listing disabled,
a compressed 128 MiB checkpoint, and a directory that redirects to its index.
The `mixed/` fixture measures transfer order with twelve small configuration
files, two slower weight files and a slower tokenizer.
The component fixture retrieves 17 indexes and nine files. The redirect
fixture includes two links to the tokenizer directory and a hidden cache tree.
To compare your working tree to a particular commit, save that commit's
bootstrap and pass its path to the test.

```bash
git show HEAD:crates/modelrelay-fleet/src/bootstrap.rs > /tmp/baseline-bootstrap.rs
MODELRELAY_BENCH_BASELINE=/tmp/baseline-bootstrap.rs cargo test -p modelrelay-fleet \
  --lib benchmark_checkpoint_preparation -- --ignored --nocapture
```

Use `benchmark_interrupted_checkpoint` in the same command to exercise two
mid-file disconnects. It reports the time to assemble the verified file,
request count, and response body bytes with the real retry delays.

For an image you already build, the worker can be installed on its `PATH`.
A prepopulated Hugging Face Hub cache can be selected with `HF_HUB_CACHE` in
the model's `env`. Pin the model revision to the commit used to populate it.
[Hugging Face cache settings](https://huggingface.co/docs/huggingface_hub/en/package_reference/environment_variables)

With default cache settings, vLLM and SGLang can reuse completed files from
the image's Hub cache when the payload and the fleet's working cache share
a filesystem that supports cheap hard links, such as ext4 or XFS. The Hub
client resolves the requested revision and fetches files whose hashes are
missing. This also works when only some shards match a newer revision.
Separate mounts and overlay filesystems use the normal download path.

For llama.cpp and vLLM, a source such as
`org/repo/weights.gguf@<40-hex-commit>` lets the bootstrap open the exact
file in the Hub snapshot without a download or a working copy. With the
default cache settings it also checks the image's original Hub cache.
A missing file, broken link or invalid GGUF signature falls back to the
source URL. [Hub snapshot layout](https://huggingface.co/docs/huggingface_hub/en/guides/manage-cache)

To measure this path, run the following benchmark. Each trial starts with a
fresh working directory and a prepared 64 MiB file. The benchmark checks the
bytes returned and reports elapsed time and transfer size. Set
`MODELRELAY_BENCH_BASELINE` as above for a paired comparison.

```bash
cargo test -p modelrelay-fleet --lib benchmark_pinned_gguf_cache -- --ignored --nocapture
```

For a vLLM image, a compilation cache produced by an existing run with the
same model, runtime, GPU and serving configuration can be packaged at its
usual path, `~/.cache/vllm/torch_compile_cache`. Include the matching Triton
cache if the image sets `TRITON_CACHE_DIR`. Check for a cache hit in the server
log and include image-pull time and transfer charges in the comparison. A
larger layer pays off only if it saves more than it costs to deliver.
[vLLM compilation cache](https://docs.vllm.ai/en/stable/design/torch_compile/#compilation-cache)


## Dynamic reuse and warm standby

Rented GPUs are not tied permanently to the virtual model that first launched
them. Instead of throwing away a healthy rental on wind-down and waiting
through a full cloud provision, image pull, and weight download for the next
model, the fleet can repurpose existing rentals across models and keep a small
warm standby pool:

- **In-place container reuse.** When a target model uses the same container
  image (and compatible Dockerfile `RUN` setup) as a rented GPU whose hardware
  satisfies its constraints, the relay signals the instance's supervisor to
  stop the old server and worker cleanly, free VRAM, and reload into the new
  model. The `modelrelay-worker` binary and local disk weight caches (Hugging
  Face Hub cache, llama.cpp cache, and isolated per-source URL directories)
  stay on disk, with automatic LRU cache pruning when free disk space runs low.
  When a model returns to a box that already cached its weights, startup skips
  both image pull and weight download.
- **In-place cloud image replacement (reimage).** When a target model needs a
  different Docker image (for example switching between vLLM and SGLang) or a
  different Dockerfile setup, the fleet can replace the container image on the
  existing rental without ending it on **RunPod**, **Lium**, and
  **SaladCloud**. **Vast.ai** and **Clore.ai** use same-image in-place reuse
  only.
- **Warm standby spares.** On accounts with multiple enabled virtual models
  and `reuse_instances` enabled, an idle machine can unload its model server
  and linger in `standby` (zero VRAM, ready to reload) up to
  `warm_spare_max_instances` (default `1`) for up to `warm_spare_ttl_secs`
  (default `300`). New demand claims a compatible warm spare before renting
  cold, preferring same-image matches and boxes that already have the target
  model's weights cached on disk. Single-model accounts still end idle machines
  directly.
- **Dynamic cross-model reallocation.** As request volumes shift across models,
  the fleet claims warm spares, retargets machines already draining, shifts
  idle or surplus GPUs from quiet models, and under `max_instances` pressure
  rebalances rented GPUs proportionally to live demand (with anti-starvation
  and hold-time damping to prevent thrashing). In-flight requests always drain
  gracefully before a machine switches models.
- **Split spend accounting.** When one rental serves multiple models over its
  lifetime, `/v1/fleet/spend` partitions its cost accurately across each served
  model and the `warm_spare` standby bucket.

## Spending limits and the off switch

Each account has limits, enforced before anything is rented:

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `true` | The off switch. |
| `max_instances` | 8 | Machines at once, across all the account's models. |
| `max_hourly_usd` | 10 | Total hourly price of everything rented. |
| `max_instance_hourly_usd` | 4 | The most any one machine may cost per hour. |
| `daily_budget_usd` | none | Spend per UTC day after which nothing new is rented. |
| `reuse_instances` | `true` | Reuse and dynamically reallocate rented GPUs across models. |
| `warm_spare_max_instances` | 1 | Maximum idle GPUs kept in warm standby on multi-model accounts (`0` disables warm standby). |
| `warm_spare_ttl_secs` | 300 | Maximum seconds an unassigned warm standby GPU waits before it is ended. |

```bash
curl -X PUT $RELAY/v1/fleet/settings -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"enabled": true, "max_instances": 2, "max_hourly_usd": 3, "max_instance_hourly_usd": 1.5, "daily_budget_usd": 20}'
```

Setting `enabled` to `false`, on the account or on one model, is a kill switch
and not a pause: nothing new is rented, requests for the affected models are
refused, and machines already running are ended right away rather than after
their idle timeout.

The costs the relay reports are each machine's hourly price for the time it
was rented, plus any fixed fee the cloud charges per rental. They are an
estimate. The cloud's bill is the final word.

## Accounts

Everything on a relay belongs to exactly one account: the workers that join
it and the models they serve, virtual models, cloud keys, limits, rented
machines and spend. A request reaches what its own account has and nothing
else. No model, worker or cloud key is shared between accounts, and the
relay has no account of its own.

People make accounts and API keys on the dashboard. Every key of an account
sees the same things. A worker that joins with one of those keys serves that
account and no other.

Each account manages its own virtual models, in either of two ways:

| With | Where | Acts on |
|---|---|---|
| A sign-in | The dashboard's **Models**, **Machines**, **Spend** and **GPU Clouds** pages | The signed-in account. |
| An API key | `/v1/virtual-models` and `/v1/fleet/*` on the relay | The key's account. |

These endpoints spend money and can run arbitrary code on your cloud account.
They answer only to an API key. A request with no key, or with one that is
unknown or revoked, gets `401`.

The dashboard reaches the same things for the signed-in account over the
relay's `/admin/*` routes, with the secret the two programs share. That is
an interface between the two programs, not one for people or scripts: use an
API key on `/v1/...` instead.

Every answer names the account a thing belongs to in `account_id`.

An account outlives its keys. When the last key of an account is revoked,
nothing can ask for its models any more, so renting is turned off for it and
its machines are ended; what it registered is kept, and renting stays off
until `enabled` is set again.

Cloud keys are never returned by any endpoint. Listings show the last four
characters.

### Upgrading

A relay from 0.1.15 or earlier kept virtual models, cloud keys and limits
before anyone had an account on a dashboard. The first account made on the
dashboard takes them over, along with the API keys and routing settings.
See
[Upgrading from 0.1.15 or earlier](https://github.com/ericflo/modelrelay#upgrading-from-0115-or-earlier)
in the README.

## API

Every path takes an API key, as `Authorization: Bearer <key>`, and acts on
that key's account.

| Method | Path | |
|---|---|---|
| `GET` | `/v1/virtual-models` | List models with their state. `fleet.enabled` and `fleet.reason` say whether anything can be rented. |
| `POST` | `/v1/virtual-models` | Register a model. `409` if the ID is taken. |
| `GET` | `/v1/virtual-models/{id}` | One model. The ID may contain slashes. |
| `PUT` | `/v1/virtual-models/{id}` | Create or replace. |
| `DELETE` | `/v1/virtual-models/{id}` | Remove it and end its machines. |
| `GET` | `/v1/fleet/credentials` | Which clouds have a key, and the result of the last check. |
| `PUT` | `/v1/fleet/credentials/{provider}` | Store a key: `{"api_key": "...", "enabled": true}`. SaladCloud also takes `organization` and `project`. |
| `POST` | `/v1/fleet/credentials/{provider}/verify` | Check the stored key against the cloud. |
| `DELETE` | `/v1/fleet/credentials/{provider}` | Remove it. `409` while a machine rented with it is alive. |
| `GET` `PUT` | `/v1/fleet/settings` | The account's limits and off switch. |
| `GET` | `/v1/fleet/instances` | Machines rented now. `?include_ended=true&limit=N` adds history. |
| `POST` | `/v1/fleet/instances` | Manually launch a machine (claims a compatible warm standby spare first unless `reuse_standby: false`). |
| `POST` | `/v1/fleet/instances/{id}/drain` | Gracefully drain a machine and end it once in-flight requests finish. Answers `202`. |
| `POST` | `/v1/fleet/instances/{id}/reallocate` | Repurpose a live or standby machine to another enabled virtual model (`{"model_id": "...", "allow_reimage": true}`). Gracefully drains in-flight requests first. Answers `202`. |
| `POST` | `/v1/fleet/instances/{id}/standby` | Unload the current model and park the machine in warm standby. Gracefully drains in-flight requests first. Answers `202`. |
| `DELETE` | `/v1/fleet/instances/{id}` | End one machine now. Answers `202`. |
| `GET` | `/v1/fleet/events` | What the fleet did and why, newest last. `?limit=N`. |
| `GET` | `/v1/fleet/spend` | Spend today, over 7 and 30 days and in total, by cloud, by model and by day. |
| `POST` | `/v1/fleet/offers` | Machines available right now for a `constraints` body, cheapest first. Rents nothing. |

`{provider}` is one of `runpod`, `vast`, `lium`, `salad`, `clore`, or
`huggingface`.

Registering a model is safe to automate. A training job that has just written
a checkpoint to some URL can `PUT` a model that points at it and send its
first request; the request is what brings up the machine.

```python
import requests

relay, headers = "https://relay.example.com", {"Authorization": f"Bearer {API_KEY}"}
requests.put(f"{relay}/v1/virtual-models/runs/step-4000", headers=headers, json={
    "type": "llama_cpp",
    "source": "https://storage.example.com/runs/step-4000.gguf",
    "scaling": {"idle_timeout_secs": 300},
}).raise_for_status()
```

For a checkpoint that is a directory, point `source` at the directory itself,
as in `"type": "vllm", "source": "https://storage.example.com/runs/step-4000/"`.

A model's `status.state` is one of:

| State | Meaning |
|---|---|
| `cold` | Nothing rented. The next request starts a machine. |
| `starting` | A machine is renting or booting. |
| `ready` | At least one machine is serving. |
| `blocked` | It cannot start; `status.last_error` says why. |
| `disabled` | Switched off. |

## Dashboard

Four pages of the dashboard are about virtual models, each at an address of
its own:

- **Models** (`/dashboard/models`) lists every model the account can call,
  virtual or on its own machines, with its state and routing. *New virtual
  model* opens the form: *Server options* takes any argument, environment
  variable or file for the model server, and *See what this would rent* shows
  what the current constraints would rent, and from where. An open model
  shows its machines and the command it runs.
- **Machines** (`/dashboard/machines`) shows what is rented now and what each
  machine is doing (with the tail of its boot log), what was rented before,
  and a log of what the fleet did.
- **Spend** (`/dashboard/spend`) shows what renting costs right now, spend by
  day, cloud and model, the spending limits, and the off switch.
- **GPU Clouds** (`/dashboard/clouds`) stores and checks cloud keys.

**Overview** puts anything that needs attention first: a model that cannot
start, a cloud key that stopped working, a limit that has been reached.

Every account has these pages, and sees and changes only its own models, cloud
keys, limits and machines. Where subscriptions are sold, an account has them
while its subscription is active.

## How the fleet is kept in line

GPU clouds are unreliable in every way a remote machine can be: offers
vanish between listing and renting, rentals come up without a GPU, hosts
disappear, and an API call that timed out may or may not have rented
something. The fleet does not trust its own memory of what it did. Every few
seconds it runs one loop:

1. **Observe.** Read the relay (requests waiting, workers connected and how
   busy they are) and list what each cloud says is rented.
2. **Decide.** Compare that with what should exist. The decision is a pure
   function of what was observed, so it is the same after a restart.
3. **Act.** Rent, drain, or end, one step per instance per round.

What follows from that:

- **Each machine gets its own boot token and per-assignment worker token.**
  The boot token fetches its stage-2 script, downloads the worker binary if
  needed, and reports progress. On every model assignment or repurpose, the
  relay rotates a separate worker token scoped strictly to that model; once an
  instance enters standby or switches models, the previous worker token is
  immediately revoked. Both tokens die with the machine.
- **A rental the relay is unsure about is found again.** Every machine is
  named after the relay and the instance, so a rental that succeeded after
  the call timed out is recognised in the next listing, or when it calls
  home. When the machine knows its provider rental ID, it sends it with
  the boot script request. That request also serves as the first boot report.
- **Strays are ended.** A machine carrying this relay's name that the relay
  has no record of is ended. Machines without that name are never touched.
- **Nothing is rented where the fleet cannot look.** While a cloud account's
  listing of rentals is failing, no new machine is rented on that account;
  the other clouds are used instead.
- **Failures back off.** A machine that never calls home, stops reporting, or
  whose model server exits is ended and replaced after a pause that doubles
  from 30 seconds to 10 minutes. After three in a row the model is `blocked`
  for the length of the pause, so requests are refused instead of queued.
- **A host that starts badly is remembered.** The host of a machine that
  failed is not rented again for an hour. A second bad start in a row costs
  it six hours, a third a day, and any more three days each, counted over a
  week and until a machine on it serves again. A machine that is let go
  before it ever called home, ten minutes or more after it was rented, counts
  the same: its host was too slow to pull the image, and would be again. This
  is read from the relay's stored history of machines, so a restart does not
  forget it. RunPod and Salad assign a machine from a GPU class. A failed
  start sets that class aside for an hour for the same account, model
  configuration, serving image, and requested GPU count, CPU, RAM and disk.
  On RunPod the comparison uses per-GPU CPU and RAM and the minimum CUDA
  driver requested. Other workloads can still rent from the class, and stock
  previews can still show it. The history records each cooldown as `host_set_aside`.
- **A model is not rented a driver its server found too old.** A server
  built with a newer CUDA than a machine's NVIDIA driver supports exits when
  it first reaches for the GPU, which is after the image is pulled and the
  weights are down. The relay reads the driver the server names from the end
  of its log (`The NVIDIA driver on your system is too old (found version
  12060)` is a driver for CUDA 12.6) and ends the machine as its host's
  failure, not the model's. On subsequent starts the relay requests the next
  CUDA major version or later for that model. Vast.ai filters hosts by their
  advertised driver. The relay checks Clore's `cuda_version` and Lium's
  `max_cuda_version` when it compares listings. Hosts with an unknown version
  stay eligible. RunPod applies the minimum to the stock lookup and to pod
  creation. The relay reads the minimum from failures with the
  same model configuration across restarts. Changing the serving image lets
  the model try previously excluded drivers again.
- **A machine that is starting is seen through.** When whoever asked gives up
  and nobody asks again, a model with nothing serving keeps the machine it is
  furthest along with until that one serves, and for the idle timeout after.
  Starting is most of what a cold model costs, and a machine given up on is
  started again from nothing at the next request.
- **A slow start gets a second machine.** A machine calls home once its
  image is pulled, a few minutes after it is rented on a host with a working
  link. One that has not after `hedge_after_secs` (seven minutes), while a
  request waits and nothing serves, gets a second machine on a different host.
  The relay prices each backup for the configured hedge interval, up to one
  hour, including its full one-time fee. It prefers another cloud within 50%
  of both the lowest backup quote for that interval and its hourly rate.
  When several backups have the same hourly price and entry fee, the relay
  learns from the past day's races for the same account and model configuration.
  It compares races where the same primary cloud, GPU and tier had already
  stalled for a similar length of time. A primary that recovers gives a lower
  bound on the backup's startup time. A backup that serves first gives a
  completed measurement. With five observations on each side, a consistently
  faster backup can win. A fast incumbent shares traffic with backups whose
  upper-quartile finish time is at least as good. When even the fast quarter
  stalls for another one to two minutes, ordinary backup requests can also try
  unmeasured providers and smaller cards. The original order applies when the backup rate exceeds
  the primary's serving rate.
  Whichever serves first is kept and the other is ended at once, as
  `another machine was ready first`. Two is the most, both count against the
  account's limits, and both accrue charges while rented.
- **A machine is checked against its listing.** Before anything is
  downloaded, the machine's GPUs are counted and their memory read. A machine
  with fewer GPUs than it was rented for, or with a tenth or more less memory
  than the model asks for, is ended as the host's failure, not the model's:
  the next machine is another host, and the model is not blocked. Without
  this the model server would find the shortfall only after the weights were
  down, and say the model did not fit.
- **Weights are downloaded several files at a time.** A model whose source is
  a directory at a URL has up to six files in flight. Each freed slot can
  start the next file immediately. A host gives
  one connection only so much, and the weights are most of what a cold start
  waits for.
- **A changed model is served as it was until its replacement serves.**
  A machine is started with the model's source, type, image, server options,
  context length, GPU count and concurrency. When any of these changes, a
  machine that is still starting is ended, because it would come up as the
  model was. A machine that is serving serves on. At the next request its
  replacement is rented beside it, and when that one serves, the old one
  takes no new requests, finishes those it has, and is ended. Requests are
  answered throughout, by the model as it was until then; the instance list
  marks that machine `outdated`. For that time both machines are paid for.
  Where the account's limits leave no room for a second machine like it, the
  old one is ended first and the model waits for the new one. A change no
  machine can start with (see the next point) leaves the old machine
  serving, and the model shows the fault. To stop serving the model as it
  was at once, disable the model and enable it again.
- **A fault in the model's settings stops the renting.** When the model
  server exits, the relay reads the end of its log. A repository that needs
  `--trust-remote-code`, a gated or missing Hugging Face repository, a model
  or a context too large for the GPU's memory, and a full disk are
  recognised: the model
  is `blocked` with what to change, and nothing more is rented for it until
  it is saved again, because another machine would fail the same way. (A
  machine started before the change that brought the fault goes on serving,
  and the model is then not blocked.) Any
  other exit is reported with the exception that caused it, or failing that
  the last line the server printed.
- **A cloud that keeps failing a model is tried last.** When two rentals in a
  row on one cloud end before the machine has started, that cloud's offers go
  to the back of the line for that model for 30 minutes.
- **A machine ends itself** if the relay tells it to, or if it has not been
  able to reach the relay for 30 minutes. A relay that is down or has lost
  its state does not leave machines running forever.
- **Ending is retried** until the cloud confirms the machine is gone, and it
  keeps counting toward spend until then.
- **Idle machines drain first.** The worker stops taking new requests,
  finishes the ones it has, and then the rental is ended.

## Cloud notes

| Cloud | Worth knowing |
|---|---|
| RunPod | Per-second billing. The relay checks Secure and Community concurrently for the requested GPU count, host RAM, CPU cores and any learned CUDA minimum. It compares both tiers until they answer or the lookup deadline expires. If one tier fails, eligible quotes from the other enter the cross-provider comparison at the quoted per-GPU price multiplied by the requested count. |
| Vast.ai | A marketplace of hosts of varying quality. Disk is priced separately and is included in the hourly price shown. Its ARM machines, such as the GB10, are left out: see [Limits](#limits). |
| Lium | Ends every rental after 24 hours at most. A model kept warm is replaced then. Ends a rental that is slow to pull its image: hosts downloading at about 330 Mbps were ended six minutes into pulling the vLLM image, so hosts under 800 Mbps are not rented. |
| SaladCloud | Needs an organization and a project along with the key. Rents one GPU per instance, on machines that can be reclaimed at any time. The relay applies the request's cooldowns and excludes a stalled primary’s class when choosing a backup, then checks the six cheapest eligible classes. If all six report zero stock, it searches the remaining classes in price order, skipping ranges that report zero and checking individual classes before quoting them. If a search batch ends inside the cheapest available price tier, the fleet also checks the remaining classes at that price. Only individually confirmed peers join the comparison. A pending rental uses the time left in its two-second optional lookup window for those checks. Each client runs up to three stock checks at once. [GPU availability API](https://docs.salad.com/reference/saladcloud-api/organizations/get-gpu-availability) |
| Clore.ai | Charges a fixed fee of about $0.10 per rental on top of the hourly price, and ends every rental after 24 hours at most. |

After the six cheapest Salad classes sell out, the relay times how long
it takes to check a full batch individually. It uses the most recent full
batch to estimate how long a direct scan of the next group would take.
The grouped query gets up to that estimate, capped at two seconds and half
the remaining lookup time. If the query stalls, individual checks resume
in price order.

The search also reuses a positive group count within the current lookup.
For example, if classes 7–24 have stock and classes 7–15 are sold out,
the relay checks within classes 16–24 immediately. It still queries the
individual classes to find the cheapest available GPU.

When four or more consecutive classes at the start of Salad's price ranking
advertise less CPU, RAM, or disk than the container requests, the relay checks
them together. A live zero lets it move on. A positive count, missing answer,
or timeout sends the classes through the usual individual stock checks.
Missing or zero catalog limits leave a class eligible. [Salad GPU class fields](https://github.com/SaladTechnologies/salad-cloud-sdk-python/blob/main/documentation/models/GpuClass.md)

Overlapping launches and offer previews using the same Salad credentials
share an in-flight GPU class catalog read. Each caller applies its own
GPU, resource and price constraints, checks live stock, and keeps its own
deadline. Once the read finishes, the next lookup fetches current prices.
A new lookup after a rental response or release also fetches fresh data.
[Salad GPU class catalog](https://docs.salad.com/reference/saladcloud-api/organizations/list-gpu-classes)

## Limits

- **One relay process per state store.** The loop has no leader election. Two
  relays pointed at the same database or file would each rent.
- **The model must be named exactly.** A request starts a virtual model only
  when its `model` field is that model's ID. Aliases and pooled names route
  among workers that are already connected.
- **Linux x86-64 machines only.** The worker binary and the servers the
  runtimes start are built for x86-64. Vast.ai also lists ARM machines, the
  GB10 among them; they are never offered or rented. A machine that turns
  out to have another CPU all the same ends as failed and says which.
- **The worker binary is downloaded at boot** unless the image has one. The
  machine tries, in order, `--fleet-worker-url` (`MODELRELAY_FLEET_WORKER_URL`),
  a binary this relay serves itself when `--fleet-worker-binary`
  (`MODELRELAY_FLEET_WORKER_BINARY`) points at one, the statically linked
  `modelrelay-worker-linux-amd64-musl` from the GitHub release of this
  relay's own version and then from the latest release, and last
  `modelrelay-worker-linux-amd64` from the same two places, taking the first
  that runs. Set one of the two flags for a relay that should not depend on
  GitHub, or that is built from a version with no release of its own.
- **Dockerfiles are replayed, not built**, as described under
  [Model types](#model-types).
