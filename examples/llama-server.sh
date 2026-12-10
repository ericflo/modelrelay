#!/usr/bin/env bash
# Example: a modelrelay-worker pointing at a local llama-server
#
# Assumes the relay and its dashboard are already running (from the repository
# root: `cp .env.example .env`, set the two secrets, `docker compose up -d`)
# and that llama-server (from llama.cpp) is running on port 8000:
#   llama-server -m /path/to/model.gguf --host 127.0.0.1 --port 8000
#
# The worker joins with an API key of your account. Make an account on the
# dashboard (http://localhost:8081), copy a key from its API Keys tab, and
# run:
#   MODELRELAY_API_KEY=mr_live_... ./examples/llama-server.sh
#
# Adjust PROXY_URL, BACKEND_URL and MODELS to match your setup.

set -euo pipefail

PROXY_URL="${PROXY_URL:-http://127.0.0.1:8080}"
BACKEND_URL="${BACKEND_URL:-http://127.0.0.1:8000}"
MODELS="${MODELS:-llama3.2:3b}"
WORKER_NAME="${WORKER_NAME:-local-gpu}"

if [[ -z "${MODELRELAY_API_KEY:-}" ]]; then
    echo "MODELRELAY_API_KEY is not set." >&2
    echo "Make an account on the dashboard, copy a key from its API Keys tab, and run:" >&2
    echo "  MODELRELAY_API_KEY=mr_live_... $0" >&2
    exit 1
fi
export MODELRELAY_API_KEY

# Build if needed
if [[ ! -f target/release/modelrelay-worker ]]; then
    echo "Building modelrelay-worker..."
    cargo build --release -p modelrelay-worker
fi

echo "Starting modelrelay-worker for models: $MODELS ..."
echo ""
echo "Test from another terminal, with the same key:"
echo "  curl ${PROXY_URL%/}/v1/chat/completions \\"
echo "    -H \"Authorization: Bearer \$MODELRELAY_API_KEY\" \\"
echo "    -H 'Content-Type: application/json' \\"
echo "    -d '{\"model\": \"${MODELS%%,*}\", \"messages\": [{\"role\": \"user\", \"content\": \"Hello!\"}], \"stream\": false}'"
echo ""
echo "Press Ctrl-C to stop."
echo ""

# The worker reads the key from MODELRELAY_API_KEY, so it does not show in
# the process list.
exec ./target/release/modelrelay-worker \
    --proxy-url "$PROXY_URL" \
    --backend-url "$BACKEND_URL" \
    --models "$MODELS" \
    --worker-name "$WORKER_NAME"
