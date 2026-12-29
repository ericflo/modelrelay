/**
 * Dynamic `@earendil-works/pi-ai` provider backed by a user's own ModelRelay server.
 *
 * Supports every ModelRelay-hosted model — virtual models, self-hosted real worker
 * models, and unified pool / grouped models — and injects:
 *   - `X-ModelRelay-Internal-Agent: 1` so the agent's own inference calls never
 *     emit recursive `DemandEvent`s back into the orchestrator loop.
 *   - `sendSessionAffinityHeaders: true` so ModelRelay's `PrefixAware` router
 *     keeps the everlasting `pi-durable` session warm on the same KV-cache host.
 */

import { Agent } from "undici";
import {
  createModels,
  createProvider,
  lazyApi,
  type Model,
  type MutableModels,
  type OpenAICompletionsCompat,
  type Provider,
  type ProviderStreams,
  type ThinkingLevelMap,
} from "@earendil-works/pi-ai";
import {
  INTERNAL_AGENT_HEADER,
  normalizeRelayOrigin,
  normalizeRelayV1BaseUrl,
  type RelayApiModelEntry,
} from "./relay-client.js";
import type { WorkloadModelCatalogEntry } from "./types.js";

export const MODELRELAY_PROVIDER_ID = "modelrelay";

const DEFAULT_CONTEXT_WINDOW = 65_536;
const DEFAULT_MAX_TOKENS = 8_192;

// Node's default HTTP dispatcher gives up on response headers after five
// minutes, even when the SDK has a longer, abortable cold-start deadline.
// Scope this pool to long inference requests, leaving all other fetches alone.
// @types/node and the runtime ship different versions of undici's types.
const coldStartPool = new Agent({ headersTimeout: 0 }) as unknown as RequestInit["dispatcher"];
const coldStartFetch: typeof fetch = (input, init) =>
  fetch(input, { ...init, dispatcher: coldStartPool });

function withColdStartTransport<T extends { timeoutMs?: number; fetch?: typeof fetch }>(options?: T) {
  return options && !options.fetch && (options.timeoutMs ?? 0) > 300_000
    ? { ...options, fetch: coldStartFetch }
    : options;
}
const EFFORT_LEVELS = ["minimal", "low", "medium", "high", "xhigh", "max"] as const;

const BINARY_THINKING_MAP: ThinkingLevelMap = {
  off: "off",
  minimal: null,
  low: null,
  medium: "medium",
  high: null,
  xhigh: null,
};

const OPENAI_EFFORT_MAP: ThinkingLevelMap = {
  off: null,
  minimal: null,
  low: "low",
  medium: "medium",
  high: "high",
  xhigh: null,
};

const ALWAYS_ON_THINKING_MAP: ThinkingLevelMap = {
  off: null,
  minimal: null,
  low: null,
  medium: "medium",
  high: null,
  xhigh: null,
};

type ThinkingFormat = NonNullable<OpenAICompletionsCompat["thinkingFormat"]>;

function positiveInt(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value > 0
    ? Math.floor(value)
    : undefined;
}

function isEmbeddingOrDecisionModel(entry: RelayApiModelEntry): boolean {
  const type = entry.type?.toLowerCase();
  if (type === "embedding" || type === "embeddings") return true;
  const out = entry.architecture?.output_modalities;
  if (Array.isArray(out) && out.includes("decisions") && !out.includes("text")) {
    return true;
  }
  return false;
}

function extractContextWindow(entry: RelayApiModelEntry): number {
  return (
    positiveInt(entry.contextWindow) ??
    positiveInt(entry.meta?.n_ctx) ??
    positiveInt(entry.loaded_context_length) ??
    positiveInt(entry.context_window) ??
    positiveInt(entry.context_length) ??
    positiveInt(entry.max_model_len) ??
    positiveInt(entry.max_context_length) ??
    positiveInt(entry.n_ctx) ??
    positiveInt(entry.limits?.context_length) ??
    positiveInt(entry.limits?.context_window) ??
    positiveInt(entry.top_provider?.context_length) ??
    DEFAULT_CONTEXT_WINDOW
  );
}

