# Virtual Models

A virtual model is a model ID with no machine behind it. When a request for
it arrives, the relay rents a GPU from one of your cloud accounts, boots the
model there, and starts a `modelrelay-worker` on that machine which connects
back like any other worker. Requests then flow through the normal queue and
load balancing. When the model has had nothing to do for a while, the relay
gives the machine back.

Nothing is rented, and nothing is spent, until a request names the model.

- [Turn it on](#turn-it-on)
- [Five-minute tour](#five-minute-tour)
- [Model types](#model-types)
- [Machine and scaling](#machine-and-scaling)
- [What a request sees](#what-a-request-sees)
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
on the dashboard's **Virtual Models** tab. With an API key of your account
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

1. A web server's index page, as nginx (`autoindex`), Apache and
   `python -m http.server` write one: every file the page links to, and those
   in the directories below it.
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

A query string on the URL, such as a signature, goes on every request. Hidden
files are skipped, and so is the optimizer state a training run leaves beside
its weights (`optimizer.pt`, `scheduler.pt`, `rng_state*.pth`,
`training_args.bin`), which is as large as the model and never read. A
directory that holds only other directories, such as a run's `checkpoint-500/`
and `checkpoint-1000/`, is refused with their names: point the source at the
one to serve. A directory that holds a single directory is taken to be that
one.

A source with no model behind it (nothing at the URL, a directory with no
weights, a file that is neither a GGUF nor an archive) stops the model as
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
[SGLang](https://docs.sglang.io/docs/advanced_features/server_arguments) or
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

The relay asks every cloud with a working key, and takes the cheapest machine
that fits. If that one turns out to be gone, it tries the next. A host that
started badly the last time it was rented is passed over (see
[How the fleet is kept in line](#how-the-fleet-is-kept-in-line)).

`scaling` says how many and for how long.

| Field | Default | Meaning |
|---|---|---|
| `min_instances` | 0 | Machines kept rented with no requests. Above 0 costs money around the clock. |
| `max_instances` | 1 | The most machines at once. A second rented beside a slow one (`hedge_after_secs`) is not counted here, nor is one that takes over from a machine started before the model changed; both are counted against the account's limits. |
| `max_concurrency` | 16 for vLLM and SGLang, 4 otherwise | Requests one machine is sent at once. One more machine is wanted for each multiple of this. |
| `idle_timeout_secs` | 600 | How long a machine with nothing to do is kept. |
| `cold_start_timeout_secs` | 900 | How long a request waits for a machine to boot. |
| `boot_timeout_secs` | 2400 | How long a machine may take to boot before it is ended as failed. |
| `hedge_after_secs` | 420 | How long a machine may go without calling home before a second is rented beside it, while a request waits. `0` never rents a second. |

## What a request sees

A request for a virtual model that is already running is an ordinary request.

A request for one that is cold is queued, and that is what starts a machine.
It waits up to `cold_start_timeout_secs`. A cold start is as long as the
cloud takes to hand over a machine plus the download and load of the weights:
often a few minutes, more for large models.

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
   `--context-length`, or llama.cpp's `--ctx-size` divided among its slots)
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

## Spending limits and the off switch

Each account has limits, enforced before anything is rented:

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `true` | The off switch. |
| `max_instances` | 8 | Machines at once, across all the account's models. |
| `max_hourly_usd` | 10 | Total hourly price of everything rented. |
| `max_instance_hourly_usd` | 4 | The most any one machine may cost per hour. |
| `daily_budget_usd` | none | Spend per UTC day after which nothing new is rented. |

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
| A sign-in | The dashboard's **Virtual Models** tab | The signed-in account. |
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

The dashboard has a **Virtual Models** tab with three views:

- **Models** registers and edits models. *Server options* in the form takes
  any argument, environment variable or file for the model server, and each
  model shows the command it runs. *Preview machines* shows what the current
  constraints would rent, and from where.
- **GPU Clouds** stores and checks cloud keys, and sets the spending limits.
- **Fleet & Spend** shows what is rented now and what each machine is doing
  (with the tail of its boot log), spend by day, cloud and model, the launch
  history, and a log of what the fleet did.

Every account has the tab, and sees and changes only its own models, cloud
keys, limits and machines. Where subscriptions are sold, an account has it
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

- **Each machine gets its own token**, which fetches its boot script, lets it
  report progress, and connects its worker. The worker it connects can serve
  only that machine's model. The token dies with the machine.
- **A rental the relay is unsure about is found again.** Every machine is
  named after the relay and the instance, so a rental that succeeded after
  the call timed out is recognised in the next listing, or when it calls
  home.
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
  forget it. RunPod and Salad rent a kind of machine, not a named host, and
  there the kind is passed over for an hour each time. The history shows each
  as `host_set_aside`.
- **A model is not rented a driver its server found too old.** A server
  built with a newer CUDA than a machine's NVIDIA driver supports exits when
  it first reaches for the GPU, which is after the image is pulled and the
  weights are down. The relay reads the driver the server names from the end
  of its log (`The NVIDIA driver on your system is too old (found version
  12060)` is a driver for CUDA 12.6) and ends the machine as its host's
  failure, not the model's. From then on it asks Vast.ai, which lists the
  driver of every host, only for machines whose driver is for the next major
  CUDA version or later: a driver runs what was built with any CUDA of its
  own major version, so one found too old is a major version behind. This
  holds for that model alone, and is read from the stored history of its
  machines, so a restart does not forget it. No other cloud is asked for a
  driver; there the host is passed over as any that starts badly.
- **A machine that is starting is seen through.** When whoever asked gives up
  and nobody asks again, a model with nothing serving keeps the machine it is
  furthest along with until that one serves, and for the idle timeout after.
  Starting is most of what a cold model costs, and a machine given up on is
  started again from nothing at the next request.
- **A slow start gets a second machine.** A machine calls home once its
  image is pulled, a few minutes after it is rented on a host with a working
  link. One that has not after `hedge_after_secs` (seven minutes), while a
  request waits and nothing serves, gets a second machine rented beside it:
  never on the same host, and on another cloud when one has a machine for no
  more than half again the price. Whichever serves first is kept and the
  other is ended at once, as `another machine was ready first`. Two is the
  most, both count against the account's limits, and for those minutes both
  are paid for.
- **A machine is checked against its listing.** Before anything is
  downloaded, the machine's GPUs are counted and their memory read. A machine
  with fewer GPUs than it was rented for, or with a tenth or more less memory
  than the model asks for, is ended as the host's failure, not the model's:
  the next machine is another host, and the model is not blocked. Without
  this the model server would find the shortfall only after the weights were
  down, and say the model did not fit.
- **Weights are downloaded several files at a time.** A model whose source is
  a directory at a URL has six of its files fetched at once. A host gives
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
| RunPod | Per-second billing. |
| Vast.ai | A marketplace of hosts of varying quality. Disk is priced separately and is included in the hourly price shown. Its ARM machines, such as the GB10, are left out: see [Limits](#limits). |
| Lium | Ends every rental after 24 hours at most. A model kept warm is replaced then. Ends a rental that is slow to pull its image: hosts downloading at about 330 Mbps were ended six minutes into pulling the vLLM image, so hosts under 800 Mbps are not rented. |
| SaladCloud | Needs an organization and a project along with the key. Rents one GPU per instance, on machines that can be reclaimed at any time. |
| Clore.ai | Charges a fixed fee of about $0.10 per rental on top of the hourly price, and ends every rental after 24 hours at most. |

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
