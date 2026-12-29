//! The scripts a rented machine runs.
//!
//! Booting happens in two stages. Stage 1 is tiny, because clouds cap the
//! size of a start command: it makes sure `curl` exists and fetches stage 2
//! from the relay. Stage 2 is generated per instance and does the work: it
//! fetches the worker binary and the model, starts the model server on
//! localhost, waits for it to answer, and then starts `modelrelay-worker`,
//! which dials back to the relay. From then on it supervises both, reports
//! in, and ends the rental from the inside if the relay tells it to or goes
//! silent for too long.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use modelrelay_protocol::fleet_api::MODEL_FILES_DIR;

use crate::runtime::RuntimePlan;
use crate::shell::quote;

/// Everything stage 2 needs to know about one instance.
#[derive(Debug, Clone)]
pub struct BootSpec<'a> {
    /// The relay's public base URL, without a trailing slash.
    pub relay_url: &'a str,
    /// The instance's permanent bootstrap/report token.
    pub token: &'a str,
    /// Per-assignment worker join token (`None` uses `token`, for generation 1).
    pub worker_token: Option<&'a str>,
    /// The instance ID.
    pub instance_id: &'a str,
    /// The virtual model the worker will serve.
    pub model_id: &'a str,
    /// All model IDs the worker will serve (including `model_id`, any
    /// `additional_models`, and any `lora_modules` keys). When empty, defaults
    /// to `[model_id]`.
    pub served_models: &'a [String],
    /// Monotonically increasing assignment generation (starts at 1).
    pub generation: u64,
    /// Optional safe directory key isolating URL/file downloads on shared disk.
    pub source_cache_key: Option<&'a str>,
    /// The runtime's part of the script.
    pub plan: &'a RuntimePlan,
    /// A Hugging Face token to export, when the owner stored one.
    pub hf_token: Option<&'a str>,
    /// Where to download `modelrelay-worker` from, in order of preference.
    pub worker_urls: &'a [String],
    /// Seconds without reaching the relay after which the instance ends itself.
    pub deadman_secs: u64,
    /// GPUs the model asks for.
    pub gpu_count: u32,
    /// Memory the model asks of each GPU, in GB. Zero checks nothing.
    pub min_vram_gb: u32,
    /// Optional minimum `"major.minor"` CUDA version checked via `nvidia-smi`
    /// before downloading weights (e.g. `"12.8"`).
    pub min_cuda_version: Option<&'a str>,
}

/// Everything a warm-standby stage-2 script needs to know about one instance.
#[derive(Debug, Clone)]
pub struct StandbySpec<'a> {
    /// The relay's public base URL, without a trailing slash.
    pub relay_url: &'a str,
    /// The instance's permanent bootstrap/report token.
    pub token: &'a str,
    /// The instance ID.
    pub instance_id: &'a str,
    /// Current assignment generation for this instance.
    pub generation: u64,
    /// Seconds without reaching the relay after which the instance ends itself.
    pub deadman_secs: u64,
}

/// The stage-1 script: small enough for every cloud's start command.
#[must_use]
pub fn stage1(relay_url: &str, token: &str, instance_id: &str) -> String {
    STAGE1
        .replace("@@CLOUD_ID@@", CLOUD_ID)
        .replace("@@RELAY@@", &quote(relay_url))
        .replace("@@TOKEN@@", &quote(token))
        .replace("@@INSTANCE@@", &quote(instance_id))
}

/// Bash that writes a model's files into `dir` and exports `MR_FILES`.
/// Word for word: `printf` adds nothing, and the quoting keeps every byte
/// as it is. Empty when there are no files.
fn write_files(dir: &str, files: &BTreeMap<String, String>) -> String {
    let mut script = String::new();
    if files.is_empty() {
        return script;
    }
    let _ = writeln!(
        script,
        "  mkdir -p {} || mr_fail {}",
        quote(dir),
        quote(&format!("could not create {dir}"))
    );
    for (name, content) in files {
        let _ = writeln!(
            script,
            "  printf '%s' {} > {} || mr_fail {}",
            quote(content),
            quote(&format!("{dir}/{name}")),
            quote(&format!("could not write the file {name}"))
        );
    }
    let _ = writeln!(script, "  export MR_FILES={}", quote(dir));
    script
}

/// The stage-2 script for one instance.
#[must_use]
pub fn stage2(spec: &BootSpec<'_>) -> String {
    stage2_for_bootstrap(spec, false)
}

pub(crate) fn stage2_for_bootstrap(spec: &BootSpec<'_>, boot_reported: bool) -> String {
    let mut exports = String::new();
    if let Some(token) = spec.hf_token.filter(|token| !token.is_empty()) {
        let token = quote(token);
        let _ = writeln!(
            exports,
            "  export HF_TOKEN={token} HUGGING_FACE_HUB_TOKEN={token}"
        );
    }
    for (name, value) in &spec.plan.env {
        let _ = writeln!(exports, "  export {name}={}", quote(value));
    }
    exports.push_str(&write_files(MODEL_FILES_DIR, &spec.plan.files));
    let worker_urls = spec
        .worker_urls
        .iter()
        .map(|url| quote(url))
        .collect::<Vec<_>>()
        .join(" ");
    // One pass over the template, so text substituted in is never itself
    // searched for markers.
    let mut out = String::with_capacity(STAGE2.len() + 4096);
    for (index, piece) in STAGE2.split("@@").enumerate() {
        if index % 2 == 0 {
            out.push_str(piece);
            continue;
        }
        match piece {
            "RELAY" => out.push_str(&quote(spec.relay_url)),
            "TOKEN" => out.push_str(&quote(spec.token)),
            "WORKER_TOKEN" => out.push_str(&quote(spec.worker_token.unwrap_or(spec.token))),
            "INSTANCE" => out.push_str(&quote(spec.instance_id)),
            "MODEL_ID" => out.push_str(&quote(spec.model_id)),
            "SERVED_MODELS" => {
                let joined = if spec.served_models.is_empty() {
                    spec.model_id.to_string()
                } else {
                    spec.served_models.join(",")
                };
                out.push_str(&quote(&joined));
            }
            "GENERATION" => out.push_str(&spec.generation.max(1).to_string()),
            "SOURCE_KEY" => out.push_str(&quote(spec.source_cache_key.unwrap_or(""))),
            "CLOUD_ID" => out.push_str(CLOUD_ID),
            "BOOT_REPORTED" => out.push(if boot_reported { '1' } else { '0' }),
            "PORT" => out.push_str(&spec.plan.port.to_string()),
            "HEALTH_PATH" => out.push_str(&quote(&spec.plan.health_path)),
            "HEALTH_LENIENT" => out.push(if spec.plan.health_lenient { '1' } else { '0' }),
            "CONCURRENCY" => out.push_str(&spec.plan.max_concurrency.to_string()),
            "GPU_COUNT" => out.push_str(&spec.gpu_count.to_string()),
            "MIN_VRAM_GB" => out.push_str(&spec.min_vram_gb.to_string()),
            "MIN_CUDA_VERSION" => out.push_str(&quote(spec.min_cuda_version.unwrap_or(""))),
            "DEADMAN" => out.push_str(&spec.deadman_secs.to_string()),
            "LOG_TAIL" => out.push_str(&crate::diagnose::LOG_TAIL_CHARS.to_string()),
            "WORKER_URLS" => out.push_str(&worker_urls),
            "EXPORTS" => out.push_str(&exports),
            // Not indented: these blocks may hold heredocs.
            "PREPARE" => out.push_str(&spec.plan.prepare),
            "SETUP" => out.push_str(&spec.plan.setup),
            "COMMAND" => out.push_str(&spec.plan.command),
            other => unreachable!("unknown marker {other} in the stage-2 template"),
        }
    }
    out
}

/// The stage-2 script for an instance parked in warm standby: holds zero GPU
/// memory, preserves cached weights and the worker binary on disk, and polls
/// the relay for a `"reload"` or `"terminate"` directive.
#[must_use]
pub fn stage2_standby(spec: &StandbySpec<'_>) -> String {
    let mut out = String::with_capacity(STAGE2_STANDBY.len() + 512);
    for (index, piece) in STAGE2_STANDBY.split("@@").enumerate() {
        if index % 2 == 0 {
            out.push_str(piece);
            continue;
        }
        match piece {
            "RELAY" => out.push_str(&quote(spec.relay_url)),
            "TOKEN" => out.push_str(&quote(spec.token)),
            "INSTANCE" => out.push_str(&quote(spec.instance_id)),
            "GENERATION" => out.push_str(&spec.generation.max(1).to_string()),
            "DEADMAN" => out.push_str(&spec.deadman_secs.to_string()),
            "CLOUD_ID" => out.push_str(CLOUD_ID),
            other => unreachable!("unknown marker {other} in the standby template"),
        }
    }
    out
}

/// What an instance is sent instead of stage 2 when it should not be
/// running: it ends its own rental where the cloud allows, and exits.
#[must_use]
pub fn goodbye() -> String {
    GOODBYE.to_string()
}

const GOODBYE: &str = r#"#!/usr/bin/env bash
# Model Relay fleet: the relay has ended this instance.
echo "mr: the relay has ended this instance"
if [ -n "${RUNPOD_POD_ID:-}" ] && command -v runpodctl >/dev/null 2>&1; then
  runpodctl remove pod "$RUNPOD_POD_ID" >/dev/null 2>&1
fi
if [ -n "${CONTAINER_ID:-}" ] && [ -n "${CONTAINER_API_KEY:-}" ]; then
  curl -sS -m 30 -X DELETE -H "Authorization: Bearer $CONTAINER_API_KEY" \
    "https://console.vast.ai/api/v0/instances/$CONTAINER_ID/" >/dev/null 2>&1
fi
exit 0
"#;

// A rental can report its provider ID even when the create call lost its reply.
const CLOUD_ID: &str = r#"MR_CLOUD_ID="${RUNPOD_POD_ID:-${CONTAINER_ID:-}}"
if [ -z "$MR_CLOUD_ID" ]; then
  for mr_file in /init-clore-order-*.sh; do
    if [ -e "$mr_file" ]; then
      MR_CLOUD_ID="${mr_file#/init-clore-order-}"
      MR_CLOUD_ID="${MR_CLOUD_ID%.sh}"
    fi
  done
