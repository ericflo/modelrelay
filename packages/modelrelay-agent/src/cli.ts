#!/usr/bin/env node
/**
 * CLI entrypoint for the ModelRelay Agentic Workload Manager (`pi-durable` + PostgreSQL).
 *
 * Commands:
 *   modelrelay-agent serve      Multi-account hosted daemon (uses DATABASE_URL + MODELRELAY_INTERNAL_SECRET)
 *   modelrelay-agent run        Single-account daemon (uses DATABASE_URL + MODELRELAY_API_KEY)
 *   modelrelay-agent status     Fetch live orchestrator status from the ModelRelay server
 *   modelrelay-agent trigger    Request an immediate orchestration turn
 *   modelrelay-agent compact    Request manual compaction of the everlasting session
 *   modelrelay-agent transcript Inspect the append-only pi-durable transcript in PostgreSQL
 */

import { BACKGROUND_CONTEXT } from "@earendil-works/chord/context";
import { createModels } from "@earendil-works/pi-ai";
import { createRegistry, Harness } from "@earendil-works/pi-durable";
import { AgenticWorkloadManager } from "./manager.js";
import { MultiAccountWorkloadManager } from "./multi-manager.js";
import { openPostgresStorage } from "./postgres-storage.js";
import { RelayClient } from "./relay-client.js";

function parseArgs(argv: string[]): { command: string; flags: Record<string, string | boolean> } {
  const args = argv.slice(2);
  let command = process.env.MODELRELAY_INTERNAL_SECRET?.trim() ? "serve" : "run";
  let idx = 0;
  if (args[0] && !args[0].startsWith("-")) {
    command = args[0];
    idx = 1;
  }
  const flags: Record<string, string | boolean> = {};
  for (; idx < args.length; idx++) {
    const raw = args[idx];
    if (!raw || !raw.startsWith("--")) continue;
    const eq = raw.indexOf("=");
    if (eq !== -1) {
      flags[raw.slice(2, eq)] = raw.slice(eq + 1);
    } else {
      const key = raw.slice(2);
      const next = args[idx + 1];
      if (next && !next.startsWith("--")) {
        flags[key] = next;
        idx++;
      } else {
        flags[key] = true;
      }
    }
  }
  return { command, flags };
}

function flagStr(
  flags: Record<string, string | boolean>,
  key: string,
  envKey?: string,
): string | undefined {
  const v = flags[key];
  if (typeof v === "string" && v.trim()) return v.trim();
  if (envKey && process.env[envKey]?.trim()) return process.env[envKey]!.trim();
  return undefined;
}

function flagInt(
  flags: Record<string, string | boolean>,
  key: string,
  envKey?: string,
): number | undefined {
  const raw = flagStr(flags, key, envKey);
  if (!raw) return undefined;
  const n = Number(raw);
  return Number.isFinite(n) ? Math.floor(n) : undefined;
}

function printHelp(): void {
  console.log(`modelrelay-agent — Optional pi-durable + PostgreSQL Agentic Workload Manager for ModelRelay

Commands:
  serve       Run multi-account hosted daemon (default when MODELRELAY_INTERNAL_SECRET is set)
  run         Run single-account daemon (uses MODELRELAY_API_KEY + DATABASE_URL)
  status      Fetch live orchestrator status from the ModelRelay server
  trigger     Request an immediate orchestration turn on the running agent
  compact     Request manual compaction of the everlasting pi-durable session
  transcript  Inspect the append-only pi-durable transcript from PostgreSQL

Options (or env vars):
  --url <url>                ModelRelay server URL (MODELRELAY_URL, default http://127.0.0.1:8080)
  --database-url <url>       PostgreSQL connection string (DATABASE_URL)
  --internal-secret <sec>    Relay internal secret for multi-account mode (MODELRELAY_INTERNAL_SECRET)
  --api-key <key>            ModelRelay account API key for single-account mode (MODELRELAY_API_KEY)
  --account <id>             Account ID / Postgres namespace (MODELRELAY_AGENT_ACCOUNT)
  --model <id>               Override ModelRelay model ID (MODELRELAY_AGENT_MODEL)
  --thinking <level>         Thinking level: off|minimal|low|medium|high|xhigh (MODELRELAY_AGENT_THINKING)
  --poll-secs <n>            Periodic polling cadence in seconds (MODELRELAY_AGENT_POLL_SECS, default 150)
  --cooldown-secs <n>        On-demand per-model cooldown in seconds (MODELRELAY_AGENT_COOLDOWN_SECS, default 15)
  --control-port <port>      HTTP probe/control server port (MODELRELAY_AGENT_CONTROL_PORT, default 4190 in serve)
  --control-host <host>      HTTP probe/control server host (MODELRELAY_AGENT_CONTROL_HOST)
  --instructions <text>      Extra operator instructions or compaction focus
  --reason <text>            Reason for manual trigger
  --force                    Run actively even if server settings are still in deterministic mode
  --no-initial-poll          Wait for first interval/SSE demand instead of polling immediately on startup
  --help                     Show this help
`);
}

