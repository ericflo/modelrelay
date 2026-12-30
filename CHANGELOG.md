# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- The agentic orchestrator now runs on client demand, fleet decisions and manual triggers. The relay signals idle deadlines, warm capacity shortfalls and recovery opportunities even when no new requests arrive. The periodic and startup turns and polling controls have been removed.

### Added

- Virtual models can serve native `.ninfer` files with NInfer-all. The Muse Glimmer 1.5 preset builds a verified pack from Unsloth UD-IQ4_XS with vision and DFlash2 for four concurrent requests on one RTX 4090.
- Virtual models can now use Basalt for native `.basalt` packs on RTX Blackwell GPUs and NVIDIA TensorRT-LLM for supported model repositories and directories. Both are available in the dashboard and fleet API.

### Fixed

- Automatic session compaction now preserves recent fleet decisions locally so a truncated model summary cannot block orchestration. Previously stuck sessions recover on reopen. Explicitly focused summaries use a context-scaled output budget with local fallback.

- The hosted orchestrator now allows time for its own virtual model to start before timing out. Boot reports show progress for single-file downloads, and a stalled connection triggers a bounded retry from the last saved byte when the source supports resuming.

## [0.1.20] — 2026-12-11

### Changed

- The dashboard is rebuilt. Each section is a page with an address of its own that a reload keeps: Overview, Models, Machines, Spend, API Keys, GPU Clouds, Settings and, for an administrator, Accounts. A sidebar leads between them on a desktop, a rail of icons on a tablet and a tab bar on a phone, and every page is laid out for all three.

- Models on your own machines and virtual models are in one list on the Models page, each with its status, its machines and its routing. The routing policy and groups are on the same page.

- Spend is a page of its own: what is rented now, today against the daily budget, the last 7 and 30 days, each day in a chart or a table, the cost by cloud and by model, and the limits. An account that has never rented is told what renting is, not that it spent $0.00.

- The virtual model form starts with the ID, the runtime, the source, the machine to rent and scaling. CPU, memory, disk, GPU models, clouds, concurrency, server options, the image and the context length are in sections that open.

- A form says which field it refused, marks the field and puts the keyboard in it. Saving, deleting and copying each say what they did.

- A new account sees the steps to its first request, not panels with nothing in them.

- When the relay cannot be reached, the dashboard says so and keeps trying. It used to show an account with no machines and no models. The check on Connect a machine says the same. `/dashboard/workers` and `/dashboard/stats` answer 502 in that case, where they answered 200 with an empty list.

- The public site says what the relay does now. The front page, Connect a machine, Call your models, Downloads and the docs are rewritten in plain words. The docs have a Virtual models page, and the API reference lists the routing and virtual-model endpoints.

- On a touch screen, buttons, switches and menu items are larger.

### Fixed

- Machines and models keep one order from one load to the next.

- No page of the dashboard or the site scrolls sideways at any width from 320px up, and no dialog is wider than a small phone.

- Menus and dialogs work from the keyboard, and closing one returns the keyboard to where it was, also after the list behind it has been redrawn.

- Text on the public site meets WCAG AA contrast in both themes. Each docs page has a description of its own for a search result or a link preview, headings no longer skip a level, and every input has a name.

### Added

- `scripts/ux` has a local stack for working on the dashboard and the site, and the browser checks used for this release: behaviour, sideways scroll, dialogs, contrast and page structure.

## [0.1.19] — 2026-12-10

### Changed

- For vLLM and SGLang, Vast, Clore and Lium can use reported download speed to break a tie between untried hosts at the same price. Compatible 16 GB RTX 2000 Ada cards can compete for ordinary cold launches.

- SaladCloud uses measured availability response times to decide when to check GPU classes individually. A positive group count guides the search for the cheapest available class, and equal-price classes can compete on observed startup times.

- Downloads from HTTP model mirrors skip redundant TensorFlow and Flax exports when the complete native weight shard set is present.

- A failed Vast machine no longer sidelines listings that only identify the same seller. Host startup estimates also follow the GPU, VRAM and service tier of the current listing when a machine is relisted.

- A queued cold start now counts a rental that failed before serving as a missed deadline. This helps the fleet choose a more reliable machine at the same hourly rate and entry fee. Early cancellations and relay timeouts still count as uncertain outcomes.

- Cold placement recognizes a change in host or GPU startup speed, paid startup time or reliability after five comparable outcomes in the last day. Recovered low-cost machines can displace a pricier rental. Stable and infrequently rented machines keep up to a week of history.

- Cold placement compares startup times from rentals with the same image and requested resources. Changing host RAM, for example, lets the fleet learn which affordable GPU now serves faster without carrying over a price premium earned on the old configuration.

- A cold start and overlapping offer previews on the same RunPod account can share a live GPU catalog request for the same tier and hardware requirements. Each caller still compares prices and applies its own model constraints.

- After a provider reports an offer taken, a cold start can recheck the marketplaces, including one that returned a partial catalog. With costlier fallbacks available, fresh offers can compete up to the lowest remaining hourly rate and one-time fee. If the last offer sells out, its quote sets both limits.

- A pending SaladCloud rental can use confirmed stock while a more expensive class is slow to answer. Cheaper and equally priced classes get the full lookup deadline, and offer previews continue collecting higher-priced alternatives.

- Overlapping SaladCloud offer previews and cold starts share in-flight stock checks for identical GPU classes, CPU, RAM and disk on the same account. Each search still compares its own live prices and eligible machines.

- RunPod checks both Community and Secure stock for the GPU count, host CPU and memory that a cold start will actually request. RunPod and Vast apply a learned minimum CUDA version only to the model configuration that failed on the older driver.

- Vast.ai offer searches can recover machines hidden behind lower-priced listings for incompatible GPUs. The fleet learns the catalog's GPU names from searches and reapplies each model's own constraints before requesting the next set of live quotes.

- For a queued cold start, the fleet can select an equally priced machine whose recent boots of the model routinely finished within the caller's remaining wait. A boot stopped when demand expired contributes the time already spent waiting.

- Cold placement can use two recent starts on a relisted physical host to break ties within the same provider, GPU, service tier and price for vLLM and SGLang.

- When a virtual model needs a backup rental, the fleet compares equally priced hosts using recent races against a similar stalled primary. It learns from early primary recoveries and rotates eligible backups across providers.

### Fixed

- Vast.ai can find affordable hosts beyond a full page of ineligible or duplicate listings. The fleet accounts for recent failures before refining the search and checks the current quote when a listing reappears.

- SaladCloud checks stock for the classes a request can rent. A class on cooldown, or the class already running a stalled primary, no longer hides an affordable alternative beyond the first six catalog entries.

- RunPod keeps eligible quotes from Community or Secure when the other catalog fails or times out. A model that cannot use the available tier can see the failed lookup without putting RunPod on cooldown for other models.

- A failed RunPod or Salad boot only sets the GPU class aside for comparable requests from that model and account. A cold vLLM start can still use a class where SGLang failed, and RunPod can retry the affordable class after the model learns it needs a newer driver.