fi
if (( ${#MR_CLOUD_ID} > 80 )) || [[ "$MR_CLOUD_ID" == *[!a-zA-Z0-9_-]* ]]; then MR_CLOUD_ID=""; fi"#;

const STAGE1: &str = r#"#!/usr/bin/env bash
# Model Relay fleet bootstrap, stage 1: fetch stage 2 from the relay and run it.
R=@@RELAY@@
T=@@TOKEN@@
I=@@INSTANCE@@
@@CLOUD_ID@@
# An image without curl is given one. The install is tried again on every
# pass: a container's network or package lock is often not ready at its start.
mr_curl() {
  command -v curl >/dev/null 2>&1 && return 0
  export DEBIAN_FRONTEND=noninteractive
  { apt-get update -qq && apt-get install -y -qq curl ca-certificates; } >/dev/null 2>&1 ||
    apk add --no-cache curl ca-certificates >/dev/null 2>&1 ||
    dnf install -y curl >/dev/null 2>&1 ||
    yum install -y curl >/dev/null 2>&1
  command -v curl >/dev/null 2>&1
}
n=0
until mr_curl && SECONDS=0 && curl -fsSL -m 60 -G --data-urlencode "cloud_id=$MR_CLOUD_ID" \
  -H "Authorization: Bearer $T" -o /tmp/mr-stage2.sh "$R/v1/fleet/bootstrap?instance=$I"; do
  n=$((n + 1))
  if [ "$n" -ge 60 ]; then
    echo "mr: could not reach $R; giving up"
    if [ -n "${RUNPOD_POD_ID:-}" ] && command -v runpodctl >/dev/null 2>&1; then
      runpodctl remove pod "$RUNPOD_POD_ID"
    fi
    if [ -n "${CONTAINER_ID:-}" ] && [ -n "${CONTAINER_API_KEY:-}" ]; then
      curl -sS -m 30 -X DELETE -H "Authorization: Bearer $CONTAINER_API_KEY" "https://console.vast.ai/api/v0/instances/$CONTAINER_ID/"
    fi
    exit 1
  fi
  sleep 15
done
exec bash /tmp/mr-stage2.sh --boot-reported "$MR_CLOUD_ID" "$SECONDS"
"#;

const STAGE2_STANDBY: &str = r#"#!/usr/bin/env bash
# Model Relay fleet bootstrap, stage 2 (warm standby). Generated by the relay.
set -u
MR_RELAY=@@RELAY@@
MR_TOKEN=@@TOKEN@@
MR_INSTANCE=@@INSTANCE@@
MR_GENERATION=@@GENERATION@@
MR_DEADMAN_SECS=@@DEADMAN@@
MR_LAST_OK=$(date +%s)
MR_DENIED=0
MR_REPORTED_CUDA_MAJOR=""
MR_REPORTED_CUDA_VERSION=""
MR_REPORTED_VRAM_GB=""
MR_REPORTED_GPU_COUNT=""

@@CLOUD_ID@@

mr_log() { echo "[mr $(date -u +%H:%M:%S)] $*"; }

mr_end() {
  mr_log "ending standby: $1"
  if [ -n "${RUNPOD_POD_ID:-}" ] && command -v runpodctl >/dev/null 2>&1; then
    runpodctl remove pod "$RUNPOD_POD_ID" >/dev/null 2>&1
  fi
  if [ -n "${CONTAINER_ID:-}" ] && [ -n "${CONTAINER_API_KEY:-}" ]; then
    curl -sS -m 30 -X DELETE -H "Authorization: Bearer $CONTAINER_API_KEY" \
      "https://console.vast.ai/api/v0/instances/$CONTAINER_ID/" >/dev/null 2>&1
  fi
  exit 0
}

mr_deadman() {
  local now
  now=$(date +%s)
  if [ $((now - MR_LAST_OK)) -ge "$MR_DEADMAN_SECS" ]; then
    mr_end "the relay has been unreachable for too long"
  fi
}

mr_reload() {
  mr_log "reloading from standby: $1"
  local n=0
  until curl -fsSL -m 60 -G --data-urlencode "cloud_id=$MR_CLOUD_ID" \
    -H "Authorization: Bearer $MR_TOKEN" -o /tmp/mr-stage2.next \
    "$MR_RELAY/v1/fleet/bootstrap?instance=$MR_INSTANCE"; do
    n=$((n + 1))
    mr_deadman
    if [ "$n" -ge 30 ]; then
      mr_end "could not fetch updated stage-2 script from standby"
    fi
    sleep 3
  done
  mv -f /tmp/mr-stage2.next /tmp/mr-stage2.sh
  exec bash /tmp/mr-stage2.sh --reloaded "$MR_CLOUD_ID"
}

if command -v nvidia-smi >/dev/null 2>&1; then
  mr_gpus=$(nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits 2>/dev/null |
    tr -d ' \r' | grep -E '^[0-9]+$' || true)
  if [ -n "$mr_gpus" ]; then
    mr_gpu_count=$(printf '%s\n' "$mr_gpus" | wc -l | tr -d ' ')
    mr_gpu_least=$(printf '%s\n' "$mr_gpus" | sort -n | head -n 1)
    MR_REPORTED_GPU_COUNT="$mr_gpu_count"
    MR_REPORTED_VRAM_GB="$(((mr_gpu_least + 512) / 1024))"
  fi
  mr_cuda_ver=$(nvidia-smi 2>/dev/null | sed -n 's/.*CUDA Version: \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p' | head -n 1)
  if [[ "$mr_cuda_ver" =~ ^([0-9]+)\.([0-9]+)$ ]]; then
    MR_REPORTED_CUDA_VERSION="$mr_cuda_ver"
    MR_REPORTED_CUDA_MAJOR="${BASH_REMATCH[1]}"
  else
    mr_cuda=$(nvidia-smi 2>/dev/null | sed -n 's/.*CUDA Version: \([0-9][0-9]*\).*/\1/p' | head -n 1)
    if [[ "$mr_cuda" =~ ^[0-9]+$ ]]; then
      MR_REPORTED_CUDA_MAJOR="$mr_cuda"
      MR_REPORTED_CUDA_VERSION="${mr_cuda}.0"
    fi
  fi
fi

mr_log "entering warm standby (generation $MR_GENERATION)"
while true; do
  args=(
    --data-urlencode "phase=standby"
    --data-urlencode "detail=warm spare awaiting assignment"
    --data-urlencode "cloud_id=$MR_CLOUD_ID"
    --data-urlencode "generation=$MR_GENERATION"
  )
  [ -n "$MR_REPORTED_CUDA_MAJOR" ] && args+=(--data-urlencode "cuda_major=$MR_REPORTED_CUDA_MAJOR")
  [ -n "$MR_REPORTED_CUDA_VERSION" ] && args+=(--data-urlencode "cuda_version=$MR_REPORTED_CUDA_VERSION")
  [ -n "$MR_REPORTED_VRAM_GB" ] && args+=(--data-urlencode "vram_gb=$MR_REPORTED_VRAM_GB")
  [ -n "$MR_REPORTED_GPU_COUNT" ] && args+=(--data-urlencode "gpu_count=$MR_REPORTED_GPU_COUNT")
  code=$(curl -sS -m 20 -o /tmp/mr-reply.txt -w '%{http_code}' -H "Authorization: Bearer $MR_TOKEN" \
    "${args[@]}" "$MR_RELAY/v1/fleet/report" 2>/dev/null) || code=0
  case "$code" in
    200)
      MR_LAST_OK=$(date +%s)
      MR_DENIED=0
      reply=$(cat /tmp/mr-reply.txt 2>/dev/null)
      case "$reply" in
        terminate) mr_end "the relay asked this warm spare to end" ;;
        reload) mr_reload "the relay assigned a model to this warm spare" ;;
      esac
      ;;
    401 | 403 | 404)
      MR_DENIED=$((MR_DENIED + 1))
      if [ "$MR_DENIED" -ge 5 ]; then mr_end "the relay no longer knows this instance"; fi
      ;;
  esac
  mr_deadman
  sleep 3
done
"#;

const STAGE2: &str = r#"#!/usr/bin/env bash
# Model Relay fleet bootstrap, stage 2. Generated by the relay for one instance.
set -u
MR_RELAY=@@RELAY@@
MR_TOKEN=@@TOKEN@@
MR_WORKER_TOKEN=@@WORKER_TOKEN@@
MR_INSTANCE=@@INSTANCE@@
MR_MODEL_ID=@@MODEL_ID@@
MR_SERVED_MODELS=@@SERVED_MODELS@@
MR_GENERATION=@@GENERATION@@
MR_SOURCE_KEY=@@SOURCE_KEY@@
MR_PORT=@@PORT@@
MR_HEALTH_PATH=@@HEALTH_PATH@@
MR_HEALTH_LENIENT=@@HEALTH_LENIENT@@
MR_CONCURRENCY=@@CONCURRENCY@@
MR_GPU_COUNT=@@GPU_COUNT@@
MR_MIN_VRAM_GB=@@MIN_VRAM_GB@@
MR_MIN_CUDA_VERSION=@@MIN_CUDA_VERSION@@
MR_DEADMAN_SECS=@@DEADMAN@@
MR_WORKER_URLS=(@@WORKER_URLS@@)
MR_LAST_OK=$(date +%s)
MR_DENIED=0
MR_SERVER_PID=""
MR_WORKER_PID=""
MR_REPORTED_CUDA_MAJOR=""
MR_REPORTED_CUDA_VERSION=""
MR_REPORTED_VRAM_GB=""
MR_REPORTED_GPU_COUNT=""
export MR_MODEL_ID MR_PORT

# The cloud's own ID for this rental, where the container can tell. If the
# relay lost track of the rental while it was being made, this is how it
# finds it again.
@@CLOUD_ID@@

mr_log() { echo "[mr $(date -u +%H:%M:%S)] $*"; }