function extractMaxTokens(entry: RelayApiModelEntry, contextWindow: number): number {
  const explicit =
    positiveInt(entry.maxTokens) ??
    positiveInt(entry.max_output_tokens) ??
    positiveInt(entry.max_completion_tokens) ??
    positiveInt(entry.max_tokens) ??
    positiveInt(entry.limits?.max_output_tokens) ??
    positiveInt(entry.limits?.max_completion_tokens) ??
    positiveInt(entry.limits?.max_tokens) ??
    positiveInt(entry.top_provider?.max_completion_tokens);
  const candidate = explicit ?? Math.min(DEFAULT_MAX_TOKENS, Math.floor(contextWindow / 4));
  return Math.max(512, Math.min(candidate, Math.max(512, Math.floor(contextWindow / 2))));
}

function inferThinking(entry: RelayApiModelEntry): {
  reasoning: boolean;
  thinkingLevelMap?: ThinkingLevelMap;
  thinkingFormat?: ThinkingFormat;
  supportsReasoningEffort: boolean;
  chatTemplateKwargs?: OpenAICompletionsCompat["chatTemplateKwargs"];
} {
  const caps =
    entry.capabilities && !Array.isArray(entry.capabilities) ? entry.capabilities : undefined;

  const explicitMap = entry.thinkingLevelMap ?? entry.thinking_level_map;
  if (explicitMap && typeof explicitMap === "object") {
    const reasoning =
      entry.reasoning !== false &&
      Object.entries(explicitMap).some(([k, v]) => k !== "off" && typeof v === "string");
    const thinkingFormat =
      ((entry.thinking_format ?? entry.compat?.thinkingFormat) as ThinkingFormat | undefined) ??
      (reasoning ? "openai" : undefined);
    const usesChatTemplate =
      thinkingFormat === "qwen-chat-template" || thinkingFormat === "chat-template";
    return {
      reasoning,
      thinkingLevelMap: explicitMap as ThinkingLevelMap,
      thinkingFormat,
      supportsReasoningEffort: reasoning && !usesChatTemplate,
    };
  }

  const rawEfforts =
    entry.reasoning_efforts ??
    entry.supported_reasoning_efforts ??
    entry.supported_reasoning_levels ??
    entry.reasoning_levels ??
    entry.reasoning_effort_levels ??
    caps?.reasoning_efforts ??
    entry.thinking_levels ??
    (Array.isArray(entry.reasoning_effort) ? entry.reasoning_effort : undefined) ??
    (typeof entry.reasoning === "object" && entry.reasoning !== null
      ? entry.reasoning.efforts ?? entry.reasoning.allowed_options
      : undefined) ??
    (typeof caps?.reasoning === "object" && caps.reasoning !== null
      ? caps.reasoning.efforts ?? caps.reasoning.allowed_options
      : undefined);

  if (Array.isArray(rawEfforts)) {
    const strings = rawEfforts.filter((e): e is string => typeof e === "string");
    const byLower = new Map(strings.map((e) => [e.toLowerCase(), e]));
    const levelMap: ThinkingLevelMap = {
      off: byLower.get("none") ?? byLower.get("off") ?? byLower.get("disabled") ?? null,
    };
    let hasActive = false;
    for (const lvl of EFFORT_LEVELS) {
      const val = byLower.get(lvl) ?? null;
      levelMap[lvl] = val;
      if (val) hasActive = true;
    }
    const thinkingFormat =
      (entry.thinking_format as ThinkingFormat | undefined) ?? (hasActive ? "openai" : undefined);
    const usesChatTemplate =
      thinkingFormat === "qwen-chat-template" || thinkingFormat === "chat-template";
    return {
      reasoning: hasActive,
      ...(hasActive ? { thinkingLevelMap: levelMap } : {}),
      thinkingFormat,
      supportsReasoningEffort: hasActive && !usesChatTemplate,
    };
  }

  if (
    typeof entry.reasoning === "boolean" ||
    (typeof entry.reasoning === "object" && entry.reasoning !== null) ||
    typeof caps?.reasoning === "boolean" ||
    typeof caps?.thinking === "boolean"
  ) {
    const reasoning =
      typeof entry.reasoning === "boolean"
        ? entry.reasoning
        : typeof entry.reasoning === "object" && entry.reasoning !== null
          ? Boolean(entry.reasoning.supported)
          : typeof caps?.reasoning === "boolean"
            ? caps.reasoning
            : Boolean(caps?.thinking);
    if (!reasoning) {
      return { reasoning: false, supportsReasoningEffort: false };
    }
    const thinkingFormat = (entry.thinking_format as ThinkingFormat | undefined) ?? "openai";
    if (thinkingFormat === "qwen-chat-template") {
      return {
        reasoning: true,
        thinkingLevelMap: BINARY_THINKING_MAP,
        thinkingFormat,
        supportsReasoningEffort: false,
      };
    }
    return {
      reasoning: true,
      thinkingLevelMap: OPENAI_EFFORT_MAP,
      thinkingFormat,
      supportsReasoningEffort: true,
    };
  }

  // Name heuristics matching ModelRelay's built-in Pi extension (`modelrelay.ts`)
  const hint = [entry.id, entry.root ?? undefined, entry.arch].filter(Boolean).join(" ").toLowerCase();
  if (/(?:^|[-_./\s])gpt[-_]?oss(?:$|[-_./\s])/.test(hint)) {
    return {
      reasoning: true,
      thinkingLevelMap: OPENAI_EFFORT_MAP,
      thinkingFormat: "openai",
      supportsReasoningEffort: true,
    };
  }
  if (/deepseek[-_.]?v3\.[12]/.test(hint)) {
    return {
      reasoning: true,
      thinkingLevelMap: BINARY_THINKING_MAP,
      thinkingFormat: "chat-template",
      supportsReasoningEffort: false,
      chatTemplateKwargs: { thinking: { $var: "thinking.enabled" } },
    };
  }
  const isHybridQwen =
    /qwen[-_.]?(?:3(?:\.5)?|4)(?:$|[-_./\s])/.test(hint) &&
    !/(?:^|[-_./\s])(instruct|coder|thinking|embed|embedding|rerank|reranker|guard)(?:$|[-_./\s])/.test(
      hint,
    );
  const isHybridGlm = /glm[-_.]?(?:4\.[5-9]|5)(?:$|[-_./\s])/.test(hint);
  const isHybridSmol = /smollm3/.test(hint);
  const isHybridGemma4 = /gemma[-_.]?4(?:$|[-_./\s:])/.test(hint);
  if (isHybridQwen || isHybridGlm || isHybridSmol || isHybridGemma4) {
    return {
      reasoning: true,
      thinkingLevelMap: BINARY_THINKING_MAP,
      thinkingFormat: "qwen-chat-template",
      supportsReasoningEffort: false,
    };
  }
  if (
    /(?:^|[-_./\s])(deepseek[-_.]?r1|r1[-_.]?distill|qwq|magistral|sky[-_.]?t1|marco[-_.]?o1)(?:$|[-_./\s:])/.test(
      hint,
    ) ||
    /(?:^|[-_./\s])minimax[-_.]?m2(?:\.\d+)?(?:$|[-_./\s:])/.test(hint) ||
    /(?:^|[-_./\s])(thinking|reasoning)(?:$|[-_./\s:])/.test(hint)
  ) {
    return {
      reasoning: true,
      thinkingLevelMap: ALWAYS_ON_THINKING_MAP,
      supportsReasoningEffort: false,
    };
  }

  return { reasoning: false, supportsReasoningEffort: false };
}

