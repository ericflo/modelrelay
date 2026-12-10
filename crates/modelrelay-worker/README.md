# modelrelay-worker

Worker daemon that connects to the relay and forwards LLM inference requests to a local backend (llama-server, Ollama, vLLM, etc.). Part of the [ModelRelay](https://github.com/ericflo/modelrelay) system.

## Install

```bash
cargo install modelrelay-worker
```

Or download pre-built binaries from [GitHub Releases](https://github.com/ericflo/modelrelay/releases).

## Usage

A worker joins the relay with an API key of the account it serves. Make one on the dashboard's **API Keys** tab.

```bash
modelrelay-worker \
  --proxy-url http://<relay-host>:8080 \
  --api-key mr_live_... \
  --backend-url http://127.0.0.1:8000 \
  --models llama3.2:3b
```

The same settings can come from the environment (`PROXY_URL`, `MODELRELAY_API_KEY`, `BACKEND_URL`, `MODELS`) or from a TOML file given with `--config`:

```toml
proxy_url = "http://<relay-host>:8080"
api_key = "mr_live_..."
backend_url = "http://127.0.0.1:8000"
models = ["llama3.2:3b"]
```

With Docker, on a machine that runs only the worker:

```bash
docker run \
  --add-host host.docker.internal:host-gateway \
  -e PROXY_URL=http://<relay-host>:8080 \
  -e MODELRELAY_API_KEY=mr_live_... \
  -e BACKEND_URL=http://host.docker.internal:8000 \
  -e MODELS=llama3.2:3b \
  ghcr.io/ericflo/modelrelay/modelrelay-worker:latest
```

The worker connects out to the relay over WebSocket, so no inbound ports are needed on the GPU box. Its models are served to the API keys of its own account and to nobody else.

See the [main repository](https://github.com/ericflo/modelrelay) for full documentation, configuration options, and quickstart guides.

## License

MIT