# Lists descendant PIDs of $1 bottom-up so multiprocessing model servers
# (vLLM EngineCore, SGLang workers) release GPU VRAM cleanly on reload or exit.
mr_descendants() {
  local root="$1" child children=""
  if [ -d "/proc/$root/task" ]; then
    children=$(cat "/proc/$root/task"/*/children 2>/dev/null || true)
  elif command -v ps >/dev/null 2>&1; then
    children=$(ps -o pid= --ppid "$root" 2>/dev/null || true)
  fi
  for child in $children; do
    case "$child" in
      '' | *[!0-9]*) continue ;;
    esac
    mr_descendants "$child"
    printf '%s\n' "$child"
  done
}

# Stops $1 and all of its descendants gracefully (SIGTERM), escalating to
# SIGKILL after 10 seconds so VRAM is guaranteed free before another model loads.
mr_stop_tree() {
  local root="$1" pids pid i alive
  [ -n "$root" ] || return 0
  pids="$(mr_descendants "$root") $root"
  for pid in $pids; do kill -TERM "$pid" 2>/dev/null || true; done
  for ((i = 0; i < 20; i++)); do
    alive=0
    for pid in $pids; do
      if kill -0 "$pid" 2>/dev/null; then alive=1; break; fi
    done
    [ "$alive" = 0 ] && { wait "$root" 2>/dev/null || true; return 0; }
    sleep 0.5
  done
  pids="$(mr_descendants "$root") $root $pids"
  for pid in $pids; do kill -KILL "$pid" 2>/dev/null || true; done
  wait "$root" 2>/dev/null || true
}

# Ends this rental from the inside where the cloud allows it, then stops.
mr_end() {
  mr_log "ending: $1"
  mr_stop_tree "$MR_WORKER_PID"
  mr_stop_tree "$MR_SERVER_PID"
  if [ -n "${RUNPOD_POD_ID:-}" ] && command -v runpodctl >/dev/null 2>&1; then
    runpodctl remove pod "$RUNPOD_POD_ID" >/dev/null 2>&1
  fi
  if [ -n "${CONTAINER_ID:-}" ] && [ -n "${CONTAINER_API_KEY:-}" ]; then
    curl -sS -m 30 -X DELETE -H "Authorization: Bearer $CONTAINER_API_KEY" \
      "https://console.vast.ai/api/v0/instances/$CONTAINER_ID/" >/dev/null 2>&1
  fi
  exit 0
}

# Stops the current model server and worker, keeps disk weight caches and the
# downloaded worker binary intact, fetches the updated stage-2 script, and
# execs into the new model or warm standby.
mr_reload() {
  mr_log "reloading: $1"
  mr_stop_tree "$MR_WORKER_PID"
  MR_WORKER_PID=""
  mr_stop_tree "$MR_SERVER_PID"
  MR_SERVER_PID=""
  rm -rf /tmp/mr-files "$MR_DATA/failure"
  local n=0
  until curl -fsSL -m 60 -G --data-urlencode "cloud_id=$MR_CLOUD_ID" \
    -H "Authorization: Bearer $MR_TOKEN" -o /tmp/mr-stage2.next \
    "$MR_RELAY/v1/fleet/bootstrap?instance=$MR_INSTANCE"; do
    n=$((n + 1))
    mr_deadman
    if [ "$n" -ge 30 ]; then
      mr_end "could not fetch updated stage-2 script for reload"
    fi
    sleep 3
  done
  mv -f /tmp/mr-stage2.next /tmp/mr-stage2.sh
  exec bash /tmp/mr-stage2.sh --reloaded "$MR_CLOUD_ID"
}

# Ends the rental when the relay has been out of reach for too long: a relay
# that is gone for good must not leave a GPU billing.
mr_deadman() {
  local now
  now=$(date +%s)
  if [ $((now - MR_LAST_OK)) -ge "$MR_DEADMAN_SECS" ]; then
    mr_end "the relay has been unreachable for too long"
  fi
}

# Tells the relay where this instance is. The relay may answer "terminate" or "reload".
mr_report() {
  local phase="$1" detail="${2:-}" log="${3:-}" code reply args
  args=(
    --data-urlencode "phase=$phase"
    --data-urlencode "detail=$detail"
    --data-urlencode "cloud_id=$MR_CLOUD_ID"
    --data-urlencode "generation=$MR_GENERATION"
  )
  [ -n "$MR_REPORTED_CUDA_MAJOR" ] && args+=(--data-urlencode "cuda_major=$MR_REPORTED_CUDA_MAJOR")
  [ -n "$MR_REPORTED_CUDA_VERSION" ] && args+=(--data-urlencode "cuda_version=$MR_REPORTED_CUDA_VERSION")
  [ -n "$MR_REPORTED_VRAM_GB" ] && args+=(--data-urlencode "vram_gb=$MR_REPORTED_VRAM_GB")
  [ -n "$MR_REPORTED_GPU_COUNT" ] && args+=(--data-urlencode "gpu_count=$MR_REPORTED_GPU_COUNT")
  if [ -n "$log" ] && [ -f "$log" ] && tail -c @@LOG_TAIL@@ "$log" > /tmp/mr-tail.txt 2>/dev/null; then
    args+=(--data-urlencode "log@/tmp/mr-tail.txt")
  fi
  code=$(curl -sS -m 20 -o /tmp/mr-reply.txt -w '%{http_code}' -H "Authorization: Bearer $MR_TOKEN" \
    "${args[@]}" "$MR_RELAY/v1/fleet/report" 2>/dev/null) || return 1
  case "$code" in
    200)
      MR_LAST_OK=$(date +%s)
      MR_DENIED=0
      reply=$(cat /tmp/mr-reply.txt 2>/dev/null)
      case "$reply" in
        terminate) mr_end "the relay asked this instance to end" ;;
        reload) mr_reload "the relay reassigned this instance" ;;
      esac
      ;;
    401 | 403 | 404)
      MR_DENIED=$((MR_DENIED + 1))
      if [ "$MR_DENIED" -ge 5 ]; then mr_end "the relay no longer knows this instance"; fi
      return 1
      ;;
    *) return 1 ;;
  esac
}

# Records the step the instance is on. Safe to call from the server's subshell.
mr_phase() {
  printf '%s\n%s\n%s\n' "$1" "${2:-}" "${3:-}" > "$MR_STATE"
  mr_log "$1: ${2:-}"
}

# Reports the step last recorded, and checks the dead man's switch.
mr_beat() {
  local phase="" detail="" partial="" bytes
  { IFS= read -r phase && IFS= read -r detail && IFS= read -r partial; } < "$MR_STATE" 2>/dev/null
  # The server's subshell is busy in curl. Sample the file here so a slow
  # transfer and a stalled connection are distinguishable in the dashboard.
  if [ "$phase" = downloading ] && [ -f "$partial" ]; then
    bytes=$(stat -c %s "$partial" 2>/dev/null)
    if [[ "$bytes" =~ ^[0-9]+$ ]]; then detail="$detail ($((bytes / 1048576)) MiB received)"; fi
  fi
  mr_report "${phase:-boot}" "$detail" "$MR_LOG"
  mr_deadman
}

# The main shell's way to fail: stop everything, tell the relay, wait for a
# directive to reload into another model/standby or end.
mr_die() {
  local reason="$1" log="${2:-$MR_LOG}"
  mr_log "FAILED: $reason"
  mr_stop_tree "$MR_WORKER_PID"
  MR_WORKER_PID=""
  mr_stop_tree "$MR_SERVER_PID"
  MR_SERVER_PID=""
  while true; do
    mr_report failed "$reason" "$log"
    mr_deadman
    sleep 10
  done
}

# Downloads URL to DEST, resuming where it can. Hugging Face gets the token.
# Returns 2 when the host says the file is not there or not to be had, which
# asking again would not change, and leaves what it answered in MR_HTTP.
mr_fetch() {
  local url="$1" dest="$2" auth=() conditional=() etag="" tag range total size
  local try offset rc reply result code etag_changed expected="" range_supported=1
  MR_HTTP=""
  MR_EFFECTIVE_URL=""
  case "$url" in
    https://huggingface.co/* | https://hf.co/*)
      if [ -n "${HF_TOKEN:-}" ]; then auth=(-H "Authorization: Bearer $HF_TOKEN"); fi
      ;;
  esac
  [ -s "$dest" ] && return 0
  mkdir -p "$(dirname "$dest")"
  for ((try = 1; try <= 4; try++)); do
    offset=0
    if [ "$range_supported" = 0 ]; then rm -f "$dest.part" || return 1; fi
    if [ -s "$dest.part" ]; then offset=$(wc -c < "$dest.part"); fi
    if [ "$offset" = 0 ]; then expected=""; fi
    conditional=()
    if [ "$offset" -gt 0 ] && [ -n "$etag" ]; then conditional=(-H "If-Range: $etag"); fi
    rc=0
    # A connected peer can stop sending without closing the socket. Let
    # this loop retry from disk: curl's own timeout retries rewind the body.
    reply=$(curl -fLsS --connect-timeout 30 --speed-limit 1024 --speed-time 60 -C - ${auth[@]+"${auth[@]}"} \
      ${conditional[@]+"${conditional[@]}"} -D - -o "$dest.part" -w '\n%{http_code} %{url_effective}' "$url") || rc=$?
    result="${reply##*$'\n'}"
    code="${result%% *}"
    case "$code" in
      401 | 403 | 404 | 410)
        rm -f "$dest.part"
        MR_HTTP="$code"
        return 2
        ;;
    esac
    tag=""
    if [ "$offset" -gt 0 ] || [ "$rc" = 18 ] || [ "$rc" = 28 ] || [ "$rc" = 56 ]; then
      tag=$(mr_fetch_header etag <<< "$reply")
    fi
    etag_changed=0
    if [ -n "$etag" ] && [ -n "$tag" ] && [ "$tag" != "$etag" ]; then
      etag_changed=1
      case "$code" in 200 | 206 | 416) rc=33 ;; esac
    fi
    case "$code:$rc" in
      200:0)
        # curl can accept a same-length full response to a range request
        # without writing its body. Reuse it only with a matching validator.
        if [ "$offset" -gt 0 ] && { [ -z "$etag" ] || [ -z "$tag" ]; }; then
          rc=33
        fi
        ;;
      206:0 | 206:18 | 206:28 | 206:56)
        range=$(mr_fetch_header content-range <<< "$reply")
        total="${range##*/}"
        if [ "$total" = '*' ]; then total="$expected"; fi
        if [[ ! "$range" =~ ^bytes\ ([0-9]+)-([0-9]+)/([0-9]+|\*)$ ]] || [ "${BASH_REMATCH[1]}" != "$offset" ]; then
          rc=33
        elif [ -n "$expected" ] && [ "$total" != "$expected" ]; then
          rc=33
        elif [ "$rc" = 0 ]; then
          # Some origins cap a range even when curl received that whole
          # response. Compare the assembled file with the object's size.
          size=$(wc -c < "$dest.part")
          if [ "${BASH_REMATCH[2]}" != "$((size - 1))" ]; then
            rc=33
          elif [ -n "$total" ] && [ "$size" != "$total" ]; then
            if [ "$size" -lt "$total" ]; then rc=18; else rc=33; fi
          fi
        fi
        ;;
      416:0 | 416:22)
        # curl can report success for an unsatisfied range, including
        # when the local partial file is longer than the remote object.
        range=$(mr_fetch_header content-range <<< "$reply")
        [ "$offset" -gt 0 ] || return 1
        if [ "$range" = "bytes */$offset" ] && { [ -z "$expected" ] || [ "$expected" = "$offset" ]; } &&
           [ "$(wc -c < "$dest.part")" = "$offset" ]; then
          rc=0
        else
          rc=33
        fi
        ;;
    esac
    if [ "$rc" = 0 ]; then
      if [ "$offset" = 0 ] && [ "$code" = 200 ]; then MR_EFFECTIVE_URL="${result#* }"; fi
      mv "$dest.part" "$dest"
      return $?
    fi
    if [ "$rc" = 33 ]; then
      rm -f "$dest.part" || return 1
      etag=""
      if [ "$offset" -gt 0 ]; then
        if [ "$code" = 200 ] && [ "$etag_changed" = 0 ]; then range_supported=0; fi
        continue
      fi
    fi
    [ "$try" -lt 4 ] || return 1
    # Resume immediately only after a response body made progress. HTTP
    # throttling and failures with no new bytes keep their normal backoff.
    case "$code:$rc" in
      200:18 | 206:18 | 200:28 | 206:28 | 200:56 | 206:56)
        if [ "$range_supported" = 1 ] && [ -s "$dest.part" ] && [ "$(wc -c < "$dest.part")" -gt "$offset" ]; then
          if [ -n "$tag" ]; then etag="$tag"; fi
          if [ "$code" = 200 ]; then total=$(mr_fetch_header content-length <<< "$reply"); fi
          if [[ "$total" =~ ^[0-9]+$ ]]; then expected="$total"; fi
          continue
        fi
        ;;
    esac
    # A connect timeout or transient HTTP error doesn't invalidate the
    # prior partial file. A refused range or changed object did so above.
    if [ "$try" -ge 2 ] && [ -z "$etag" ]; then rm -f "$dest.part"; fi
    sleep $((try * 5))
  done
  return 1
}

# Read the final response's header from curl -D, across redirects and retries.
mr_fetch_header() {
  awk -v field="$1" '
    /^HTTP\// { value = "" }
    index(tolower($0), field ":") == 1 {
      sub(/^[^:]*:[ \t]*/, ""); sub(/[ \t\r]+$/, "")
      if (field == "content-range") { $0 = tolower($0); $1 = $1 }
      if (field == "etag" && $0 !~ /^"[^"[:space:][:cntrl:]]*"$/) $0 = ""
      value = $0
    }
    END { print value }'
}

# Destination directory for URL/file model downloads: isolated per source key
# when set so repurposed instances keep multiple models cached without clashes.
mr_model_dir() {
  if [ -n "${MR_SOURCE_KEY:-}" ]; then
    printf '%s/models/%s' "$MR_DATA" "$MR_SOURCE_KEY"
  else
    printf '%s/model' "$MR_DATA"
  fi
}

# Evicts oldest cached model directories when disk space runs low on a reused
# instance, keeping the current model's cache intact.
mr_prune_cache() {
  local free_kb total_kb min_free_kb=15728640 entry
  read -r total_kb free_kb < <(df -Pk "$MR_DATA" 2>/dev/null | awk 'NR==2 {print $2, $4}') || return 0
  [ -n "${free_kb:-}" ] && [ -n "${total_kb:-}" ] || return 0
  if [ "$free_kb" -ge "$min_free_kb" ] || [ $((free_kb * 4)) -ge "$total_kb" ]; then
    return 0
  fi
  mr_log "disk free space low ($((free_kb / 1024)) MiB); pruning oldest cached weights"
  while IFS=$'\t' read -r _ entry; do
    [ -n "$entry" ] || continue
    if [ -n "${MR_SOURCE_KEY:-}" ] && [ "$entry" = "$MR_DATA/models/$MR_SOURCE_KEY" ]; then
      continue
    fi
    mr_log "pruning cached model dir $entry"
    rm -rf "$entry" 2>/dev/null || true
    read -r total_kb free_kb < <(df -Pk "$MR_DATA" 2>/dev/null | awk 'NR==2 {print $2, $4}') || break
    if [ "${free_kb:-0}" -ge "$min_free_kb" ] || [ $((${free_kb:-0} * 4)) -ge "${total_kb:-1}" ]; then
      break
    fi
  done < <(
    {
      [ -d "$MR_DATA/models" ] && find "$MR_DATA/models" -mindepth 1 -maxdepth 1 -type d -printf '%T@\t%p\n' 2>/dev/null
      [ -d "$MR_DATA/hf/hub" ] && find "$MR_DATA/hf/hub" -mindepth 1 -maxdepth 1 -type d -name 'models--*' -printf '%T@\t%p\n' 2>/dev/null
      [ -d "$MR_DATA/llama" ] && find "$MR_DATA/llama" -mindepth 1 -maxdepth 1 -printf '%T@\t%p\n' 2>/dev/null
    } | sort -n
  )
}

# How many files of a directory are downloaded at once.
MR_FETCHES=6