/** Build a `pi-ai` `Model<"openai-completions">` descriptor for any ModelRelay model ID. */
export function buildModelRelayModel(
  v1BaseUrl: string,
  entry: RelayApiModelEntry,
): Model<"openai-completions"> {
  const contextWindow = extractContextWindow(entry);
  const maxTokens = extractMaxTokens(entry, contextWindow);
  const thinking = inferThinking(entry);

  const compat: OpenAICompletionsCompat = {
    supportsDeveloperRole: false,
    supportsStore: false,
    supportsUsageInStreaming: true,
    supportsReasoningEffort: thinking.supportsReasoningEffort,
    sendSessionAffinityHeaders: true,
    // Keep standard session affinity headers without sending non-standard
    // `prompt_cache_retention: "24h"` to self-hosted OpenAI-compatible servers.
    supportsLongCacheRetention: false,
    ...(thinking.thinkingFormat ? { thinkingFormat: thinking.thinkingFormat } : {}),
    ...(thinking.chatTemplateKwargs ? { chatTemplateKwargs: thinking.chatTemplateKwargs } : {}),
    ...(entry.compat && typeof entry.compat === "object"
      ? (entry.compat as OpenAICompletionsCompat)
      : {}),
  };

  return {
    id: entry.id,
    name: entry.name || entry.id,
    api: "openai-completions",
    provider: MODELRELAY_PROVIDER_ID,
    baseUrl: v1BaseUrl,
    reasoning: thinking.reasoning,
    ...(thinking.thinkingLevelMap ? { thinkingLevelMap: thinking.thinkingLevelMap } : {}),
    input: ["text"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow,
    maxTokens,
    headers: {
      [INTERNAL_AGENT_HEADER]: "1",
    },
    compat,
  };
}

export interface ModelRelayModelsController {
  /** Live `pi-ai` Models registry consumed by `pi-durable` `Harness`. */
  readonly models: MutableModels;
  /** Sync catalog from `/v1/models` and optional workload snapshot catalog, guaranteeing `pinnedModelId` exists. */
  syncModels(options: {
    pinnedModelId?: string;
    relayModels?: readonly RelayApiModelEntry[];
    catalogEntries?: readonly WorkloadModelCatalogEntry[];
  }): Model<"openai-completions"> | undefined;
  /** Get a model's resolved descriptor (context window, reasoning, etc.). */
  getModel(modelId: string): Model<"openai-completions"> | undefined;
}

export interface CreateModelRelayModelsOptions {
  baseUrl: string;
  /** Account API key (single-account mode). */
  apiKey?: string;
  /** Shared internal secret + accountId (hosted multi-account mode). */
  internalSecret?: string;
  accountId?: string;
  /** Optional initial model ID to ensure is always registered. */
  initialModelId?: string;
  /** Optional custom `fetch` implementation for `/v1/models` refresh. */
  fetchImpl?: typeof globalThis.fetch;
}

/**
 * Create a `pi-ai` `Models` container registered with a `"modelrelay"` OpenAI-completions provider.
 *
 * The provider always marks its requests with `X-ModelRelay-Internal-Agent: 1` and
 * `sendSessionAffinityHeaders: true`, and supports hot-swapping the active model across
 * virtual models, real self-hosted worker models, and unified pools without restarting `Harness`.
 */
export function createModelRelayModels(
  options: CreateModelRelayModelsOptions,
): ModelRelayModelsController {
  const internalSecret = options.internalSecret?.trim() || undefined;
  const accountId = options.accountId?.trim() || undefined;
  const v1BaseUrl =
    internalSecret && accountId
      ? `${normalizeRelayOrigin(options.baseUrl)}/admin/inference/${encodeURIComponent(accountId)}/v1`
      : normalizeRelayV1BaseUrl(options.baseUrl);
  const fetchImpl = options.fetchImpl ?? globalThis.fetch;
  const models = createModels();
  const openAiCompletionsApi = lazyApi(async () => {
    const api: ProviderStreams = await import("@earendil-works/pi-ai/api/openai-completions");
    return {
      stream: (model, context, opts) => api.stream(model, context, withColdStartTransport(opts)),
      streamSimple: (model, context, opts) =>
        api.streamSimple(model, context, withColdStartTransport(opts)),
    };
  });

  const authHeaders: Record<string, string> = {
    [INTERNAL_AGENT_HEADER]: "1",
  };
  const bearerToken = internalSecret || options.apiKey || "modelrelay-local";

  let currentCatalog: Model<"openai-completions">[] = options.initialModelId
    ? [buildModelRelayModel(v1BaseUrl, { id: options.initialModelId })]
    : [];
  let lastCatalogFingerprint = JSON.stringify(currentCatalog);

  const buildProvider = (catalog: readonly Model<"openai-completions">[]): Provider<"openai-completions"> =>
    createProvider({
      id: MODELRELAY_PROVIDER_ID,
      name: "ModelRelay",
      baseUrl: v1BaseUrl,
      headers: authHeaders,
      auth: {
        apiKey: {
          name: internalSecret ? "ModelRelay internal agent auth" : "ModelRelay API key",
          async resolve() {
            return {
              auth: {
                apiKey: bearerToken,
                baseUrl: v1BaseUrl,
                headers: authHeaders,
              },
              source: internalSecret
                ? "MODELRELAY_INTERNAL_SECRET"
                : options.apiKey
                  ? "MODELRELAY_API_KEY"
                  : "unauthenticated",
            };
          },
        },
      },
      models: catalog,
      async fetchModels(ctx) {
        if (!ctx.allowNetwork) return catalog;
        try {
          const res = await fetchImpl(`${v1BaseUrl}/models`, {
            headers: {
              Accept: "application/json",
              ...authHeaders,
              ...(internalSecret || options.apiKey
                ? { Authorization: `Bearer ${bearerToken}` }
                : {}),
            },
            signal: ctx.signal,
          });
          if (!res.ok) return catalog;
          const json = (await res.json()) as { data?: RelayApiModelEntry[] };
          const discovered = Array.isArray(json?.data)
            ? json.data
                .filter((m) => m && typeof m.id === "string" && !isEmbeddingOrDecisionModel(m))
                .map((m) => buildModelRelayModel(v1BaseUrl, m))
            : [];
          const byId = new Map<string, Model<"openai-completions">>();
          for (const existing of catalog) {
            byId.set(existing.id, existing);
          }
          for (const entry of discovered) {
            byId.set(entry.id, entry);
          }
          return [...byId.values()];
        } catch {
          return catalog;
        }
      },
      api: openAiCompletionsApi,
    });

  models.setProvider(buildProvider(currentCatalog));

  return {
    models,
    syncModels({ pinnedModelId, relayModels, catalogEntries }) {
      const byId = new Map<string, Model<"openai-completions">>();
      for (const existing of currentCatalog) {
        byId.set(existing.id, existing);
      }
      if (catalogEntries) {
        for (const item of catalogEntries) {
          const existing = byId.get(item.model_id);
          // Never downgrade a previously discovered `/v1/models` descriptor
          // (e.g. `contextWindow: 262144` + reasoning map) to the bare fallback
          // default when `/v1/models` temporarily misses a reconnecting worker.
          if (existing && !item.context_window && item.reasoning === undefined) {
            continue;
          }
          const entry: RelayApiModelEntry = {
            id: item.model_id,
            ...(item.context_window
              ? { context_window: item.context_window }
              : existing?.contextWindow
                ? { context_window: existing.contextWindow }
                : {}),
            ...(item.reasoning !== undefined
              ? { reasoning: item.reasoning }
              : existing
                ? { reasoning: existing.reasoning }
                : {}),
          };
          const built = buildModelRelayModel(v1BaseUrl, entry);
          if (existing && !item.context_window) {
            byId.set(item.model_id, {
              ...existing,
              ...(item.reasoning !== undefined ? { reasoning: built.reasoning } : {}),
            });
          } else {
            byId.set(item.model_id, built);
          }
        }
      }
      if (relayModels) {
        for (const entry of relayModels) {
          if (!entry || typeof entry.id !== "string" || isEmbeddingOrDecisionModel(entry)) {
            continue;
          }
          byId.set(entry.id, buildModelRelayModel(v1BaseUrl, entry));
        }
      }
      if (pinnedModelId && !byId.has(pinnedModelId)) {
        byId.set(pinnedModelId, buildModelRelayModel(v1BaseUrl, { id: pinnedModelId }));
      }

      const nextCatalog = [...byId.values()];
      const nextFingerprint = JSON.stringify(nextCatalog);
      if (nextFingerprint !== lastCatalogFingerprint) {
        currentCatalog = nextCatalog;
        lastCatalogFingerprint = nextFingerprint;
        models.setProvider(buildProvider(currentCatalog));
      }
      return pinnedModelId ? byId.get(pinnedModelId) : undefined;
    },
    getModel(modelId: string) {
      return currentCatalog.find((m) => m.id === modelId);
    },
  };
}