- If SaladCloud reports its six cheapest eligible GPU classes are sold out, cold placement searches the remaining classes under the price cap. It checks stock for each class it quotes and can skip an entire price range with one availability request.

- Cancelled Clore offer previews release their place in the rate limiter. Overlapping previews and cold starts on the same account share one in-flight marketplace read and apply their own GPU requirements to the response.

- A failed four-GPU RunPod rental no longer hides the same GPU type from a one-GPU request or another account. A vanished Vast listing no longer hides a fresh offer on the same machine. Offer previews also honor the account's recent capacity rejections.

- A cold request can wait within its existing timeout when another on-demand model holds the account's last rental slot. The dashboard shows this wait and labels an earlier launch failure while a replacement starts.

## [0.1.18] — 2026-12-10

### Added

- Cold streaming requests log admission-to-first-output time, queue time, and the time from dispatch to generated output. The managed instance ID connects the observation to that rental's history.

- `/v1/models` says whether a virtual model has a machine up. Each virtual model's entry has `virtual_model.state`: `ready` when a worker serves it and a request is answered at once, `starting` when a machine is rented or booting, `cold` when a request would start one, and `blocked`, with `virtual_model.reason`, when a request would be refused. The list has always shown a virtual model whether or not anything ran for it, so a client had no way to tell a warm model from a cold one short of asking for it, and one that took "listed" to mean "running" showed every cold model as warm.
- A virtual model can say what the model list is to say of it. `metadata` on a model takes any fields, as a JSON object, and each is put in the model's entry in `/v1/models` as given, over the same field from anywhere else: `"reasoning": true`, `"input_modalities": ["text", "image"]`, a `max_output_tokens`. It is for what a server does not say of itself and a client such as Pi needs to know before it sends anything. Changing it restarts nothing. The dashboard's model form has it under Advanced, as "Model list fields".

### Changed

- Stock vLLM and SGLang launches skip standard TensorFlow and Flax weight files when a listed HTTP checkpoint contains a standalone safetensors or PyTorch export.
- Listed HTTP checkpoints start weight and tokenizer downloads ahead of metadata when there are more files than transfer slots.
- A machine now sends its provider rental ID when it fetches its launch script, saving a relay round trip before model loading on a normal cold start.
- Stock vLLM and SGLang launches can skip DeepSpeed ZeRO optimizer partitions when an HTTP checkpoint directory already contains a standalone safetensors export.
- Pinned Hugging Face models on the default SGLang image skip full-repository downloads when using common serving options, including the dashboard's tool parser and GPU memory settings.
- Interrupted HTTP checkpoint downloads can resume immediately from the bytes already written. A worker can finish across repeated disconnects without downloading the same prefix again.
- Cold starts from an HTTP checkpoint directory can read up to six HTML indexes at once. This shortens the wait before weights begin downloading for checkpoints with several component directories.
- vLLM and SGLang cold starts can reuse content-addressed files already on the same cache volume. The Hub client still resolves the requested revision and downloads changed or missing shards.
- Checkpoint downloads reuse the directory index from a redirect when its URL and query match, skip hidden HTML subdirectories, and follow repeated links to a subdirectory once per page. The worker answers its bootstrap version check before starting its async runtime.
- A newly registered worker can receive its first small queued request in the same socket write as its registration acknowledgment. For llama.cpp and vLLM, a GGUF file pinned to a full Hugging Face commit can start directly from an existing Hub snapshot, saving the download and a second copy of the weights.
- An idle fleet searches immediately when demand arrives. RunPod reads its two catalogs concurrently. Salad checks availability for up to three GPU classes at once and applies the model's GPU constraints before choosing which classes to check.
- A new virtual model can use recent time to first contact from other models in the same account that requested the same runtime, container image, GPU count, CPU, RAM, and disk. This helps it select a faster host at the same hourly rate and one-time fee before it has its own startup history.
- Virtual-model placement starts at the quoted first-hour cost across providers and service tiers. It learns host and card startup times separately for each model configuration, includes time lost to failed boots, and samples affordable alternatives on requested launches. A higher rate can earn regular placements when measured startup savings cover the projected serving bill. Backup races include the full one-time fee in their short-run quote.
- Checkpoint downloads refill free transfer slots immediately, fetch optional tokenizer files concurrently, and recognise common compressed tar archives from a short prefix. Pinned repositories on the default SGLang runtime use its native revision loader. The worker CLI queries the backend once at registration.

- A virtual model that is changed while it serves is no longer taken down for the length of a cold start. Changing anything a machine is started with (the source, the server options, the context length, the concurrency) used to end the serving machine at once and start another from nothing. Now the serving machine serves on as it was; at the next request its replacement is rented beside it, and when that one serves, the old one finishes its requests and is ended. A change no machine can start with leaves the old machine serving, where it used to leave the model with nothing. Both machines are paid for during the change-over and count against the account's limits; where those leave no room for a second machine like it, the old one is ended first, as before. The instance list marks a machine that serves the model as it was `outdated`, and the dashboard says so beside it. To stop serving the model as it was at once, disable the model and enable it again.
- A host that starts a virtual model's machine badly is remembered, for longer each time. It is not rented again for an hour after a failed start, six hours after a second in a row, a day after a third and three days after any more, counted over a week and until a machine on it serves again. A machine let go before it ever called home, ten minutes or more after it was rented, counts the same: its host was too slow to pull the image. This is read from the relay's stored history of machines, so a restart no longer forgets it, and the cheapest host listed is no longer rented again and again while it keeps failing. The history shows each as `host_set_aside`, and the offers preview leaves such hosts out.
- A machine that is starting is seen through. When whoever asked gave up and nobody asked again within the idle timeout, the machine was ended while it was still starting, and the next request started another from nothing. A model with nothing serving now keeps the machine it is furthest along with until that one serves, and a machine has its idle timeout from when it began to serve.
- A slow start gets a second machine. When a virtual model's machine has not called home seven minutes after it was rented, while a request waits and nothing serves, a second is rented beside it: never on the same host, and on another cloud when one has a machine for no more than half again the price. Whichever serves first is kept and the other is ended at once. Two is the most, and both count against the account's instance and spending limits. `scaling.hedge_after_secs` sets the wait, and `0` never rents a second; the dashboard's model form has it as "Second machine after (s)".
- A machine is checked against its listing before anything is downloaded to it. One with fewer GPUs than it was rented for, or with a tenth or more less GPU memory than the model asks for, is ended as its host's failure and replaced on another host. The model server used to find the shortfall only after the weights were down, and the model was then blocked as too large for the GPU.

### Fixed