# Downloads the files named on standard input, as paths below BASE, into
# DIR, several at a time: a host gives one connection only so much, and a
# model's weights are most of what a cold start waits for. TOTAL is how many
# there are, for the progress that is reported. Returns 1 with MR_WHY set to
# the first file that could not be had.
mr_fetch_all() {
  local base="$1" query="$2" dir="$3" total="$4" mode="${5:-required}"
  local path name pid n=0 pids=() running=() failed="$MR_DATA/fetch-failed"
  mkdir -p "$MR_DATA"
  rm -f "$failed"
  while IFS= read -r path; do
    name=$(mr_decode "$path")
    case "/$name/" in */../* | *//*) continue ;; esac
    while [ -n "${pids[0]:-}" ] && [ "${#pids[@]}" -ge "$MR_FETCHES" ]; do
      running=()
      for pid in "${pids[@]}"; do
        if kill -0 "$pid" 2>/dev/null; then running+=("$pid"); fi
      done
      pids=(${running[@]+"${running[@]}"})
      if [ -n "${pids[0]:-}" ] && [ "${#pids[@]}" -ge "$MR_FETCHES" ]; then
        # Wake as soon as any slot is free. Older bash only waits by PID.
        wait -n 2>/dev/null || wait "${pids[0]}" 2>/dev/null
      fi
    done
    [ -s "$failed" ] && break
    n=$((n + 1))
    mr_phase downloading "$name ($n of $total)"
    (mr_fetch "$base$path$query" "$dir/$name" || [ "$mode" = optional ] || printf '%s\n' "$name" >> "$failed") &
    pids+=("$!")
  done
  for pid in ${pids[@]+"${pids[@]}"}; do
    [ -s "$failed" ] && break
    wait "$pid" 2>/dev/null
  done
  if [ -s "$failed" ]; then
    for pid in ${pids[@]+"${pids[@]}"}; do kill "$pid" 2>/dev/null; done
    MR_WHY="could not download $(head -n 1 "$failed") from the model's source directory"
    rm -f "$failed"
    return 1
  fi
  return 0
}

# Percent-encodes a path for a URL, leaving its slashes.
mr_encode() {
  local LC_ALL=C text="$1" out="" c i
  for ((i = 0; i < ${#text}; i++)); do
    c="${text:i:1}"
    case "$c" in
      [a-zA-Z0-9._~/-]) out+="$c" ;;
      *) out+=$(printf '%%%02X' "'$c") ;;
    esac
  done
  printf '%s' "$out"
}

# Undoes it, for the name a file is saved under.
mr_decode() { printf '%b' "${1//%/\\x}"; }

# Keeps the listed paths worth downloading: nothing hidden, nothing that
# climbs out of the directory, and not the optimizer state a training run
# leaves beside its weights, which is as large as the model and never read.
mr_wanted() {
  grep -vE '(^|/)\.|^/|(^|/)(optimizer|scheduler|scaler)\.(pt|bin)$|(^|/)rng_state[^/]*\.pth$|(^|/)training_args\.bin$' | sort -u
}

# Prints the relative file and directory links from one HTML index.
mr_html_links() {
  local base="$1" query="$2" prefix="$3"
  if [ -n "${4:-}" ]; then
    head -c 8000000 "$4"
  else
    curl -fsSL -m 60 --retry 2 "$base$prefix$query" 2>/dev/null | head -c 8000000
  fi |
    grep -oiE "<a [^>]*href=(\"[^\"]*\"|'[^']*')" |
    MR_HTML_PREFIX="$prefix" awk '
      BEGIN { prefix = ENVIRON["MR_HTML_PREFIX"] }
      {
        sub(/^.*[hH][rR][eE][fF]=./, ""); sub(/.$/, ""); gsub(/&amp;/, "\\&"); sub(/^\.\//, "")
        if ($0 == "" || $0 ~ /^([./]|mailto:|javascript:)/ || $0 ~ /[?#]/ ||
            index($0, "/.") || index($0, "://")) next
        if ($0 !~ /\/$/ || !dirs[$0]++) print prefix $0
      }'
}

# Split a level between at most SLOTS readers. Each writes to its own pipe
# so paths from different indexes stay intact even when a page fills a pipe.
mr_html_level() {
  local base="$1" query="$2" page="$3" slots="$4" prefix left split
  shift 4
  if (( $# < slots )); then slots=$#; fi
  if (( slots <= 1 )); then
    for prefix in "$@"; do mr_html_links "$base" "$query" "$prefix" "$page"; done
    return
  fi
  left=$((slots / 2))
  split=$(($# * left / slots))
  cat <(mr_html_level "$base" "$query" "" "$left" "${@:1:split}") \
      <(mr_html_level "$base" "$query" "" "$((slots - left))" "${@:split+1}")
}

# Traverse one level at a time so nested listings share one concurrency
# limit. A cached redirect page can supply the root index.
mr_list_html() {
  local base="$1" query="$2" page="${3:-}" depth path dirs=("") next=()
  for ((depth = 0; depth <= 6; depth++)); do
    next=()
    while IFS= read -r path; do
      case "$path" in
        */) next+=("$path") ;;
        *) printf '%s\n' "$path" ;;
      esac
    done < <(mr_html_level "$base" "$query" "$page" "$MR_FETCHES" "${dirs[@]}")
    [ -n "${next[0]:-}" ] || break
    dirs=("${next[@]}")
    page=""
  done
}

# Lists a directory on a host that keeps one index of all its files at its
# root and no page for each directory, as NeuralColumn does: pages of links
# sorted by path, each with a link to the next. The index is asked to start
# at the directory and is read until it has moved past it.
mr_list_site() {
  local base="$1" origin dir next more href path last pages=0
  origin=$(printf '%s' "$base" | sed -E 's|^([a-zA-Z]+://[^/]+).*|\1|')
  dir=$(mr_decode "/${base#"$origin"/}")
  next="/?after=$(mr_encode "${dir#/}")"
  while [ -n "$next" ] && [ "$pages" -lt 1000 ]; do
    pages=$((pages + 1))
    last=""
    more=""
    while IFS= read -r href; do
      case "$href" in "$origin"/*) href="${href#"$origin"}" ;; esac
      case "$href" in
        /\?after=*) more="$href" ;;
        /*\?* | /*\#* | */) ;;
        /*)
          path=$(mr_decode "$href")
          last="$path"
          case "$path" in
            "$dir"?*)
              mr_encode "${path#"$dir"}"
              echo
              ;;
          esac
          ;;
      esac
    done < <(curl -fsSL -m 60 --retry 2 "$origin$next" 2>/dev/null | head -c 8000000 |
      grep -oiE "<a [^>]*href=(\"[^\"]*\"|'[^']*')" |
      sed -E "s/^.*[hH][rR][eE][fF]=.//; s/.\$//; s/&amp;/\\&/g")
    # Sorted by path: a page that ends outside the directory is the last
    # with anything in it.
    case "$last" in
      "$dir"?*) next="$more" ;;
      *) next="" ;;
    esac
  done
}

# Prints the files under PREFIX in the S3-style bucket at ENDPOINT, as paths
# below the prefix. Fails when the bucket does not list itself to anyone.
mr_list_keys() {
  local endpoint="$1" prefix="$2" token="" page ask key
  while true; do
    ask="$endpoint?list-type=2&prefix=$(mr_encode "$prefix")"
    [ -n "$token" ] && ask="$ask&continuation-token=$(mr_encode "$token")"
    page=$(curl -fsSL -m 60 --retry 2 "$ask" 2>/dev/null) || return 1
    case "$page" in *"<ListBucketResult"*) ;; *) return 1 ;; esac
    while IFS= read -r key; do
      key="${key#"$prefix"}"
      case "$key" in "" | */) continue ;; esac
      mr_encode "$key"
      echo
    done < <(printf '%s' "$page" | grep -o '<Key>[^<]*</Key>' |
      sed -e 's/^<Key>//' -e 's/<\/Key>$//' -e 's/&lt;/</g' -e 's/&gt;/>/g' -e "s/&apos;/'/g" -e 's/&quot;/"/g' -e 's/&amp;/\&/g')
    case "$page" in *"<IsTruncated>true</IsTruncated>"*) ;; *) return 0 ;; esac
    token=$(printf '%s' "$page" | grep -o '<NextContinuationToken>[^<]*' | head -n 1)
    token="${token#<NextContinuationToken>}"
    [ -n "$token" ] || return 0
  done
}

# Lists a directory URL that is in an S3-style bucket. The bucket is named
# by the host or by the first part of the path, so it is asked both ways.
mr_list_bucket() {
  local base="$1" origin path keys
  origin=$(printf '%s' "$base" | sed -E 's|^([a-zA-Z]+://[^/]+).*|\1|')
  path=$(mr_decode "${base#"$origin"/}")
  keys=$(mr_list_keys "$origin/" "$path")
  case "$path" in
    */*/ | */)
      [ -n "$keys" ] || keys=$(mr_list_keys "$origin/$(mr_encode "${path%%/*}")" "${path#*/}")
      ;;
  esac
  [ -n "$keys" ] && printf '%s\n' "$keys"
}

# The Python files a model's own code lives in, as its configuration names them.
mr_own_code() {
  local file
  for file in "$1/config.json" "$1/tokenizer_config.json"; do
    [ -f "$file" ] && tr -d ' \n\r\t' < "$file" | grep -oE '"auto_map":\{[^}]*\}'
  done | grep -oE '"[^"]+\.[A-Za-z0-9_]+"' | tr -d '"' |
    sed -E 's/^.*--//; s/\.[A-Za-z0-9_]+$/.py/' | grep -E '^[A-Za-z0-9_]+\.py$' | sort -u
}

# For a host that will not list a directory: fetches, by name, the files a
# model directory in the Hugging Face layout holds. The weights are found
# through the index that names their parts. Returns 1 with MR_WHY set.
mr_probe_dir() {
  local base="$1" query="$2" dir="$3" name weights="" found=0
  mr_phase downloading "config.json"
  if ! mr_fetch "${base}config.json$query" "$dir/config.json" 2>/dev/null; then
    MR_WHY="nothing could be listed at the model's source URL, and no config.json is there: point the source at a model file, at a directory of model files, or at an archive of one"
    return 1
  fi
  for name in model.safetensors.index.json pytorch_model.bin.index.json; do
    if mr_fetch "$base$name$query" "$dir/$name" 2>/dev/null; then
      weights=$(grep -oE '"[^"/]+\.(safetensors|bin)"' "$dir/$name" | tr -d '"' | sort -u)
      break
    fi
  done
  if [ -n "$weights" ]; then
    # shellcheck disable=SC2086
    mr_fetch_all "$base" "$query" "$dir" "$(printf '%s\n' $weights | wc -l | tr -d ' ')" \
      < <(printf '%s\n' $weights) || return 1
    found=1
  fi
  if [ "$found" = 0 ]; then
    for name in model.safetensors pytorch_model.bin; do
      mr_phase downloading "$name"
      if mr_fetch "$base$name$query" "$dir/$name" 2>/dev/null; then
        found=1
        break
      fi
    done
  fi
  if [ "$found" = 0 ]; then
    MR_WHY="the model's source directory has a config.json but none of the weights looked for by name (model.safetensors, pytorch_model.bin, or the index of their parts); its host does not list the directory, so point the source at an archive of it"
    return 1
  fi
  # Whatever else a model directory may hold. Most of these are absent.
  mr_phase downloading "the tokenizer and settings"
  local settings=(generation_config.json tokenizer.json tokenizer_config.json special_tokens_map.json
    added_tokens.json vocab.json vocab.txt merges.txt tokenizer.model spiece.model
    sentencepiece.bpe.model chat_template.jinja chat_template.json preprocessor_config.json
    processor_config.json image_processor_config.json video_preprocessor_config.json
    params.json tekken.json)
  mr_fetch_all "$base" "$query" "$dir" "${#settings[@]}" optional < <(printf '%s\n' "${settings[@]}")
  for name in $(mr_own_code "$dir"); do
    mr_fetch "$base$name$query" "$dir/$name" 2>/dev/null
  done
  return 0
}

# Confirm that every listed native index names a complete, locally available
# set of conventional shards. The input is the listing for this request.
mr_complete_native_shards() {
  python3 -c '
import json, os, sys
listed = set(sys.stdin.read().splitlines())
def complete(index, stem, extension):
    root = sys.argv[1]
    with open(os.path.join(root, index), "rb") as stream:
        mapping = json.load(stream)["weight_map"]
    if not isinstance(mapping, dict) or not mapping:
        return False
    shards = set(mapping.values())
    count = len(shards)
    expected = {f"{stem}-{i:05d}-of-{count:05d}.{extension}" for i in range(1, count + 1)}
    return (shards == expected and shards <= listed and
            all(os.path.getsize(os.path.join(root, name)) > 0 for name in shards))
indexes = [(index, stem, ext) for index, stem, ext in (
    ("model.safetensors.index.json", "model", "safetensors"),
    ("pytorch_model.bin.index.json", "pytorch_model", "bin"),
) if index in listed]
try:
    ok = bool(indexes) and all(complete(*args) for args in indexes)
except (KeyError, OSError, TypeError, ValueError, RecursionError):
    ok = False
sys.exit(0 if ok else 1)
' "$1"
}

