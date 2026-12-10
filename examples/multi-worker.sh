#!/usr/bin/env bash
# Example: several workers of one account serving different models
#
# Assumes the relay and its dashboard are already running (from the repository
# root: `cp .env.example .env`, set the two secrets, `docker compose up -d`).
#
# Each worker connects to its own local backend (llama-server or similar).
# Workers can run on different machines — just point PROXY_URL at the
# relay. This example runs all three on localhost for demonstration.
#
# Layout used here:
#   Worker A: llama3.2:3b   served by a backend on port 8001
#   Worker B: llama3.2:1b   served by a backend on port 8002
#   Worker C: llama3.2:3b   second replica for the same model (load balancing)
#
# The relay queues requests and distributes them across workers that advertise
# the requested model. No client-side changes are needed when workers come or go.
#
# Every worker joins with an API key of your account, and all three here use
# the same one, so they serve the same account. Make an account on the
# dashboard (http://localhost:8081), copy a key from its API Keys tab, and
# run:
#   MODELRELAY_API_KEY=mr_live_... ./examples/multi-worker.sh

set -euo pipefail

PROXY_URL="${PROXY_URL:-http://127.0.0.1:8080}"

if [[ -z "${MODELRELAY_API_KEY:-}" ]]; then
    echo "MODELRELAY_API_KEY is not set." >&2
    echo "Make an account on the dashboard, copy a key from its API Keys tab, and run:" >&2
    echo "  MODELRELAY_API_KEY=mr_live_... $0" >&2
    exit 1
fi
# Each worker reads the key from MODELRELAY_API_KEY, so it does not show in
# the process list.
export MODELRELAY_API_KEY

# Build if needed
if [[ ! -f target/release/modelrelay-worker ]]; then
    echo "Building modelrelay-worker..."
    cargo build --release -p modelrelay-worker
fi

# Worker A — llama3.2:3b on port 8001
echo "Starting worker-a (llama3.2:3b, backend :8001) ..."
./target/release/modelrelay-worker \
    --proxy-url "$PROXY_URL" \
    --backend-url "http://127.0.0.1:8001" \
    --models "llama3.2:3b" \
    --worker-name "worker-a" \
    --max-concurrency 2 &
WORKER_A_PID=$!

# Worker B — llama3.2:1b on port 8002
echo "Starting worker-b (llama3.2:1b, backend :8002) ..."
./target/release/modelrelay-worker \
    --proxy-url "$PROXY_URL" \
    --backend-url "http://127.0.0.1:8002" \
    --models "llama3.2:1b" \
    --worker-name "worker-b" \
    --max-concurrency 4 &
WORKER_B_PID=$!

# Worker C — second replica for llama3.2:3b (same model, different backend port)
echo "Starting worker-c (llama3.2:3b replica, backend :8003) ..."
./target/release/modelrelay-worker \
    --proxy-url "$PROXY_URL" \
    --backend-url "http://127.0.0.1:8003" \
    --models "llama3.2:3b" \
    --worker-name "worker-c" \
    --max-concurrency 2 &
WORKER_C_PID=$!

echo ""
echo "Workers: $WORKER_A_PID (worker-a), $WORKER_B_PID (worker-b), $WORKER_C_PID (worker-c)"
echo ""
echo "Requests for llama3.2:3b are distributed between worker-a and worker-c."
echo "Requests for llama3.2:1b go to worker-b."
echo ""
echo "Test, with the same key:"
echo "  curl ${PROXY_URL%/}/v1/chat/completions \\"
echo "    -H \"Authorization: Bearer \$MODELRELAY_API_KEY\" \\"
echo "    -H 'Content-Type: application/json' \\"
echo "    -d '{\"model\": \"llama3.2:3b\", \"messages\": [{\"role\": \"user\", \"content\": \"Hi\"}]}'"
echo ""
echo "Press Ctrl-C to stop all workers."

trap 'kill $WORKER_A_PID $WORKER_B_PID $WORKER_C_PID 2>/dev/null; exit' INT TERM
wait
