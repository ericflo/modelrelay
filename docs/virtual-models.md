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
- [Who can manage what](#who-can-manage-what)
- [API](#api)
- [Dashboard](#dashboard)
- [How the fleet is kept in line](#how-the-fleet-is-kept-in-line)
- [Cloud notes](#cloud-notes)
- [Limits](#limits)

## Turn it on

Virtual models are part of `modelrelay-server`. Three settings matter:

| Flag | Environment | What it is for |
|---|---|---|
| `--public-url` | `MODELRELAY_PUBLIC_URL` | The URL rented machines use to reach this relay, such as `https://relay.example.com`. **Nothing is rented without it.** |
| `--fleet-state` | `MODELRELAY_FLEET_STATE` | A JSON file for the fleet's state (models, cloud keys, rentals) when `DATABASE_URL` is not set. With `DATABASE_URL`, the state lives in Postgres instead. |
| `--secrets-key` | `MODELRELAY_SECRETS_KEY` | A passphrase that encrypts cloud keys at rest. Without it they are stored as given, and the relay says so at startup. Changing it makes stored keys unreadable. |

```bash
modelrelay-server \
  --admin-token "$ADMIN_TOKEN" \
  --public-url https://relay.example.com \
  --fleet-state /var/lib/modelrelay/fleet.json \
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

Store a cloud key, register a model, send a request.

```bash
RELAY=https://relay.example.com
AUTH="Authorization: Bearer $ADMIN_TOKEN"

# 1. A GPU cloud key. The relay checks it and never shows it again.
curl -X PUT $RELAY/admin/fleet/credentials/runpod -H "$AUTH" \
  -H 'Content-Type: application/json' -d '{"api_key":"rpa_..."}'

# 2. A virtual model.
curl -X POST $RELAY/admin/virtual-models -H "$AUTH" \
  -H 'Content-Type: application/json' -d '{
    "model_id": "acme/chat",
    "type": "vllm",
    "source": "Qwen/Qwen2.5-7B-Instruct",
    "constraints": {"min_vram_gb": 24}
  }'

# 3. Ask for it. The first request waits while a machine boots.
curl $RELAY/v1/chat/completions -H 'Content-Type: application/json' -d '{
    "model": "acme/chat",
    "messages": [{"role": "user", "content": "Hello"}]
  }'
```

To see what would be rented before anything is, ask for offers:

```bash
curl -X POST $RELAY/admin/fleet/offers -H "$AUTH" \
  -H 'Content-Type: application/json' -d '{"min_vram_gb": 24}'
```

To try all of this without a cloud account, run the demo relay. It uses a
pretend cloud whose machines are simulated in the same process:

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
`args`, `env` or `files` replaces the instances that are running.

## Machine and scaling

`constraints` says what to rent. Everything is a minimum except the price.

| Field | Default | Meaning |
|---|---|---|
| `gpu_count` | 1 | GPUs in the machine. |
| `min_vram_gb` | 24 | VRAM per GPU. |
| `gpu_models` | any | Only these GPUs, such as `["RTX 4090", "A6000"]`. |
| `min_cpu_cores` | 4 | CPU cores. |
| `min_ram_gb` | 16 | System memory. |
| `disk_gb` | 80 | Disk. Model weights are downloaded onto it. |
| `max_hourly_usd` | account limit | The most this model's machine may cost per hour. |
| `clouds` | any | Only these clouds, such as `["runpod", "vast"]`. |

The relay asks every cloud with a working key, and takes the cheapest machine
that fits. If that one turns out to be gone, it tries the next.

`scaling` says how many and for how long.

| Field | Default | Meaning |
|---|---|---|
| `min_instances` | 0 | Machines kept rented with no requests. Above 0 costs money around the clock. |
| `max_instances` | 1 | The most machines at once. |
| `max_concurrency` | 16 for vLLM and SGLang, 4 otherwise | Requests one machine is sent at once. One more machine is wanted for each multiple of this. |
| `idle_timeout_secs` | 600 | How long a machine with nothing to do is kept. |
| `cold_start_timeout_secs` | 900 | How long a request waits for a machine to boot. |
| `boot_timeout_secs` | 2400 | How long a machine may take to boot before it is ended as failed. |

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
  not anything is running.
- **Metadata probes.** `/props`, `/api/show`, `/api/v1/models` and
  `/api/v0/models` for a cold model answer `503`. Tools that poll these in
  the background would otherwise keep a GPU rented.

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
curl -X PUT $RELAY/admin/fleet/settings -H "$AUTH" -H 'Content-Type: application/json' \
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
else. No model, worker or cloud key is shared between accounts.

**Every relay has one account of its own, named `relay`.** Its admin token
and its worker secret act for it, and so does a request with no API key on a
relay that asks for none. On a relay you run for yourself that is the only
account there is: what you register, the machines you connect and the
dashboard all work together.

**Every API key is in an account, and the account is always named.** A key
is made in the account its request names, and a request that names none is
refused (`400`, `account_required`). Nothing puts a key in an account by
default, the relay's own included:

```bash
# A key of the relay's own account.
curl -X POST $RELAY/admin/keys -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"name": "my-laptop", "account_id": "relay"}'

# A key in another account, which exists once a key is made in it.
curl -X POST $RELAY/admin/keys -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"name": "alice-laptop", "account_id": "alice"}'
```

An account ID is 1 to 128 characters from letters, digits and `. _ : @ -`.
Every key of an account sees the same things. A worker that joins with one of
those keys as its worker secret serves that account and no other. The hosted
service makes one account for each sign-up and makes every key a user creates
in it, so a signed-in dashboard shows that user's account and nobody else's.
A dashboard shows one account: the relay's own page shows `relay`, and to see
another you sign in as it.

These endpoints spend money and can run arbitrary code on your cloud account,
so they always need a credential, even on a relay that otherwise runs open.

| Caller | Reaches | Acts on |
|---|---|---|
| API key | `/v1/...` only | The key's account. |
| Admin token | `/admin/...` and `/v1/...` | The relay's own account. Add `?account_id=<id>` to act on another, or `?scope=all` on the list endpoints to list every account's. |

On a relay that does not require API keys, a request with no key is made for
the relay's own account, and a request that presents a key is made for that
key's account.

Every answer names the account a thing belongs to in `account_id`, the
relay's own as `relay`.

Only the admin moves things between accounts:

| Method | Path | |
|---|---|---|
| `PUT` | `/admin/keys/{id}/account` | `{"account_id": "alice"}` puts a key in an account. The workers that joined with the key follow it. One that names no account is refused. |
| `POST` | `/admin/fleet/transfer` | `{"from_account_id": "a", "to_account_id": "b"}` moves an account's virtual models, cloud keys, limits, machines and history to another. |
| `GET` | `/admin/accounts` | Every account, with its keys and how many virtual models it has. |
| `GET` | `/admin/workers` | Every connected worker with the account it serves. `?account_id=<id>` lists one account's. |
| `GET` | `/admin/stats` | Waiting requests and connected workers. `?account_id=<id>` counts one account's. |

A transfer joins what moves to what is there. Where both accounts have a
model of the same name, the one saved most recently is kept. The receiving
account keeps its own cloud keys and its own limits. Machines keep running
and serve the account they moved to. A transfer is refused (`409`) while
machines are alive that were rented with a cloud key the receiving account
would not keep, because only that key can end them.

An account outlives its keys. When the last key of an account is revoked,
nothing can ask for its models any more, so renting is turned off for it and
its machines are ended; what it registered is kept, and renting stays off
until `enabled` is set again. Revoking keys never turns off the relay's own
account, which always has its admin token.

Cloud keys are never returned by any endpoint. Listings show the last four
characters.

### Upgrading from 0.1.14 or earlier

Those releases had a shared scope that answered every API key, and gave each
API key a scope of its own. Both are gone. The upgrade moves nothing from one
owner to another, so nothing becomes visible to anyone who could not see it
before. Some things that every key reached are no longer reached by a key
until you say which account the key is in.

- **Each API key that existed is the one key of an account of its own**,
  named by the key's ID. It reaches exactly what it registered (virtual
  models, cloud keys, limits, routing settings) and the workers that joined
  with it, as before. `GET /admin/keys` shows each key's `account_id`.
- **The shared scope is now the relay's own account, `relay`.** The admin
  token, the worker secret and requests with no API key reach it. No API key
  is in it after the upgrade.
- **A worker that joined with the relay's worker secret** used to serve
  every key. It now serves the `relay` account only. A virtual model
  registered with the admin token or in the relay's dashboard likewise
  answers the `relay` account only. On a relay that runs without API keys
  nothing changes. On one that requires API keys, **requests stop reaching
  those workers and models until you put the keys in the `relay` account**:

  ```bash
  curl -X PUT $RELAY/admin/keys/$KEY_ID/account -H "$AUTH" \
    -H 'Content-Type: application/json' -d '{"account_id": "relay"}'
  ```

  What the key had registered alone comes with it. The relay says so in its
  log at start while it requires API keys, has a worker secret and has no
  key in `relay`.
- **To keep people apart instead**, leave their keys as they are, or put the
  keys of one person or team in one account with the same call and another
  ID. Each account's machines then join with one of its keys as their worker
  secret.
- **New keys name their account.** `POST /admin/keys` with only a `name` is
  refused; add `"account_id"`. The relay's dashboard makes its keys in
  `relay`.
- **Revoking the last key of an account** turns renting off for it and keeps
  what it registered, where before revoking a key deleted its virtual
  models.
- **A key imported with `MODELRELAY_BOOTSTRAP_API_KEY`** goes in the account
  named by `MODELRELAY_BOOTSTRAP_API_KEY_ACCOUNT`, or with none named in an
  account of its own. One that is already in the database stays in the
  account it is in.
- **The hosted service** puts each user's keys in the user's account as it
  starts, bringing what each key held. Start it together with the relay.
- In API answers `owner_scope` is now `account_id` and is always present,
  and the admin's `?owner_key_id=` is `?account_id=`. The old parameter name
  still works.

## API

Paths are given for `/v1`. The same paths exist under `/admin` for the admin
token.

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

In the self-hosted dashboard it talks to the relay with the admin token from
Queue & Settings. In the hosted dashboard it is shown to administrators.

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
  for the length of the pause, so requests are refused instead of queued. The
  host that failed is avoided for an hour.
- **A fault in the model's settings stops the renting.** When the model
  server exits, the relay reads the end of its log. A repository that needs
  `--trust-remote-code`, a gated or missing Hugging Face repository, a model
  or a context too large for the GPU's memory, and a full disk are
  recognised: the model
  is `blocked` with what to change, and nothing more is rented for it until
  it is saved again, because another machine would fail the same way. Any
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
| Vast.ai | A marketplace of hosts of varying quality. Disk is priced separately and is included in the hourly price shown. |
| Lium | Ends every rental after 24 hours at most. A model kept warm is replaced then. Ends a rental that is slow to pull its image: hosts downloading at about 330 Mbps were ended six minutes into pulling the vLLM image, so hosts under 800 Mbps are not rented. |
| SaladCloud | Needs an organization and a project along with the key. Rents one GPU per instance, on machines that can be reclaimed at any time. |
| Clore.ai | Charges a fixed fee of about $0.10 per rental on top of the hourly price, and ends every rental after 24 hours at most. |

## Limits

- **One relay process per state store.** The loop has no leader election. Two
  relays pointed at the same database or file would each rent.
- **The model must be named exactly.** A request starts a virtual model only
  when its `model` field is that model's ID. Aliases and pooled names route
  among workers that are already connected.
- **Linux x86-64 machines only**, which is what the supported clouds rent.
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