# Downloads the files under a directory URL and sets MR_MODEL_PATH to the
# directory they land in. Hosts list a directory in different ways and some
# not at all, so each way is tried in turn: a web server's index page, a
# site's index of all its files, an S3-style bucket listing, and last the
# names a model's files go by.
# Returns 1 with MR_WHY set.
mr_download_dir() {
  local url="$1" base query="" list tops total deferred="" dir
  dir="$(mr_model_dir)"
  base="${url%%[?#]*}"
  case "$url" in
    *\?*)
      query="?${url#*\?}"
      query="${query%%\#*}"
      ;;
  esac
  mr_phase downloading "listing the model's directory"
  list=$(mr_list_html "$base" "$query" "${2:-}" | mr_wanted)
  if [ -n "${2:-}" ]; then rm -f "$2"; fi
  [ -n "$list" ] || list=$(mr_list_site "$base" | mr_wanted)
  [ -n "$list" ] || list=$(mr_list_bucket "$base" | mr_wanted)
  if [ -z "$list" ]; then
    mr_probe_dir "$base" "$query" "$dir" || return 1
    MR_MODEL_PATH="$dir"
    return 0
  fi
  if [ "${3:-}" = safetensors-export ] &&
     [[ "$list" == *"_optim_states.pt"* || "$list" == *tf_model* || "$list" == *flax_model* ]]; then
    local paths=$'\n'"$list"$'\n' exclude
    if [[ "$paths" == *$'\nconfig.json\n'* ]]; then
      # Stock inference loaders can use either native export. The TensorFlow
      # and Flax files are alternative serializations at the checkpoint root.
      exclude='^(tf_model\.h5|flax_model\.msgpack)(\.index\.json)?$|^(tf_model-[0-9]{5}-of-[0-9]{5}\.h5|flax_model-[0-9]{5}-of-[0-9]{5}\.msgpack)$'
      if [[ "$paths" == *$'\nmodel.safetensors\n'* && "$paths" != *$'\nmodel.safetensors.index.json\n'* ]]; then
        # ZeRO partitions can hold the master weights. Skip these only for
        # the standalone safetensors case, as before.
        exclude+='|^global_step[0-9]+/((bf16|fp16)_)?zero_pp_rank_[0-9]+_mp_rank_[0-9]{2,}_optim_states\.pt$'
        list=$(grep -vE "$exclude" <<< "$list")
      elif [[ "$paths" == *$'\npytorch_model.bin\n'* && "$paths" != *$'\npytorch_model.bin.index.json\n'* ]]; then
        list=$(grep -vE "$exclude" <<< "$list")
      elif [[ "$paths" == *$'\nmodel.safetensors.index.json\n'* || "$paths" == *$'\npytorch_model.bin.index.json\n'* ]]; then
        # Fetch native weights and their indexes first. A nonstandard or incomplete
        # index keeps all exports. Nested component files stay in the first batch.
        deferred=$(grep -E "$exclude" <<< "$list")
        if [ -n "$deferred" ]; then list=$(grep -vE "$exclude" <<< "$list"); fi
      fi
    fi
  fi
  if ! printf '%s\n' "$list" | grep -qv '/'; then
    tops=$(printf '%s\n' "$list" | cut -d/ -f1 | sort -u)
    if [ "$(printf '%s\n' "$tops" | wc -l)" -gt 1 ]; then
      MR_WHY="the model's source directory holds no files of its own, only other directories ($(printf '%s\n' "$tops" | head -n 6 | paste -sd, - | sed 's/,/, /g')): point the source at the one to serve"
      return 1
    fi
  fi
  total=$(printf '%s\n' "$list" | wc -l)
  # Without size hints, give known weights and tokenizer data a head start
  # over metadata. Leave unfamiliar payloads in their original queue slots.
  if (( total > MR_FETCHES )); then
    local ordered
    if ordered=$(awk -F/ '
      $NF ~ /\.(safetensors|gguf)$/ || $NF ~ /^pytorch_model(-[0-9]+-of-[0-9]+)?\.bin$/ {
        weights[++w] = $0; next
      }
      $NF ~ /^(tokenizer\.(json|model)|spiece\.model|sentencepiece\.bpe\.model|tekken\.json|vocab\.(json|txt)|merges\.txt)$/ {
        vocab[++v] = $0; next
      }
      $NF ~ /\.(json|txt|md|yaml|yml|toml|jinja|py)$/ || $NF ~ /^(README|LICENSE|NOTICE)$/ {
        metadata[++m] = $0; next
      }
      { fixed[NR] = $0 }
      END {
        if (!w) exit 1
        for (i = 1; i <= NR; i++) {
          if (i in fixed) print fixed[i]
          else if (wi < w) print weights[++wi]
          else if (vi < v) print vocab[++vi]
          else print metadata[++mi]
        }
      }' <<< "$list"); then
      list="$ordered"
    fi
  fi
  mr_fetch_all "$base" "$query" "$dir" "$((total))" < <(printf '%s\n' "$list") || return 1
  if [ -n "$deferred" ] && ! mr_complete_native_shards "$dir" <<< "$list"; then
    total=$(wc -l <<< "$deferred")
    mr_fetch_all "$base" "$query" "$dir" "$((total))" <<< "$deferred" || return 1
  fi
  MR_MODEL_PATH="$dir"
}

# Ask tar to recognise a member in a short decompressed prefix. Listing the
# whole archive first would decompress large weights twice. The full extract
# still checks the archive. Fall back for older formats and unusual headers.
mr_is_tar() {
  local file="$1" magic="$2" decoder
  case "$magic" in
    1f8b08*) decoder=gzip ;;
    425a68*) decoder=bzip2 ;;
    fd377a58) decoder=xz ;;
    28b52ffd) decoder=zstd ;;
    *) tar -tf "$file" >/dev/null 2>&1; return ;;
  esac
  (set +o pipefail; "$decoder" -dc < "$file" 2>/dev/null | head -c 65536 |
    tar -tf - 2>/dev/null | grep -q .) || tar -tf "$file" >/dev/null 2>&1
}

# Let a native Hub client find the image's completed blobs on the working
# disk. The client still resolves revisions, file lists and hashes itself.
mr_reuse_hub_blobs() {
  [ -n "${MR_IMAGE_HUB_CACHE:-}" ] && [ "${HF_HOME:-}" = "$MR_DATA/hf" ] || return 0
  [ -z "${HF_HUB_CACHE:-}${HUGGINGFACE_HUB_CACHE:-}" ] || return 0
  case "${HF_HUB_DISABLE_SYMLINKS:-}" in 1 | [Oo][Nn] | [Yy][Ee][Ss] | [Tt][Rr][Uu][Ee]) return 0 ;; esac
  local source="$MR_IMAGE_HUB_CACHE/$1/blobs" dest="$HF_HOME/hub/$1/blobs" linked
  [ -d "$source" ] && ! [ "$source" -ef "$dest" ] || return 0
  mkdir -p "$dest" 2>/dev/null || return 0
  # A hard link is metadata-only on these filesystems. OverlayFS may copy
  # the entire lower-layer file up just to create a hard link.
  case "$(stat -f -c %T "$dest" 2>/dev/null)" in
    ext2/ext3 | ext4 | xfs | btrfs | tmpfs | zfs) ;;
    *) return 0 ;;
  esac
  # Link completed regular files by their Git or LFS hash. ln -L follows
  # image-side blob links. A working-cache prune can then unlink its own
  # name without following a symlink back into the image. Existing entries
  # win, and files on other mounts fall through to the usual download.
  linked=$(LC_ALL=C find -L "$source" -maxdepth 1 -regextype posix-extended -type f -readable \
    -regex '.*/([0-9a-f]{40}|[0-9a-f]{64})' -exec ln -Lv -t "$dest" -- {} + 2>/dev/null | wc -l)
  if [ "$linked" -gt 0 ]; then mr_log "made $((linked)) image cache blobs available for $1"; fi
}