- A worker that takes any model (`*`) no longer has a virtual model's requests. The relay handed a request for a virtual model to any worker of the account that advertised `*`, so the model's own machine was never started: the request failed, or was answered by whatever that worker's server made of the name. A worker advertises `*` and nothing else when it is older than 0.1.8, and for about a minute after it connects while its server cannot be reached. A worker now has a virtual model only by listing it, by name among its models or in its server's own model list. It takes every other name as before.
- A virtual model is not rented a machine whose NVIDIA driver its server has found too old. On a host whose driver stops at CUDA 12.6, a vLLM built with a later CUDA exited with `The NVIDIA driver on your system is too old (found version 12060)` ten minutes into the rental, once the image was pulled and the model downloaded; an hour later the same host, which may be the cheapest listed, could be rented again. The relay now reads the driver the server names, says so in the machine's end reason, and from then on asks Vast.ai, which lists the driver of every host, only for machines with a driver for the next major CUDA version or later. This holds for that model alone. It is read from the stored history of the model's machines, so it holds across a restart, and a model whose machine failed this way before this change is covered from the start. No other cloud is asked for a driver; there the host is set aside as any that starts badly.
- `/v1/models` says how long a context a virtual model takes, with a machine up or without. A virtual model with no machine was listed by its name and nothing else, so a client reading the list had no context length to go by and used its own default: every virtual model showed as 128k in a client that assumes 131,072, whether it was configured for 32,768 or 393,216. A model is now listed with the context length it is configured with (`context_length`, or the server's own option for it in `args`) from the moment it is registered, and once a machine has served it, with everything its server said of it (`max_model_len`, `owned_by` and the rest), which the relay keeps and goes on listing after the machine has gone. What was kept is dropped when the model's configuration changes. Kept across a restart of the relay.
- A rented machine's worker tells the relay what its server says of the model. It was started with the model's name alone, and a worker given a name never asks its server for its model list, so the relay learned a warm model's context length only when a client happened to ask for the list while the machine was up and had a free slot. The worker now reads the server's list when it joins and every thirty seconds after.
- Quadro RTX cards are left out under the name Vast.ai gives them. A "Q RTX 8000" was rented as a 48 GB card like any other; it is of the RTX 20 series' generation, and a model quantized for newer cards downloaded for seventeen minutes and then would not load on it. Naming it in `gpu_models` still rents it.
- A model whose source is a directory at a URL downloads six of its files at a time, where it took them one after another. A host gives one connection only so much, and the weights are most of what a cold start waits for: 19.5 GB in six parts took more than fifteen minutes of a twenty-three minute start.
- A machine whose image has no `curl` no longer sits for fifteen minutes when the first attempt to install it fails, as it does when the container's network is not up yet. The install is tried again every fifteen seconds until it works.
- A relay that is told to stop is gone within seconds. It used to wait, with no limit, for every open request to finish, and a request waiting in a queue for a virtual model that was still starting could hold it for minutes. Where the new relay only starts once the old one has gone, as with one replica in Kubernetes or a restarted service, nobody was served for that long. On `SIGTERM` the relay now answers every queued request `503` with `Retry-After: 10` and `The relay is restarting, retry shortly`, answers new requests and workers that ask to join the same way, gives its workers 15 seconds to finish what they have, and exits no more than 5 seconds after that whatever is still connected.

## [0.1.17] — 2026-12-09

### Fixed

- A virtual model is no longer given an ARM machine. Vast.ai lists some, the GB10 among them, often as the cheapest machine with a lot of memory. An image built for both CPUs started there, found no worker binary it could run, and the machine ended as failed with `could not get a modelrelay-worker binary that runs in this image`; the next attempt could rent the same kind again. The relay now asks Vast.ai for x86-64 machines only and drops any other listing, and a machine with another CPU says so: `this machine's CPU is aarch64, and the fleet's worker runs on x86-64 only`

## [0.1.16] — 2026-12-09

### Changed

- **Breaking.** A relay you run yourself works the way the hosted one does. It is two programs and Postgres: the relay and the dashboard site, started together with `docker compose up -d`. People make an account on the dashboard, sign in, and get API keys there. Any number of accounts work side by side, each with its own keys, workers, models, routing settings and virtual models, and none sees another's
- **Breaking.** The first account made on a new dashboard is its administrator. After that registration is closed until an administrator opens it or makes accounts for people on the dashboard's Accounts tab. Accounts differ only in being an administrator or not: an administrator decides who else has an account, and everything else on the dashboard is the same for every account
- **Breaking.** A worker joins with an API key of the account it serves: `--api-key`, `MODELRELAY_API_KEY`, or `api_key` in `worker.toml`. There is no worker secret. A relay no longer reads `--worker-secret` or `WORKER_SECRET`, and refuses a worker that presents anything but a key it knows
- **Breaking.** Every request needs an API key, and is answered `401` without one. `--require-api-keys` and `MODELRELAY_REQUIRE_API_KEYS` are gone, since there is no other way to run. A client's `Authorization` and `x-api-key` headers are never passed on to a worker or its backend
- **Breaking.** There is no account named `relay` that acts for the relay itself, and no admin token for a person to use. `/admin/*` answers only to the secret the relay shares with the dashboard (`--internal-secret`, `MODELRELAY_INTERNAL_SECRET`), acts for no account, and refuses a per-account call that does not name the account with `?account_id=` (`400`, `account_required`). `/v1/routing`, `/v1/virtual-models` and `/v1/fleet/*` answer only to API keys
- **Breaking.** An account that has saved no routing settings gets the built-in defaults. Nothing is inherited from another account
- Every account makes as many API keys as it wants on the dashboard and revokes any of them, where before only an administrator could. Where subscriptions are sold an account may while its subscription is active, and ending the subscription revokes all of its keys
- Every account sees the same dashboard: its connected machines with live load, queue depth by model, routing, virtual models and quick connect. An Account tab changes the account's own password
- The dashboard's settings for reaching the relay are `MODELRELAY_RELAY_URL` and `MODELRELAY_INTERNAL_SECRET`. The names they had, `MODELRELAY_ADMIN_URL` and `MODELRELAY_ADMIN_TOKEN`, are still read by the dashboard and the relay
- Without `STRIPE_SECRET_KEY` the dashboard charges nothing and every account may use the relay. Where such a site also has an address of its own (`PUBLIC_SITE_URL`), `/` and `/pricing` lead to the dashboard; the hosted site keeps both pages
- The dashboard marks its sign-in cookie `Secure` only when `PUBLIC_SITE_URL` is an `https://` address, so signing in works over plain HTTP on a private network
- The relay's `/health` no longer lists workers
- **Breaking.** Routing statistics are an account's own. `/v1/routing/stats`, and the `telemetry` in `/v1/routing` that the dashboard draws its routing figures from, count what the asking account's requests did, where they counted every account's together. `/admin/routing/stats` names the account with `?account_id=` like the other per-account calls
- Revoking an API key disconnects the workers that joined with it. They were left connected until they next reconnected
- A dashboard at its own address names its own relay and its own address on every page. The documentation pages and the footer named the hosted ones, so that someone following them sent their requests, and their API key, to `api.modelrelay.io`
- The desktop app asks for an API key where it asked for a worker secret

### Added

- `/signup` on the dashboard, open while nobody has an account and whenever an administrator has opened registration
- The dashboard's Accounts tab, for administrators: open or close registration, make an account with a first password, make an account an administrator or stop it being one (one always remains), give an account a new password, and remove an account. Removing one revokes every API key it has on the relay, so its workers are disconnected and nothing is rented for it, and nobody can sign in to it again. Where subscriptions are sold, an account with an active one is not removed until the subscription is cancelled
- `POST /admin/accounts/transfer` hands everything one account holds to another: API keys and the workers that joined with them, routing settings, virtual models, cloud keys, limits and rented instances. `GET /admin/keys?account_id=` lists one account's keys
- `docker-compose.yml` runs Postgres, the relay (port 8080) and the dashboard (port 8081), with a worker under the `worker` profile. The dashboard is published as the image `ghcr.io/ericflo/modelrelay/modelrelay-dashboard`
- `GET /v1/routing/stats` is listed in the API reference, now that what it counts is the asking account's own

### Removed

- The self-hosted admin page and its `modelrelay-web` program, where an operator pasted the relay's admin token into the browser. The dashboard is the one interface
- `--bootstrap-api-key`, `MODELRELAY_BOOTSTRAP_API_KEY` and `MODELRELAY_BOOTSTRAP_API_KEY_ACCOUNT`. Keys are made on the dashboard
- Cross-origin access to `/admin/*`

### Upgrading a relay you run yourself

- Start the new stack with the relay on its existing data, then make the first account on the dashboard. A relay that kept its data in a Postgres of its own goes on using it: set `RELAY_DATABASE_URL` in `.env`. A relay that was started from the old `docker-compose.yml` kept everything in memory and has nothing to bring
- The first account takes over what the relay kept before it had accounts: the API keys made on the old admin page, routing settings, virtual models, cloud keys and limits. Those keys keep working. They are listed on the API Keys tab without their secret, and can be revoked there
- That includes keys from 0.1.14 and earlier, which 0.1.15 kept each in an account of its own, apart from every other key. They are all in the first account now, and reach one another's workers. Revoke the ones that should not
- An account given a name of your own on 0.1.15 (`POST /admin/keys` with an `account_id`) is not taken over. Its keys keep working and show on no dashboard. To hand it to a dashboard account, make that account, copy its ID from the Accounts tab, and ask the relay: `POST /admin/accounts/transfer` with `{"from_account_id": "the-name", "to_account_id": "the-id"}` and the internal secret as the bearer token
- Give each worker an API key in place of the worker secret. A worker from 0.1.15 or earlier can stay as it is installed if the key is put where the worker secret was: the relay still reads a key from the old header, and the worker still reads `--worker-secret`, `WORKER_SECRET` and `worker_secret` as the key
- Give a key to every client that sent none
- At start the relay says which of the settings it no longer reads are still set

## [0.1.15] — 2026-12-09

### Changed

- **Breaking.** Everything a relay holds belongs to exactly one account, and nothing is shared between accounts. A request reaches the workers, the models they serve, the virtual models, the cloud keys and the routing groups of its own account and of no other. There is no shared scope, and an API key is no longer a scope by itself: keys of one account see the same things. See [Accounts](docs/virtual-models.md#accounts), which has a section on upgrading
- **Breaking.** Every API key is in an account that was named for it. `POST /admin/keys` needs an `account_id` and refuses a request without one (`400`, `account_required`); nothing puts a key in an account by default. Scripts that create keys have to add it
- Every relay has one account of its own, named `relay`. Its admin token and its worker secret act for it, and so does a request with no API key on a relay that asks for none, so a relay run for one person without API keys works as before with nothing to set up. An API key is in it only when it is made or put there by name
- **Breaking.** A worker serves the account of the secret it joined with and no other. One that joins with the relay's worker secret serves the `relay` account, where before it served every API key. One that joins with an API key serves that key's account. **On a relay that requires API keys, requests stop reaching workers that joined with `WORKER_SECRET` until the keys are put in the `relay` account** with `PUT /admin/keys/{id}/account`; the relay says so in its log at start
- **Breaking.** A virtual model registered with the admin token answers the `relay` account, where before it answered every API key. `POST /admin/fleet/transfer` moves an account's virtual models, cloud keys, limits and machines to another
- **Breaking.** Model groups and per-model routing overrides apply to the account that saved them. An account that has saved no routing settings still starts from the relay's default policy
- Upgrading moves nothing between owners. Each API key that existed becomes the one key of an account named by the key's ID, and reaches what it registered and the workers that joined with it, as before
- The hosted dashboard shows the Virtual Models tab to every signed-in user with an API key, for that user's own account. Each user is one account on the relay: every key a user creates is made in it, and keys made before this release are put there when the service starts, with what each held. Routing settings are kept per account, not per key. An administrator signed in to the hosted dashboard sees their own account like any other user: its machines, routing and virtual models
- The relay's own dashboard makes its API keys in the `relay` account and shows each key's account
- In API answers `owner_scope` is now `account_id`, and every answer has it, with `relay` for the relay's own account. The admin's `?owner_key_id=` is now `?account_id=`; the old name still works
- When the last API key of an account is revoked, renting is turned off for the account and what it registered is kept, where before revoking a key deleted its virtual models
- On a relay that does not require API keys, a request that presents an API key is made for that key's account

### Added

- `PUT /admin/keys/{id}/account` puts an existing key in an account, bringing along what the key held alone; the workers that joined with the key follow it. `GET /admin/accounts` lists the accounts with their keys
- `GET /admin/workers` reports the account each worker serves, and with `?account_id=` lists one account's. `GET /admin/stats?account_id=` counts one account's waiting requests and workers
- `--bootstrap-api-key-account` (`MODELRELAY_BOOTSTRAP_API_KEY_ACCOUNT`) names the account a key imported with `MODELRELAY_BOOTSTRAP_API_KEY` goes in

### Removed

- The shared scope, and `?scope=all` in the dashboard's Virtual Models panel, which shows one account

## [0.1.14] — 2026-12-09

### Added

- Any option a virtual model's server takes can be set. `args` accepts one string typed as on a command line as well as a list of words, so a command pasted from a model card works as it is; `files` carries text files (a chat template, a tool-parser plugin, a configuration file) written to `/tmp/mr-files/` on the machine before the server starts; and every model shows the command it runs (`command` in the API, *Server command* in the dashboard). The dashboard's model form has a *Server options* section for arguments, environment and files, with a link to each server's own option reference
- A virtual model's source can be the URL of a directory of model files, such as the checkpoint a training run wrote, where before a URL had to be one file or an archive. The rented machine reads the directory from a web server's index page, a NeuralColumn site's file index or an S3-style bucket listing and downloads what is under it, skipping the optimizer state a training run leaves beside its weights. On a host that lists nothing it fetches a Hugging Face-layout model's files by name. A query string on the URL goes on every request

### Changed

- A source with no model behind it (nothing at the URL, a directory of several checkpoints, a directory with no weights) blocks the model with the reason until it is saved again, instead of renting another machine after each pause
- An option set in `args` that the relay also sets (the port, the served name, the context length, the GPU count) is left out of the relay's part of the command instead of being given twice. A model whose arguments move the port or rename the served model is saved with a warning
- A model whose server refuses its arguments is `blocked` with the server's own message until it is saved again, instead of renting another machine after each pause
- Arguments may contain line breaks
- A registration the API cannot read is answered with what is wrong with it as a JSON error (`400`) on `POST` as well as `PUT`

## [0.1.13] — 2026-12-09

### Fixed

- A virtual model whose server exits at start-up is no longer reported only as "the model server exited before it was ready". The relay reads the end of the server's log: a repository that needs `--trust-remote-code`, a gated or missing Hugging Face repository, a model too large for the GPU, and a full disk are named with what to change, and any other exit quotes the exception that caused it, for which the relay now keeps the last 16,000 characters of an instance's log instead of 4,000
- Lium hosts with a download speed under 800 Mbps are no longer rented. Lium ends a rental (`CREATION_FAILED`) that is slow to pull its image: hosts at about 330 Mbps were ended six minutes into pulling the vLLM image
- vLLM models with no context length set start on GPUs that cannot hold the model's whole context. With its default image, vLLM is passed `--max-model-len auto` and serves the longest context that fits, where before it refused to start. When a set context length or a pinned image still does not fit, the reason says how many tokens would

### Changed

- A virtual model that failed because of its own settings is `blocked` and rents nothing more until it is saved again, instead of renting another machine after each pause
- A cloud on which two rentals in a row ended before the machine started is tried last for that model for 30 minutes (`cloud_set_aside` event)
- When a cloud stops a rental that was still being set up, the reason includes the step the cloud last reported, and Lium rentals show their image pull progress

## [0.1.12] — 2026-12-09

### Fixed

- Vast.ai rentals are listed through `/api/v1/instances/`, a page at a time. Vast retired the listing endpoint used before, which left the fleet unable to see the machines it had on a Vast.ai account

### Changed

- The fleet rents nothing on a cloud account whose listing of rentals is failing, and uses the other clouds instead

## [0.1.11] — 2026-12-09

### Added

- **Virtual models:** a model ID can be registered with no machine behind it. The first request for it rents a GPU from a configured cloud (RunPod, Vast.ai, Lium, SaladCloud, Clore.ai), boots vLLM, SGLang, llama.cpp or a pasted Dockerfile there, and attaches a managed `modelrelay-worker` that serves only that model; the machine is given back after an idle timeout. New `modelrelay-fleet` crate (pure planner, observe/decide/act loop, write-through state in Postgres or a JSON file, cloud keys sealed with `--secrets-key`), per-scope spending limits with an off switch, and per-instance join tokens. See `docs/virtual-models.md`
- **Virtual model API:** `/v1/virtual-models`, `/v1/fleet/{credentials,settings,instances,events,spend,offers}` for an API key acting on its own scope, and the same paths under `/admin` for the admin token. These endpoints always require a credential
- **Virtual Models dashboard tab:** register and edit models with a machine preview, store and verify GPU cloud keys, set spending limits, and see rented machines with their boot logs, launch history, and spend by day, cloud and model. In the hosted dashboard it is shown to administrators through a CSRF-protected proxy
- **Static worker release asset:** `modelrelay-worker-linux-amd64-musl`, which runs in any container image regardless of its libc; rented machines prefer it
- `modelrelay-server` flags `--public-url`, `--fleet-state`, `--secrets-key`, `--fleet-worker-url`, `--fleet-worker-binary`, and a `fleet_demo` example that runs the whole feature against a pretend cloud

### Changed

- Requests for a virtual model that is cold wait for the model's own cold-start timeout rather than the provider queue timeout, are refused at once with `503 virtual_model_unavailable` when the model cannot start, and metadata probes (`/props`, `/api/show`, `/api/v1/models`, `/api/v0/models`) never start a machine
- Revoking an API key also removes its virtual models, ends their machines, and deletes its stored GPU cloud keys
- Public CORS now allows `DELETE`, for `/v1/virtual-models` and `/v1/fleet`

## Desktop [0.1.10] — 2026-12-02

### Fixed

- Includes all `modelrelay-worker` 0.1.10 WebSocket payload size fixes: raised default WebSocket frame/message limits from 16 MiB to 129 MiB (`connect_async_with_config`), advertised `max_ws_message_bytes` during registration, guarded oversized outbound unary responses with `response_too_large` errors without disconnecting, split oversized SSE chunks safely across UTF-8 boundaries, scaled large-frame write timeouts, and closed with RFC 6455 code `1009` on frame overflow (#345)

### Changed

- Bumped desktop package metadata and `tauri.conf.json` to `0.1.10` for the coordinated `desktop-v0.1.10` release

## [0.1.10] — 2026-12-02

### Added

- **Configurable large-payload WebSocket transport (#345):** raised default WebSocket frame and message limits on both `modelrelay-server` and `modelrelay-worker` to 129 MiB (`2 * MAX_BODY_MB + 1` MiB) to carry up to 64 MiB HTTP request bodies plus JSON envelope/string-escaping overhead; added `--max-ws-message-mb` / `MAX_WS_MESSAGE_MB` on server and `--max-body-mb` / `--max-ws-message-mb` (CLI, env, and TOML) on worker, backward-compatible `max_ws_message_bytes` capability negotiation in `RegisterMessage` / `RegisterAck`, and `client_max_body_size 64m` in nginx examples
- **Control Plane dashboard & landing page:** redesigned the dashboard into a tabbed Control Plane workspace with hardware cards and live diagnostics, served brand icon/favicons from `modelrelay-web`, added a click-to-play explainer video to the landing page, and pointed `/signup` and `/login` footers to `/pricing`

### Fixed

- **16 MiB WebSocket crash loop & final HTTP 413 handling (#345):** returned structured final HTTP `413 Payload Too Large` JSON responses with the applicable limit when requests exceed HTTP body, server WebSocket envelope, or connected worker limits (including legacy v0.1.9 workers conservatively capped at 16 MiB) for both unary and streaming requests without queueing, requeueing, or disconnecting workers; added pre-send dispatch guards, RFC 6455 close-code `1009` isolation, outbound response/chunk guards, scaled large-frame write timeouts, and end-to-end adversarial & contract regression tests
- **Prefix-aware routing & CI reliability:** spread divergent shared-prefix conversations onto idle workers and bumped eviction epoch, updated `docs/architecture.md` and negative-control counts (14), and fixed CI TLC Liveness timeouts by splitting liveness configs and optimizing `DrainAll`

### Changed

- Bumped workspace crate versions to `0.1.10` for this coordinated release cut

## Desktop [0.1.9] — 2026-11-28

### Fixed

- Includes all `modelrelay-worker` 0.1.9 HTTP reliability fixes (disabled stale HTTP/1.1 idle keep-alive socket reuse, added fast pre-response transport retry, stripped `Expect: 100-continue`, bypassed proxies for loopback backends, withdrew advertised models when the local backend becomes unreachable, and surfaced full `Error::source()` chains with large-body size annotations)
- Backported the upstream `glib` variant iterator safety fix for GTK 3 (`crates/upstream/glib`)

### Changed

- Bumped desktop package metadata and `tauri.conf.json` to `0.1.9` for the coordinated `desktop-v0.1.9` release

## [0.1.9] — 2026-11-28

### Added

- **Smart multi-worker routing:** default `prefix_aware` routing with a tenant-isolated bounded LRU prefix trie, explicit session and Responses-API affinity, `spill_on_busy` / `strict_sticky` / calibrated `cost_balanced` spillover modes, `priority_failover`, `least_loaded`, and `round_robin` strategies, exact model groups, unified model pooling with native model ID rewriting, backend cache-hit token verification, PostgreSQL/in-memory persistence, unified cloud & OSS routing endpoints, and a shared dashboard routing UI
- **OAuth 2.0 PKCE & Pi integration:** OAuth 2.0 PKCE provider with zero-paste browser login and browser CORS support, dynamic `/v1/models` metadata passthrough (with `GET /models` fallback, `supported_reasoning_levels`, and `limits`), universal Pi provider (`/pi/modelrelay.ts`) supporting multiple LM Studio workers, `modelrelay.io/AGENTS.md`, and overhauled `/setup` and website UX
- **Expanded verification:** extended `spec/ModelRelay.tla` for single-hop pre-stream `Error` failover (`Failover.cfg` and 14th negative control `UnsafeFailoverAfterChunk.cfg`) and added randomized `proptest` routing invariant coverage (`crates/modelrelay-server/tests/routing_proptest.rs`)

### Fixed

- **Worker 502s & pre-stream failover:** eliminated stale HTTP/1.1 keep-alive socket failures (`pool_max_idle_per_host(0)`), added fast pre-response transport retry, stripped `Expect: 100-continue` on server and worker, bypassed proxies for loopback backends, withdrew advertised models after consecutive unreachable `/v1/models` polls, surfaced full `Error::source()` chains with request body sizes, added transparent single-hop pre-stream `backend_error` failover with work-conserving queue draining, and enforced health-first candidate selection across all routing strategies
- **Discovery, security & dependencies:** allowed internal `/v1/models` metadata probes regardless of worker `endpoint_prefixes`, fast-failed unsupported Pi discovery probes, stripped browser `Origin`/`Referer` and client-hop headers before worker forwarding, upgraded the PostgreSQL session store (`sqlx` `0.9.1`, `tower-sessions` `0.15.0`) removing vulnerable transitive locks, pinned release GitHub Actions to reviewed commit SHAs, and backported the upstream `glib` variant iterator safety fix

### Changed

- Bumped workspace crate versions to `0.1.9` for this coordinated release cut

## Desktop [0.1.8] — 2026-11-26

### Fixed

- Report connected status only after authentication succeeds and `RegisterAck` arrives instead of optimistically marking connected on TCP open
- Surface backend/worker error states reliably in the tray and dashboard, preserve existing settings on partial JSON updates, and harden reconnect/lifecycle handling
- Includes all `modelrelay-worker` 0.1.8 reliability fixes (cancellation `499` acks, split UTF-8 SSE chunk reassembly, isolated per-request backend errors, non-2xx streaming error status propagation, atomic load accounting, and bounded reconnect jitter)

### Changed

- Bumped desktop package metadata and `tauri.conf.json` to `0.1.8` for the coordinated `desktop-v0.1.8` release

## [0.1.8] — 2026-11-26

### Added

- Formal TLA+ verification of the proxy–worker protocol (`spec/ModelRelay.tla`, `scripts/check-model.sh`, `docs/verification.md`) checking 14 safety invariants, 3 temporal liveness properties, and 13 refuted `Unsafe*` negative controls, wired into the `Dockerfile` build gate
- Targeted adversarial reliability test suite (`crates/modelrelay-server/tests/adversarial_reliability.rs`) and `--healthcheck` flag for container health probes

### Fixed

- **Slot leaks & cancellation:** workers acknowledge `Cancel` frames with status `499` and the server arms a grace-period cancel-reap timer so disconnected clients can no longer permanently leak worker concurrency slots
- **Heartbeats & wedged workers:** decoupled application-level JSON `Ping`/`Pong` heartbeat tracking from transport-level WebSocket `Ping` frames and replaced 25ms busy-polling with per-worker `Notify` wakeups
- **Queueing, routing & streaming:** drained compatible queued/requeued requests immediately on worker registration and disconnect, requeued disconnected work under `request.provider` (not `worker.provider`), enforced `ProviderRouting` (`only`/`ignore`/`order`/`sort`/`allow_fallbacks`) on queued and fallback dispatch, terminated mid-stream disconnects cleanly with SSE errors instead of requeueing Franken-streams, preserved non-2xx streaming error HTTP status codes, and reassembled split multi-byte UTF-8 chunks incrementally
- **Isolation, security & lifecycle:** isolated per-request backend failures from sibling requests and WebSocket sessions, verified worker ownership before touching client response channels, removed finished requests before sending `ResponseComplete` for accurate heartbeat load reporting, enforced tenant isolation for API-key workers, added Anthropic `x-api-key` support, stripped client credentials and RFC 9110 hop-by-hop headers, raised request body limit to 64 MiB, wired `SIGTERM` graceful drain, and updated `cookie` (`0.18.3`, `RUSTSEC-2026-0594`) and `url` (`2.5.9`, `RUSTSEC-2026-0592`)

### Changed

- Bumped workspace crate versions to `0.1.8` for this coordinated release cut

## Desktop [0.1.7] — 2026-04-23

### Changed

- Recut the desktop release as `desktop-v0.1.7` from the current `main` commit to supersede the bad `desktop-v0.1.6` publish, whose assets were incorrectly still stamped `0.1.5`
- Bumped desktop package metadata to `0.1.7` so installer filenames, updater metadata, and the GitHub release tag all agree

## [0.1.7] — 2026-04-23

### Changed

- Recut the OSS server/worker release line as `v0.1.7` so the public GitHub release, crates metadata, and desktop version all converge on the same version after the bad April 2026 release sequence
- Bumped workspace crate versions to `0.1.7` for this coordinated release cut

## Desktop [0.1.5] — 2026-04-20

### Fixed

- Authed users no longer see a blank desktop app on second launch: the window now always shows on startup instead of being suppressed whenever `auto_start` was enabled and a worker secret was saved. The onboarding wizard sets `auto_start: true` on finish, which meant every returning user was silently hitting the tray-only code path in v0.1.4 and could not find a way back into the UI
- Closing the main window on macOS now hides it to the tray instead of destroying the window, so re-opening via the Dock or tray restores the same session
- Clicking the Dock icon (or re-launching the app from Finder while a copy is already running) now re-shows and focuses the main window via a new `RunEvent::Reopen` handler, instead of doing nothing

### Changed

- Worker auto-start and window visibility are now decoupled — `auto_start` only controls whether the worker daemon starts automatically on launch; the dashboard window is always visible on startup. Quit remains reachable via the tray menu and Cmd+Q

## Desktop [0.1.4] — 2026-04-18

### Fixed

- Tray icon left-click is no longer a dead no-op on macOS: the tray menu now pops on left-click and a fallback handler shows the main window if the menu fails to open
- Tray icon renders as a real monochrome silhouette in the macOS menu bar instead of a black square — the previous full-color carrier-pigeon `icon.png` was being declared as a template image, which macOS rendered as a solid blob
- First launch now shows the main window so the onboarding wizard is reachable; only returning users with `auto_start` enabled and a saved worker secret get the silent tray-only launch

### Added

- New `crates/modelrelay-desktop/icons/tray-icon.png` and `tray-icon@2x.png` — monochrome black-on-alpha derivatives of the carrier-pigeon mark, sized for the macOS menu bar (22×22 / 44×44)

## Desktop [0.1.3] — 2026-04-18

### Changed

- New brand identity: carrier-pigeon silhouette with a rolled paper scroll, replacing the placeholder connection-node icon
- Regenerated all desktop icon assets (`icon.png`, `icon.ico`, `icon.icns`, `32x32.png`, `128x128.png`, `128x128@2x.png`) with a rounded-square cream background and the pigeon mark in deep slate blue
- Bumped `crates/modelrelay-desktop/Cargo.toml` and `tauri.conf.json` to `0.1.3` to cut the release

## [0.2.7] — 2026-04-09

### Added

- Worker discovers backend models at startup instead of registering literal `*`
- New `/integrate` page with copy-paste setup instructions for coding agents (Pi, Codex CLI, Aider, Continue.dev, Cursor) and SDKs (curl, Python, Node.js, Go)
- Dynamic code snippets that update with user's server URL, API key, and model name

### Fixed

- `/v1/models` no longer returns `*` as a model ID
- Server-side filtering of wildcard entries from models list

## [0.2.6] - 2026-04-09

### Added

- Wildcard model matching: workers with `models=["*"]` now match any requested model instead of requiring exact string equality
- Queue timeout tick loop: `expire_queue_timeouts()` is now driven by a background task every 1s — queued requests actually time out after the configured timeout
- Dashboard UX: show "All models" instead of raw `*` tag for wildcard workers
- Wizard UX: added API key input field on test inference step for self-hosted users with auth-required setups

### Fixed

- Requests no longer hang indefinitely when sent to workers registered with `models=["*"]`
- Queue timeout is no longer silently inert — previously configured but never called

## [0.2.5] - 2026-04-09

### Fixed

- CORS headers on server — browser-based test inference from modelrelay.io now works (#245)
- Missing favicon on all pages (#245)

### Added

- Setup wizard: clickable step indicators for free navigation between steps (#245)
- Setup wizard: curl test command now includes `Authorization: Bearer` header (#245)
- Setup wizard: worker name input field with dynamic config snippet (#245)
- Setup wizard: Back button on final step (#245)

## [0.2.4] - 2026-04-09

### Fixed

- Worker heartbeat timeout causing constant disconnect/reconnect flapping — interval bumped from 100ms to 30s, pong timeout from 300ms to 10s (#244)

### Added

- Worker name input field in setup wizard — users can now name their machines instead of getting the default "my-gpu-box" (#244)
- Configurable heartbeat timing via `WorkerSocketApp::with_heartbeat()` for test environments

## [0.2.3] - 2026-04-09

### Added

- Per-user worker authentication via API keys — workers can now authenticate using any valid API key as their `worker_secret`, enabling multi-tenant hosted deployments (#243)
- Cloud setup wizard pre-fills the worker secret field with the user's API key
- New integration test for API-key-based worker authentication

### Changed

- `WORKER_SECRET` env var is now optional when `DATABASE_URL` is set

## [0.2.2] - 2026-04-08

### Fixed

- Enable TLS for worker WebSocket connections — `tokio-tungstenite` was missing `rustls-tls-webpki-roots` feature, causing "TLS support not compiled in" errors when connecting to `wss://` proxy URLs (#242)

### Changed

- Rate limiting on auth endpoints (#238)
- Add llamafile CLI quickstart to landing page (#240)
- Add Docs link to landing page nav and footer (#241)

## [0.2.1] - 2026-04-05

### Added

- Full setup wizard polish: 8-step flow with platform-aware hardware prereqs, multi-backend support (LM Studio, Ollama, llama.cpp, vLLM), backend-specific model loading instructions, env var alternative for config, troubleshooting hints with skip-detection on step 6, and persistence walkthrough (systemd/launchd/Windows Service) as step 8 (#235)
- Live worker status card on cloud admin dashboard with auto-polling and "Connect another machine" link
- "Make it persistent" section in README linking to systemd/launchd/Windows Service setup
- Postgres-backed `ApiKeyStore` for multi-replica correctness — atomic `UPDATE...RETURNING`, trait-based store with in-memory and Postgres implementations (#215)
- First-class admin users in modelrelay-cloud with proper `api_keys` association (#212)
- Shared admin API types in `modelrelay-protocol` crate with contract tests to prevent server/cloud drift (#216)
- Setup wizard integrated into cloud dashboard onboarding flow (#217)
- HTTP integration tests for cloud route handlers (#219)
- Integration tests for cloud checkout routes (#226)
- One-shot reprovision tool for syncing cloud API keys into server database (#222)
- `--config` flag support for worker binary, with corrected wizard instructions (#224)
- Kubernetes deployment manifests for modelrelay-server at api.modelrelay.io (#209, #210)
- Relay stats card on subscriber dashboard (#227)
- "How It Works" section with code example on cloud landing page (#228)
- SEO meta tags and favicon on cloud landing page (#229)
- Responsive CSS breakpoints for mobile on cloud landing and pricing pages (#230)
- Responsive CSS breakpoints for `page_shell` auth pages (#231)
- Custom branded 404 page for cloud (#232)
- CSRF protection on all cloud POST forms (#233)

### Changed

- README: pre-built binaries are now the recommended (first-listed) installation method; Docker moved to second position
- Setup wizard progress bar labels: "Platform | Backend | Model | Download | Configure | Connect | Test | Persist"
- "Add another machine" flow skips to step 4 (Download) instead of resetting to step 1
- Cloud checkout success template uses `include_str!` instead of runtime file read (#213)

### Fixed

- Deploy: reference `modelrelay-cloud` secret in Postgres deployment manifest
- Deploy: add `WORKER_SECRET` env var to server deployment (#211)
- Deploy: give modelrelay-server its own Postgres database instead of sharing (#220)
- Cloud: parse `secret` field from server admin API response correctly
- Cloud: add login/signup nav links to pricing page (#214)
- Web: show login/signup nav links for non-authenticated `page_shell` users (#221)

## [0.2.0] - 2026-04-05

### Added

- `GET /health` endpoint returning JSON with version, status, connected worker count, queue depth, and uptime
- Admin monitoring API: `GET /admin/workers`, `GET /admin/stats`, `GET /admin/keys` with `MODELRELAY_ADMIN_TOKEN` bearer auth
- Optional client API key authentication via `MODELRELAY_REQUIRE_API_KEYS` env var with admin `POST`/`DELETE` endpoints for key create/revoke
- `modelrelay-web` crate: Axum-based admin web service with embedded static assets, served under a configurable `/admin/` prefix
- Live admin dashboard with real-time worker status, request metrics, queue depth, and API key management panels
- Worker onboarding setup wizard: always-accessible step-by-step guide for connecting new machines (platform detection, LM Studio install, model config, worker download, live connection status, test inference)
- `modelrelay-cloud` crate: commercial features separated from OSS core (Stripe billing, user auth, API key provisioning, landing page)
- User authentication: sign-up, login, and logout flows in modelrelay-cloud
- Stripe integration: checkout skeleton, webhook handler, billing portal, and subscription status dashboard
- API key provisioning via admin API in modelrelay-cloud
- PostgreSQL and session support for modelrelay-cloud
- Login/signup/pricing navigation links on the cloud landing page
- Hosted-version blurb in README and mdBook docs intro page linking to modelrelay.io
- Admin API, API key auth, and web dashboard documentation in operational runbook
- Unit tests for cloud webhook, auth, and dashboard modules

### Changed

- OSS admin routes from `modelrelay-web` are now mounted in `modelrelay-cloud` under `/admin`
- Shared `page_shell` HTML template refactored for reuse across OSS and cloud web crates

### Fixed

- Added missing `tokio/signal` feature flag for graceful shutdown in `modelrelay-web`

## [0.1.6] - 2026-04-04

### Added

- TLS setup guide (`docs/tls.md`) explaining nginx termination for HTTPS clients and WSS workers
- Unit tests for `WorkerDaemonConfig` URL helper methods in modelrelay-worker

## [0.1.5] - 2026-04-04

### Changed

- CI now respects `rust-toolchain.toml` for MSRV verification — replaced `dtolnay/rust-toolchain@stable` with `rustup show` so the test matrix runs against the pinned 1.94.1 toolchain rather than latest stable

## [0.1.4] - 2026-04-04

### Added

- mdBook documentation site auto-deployed to GitHub Pages on every push to main
- GitHub Pages badge in README linking to https://ericflo.github.io/modelrelay/
- GitHub Pages enabled at https://ericflo.github.io/modelrelay/

## [0.1.3] - 2026-04-04

### Added

- Shell completion generation via `--completions <SHELL>` flag on both `modelrelay-server` and `modelrelay-worker` (bash, zsh, fish, PowerShell, elvish)
- Windows Service setup scripts: `extras/install-windows-service.ps1` and `extras/install-windows-service-worker.ps1`
- Timeout and queue-full wire traces in `docs/protocol-walkthrough.md`

### Changed

- README documents shell completion installation for all supported shells
- README documents Windows Service installation with `sc.exe`

### Fixed

- Bumped docker/metadata-action, docker/build-push-action, actions/download-artifact to latest major versions (dependabot)

## [0.1.2] - 2026-04-04

### Added

- CODE_OF_CONDUCT.md (Contributor Covenant)
- MSRV badge (rustc 1.94+) in README
- Rustdoc coverage on `modelrelay-protocol` public API
- Expanded architecture.md with component diagrams and state machines
- Wire trace examples, TLS nginx config, load test script, and operational runbook
- Documentation of required CI secrets for crates.io publishing

### Changed

- Cleaned up `docs/behavior-contract.md` to remove private provenance references; renamed "First Characterization Tests To Write Next" section to "Extension Points"
- Pointed homepage to GitHub until modelrelay.io is live

### Fixed

- Bumped crate versions to 0.1.2 to match release tag
- Migrated cargo audit CI step from deprecated `rustsec/audit-check` to direct `cargo audit`
- Fixed Node.js 20 deprecation warnings in release workflow; added graceful crates.io skip
- Corrected crates.io badge format in README
- Fixed stale binary names (`proxy-server`/`worker-daemon`) in docs, examples, and CONTRIBUTING.md
- Removed internal agent branch prefix from CONTRIBUTING.md
- Used compare URL for CHANGELOG v0.1.1 link

## [0.1.1] - 2026-04-04

### Added

- Windows x86_64 and arm64 release binaries
- crates.io publish step in release workflow
- Social preview image in extras/

### Changed

- Binary names now use `modelrelay-server` and `modelrelay-worker` prefix (previously `proxy-server` and `worker-daemon`)
- Repo renamed from llm-worker-proxy to modelrelay on GitHub

## [0.1.0] - 2026-04-04

### Added

- Central proxy server (`modelrelay-server`) that accepts OpenAI-compatible and Anthropic-compatible HTTP requests and routes them to remote workers over WebSocket.
- Worker daemon (`modelrelay-worker`) that connects to the proxy, registers supported models, and forwards inference requests to a local backend (e.g. llama-server).
- WebSocket-based worker protocol (`modelrelay-protocol`) with authentication, model advertisement, request dispatch, and response streaming.
- Request queueing at the proxy when no worker is immediately available, with configurable queue size and timeout.
- Streaming response pass-through preserving SSE chunk ordering and termination semantics.
- End-to-end cancellation propagation from HTTP client disconnect through WebSocket to worker backend.
- Worker heartbeat, stale-worker cleanup, and graceful shutdown/drain.
- OpenAI-compatible `/v1/chat/completions` endpoint with streaming support.
- Anthropic-compatible `/v1/messages` endpoint with streaming support.
- Comprehensive contract test suite (`modelrelay-contract-tests`) covering registration, queueing, streaming, cancellation, disconnect, timeout, and error surfaces.
- Docker support with multi-stage builds for proxy and worker images.
- GHCR container image publishing via CI.
- Cross-platform release binaries (Linux x86_64/aarch64, macOS x86_64/aarch64) via GitHub Actions.
- CI pipeline with formatting, linting, and test checks.

[Unreleased]: https://github.com/ericflo/modelrelay/compare/v0.1.20...HEAD
[0.1.20]: https://github.com/ericflo/modelrelay/compare/v0.1.19...v0.1.20
[0.1.19]: https://github.com/ericflo/modelrelay/compare/v0.1.18...v0.1.19
[0.1.18]: https://github.com/ericflo/modelrelay/compare/v0.1.17...v0.1.18
[0.1.17]: https://github.com/ericflo/modelrelay/compare/v0.1.16...v0.1.17
[0.1.16]: https://github.com/ericflo/modelrelay/compare/v0.1.15...v0.1.16
[0.1.15]: https://github.com/ericflo/modelrelay/compare/v0.1.14...v0.1.15
[0.1.14]: https://github.com/ericflo/modelrelay/compare/v0.1.13...v0.1.14
[0.1.13]: https://github.com/ericflo/modelrelay/compare/v0.1.12...v0.1.13
[0.1.12]: https://github.com/ericflo/modelrelay/compare/v0.1.11...v0.1.12
[0.1.11]: https://github.com/ericflo/modelrelay/compare/v0.1.10...v0.1.11
[0.1.10]: https://github.com/ericflo/modelrelay/compare/v0.1.9...v0.1.10
[0.1.9]: https://github.com/ericflo/modelrelay/compare/v0.1.8...v0.1.9
[0.1.8]: https://github.com/ericflo/modelrelay/compare/v0.1.7...v0.1.8
[0.1.7]: https://github.com/ericflo/modelrelay/compare/v0.1.6...v0.1.7
[0.2.1]: https://github.com/ericflo/modelrelay/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/ericflo/modelrelay/compare/v0.1.6...v0.2.0
[0.1.6]: https://github.com/ericflo/modelrelay/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/ericflo/modelrelay/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/ericflo/modelrelay/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/ericflo/modelrelay/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/ericflo/modelrelay/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/ericflo/modelrelay/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/ericflo/modelrelay/releases/tag/v0.1.0
