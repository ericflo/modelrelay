# modelrelay-server

The relay: a central HTTP server that routes LLM inference requests to remote workers over WebSocket. Part of the [ModelRelay](https://github.com/ericflo/modelrelay) system.

## Install

```bash
cargo install modelrelay-server
```

Or download pre-built binaries from [GitHub Releases](https://github.com/ericflo/modelrelay/releases).

## Usage

The relay runs beside the ModelRelay dashboard and Postgres. People make accounts and API keys on the dashboard, and every worker and every request presents one of those keys. The quickest way to run all three is the [`docker-compose.yml`](https://github.com/ericflo/modelrelay/blob/main/docker-compose.yml) in the main repository:

```bash
cp .env.example .env   # set POSTGRES_PASSWORD and MODELRELAY_INTERNAL_SECRET
docker compose up -d   # relay on :8080, dashboard on :8081
```

To run the relay by hand, give it a database and the secret it shares with the dashboard:

```bash
DATABASE_URL=postgres://modelrelay:<password>@localhost:5432/modelrelay_relay \
MODELRELAY_INTERNAL_SECRET=<the secret the dashboard has> \
  modelrelay-server --listen 0.0.0.0:8080
```

The relay accepts standard OpenAI and Anthropic API requests and routes each one to a connected worker of the same account as the request's API key.

See the [main repository](https://github.com/ericflo/modelrelay) for full documentation, configuration options, and quickstart guides.

## License

MIT