# Downloads the model at URL and sets MR_MODEL_PATH: to the file, to the
# directory an archive of one unpacked to, or, for the URL of a directory,
# to a directory holding its files. The optional second argument is a pinned
# GGUF cache key. The third selects the stock safetensors directory loader.
mr_download_model() {
  local url="$1" bare name file dir magic entries answered cached_path
  dir="$(mr_model_dir)"
  if [ -n "${MR_SOURCE_KEY:-}" ] && [ -f "$dir/.mr-complete" ]; then
    cached_path=$(cat "$dir/.mr-complete" 2>/dev/null)
    if [ -n "$cached_path" ] && [ -e "$cached_path" ]; then
      touch "$dir/.mr-complete" 2>/dev/null || true
      mr_log "reusing cached model weights at $cached_path"
      MR_MODEL_PATH="$cached_path"
      return 0
    fi
  fi
  # Native GGUF loaders accept the snapshot path directly, including its
  # siblings for split weights. Leave cached files in place.
  if [ -n "${2:-}" ]; then
    local root cached roots=("${HF_HUB_CACHE:-${HUGGINGFACE_HUB_CACHE:-${HF_HOME:-$MR_DATA/hf}/hub}}")
    if [ -z "${HF_HUB_CACHE:-}${HUGGINGFACE_HUB_CACHE:-}" ] && [ "${roots[0]}" = "$MR_DATA/hf/hub" ] &&
       [ -n "${MR_IMAGE_HUB_CACHE:-}" ] && [ "${roots[0]}" != "$MR_IMAGE_HUB_CACHE" ]; then
      roots+=("$MR_IMAGE_HUB_CACHE")
    fi
    for root in "${roots[@]}"; do
      cached="$root/$2"
      if [ -f "$cached" ] && [ -r "$cached" ] && [ "$(head -c 4 "$cached" 2>/dev/null)" = GGUF ]; then
        mr_log "using the pinned GGUF from the Hub cache"
        MR_MODEL_PATH="$cached"
        return 0
      fi
    done
  fi
  bare="${url%%[?#]*}"
  case "$bare" in
    */)
      mr_download_dir "$url" "" "${3:-}" || mr_fail "$MR_WHY"
      ;;
    *)
      name=$(basename "$bare")
      [ -n "$name" ] || name=model
      # A resumed or completed pinned download belongs to this revision.
      if [ -n "${2:-}" ]; then
        file="$MR_DATA/download/$2"
      elif [ -n "${MR_SOURCE_KEY:-}" ]; then
        file="$dir/$name"
      else
        file="$MR_DATA/download/$name"
      fi
      mr_phase downloading "$name" "$file.part"
      mr_fetch "$url" "$file"
      case $? in
        0) ;;
        2)
          # No file by that name. A directory is often written without the
          # slash that ends it.
          answered="$MR_HTTP"
          if ! mr_download_dir "$bare/${url#"$bare"}" "" "${3:-}"; then
            case "$MR_WHY" in
              "nothing could be listed"*) mr_fail "could not download the model from its source URL: its host answered $answered" ;;
              *) mr_fail "$MR_WHY" ;;
            esac
          fi
          file=""
          ;;
        *) mr_fail "could not download the model from its source URL" ;;
      esac
      ;;
  esac
  if [ -n "${file:-}" ]; then
    magic=$(head -c 4 "$file" | od -An -tx1 | tr -d ' \n')
    MR_MODEL_PATH="$file"
    if [ "$magic" = 47475546 ] || mr_is_basalt_pack || mr_is_ninfer; then
      : # Single-file GGUF, Basalt and NInfer weights are used as they are.
    elif [ "$magic" = 504b0304 ]; then
      mr_phase unpacking "$name"
      mkdir -p "$dir"
      unzip -q -o "$file" -d "$dir" 2>/dev/null ||
        python3 -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' "$file" "$dir" ||
        mr_fail "could not unpack the model archive"
      rm -f "$file"
      MR_MODEL_PATH="$dir"
    elif mr_is_tar "$file" "$magic"; then
      mr_phase unpacking "$name"
      mkdir -p "$dir"
      tar -xf "$file" -C "$dir" || mr_fail "could not unpack the model archive"
      rm -f "$file"
      MR_MODEL_PATH="$dir"
    elif head -c 2048 "$file" | grep -qiE '<(!doctype|html|head|title|\?xml|ListBucketResult)'; then
      # A redirect to the directory's own URL already fetched its index.
      # A different path or query may serve different files.
      local directory_url="$bare/${url#"$bare"}" first_page=""
      if [ "$MR_EFFECTIVE_URL" = "${directory_url%%#*}" ]; then
        first_page="$file"
      else
        rm -f "$file"
      fi
      mr_download_dir "$directory_url" "$first_page" "${3:-}" || mr_fail "$MR_WHY"
    fi
  fi
  # An archive of one folder is that folder, and so is a directory of one.
  if [ -d "$MR_MODEL_PATH" ]; then
    entries=("$MR_MODEL_PATH"/*)
    if [ "${#entries[@]}" -eq 1 ] && [ -d "${entries[0]}" ]; then MR_MODEL_PATH="${entries[0]}"; fi
  fi
  if [ -n "${MR_SOURCE_KEY:-}" ] && [ -n "${MR_MODEL_PATH:-}" ] && [ -e "$MR_MODEL_PATH" ]; then
    mkdir -p "$dir" 2>/dev/null || true
    printf '%s\n' "$MR_MODEL_PATH" > "$dir/.mr-complete" 2>/dev/null || true
  fi
}

# Downloads a LoRA adapter directory or archive into an isolated cache directory
# and sets MR_LORA_PATH without disturbing MR_MODEL_PATH or MR_SOURCE_KEY.
mr_download_lora() {
  local url="$1" key="$2" saved_key="${MR_SOURCE_KEY:-}" saved_path="${MR_MODEL_PATH:-}"
  MR_SOURCE_KEY="lora-$key"
  MR_MODEL_PATH=""
  mr_download_model "$url"
  mr_require_model_dir
  MR_LORA_PATH="$MR_MODEL_PATH"
  MR_SOURCE_KEY="$saved_key"
  MR_MODEL_PATH="$saved_path"
}

# For runtimes that load a model directory. With "gguf", one GGUF file will do too.
mr_require_model_dir() {
  [ -d "$MR_MODEL_PATH" ] && return 0
  if [ "${1:-}" = gguf ] && [ "$(head -c 4 "$MR_MODEL_PATH" | od -An -tx1 | tr -d ' \n')" = 47475546 ]; then
    return 0
  fi
  mr_fail "the source must be a directory of model files, or a tar or zip archive of one"
}

# The first eight bytes identify an NInfer v3 or v4 artifact. Exclude
# auxiliary shards, which cannot be loaded as the main model.
mr_is_ninfer() {
  [ -f "$MR_MODEL_PATH" ] || return 1
  case "$(head -c 8 "$MR_MODEL_PATH" | od -An -tx1 | tr -d ' \n')" in
    4e494e4645520003|4e494e4645520004) return 0 ;;
    *) return 1 ;;
  esac
}

mr_require_ninfer() {
  mr_is_ninfer || mr_fail "the model's source is not a single NInfer v3 or v4 artifact"
  if [ -n "${NINFER_SHA256:-}" ]; then
    printf '%s  %s\n' "$NINFER_SHA256" "$MR_MODEL_PATH" | sha256sum -c - ||
      mr_fail "the NInfer artifact does not match NINFER_SHA256"
  fi
}

mr_is_basalt_pack() {
  [ -f "$MR_MODEL_PATH" ] && [ "$(head -c 8 "$MR_MODEL_PATH" | od -An -tx1 | tr -d ' \n')" = 424153414c544d46 ]
}

mr_require_basalt() {
  mr_is_basalt_pack || mr_fail "the model's source is not a Basalt pack"
}

# For llama.cpp: of an archive or a directory, serve the largest GGUF file.
mr_pick_gguf() {
  local found
  [ -d "$MR_MODEL_PATH" ] || return 0
  found=$(find "$MR_MODEL_PATH" -type f -name '*.gguf' -printf '%s\t%p\n' | sort -rn | head -n 1 | cut -f 2-)
  [ -n "$found" ] || mr_fail "the model's source holds no .gguf file"
  MR_MODEL_PATH="$found"
}

# Work on whichever disk has the most room: clouds mount their big volume in
# different places.
MR_DATA=/tmp/modelrelay
mr_best=0
for mr_dir in /workspace /data /root /tmp; do
  if [ -d "$mr_dir" ] && [ -w "$mr_dir" ]; then
    mr_free=$(df -Pk "$mr_dir" 2>/dev/null | awk 'NR==2 {print $4}')
    if [ "${mr_free:-0}" -gt "$mr_best" ] 2>/dev/null; then
      mr_best=$mr_free
      MR_DATA="$mr_dir/modelrelay"
    fi
  fi
done
mkdir -p "$MR_DATA" 2>/dev/null || { MR_DATA=/tmp/modelrelay && mkdir -p "$MR_DATA"; }
MR_LOG="$MR_DATA/server.log"
MR_STATE="$MR_DATA/phase"
: > "$MR_LOG"
rm -f "$MR_DATA/failure"
MR_IMAGE_HUB_CACHE="${HF_HOME:-${XDG_CACHE_HOME:-${HOME:-/root}/.cache}/huggingface}/hub"
export MR_DATA HF_HOME="$MR_DATA/hf" LLAMA_CACHE="$MR_DATA/llama"
mr_phase boot "the container is up"
# The authenticated script fetch can carry the first report. Check in again
# after a slow fetch or setup (one boot heartbeat), on replay, or if the
# provider ID only became visible after the fetch.
MR_BOOT_REPORTED=@@BOOT_REPORTED@@
if [[ $MR_BOOT_REPORTED != 1 || ${1:-} != --boot-reported || ${2:-} != "$MR_CLOUD_ID" ||
      ${3:-} != [0-9] ]] || (( $3 + SECONDS >= 10 || $3 + SECONDS >= MR_DEADMAN_SECS )); then
  mr_beat
else
  MR_LAST_OK=$((MR_LAST_OK - $3))
fi

# The GPU: what the machine has is checked against what the model asks for,
# before anything large is downloaded for it. A listing can be wrong, and a
# server that finds too little memory says so only after the weights are
# down, in words that read as the model's own fault. A tenth is allowed for
# how cards and clouds round. Where nvidia-smi is missing or says nothing,
# nothing is checked.
if command -v nvidia-smi >/dev/null 2>&1; then
  mr_gpus=$(nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits 2>/dev/null |
    tr -d ' \r' | grep -E '^[0-9]+$' || true)
  if [ -n "$mr_gpus" ]; then
    mr_gpu_count=$(printf '%s\n' "$mr_gpus" | wc -l | tr -d ' ')
    mr_gpu_least=$(printf '%s\n' "$mr_gpus" | sort -n | head -n 1)
    MR_REPORTED_GPU_COUNT="$mr_gpu_count"
    MR_REPORTED_VRAM_GB="$(((mr_gpu_least + 512) / 1024))"
    mr_log "GPUs: $mr_gpu_count, the smallest with $mr_gpu_least MiB of memory"
    if [ "$MR_MIN_VRAM_GB" -gt 0 ]; then
      if [ "$mr_gpu_count" -lt "$MR_GPU_COUNT" ]; then
        mr_die "this machine has $mr_gpu_count GPU(s), not the $MR_GPU_COUNT it was rented for"
      fi
      if [ "$mr_gpu_least" -lt $((MR_MIN_VRAM_GB * 1024 * 9 / 10)) ]; then
        mr_die "this machine's GPU has $(((mr_gpu_least + 512) / 1024)) GB of memory, not the $MR_MIN_VRAM_GB GB the model asks for: the cloud listed it wrongly"
      fi
    fi
  fi
  mr_cuda_ver=$(nvidia-smi 2>/dev/null | sed -n 's/.*CUDA Version: \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p' | head -n 1)
  if [[ "$mr_cuda_ver" =~ ^([0-9]+)\.([0-9]+)$ ]]; then
    MR_REPORTED_CUDA_VERSION="$mr_cuda_ver"
    MR_REPORTED_CUDA_MAJOR="${BASH_REMATCH[1]}"
    mr_have_maj="${BASH_REMATCH[1]}"
    mr_have_min="${BASH_REMATCH[2]}"
  else
    mr_cuda=$(nvidia-smi 2>/dev/null | sed -n 's/.*CUDA Version: \([0-9][0-9]*\).*/\1/p' | head -n 1)
    if [[ "$mr_cuda" =~ ^[0-9]+$ ]]; then
      MR_REPORTED_CUDA_MAJOR="$mr_cuda"
      MR_REPORTED_CUDA_VERSION="${mr_cuda}.0"
      mr_have_maj="$mr_cuda"
      mr_have_min="0"
    else
      mr_have_maj=""
      mr_have_min=""
    fi
  fi
  if [ -n "${MR_MIN_CUDA_VERSION:-}" ] && [ -n "$mr_have_maj" ]; then
    if [[ "$MR_MIN_CUDA_VERSION" =~ ^([0-9]+)\.([0-9]+)$ ]]; then
      mr_need_maj="${BASH_REMATCH[1]}"
      mr_need_min="${BASH_REMATCH[2]}"
    elif [[ "$MR_MIN_CUDA_VERSION" =~ ^([0-9]+)$ ]]; then
      mr_need_maj="${BASH_REMATCH[1]}"
      mr_need_min="0"
    else
      mr_need_maj=""
      mr_need_min=""
    fi
    if [ -n "$mr_need_maj" ] &&
       [ $((10#$mr_have_maj * 100 + 10#$mr_have_min)) -lt $((10#$mr_need_maj * 100 + 10#$mr_need_min)) ]; then
      mr_die "this machine's NVIDIA driver supports CUDA $MR_REPORTED_CUDA_VERSION, but the model requires CUDA $MR_MIN_CUDA_VERSION"
    fi
  fi
fi

# The worker: one already in the image, or else downloaded.
# Older workers start Tokio even for --version. Limit only the probe.
mr_worker_ok() { TOKIO_WORKER_THREADS=1 "$1" --version >/dev/null 2>&1; }
MR_WORKER=$(command -v modelrelay-worker 2>/dev/null || true)
if [ -z "$MR_WORKER" ] || ! mr_worker_ok "$MR_WORKER"; then
  MR_WORKER=""
  if [ -x "$MR_DATA/modelrelay-worker" ] && mr_worker_ok "$MR_DATA/modelrelay-worker"; then
    MR_WORKER="$MR_DATA/modelrelay-worker"
  fi
fi
if [ -z "$MR_WORKER" ]; then
  for mr_url in ${MR_WORKER_URLS[@]+"${MR_WORKER_URLS[@]}"}; do
    mr_auth=()
    case "$mr_url" in "$MR_RELAY"/*) mr_auth=(-H "Authorization: Bearer $MR_TOKEN") ;; esac
    if curl -fsSL --retry 3 -m 900 ${mr_auth[@]+"${mr_auth[@]}"} -o "$MR_DATA/modelrelay-worker" "$mr_url" &&
      chmod +x "$MR_DATA/modelrelay-worker" && mr_worker_ok "$MR_DATA/modelrelay-worker"; then
      MR_WORKER="$MR_DATA/modelrelay-worker"
      break
    fi
    mr_log "no usable worker binary at $mr_url"
  done
  if [ -z "$MR_WORKER" ]; then
    # Every binary tried was built for x86-64. On another CPU none could
    # run, and that is the thing to say.
    mr_cpu=$(uname -m 2>/dev/null || true)
    case "$mr_cpu" in
      x86_64 | amd64 | "") mr_die "could not get a modelrelay-worker binary that runs in this image" ;;
      *) mr_die "this machine's CPU is $mr_cpu, and the fleet's worker runs on x86-64 only" ;;
    esac
  fi
fi

# The model server runs in a subshell, so its environment, its working
# directory, and its failures stay its own.
mr_serve() {
  set +u
  mr_fail() {
    mr_log "FAILED: $*"
    echo "$*" > "$MR_DATA/failure"
    exit 1
  }
  if [ "${MR_GENERATION:-1}" -gt 1 ]; then mr_prune_cache; fi
@@EXPORTS@@
@@PREPARE@@
@@SETUP@@
  mr_phase loading "starting the model server"
  exec @@COMMAND@@
}
(mr_serve) >> "$MR_LOG" 2>&1 &
MR_SERVER_PID=$!

mr_healthy() {
  local code
  code=$(curl -s -o /dev/null -m 5 -w '%{http_code}' "http://127.0.0.1:$MR_PORT$MR_HEALTH_PATH" 2>/dev/null) || return 1
  if [ "$MR_HEALTH_LENIENT" = 1 ]; then
    [ "$code" -ge 100 ] && [ "$code" -lt 500 ]
  else
    [ "$code" -ge 200 ] && [ "$code" -lt 300 ]
  fi
}

mr_ticks=0
until mr_healthy; do
  if ! kill -0 "$MR_SERVER_PID" 2>/dev/null; then
    mr_reason=$(cat "$MR_DATA/failure" 2>/dev/null)
    mr_die "${mr_reason:-the model server exited before it was ready}"
  fi
  mr_ticks=$((mr_ticks + 1))
  if [ $((mr_ticks % 5)) -eq 0 ]; then mr_beat; fi
  sleep 2
done

# The worker joins with this instance's join token, which it presents where
# any other worker presents an API key. WORKER_SECRET is the name workers up
# to 0.1.15 read it from.
#
# The `*` after the model's name has the worker read the server's own model
# list and pass on what it says of the model: its context length above all.
# The relay's model list says the same, and keeps saying it when this
# machine has gone. With a name alone the worker never asks. The relay holds
# the worker to the one model whatever else the server lists.
mr_start_worker() {
  local worker_token="${MR_WORKER_TOKEN:-$MR_TOKEN}"
  PROXY_URL="$MR_RELAY" MODELRELAY_API_KEY="$worker_token" WORKER_SECRET="$worker_token" \
    WORKER_NAME="$MR_INSTANCE" MODELS="${MR_SERVED_MODELS:-$MR_MODEL_ID},*" \
    BACKEND_URL="http://127.0.0.1:$MR_PORT" MAX_CONCURRENCY="$MR_CONCURRENCY" \
    "$MR_WORKER" >> "$MR_DATA/worker.log" 2>&1 &
  MR_WORKER_PID=$!
}
mr_start_worker
mr_phase ready "the model server is up and the worker is connecting"

mr_restarts=0
while true; do
  if ! kill -0 "$MR_SERVER_PID" 2>/dev/null; then mr_die "the model server stopped"; fi
  if ! kill -0 "$MR_WORKER_PID" 2>/dev/null; then
    mr_restarts=$((mr_restarts + 1))
    if [ "$mr_restarts" -gt 20 ]; then mr_die "the worker keeps exiting" "$MR_DATA/worker.log"; fi
    mr_log "the worker exited; starting it again"
    mr_start_worker
  fi
  mr_beat
  sleep 5
done
"#;

#[cfg(test)]
#[path = "bootstrap_download_tests.rs"]
mod download_tests;

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use modelrelay_protocol::fleet_api::{RuntimeKind, VirtualModelSpec};

    use super::*;
    use crate::runtime::plan;

    fn spec(runtime: RuntimeKind, source: &str) -> VirtualModelSpec {
        serde_json::from_value(serde_json::json!({
            "model_id": "acme/chat",
            "runtime": runtime,
            "source": source,
        }))
        .expect("spec")
    }

    /// `bash -n` parses a script without running it.
    fn assert_parses(script: &str) {
        let mut child = Command::new("bash")
            .arg("-n")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("bash is needed for this test");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(script.as_bytes())
            .expect("write");
        let output = child.wait_with_output().expect("bash -n");
        assert!(
            output.status.success(),
            "bash rejected the script: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn stage1_is_small_enough_for_every_cloud() {
        let script = stage1(
            "https://relay.example.com",
            "mrj_0123456789abcdef0123456789abcdef0123456789abcdef",
            "i-0123456789abcdef",
        );
        assert_parses(&script);
        // Vast caps a start script at 4,048 characters.
        assert!(script.len() < 2000, "stage 1 is {} bytes", script.len());
        // Clore carries it base64-encoded in at most 30 values of 1,536.
        assert!(script.len().div_ceil(3) * 4 < 4 * 1536);
        assert!(script.contains("R='https://relay.example.com'"));
        assert!(script.contains("/v1/fleet/bootstrap?instance=$I"));
    }

    #[test]
    fn goodbye_parses() {
        assert_parses(&goodbye());
    }

    #[test]
    fn stage2_parses_for_every_runtime() {
        let mut docker = spec(RuntimeKind::Dockerfile, "https://example.com/weights.tar");
        docker.dockerfile = Some(
            "FROM python:3.12\nENV MODE=fast\nWORKDIR /srv\nCOPY <<EOF /srv/app.py\nprint('hi')\nEOF\n\
             RUN pip install flask\nCMD [\"python3\", \"/srv/app.py\"]\n"
                .to_string(),
        );
        let mut with_env = spec(RuntimeKind::Vllm, "org/model");
        with_env.env = BTreeMap::from([("QUOTE".to_string(), "it's @@TOKEN@@".to_string())]);
        let specs = [
            with_env,
            spec(RuntimeKind::Vllm, "https://example.com/ckpt.tar.gz"),
            spec(RuntimeKind::Sglang, "org/model@rev"),
            spec(RuntimeKind::LlamaCpp, "org/repo-GGUF:Q4_K_M"),
            spec(RuntimeKind::LlamaCpp, "https://example.com/model.gguf"),
            spec(RuntimeKind::Ninfer, "org/model/file.ninfer@v1"),
            spec(
                RuntimeKind::Ninfer,
                "unsloth/Muse-Glimmer-1.5-30B-GGUF/Muse-Glimmer-1.5-30B-UD-IQ4_XS.gguf@3fd47b689ebdc2e160b537717cae869a85e1811a",
            ),
            spec(RuntimeKind::Basalt, "org/model/file.basalt@v1"),
            spec(RuntimeKind::TensorRtLlm, "https://example.com/model/"),
            spec(RuntimeKind::TensorRtLlm, "org/model@v2"),
            docker,
        ];
        for spec in specs {
            let plan = plan(&spec).expect("plan");
            let urls = vec![
                "https://relay.example.com/v1/fleet/worker".to_string(),
                "https://example.com/modelrelay-worker-linux-amd64".to_string(),
            ];
            let served = spec.served_models();
            let script = stage2(&BootSpec {
                relay_url: "https://relay.example.com",
                token: "mrj_secret",
                worker_token: None,
                instance_id: "i-1",
                model_id: &spec.model_id,
                served_models: &served,
                generation: 1,
                source_cache_key: None,
                plan: &plan,
                hf_token: Some("hf_abc"),
                worker_urls: &urls,
                deadman_secs: 1800,
                gpu_count: 1,
                min_vram_gb: 24,
                min_cuda_version: None,
            });
            assert_parses(&script);
            assert!(
                !script.contains("@@PORT"),
                "a marker was left in the script"
            );
            assert!(script.contains("MR_TOKEN='mrj_secret'"));
            assert!(script.contains("export HF_TOKEN='hf_abc'"));
            assert!(script.contains(&format!("exec {}", plan.command)));
            // The words the relay looks for before it reads the log for a cause.
            assert!(script.contains(crate::diagnose::SERVER_EXITED));
        }
    }

    #[test]
    fn substituted_text_is_not_searched_for_markers() {
        let mut spec = spec(RuntimeKind::Vllm, "org/model");
        spec.env = BTreeMap::from([("NOTE".to_string(), "@@TOKEN@@".to_string())]);
        let plan = plan(&spec).expect("plan");
        let script = stage2(&BootSpec {
            relay_url: "https://relay.example.com",
            token: "mrj_secret",
            worker_token: Some("mrj_worker_gen2"),
            instance_id: "i-1",
            model_id: "acme/chat",
            served_models: &[],
            generation: 2,
            source_cache_key: Some("abc123"),
            plan: &plan,
            hf_token: None,
            worker_urls: &[],
            deadman_secs: 1800,
            gpu_count: 1,
            min_vram_gb: 24,
            min_cuda_version: None,
        });
        assert!(script.contains("export NOTE='@@TOKEN@@'"));
        assert!(script.contains("MR_WORKER_TOKEN='mrj_worker_gen2'"));
        assert!(script.contains("MR_GENERATION=2"));
        assert!(!script.contains("HF_TOKEN="));
    }

    #[test]
    fn the_source_failures_that_hold_a_model_are_ones_the_script_reports() {
        for problem in crate::diagnose::SOURCE_PROBLEMS {
            assert!(STAGE2.contains(problem), "the script never says: {problem}");
        }
    }

    /// What the step that gets the worker reports, run by bash as a machine
    /// runs it, on a machine with this CPU where no download gives a binary
    /// that runs.
    fn the_worker_step_reports(cpu: &str) -> String {
        let start = STAGE2
            .find("# The worker: one already in the image")
            .expect("the step that gets the worker");
        let end = STAGE2
            .find("# The model server runs in a subshell")
            .expect("the step after it");
        let script = format!(
            "set -u\n\
             mr_die() {{ printf '%s' \"$1\"; exit 3; }}\n\
             mr_log() {{ :; }}\n\
             uname() {{ echo {cpu}; }}\n\
             curl() {{ return 22; }}\n\
             MR_WORKER_URLS=(https://example.com/modelrelay-worker-linux-amd64)\n\
             MR_RELAY=https://relay.example.com\n\
             MR_TOKEN=mrj_secret\n\
             MR_DATA=/nonexistent\n\
             PATH=/nonexistent\n\
             {}\n\
             printf 'went on'\n",
            &STAGE2[start..end]
        );
        let mut child = Command::new("bash")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("bash is needed for this test");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(script.as_bytes())
            .expect("write");
        let output = child.wait_with_output().expect("bash");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// With a model's name alone a worker never asks its server what it
    /// says of the model, and the relay's model list could not say how long
    /// a context the model takes. The `*` has it ask.
    #[test]
    fn the_worker_is_started_to_read_its_servers_own_model_list() {
        let start = STAGE2
            .find("mr_start_worker() {")
            .expect("the function that starts the worker");
        let end = start + STAGE2[start..].find("\n}\n").expect("its end") + 3;
        let printed = bash_prints(&format!(
            "set -u\n\
             MR_DATA=$(mktemp -d)\n\
             MR_RELAY=https://relay.example.com MR_TOKEN=mrj_secret MR_INSTANCE=i-1\n\
             MR_MODEL_ID='acme/chat' MR_PORT=8000 MR_CONCURRENCY=4\n\
             fake_worker() {{ printf '%s as %s' \"$MODELS\" \"$WORKER_NAME\"; }}\n\
             MR_WORKER=fake_worker\n\
             {}\n\
             mr_start_worker\n\
             wait\n\
             cat \"$MR_DATA/worker.log\"\n\
             rm -rf \"$MR_DATA\"\n",
            &STAGE2[start..end]
        ));
        assert_eq!(printed, "acme/chat,* as i-1");
    }

    /// Runs `script` in bash and returns what it printed.
    fn bash_prints(script: &str) -> String {
        let mut child = Command::new("bash")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("bash is needed for this test");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(script.as_bytes())
            .expect("write");
        let output = child.wait_with_output().expect("bash");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// What the step that looks at the GPU reports, run by bash as a machine
    /// runs it, for a model that asks for `count` GPUs of `need_gb` each, on
    /// a machine whose `nvidia-smi` is the body `smi`.
    fn the_gpu_step_reports(need_gb: u32, count: u32, smi: Option<&str>) -> String {
        let start = STAGE2
            .find("# The GPU: what the machine has")
            .expect("the step that looks at the GPU");
        let end = STAGE2
            .find("# The worker: one already in the image")
            .expect("the step after it");
        let smi = smi.map_or_else(
            // No nvidia-smi anywhere, and nothing else either.
            || "PATH=/nonexistent\n".to_string(),
            |body| format!("nvidia-smi() {{ {body}; }}\n"),
        );
        bash_prints(&format!(
            "set -u\n\
             mr_die() {{ printf '%s' \"$1\"; exit 3; }}\n\
             mr_log() {{ :; }}\n\
             {smi}\
             MR_MIN_VRAM_GB={need_gb}\n\
             MR_GPU_COUNT={count}\n\
             {}\n\
             printf 'went on'\n",
            &STAGE2[start..end]
        ))
    }

    #[test]
    fn a_machine_whose_gpu_is_smaller_than_listed_is_told_so_before_anything_is_downloaded() {
        // A mining card listed with 64 GB that has eight.
        assert_eq!(
            the_gpu_step_reports(48, 1, Some("echo 8192")),
            "this machine's GPU has 8 GB of memory, not the 48 GB the model asks for: \
             the cloud listed it wrongly"
        );
        assert_eq!(
            the_gpu_step_reports(48, 1, Some("echo 40960")),
            "this machine's GPU has 40 GB of memory, not the 48 GB the model asks for: \
             the cloud listed it wrongly"
        );
        // Cards of the size asked for, as they report themselves: a little
        // under the round number, and padded with spaces.
        for (need, smi) in [
            (48, "echo ' 49140'"),
            (48, "echo 46068"),
            (24, "echo 24564"),
            (80, "echo 81559"),
            (16, "printf '16380\\r\\n'"),
        ] {
            assert_eq!(the_gpu_step_reports(need, 1, Some(smi)), "went on", "{smi}");
        }
    }

    #[test]
    fn a_machine_with_fewer_gpus_than_rented_is_told_so() {
        assert_eq!(
            the_gpu_step_reports(24, 2, Some("echo 24564")),
            "this machine has 1 GPU(s), not the 2 it was rented for"
        );
        assert_eq!(
            the_gpu_step_reports(24, 2, Some("printf '24564\\n24564\\n'")),
            "went on"
        );
        // The smallest card is the one that counts.
        assert_eq!(
            the_gpu_step_reports(24, 2, Some("printf '24564\\n11264\\n'")),
            "this machine's GPU has 11 GB of memory, not the 24 GB the model asks for: \
             the cloud listed it wrongly"
        );
    }

    #[test]
    fn a_machine_that_cannot_say_what_gpu_it_has_is_not_judged() {
        // No nvidia-smi in the image.
        assert_eq!(the_gpu_step_reports(48, 1, None), "went on");
        // One that fails, or answers with no number.
        assert_eq!(the_gpu_step_reports(48, 1, Some("return 9")), "went on");
        assert_eq!(the_gpu_step_reports(48, 1, Some("echo '[N/A]'")), "went on");
        // A model that asks for no particular memory.
        assert_eq!(the_gpu_step_reports(0, 1, Some("echo 8192")), "went on");
    }

    #[test]
    fn min_cuda_version_rejects_older_driver_before_downloading_weights() {
        let start = STAGE2
            .find("# The GPU: what the machine has")
            .expect("the step that looks at the GPU");
        let end = STAGE2
            .find("# The worker: one already in the image")
            .expect("the step after it");
        let run = |need_cuda: &str, reported_cuda: &str| {
            bash_prints(&format!(
                "set -u\n\
                 mr_die() {{ printf '%s' \"$1\"; exit 3; }}\n\
                 mr_log() {{ :; }}\n\
                 nvidia-smi() {{ if [ \"$#\" -gt 0 ]; then echo 24564; else echo '| NVIDIA-SMI 550.90 Driver Version: 550.90 CUDA Version: {reported_cuda} |'; fi; }}\n\
                 MR_MIN_VRAM_GB=16\n\
                 MR_GPU_COUNT=1\n\
                 MR_MIN_CUDA_VERSION='{need_cuda}'\n\
                 {}\n\
                 printf 'went on'\n",
                &STAGE2[start..end]
            ))
        };
        assert_eq!(
            run("12.8", "12.4"),
            "this machine's NVIDIA driver supports CUDA 12.4, but the model requires CUDA 12.8"
        );
        assert_eq!(
            run("12.8", "12.6"),
            "this machine's NVIDIA driver supports CUDA 12.6, but the model requires CUDA 12.8"
        );
        assert_eq!(run("12.8", "12.8"), "went on");
        assert_eq!(run("12.8", "13.0"), "went on");
    }

    #[test]
    fn stage1_tries_again_to_install_curl_when_the_first_try_fails() {
        let script = stage1("https://relay.example.com", "mrj_secret", "i-1");
        // An image with no curl, where the first install fails, as when the
        // container's network is not up yet, and the second works.
        let printed = bash_prints(&format!(
            "have_curl=0; installs=0; slept=0\n\
             command() {{ if [ \"$1\" = -v ] && [ \"$2\" = curl ]; then [ \"$have_curl\" = 1 ]; \
             else builtin command \"$@\"; fi; }}\n\
             apt-get() {{ if [ \"$1\" = install ]; then installs=$((installs + 1)); \
             [ \"$installs\" -ge 2 ] && have_curl=1 && return 0; return 1; fi; return 0; }}\n\
             apk() {{ return 1; }}; dnf() {{ return 1; }}; yum() {{ return 1; }}\n\
             curl() {{ [ \"$have_curl\" = 1 ] || {{ printf 'curl was run before it was there'; \
             exit 9; }}; return 0; }}\n\
             sleep() {{ slept=$((slept + 1)); }}\n\
             exec() {{ printf 'stage 2 after %s installs and %s waits' \"$installs\" \"$slept\"; \
             exit 0; }}\n\
             {script}"
        ));
        assert_eq!(printed, "stage 2 after 2 installs and 1 waits");
    }

    #[test]
    fn stage1_reports_the_same_provider_id_it_passes_to_stage2() {
        let script = stage1("https://relay.example", "mrj_test", "i-1");
        let too_long = "x".repeat(81);
        for (provided, expected) in [("pod-1", "pod-1"), ("bad/id", ""), (&too_long, "")] {
            let output = bash_prints(&format!(
                r#"RUNPOD_POD_ID={provided}
curl() {{
  while (( $# )); do
    if [[ $1 == --data-urlencode ]]; then echo "$2"; fi
    shift
  done
}}
exec() {{
  if [[ $1 == bash && $2 == /tmp/mr-stage2.sh && $5 == [0-9]* ]]; then
    echo "$3:$4"
  fi
  exit
}}
{script}"#
            ));
            assert_eq!(
                output,
                format!("cloud_id={expected}\n--boot-reported:{expected}\n")
            );
        }
    }

    #[test]
    fn only_a_fresh_acknowledged_boot_report_skips_the_first_heartbeat() {
        let (_, after_phase) = STAGE2
            .split_once("mr_phase boot \"the container is up\"")
            .unwrap();
        let (check, _) = after_phase.split_once("# The GPU:").unwrap();
        for (ack, args, elapsed, deadman, expected) in [
            ("1", "--boot-reported pod-1 1", 2, 1800, " last=99"),
            ("1", "--boot-reported pod-1 1", 9, 1800, "beat last=100"),
            ("1", "--boot-reported pod-1 10", 0, 1800, "beat last=100"),
            ("1", "--boot-reported pod-1 1", 1, 2, "beat last=100"),
            ("1", "--boot-reported '' 1", 0, 1800, "beat last=100"),
            ("0", "--boot-reported pod-1 1", 0, 1800, "beat last=100"),
            ("1", "", 0, 1800, "beat last=100"),
        ] {
            let output = bash_prints(&format!(
                "set -u\nset -- {args}\nMR_CLOUD_ID=pod-1 MR_LAST_OK=100 MR_DEADMAN_SECS={deadman}\n\
                 mr_beat() {{ printf beat; }}\nSECONDS={elapsed}\n{}\nprintf ' last=%s' \"$MR_LAST_OK\"",
                check.replace("@@BOOT_REPORTED@@", ack)
            ));
            assert_eq!(output, expected, "{ack} {args} {elapsed} {deadman}");
        }
    }

    #[test]
    fn a_machine_that_is_not_x86_is_told_so_when_no_worker_runs_there() {
        assert_eq!(
            the_worker_step_reports("aarch64"),
            "this machine's CPU is aarch64, and the fleet's worker runs on x86-64 only"
        );
        assert_eq!(
            the_worker_step_reports("x86_64"),
            "could not get a modelrelay-worker binary that runs in this image"
        );
    }

    #[test]
    fn a_models_files_are_written_byte_for_byte_before_the_server_starts() {
        let template =
            "{%- for m in messages %}\n  {{ m['content'] }} \\n $HOME `id` \"q\"\n{%- endfor %}";
        let files = BTreeMap::from([
            ("chat-template.jinja".to_string(), template.to_string()),
            ("no-newline.txt".to_string(), "one line".to_string()),
            ("trailing.txt".to_string(), "ends with two\n\n".to_string()),
            ("empty".to_string(), String::new()),
            (
                "marked.txt".to_string(),
                "@@TOKEN@@ 模型 %s %d \\0".to_string(),
            ),
        ]);

        // On the machine: in the script, ahead of the model and the server.
        let mut spec = spec(RuntimeKind::Vllm, "org/model");
        spec.files.clone_from(&files);
        spec.args = vec![
            "--chat-template".to_string(),
            format!("{MODEL_FILES_DIR}/chat-template.jinja"),
        ];
        let plan = plan(&spec).expect("plan");
        let script = stage2(&BootSpec {
            relay_url: "https://relay.example.com",
            token: "mrj_secret",
            worker_token: None,
            instance_id: "i-1",
            model_id: "acme/chat",
            served_models: &[],
            generation: 1,
            source_cache_key: None,
            plan: &plan,
            hf_token: None,
            worker_urls: &[],
            deadman_secs: 1800,
            gpu_count: 1,
            min_vram_gb: 24,
            min_cuda_version: None,
        });
        assert_parses(&script);
        let written = script
            .find("> '/tmp/mr-files/chat-template.jinja'")
            .expect("the file is written");
        let served = script.find("  exec vllm serve").expect("the server starts");
        assert!(written < served);
        assert!(script.contains("export MR_FILES='/tmp/mr-files'"));
        assert!(script.contains("--chat-template /tmp/mr-files/chat-template.jinja"));
        // What a file says is not taken for one of the script's own markers.
        assert!(
            script.contains("printf '%s' '@@TOKEN@@ 模型 %s %d \\0' > '/tmp/mr-files/marked.txt'")
        );

        // And what bash writes is what was given.
        let dir = std::env::temp_dir().join(format!("mr-files-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run = format!(
            "mr_fail() {{ echo \"$*\" >&2; exit 1; }}\n{}",
            write_files(dir.to_str().expect("path"), &files)
        );
        let output = Command::new("bash")
            .arg("-c")
            .arg(&run)
            .output()
            .expect("bash is needed for this test");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for (name, content) in &files {
            let on_disk = std::fs::read_to_string(dir.join(name)).expect("written");
            assert_eq!(&on_disk, content, "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);

        // No files, nothing written.
        assert_eq!(write_files("/tmp/mr-files", &BTreeMap::new()), "");
    }

    #[test]
    fn stage2_standby_parses_and_reloads_on_directive() {
        let script = stage2_standby(&StandbySpec {
            relay_url: "https://relay.example.com",
            token: "mrj_secret",
            instance_id: "i-1",
            generation: 3,
            deadman_secs: 1800,
        });
        assert_parses(&script);
        assert!(script.contains("MR_GENERATION=3"));
        assert!(script.contains("phase=standby"));
        assert!(script.contains("reload) mr_reload"));

        // Run standby script with mocked curl returning "reload" on first poll.
        let output = bash_prints(&format!(
            r#"curl() {{
  local out="" url=""
  while (( $# )); do
    case "$1" in
      -o) out="$2"; shift 2 ;;
      http*) url="$1"; shift ;;
      *) shift ;;
    esac
  done
  if [[ "$url" == */v1/fleet/report ]]; then
    printf 'reload' > "$out"
    printf '200'
  else
    printf 'echo reloaded-ok\n' > "$out"
  fi
}}
exec() {{
  printf 'EXEC:%s:%s:%s\n' "$1" "$2" "$3"
  exit 0
}}
sleep() {{ :; }}
{script}"#
        ));
        assert!(
            output.contains("EXEC:bash:/tmp/mr-stage2.sh:--reloaded"),
            "unexpected output: {output}"
        );
    }

    #[test]
    fn mr_stop_tree_terminates_nested_descendant_processes() {
        let start = STAGE2.find("mr_descendants() {").expect("mr_descendants");
        let end = STAGE2
            .find("# Ends this rental from the inside")
            .expect("after mr_stop_tree");
        let snippet = &STAGE2[start..end];
        let output = bash_prints(&format!(
            r#"set -u
{snippet}
tmp=$(mktemp -d)
(
  (
    sleep 30 &
    echo $! > "$tmp/grandchild.pid"
    wait
  ) &
  echo $! > "$tmp/child.pid"
  wait
) &
parent=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
  [ -s "$tmp/grandchild.pid" ] && break
  sleep 0.05
done
child=$(cat "$tmp/child.pid")
grandchild=$(cat "$tmp/grandchild.pid")
mr_stop_tree "$parent"
sleep 0.1
alive=0
kill -0 "$parent" 2>/dev/null && alive=$((alive + 1))
kill -0 "$child" 2>/dev/null && alive=$((alive + 1))
kill -0 "$grandchild" 2>/dev/null && alive=$((alive + 1))
printf 'alive=%s\n' "$alive"
rm -rf "$tmp"
"#
        ));
        assert_eq!(output.trim(), "alive=0");
    }

    #[test]
    fn mr_model_dir_isolates_url_caches_by_source_key() {
        let start = STAGE2.find("mr_model_dir() {").expect("mr_model_dir");
        let end = STAGE2
            .find("# Evicts oldest cached")
            .expect("after mr_model_dir");
        let snippet = &STAGE2[start..end];
        let output = bash_prints(&format!(
            "set -u\nMR_DATA=/data/mr\n{snippet}\n\
             MR_SOURCE_KEY='' ; printf 'default=%s\\n' \"$(mr_model_dir)\"\n\
             MR_SOURCE_KEY='abc123' ; printf 'keyed=%s\\n' \"$(mr_model_dir)\"\n"
        ));
        assert_eq!(
            output,
            "default=/data/mr/model\nkeyed=/data/mr/models/abc123\n"
        );
    }
}