async function main(): Promise<void> {
  const { command, flags } = parseArgs(process.argv);
  if (flags.help || command === "help" || command === "--help") {
    printHelp();
    return;
  }

  const baseUrl = flagStr(flags, "url", "MODELRELAY_URL") ?? "http://127.0.0.1:8080";
  const databaseUrl = flagStr(flags, "database-url", "DATABASE_URL");
  const internalSecret = flagStr(flags, "internal-secret", "MODELRELAY_INTERNAL_SECRET");
  const apiKey = flagStr(flags, "api-key", "MODELRELAY_API_KEY") ?? "";
  const accountId = flagStr(flags, "account", "MODELRELAY_AGENT_ACCOUNT");

  if (command === "status") {
    const client = new RelayClient({ baseUrl, apiKey, internalSecret, accountId });
    const status = await client.getAgentStatus();
    console.log(JSON.stringify(status, null, 2));
    return;
  }

  if (command === "trigger") {
    const client = new RelayClient({ baseUrl, apiKey, internalSecret, accountId });
    await client.triggerAgent(flagStr(flags, "reason"));
    console.log("Manual orchestration trigger emitted.");
    return;
  }

  if (command === "compact") {
    const client = new RelayClient({ baseUrl, apiKey, internalSecret, accountId });
    await client.requestCompact(flagStr(flags, "instructions"));
    console.log("Manual compaction request emitted.");
    return;
  }

  if (command === "transcript") {
    if (!databaseUrl) {
      throw new Error("DATABASE_URL (or --database-url) is required to inspect transcripts.");
    }
    const limit = flagInt(flags, "limit") ?? 30;
    const storage = await openPostgresStorage(databaseUrl, {
      namespace: accountId ?? "default",
      ownsPool: true,
    });
    const harness = await Harness.open(
      storage,
      { models: createModels(), registry: createRegistry(), readOnly: true },
      BACKGROUND_CONTEXT,
    );
    try {
      const root = await harness.root(BACKGROUND_CONTEXT);
      const page = await root.entries({ order: "descending" }, limit, undefined, BACKGROUND_CONTEXT);
      const ctxView = await root.context(BACKGROUND_CONTEXT);
      console.log(
        `Session root conversation #${root.id} (namespace=${accountId ?? "default"}) — active context: ${ctxView.messages.length} message(s), showing newest ${page.items.length} entries:`,
      );
      for (const entry of [...page.items].reverse()) {
        const first = entry.model?.[0];
        let text = "";
        if (first) {
          if (typeof first.content === "string") {
            text = first.content;
          } else if (Array.isArray(first.content)) {
            text = first.content
              .map((p) =>
                p.type === "text"
                  ? p.text
                  : p.type === "toolCall"
                    ? `[call:${p.name}]`
                    : `[${p.type}]`,
              )
              .join(" ");
          }
        }
        const preview = text.replace(/\s+/g, " ").trim().slice(0, 140);
        console.log(
          `  #${entry.id} [${entry.kind}${entry.head ? ` head->#${entry.head}` : ""}] ${preview}`,
        );
      }
    } finally {
      await harness.close(BACKGROUND_CONTEXT);
    }
    return;
  }

  if (command === "serve") {
    if (!databaseUrl) {
      throw new Error("DATABASE_URL (or --database-url) is required for `modelrelay-agent serve`.");
    }
    if (!internalSecret) {
      throw new Error(
        "MODELRELAY_INTERNAL_SECRET (or --internal-secret) is required for `modelrelay-agent serve`.",
      );
    }
    const multi = new MultiAccountWorkloadManager({
      baseUrl,
      internalSecret,
      databaseUrl,
      listenHost: flagStr(flags, "control-host", "MODELRELAY_AGENT_CONTROL_HOST") ?? "0.0.0.0",
      listenPort: flagInt(flags, "control-port", "MODELRELAY_AGENT_CONTROL_PORT") ?? 4190,
      pollOnStart: !flags["no-initial-poll"],
    });

    const shutdown = async (signalName: string) => {
      console.log(`[modelrelay-agent] Received ${signalName}; shutting down gracefully...`);
      await multi.stop();
      process.exit(0);
    };

    process.once("SIGINT", () => void shutdown("SIGINT"));
    process.once("SIGTERM", () => void shutdown("SIGTERM"));

    await multi.start();
    return;
  }

  if (command !== "run") {
    console.error(`Unknown command: ${command}`);
    printHelp();
    process.exitCode = 1;
    return;
  }

  if (!databaseUrl) {
    throw new Error("DATABASE_URL (or --database-url) is required for PostgreSQL persistence.");
  }

  const manager = new AgenticWorkloadManager({
    baseUrl,
    apiKey,
    internalSecret,
    accountId,
    databaseUrl,
    pgNamespace: accountId ?? "default",
    modelIdOverride: flagStr(flags, "model", "MODELRELAY_AGENT_MODEL"),
    thinkingLevelOverride: flagStr(flags, "thinking", "MODELRELAY_AGENT_THINKING"),
    pollIntervalSecsOverride: flagInt(flags, "poll-secs", "MODELRELAY_AGENT_POLL_SECS"),
    onDemandCooldownSecsOverride: flagInt(flags, "cooldown-secs", "MODELRELAY_AGENT_COOLDOWN_SECS"),
    instructionsOverride: flagStr(flags, "instructions", "MODELRELAY_AGENT_INSTRUCTIONS"),
    controlPort: flagInt(flags, "control-port", "MODELRELAY_AGENT_CONTROL_PORT"),
    controlHost: flagStr(flags, "control-host", "MODELRELAY_AGENT_CONTROL_HOST") ?? "127.0.0.1",
    forceActive: Boolean(flags.force || process.env.MODELRELAY_AGENT_FORCE === "1"),
    pollOnStart: !flags["no-initial-poll"],
  });

  const shutdown = async (signalName: string) => {
    console.log(`[modelrelay-agent] Received ${signalName}; shutting down gracefully...`);
    await manager.stop();
    process.exit(0);
  };

  process.once("SIGINT", () => void shutdown("SIGINT"));
  process.once("SIGTERM", () => void shutdown("SIGTERM"));

  await manager.start();
}

main().catch((err) => {
  console.error("[modelrelay-agent] Fatal error:", err);
  process.exitCode = 1;
});
