/**
 * HTTP + SSE client for ModelRelay's workload telemetry, fleet control,
 * virtual model, routing, and model catalog APIs.
 *
 * Supports two authentication modes:
 *   1. Single-account mode (`apiKey`): calls `/v1/*` with `Authorization: Bearer <apiKey>`.
 *   2. Multi-account hosted mode (`internalSecret` + optional `accountId`): calls
 *      `/admin/*?account_id=<accountId>` and `/admin/inference/<accountId>/v1/*` with
 *      `X-ModelRelay-Internal-Secret` — no raw user API keys required.
 */

import type {
  AgenticAccountEntry,
  AgenticAccountsResponse,
  AgentStatusReport,
  AgentStatusView,
  FleetEventsResponse,
  FleetSettings,
  InstanceActionRequest,
  InstancesResponse,
  InstanceView,
  LaunchInstanceRequest,
  OffersResponse,
  ReallocateInstanceRequest,
  ResourceConstraints,
  RoutingStateResponse,
  TenantRoutingConfig,
  VirtualModelSpec,
  VirtualModelView,
  WorkloadSnapshot,
  WorkloadStreamEvent,
} from "./types.js";

export const INTERNAL_AGENT_HEADER = "X-ModelRelay-Internal-Agent";

export interface RelayClientOptions {
  /** Base URL of ModelRelay (either origin `http://server:80` or `.../v1`). */
  baseUrl: string;
  /** Account API key used for single-account `/v1/*` calls. */
  apiKey?: string;
  /** Relay shared internal secret for hosted multi-account `/admin/*` calls. */
  internalSecret?: string;
  /** Account ID to target when using `internalSecret` for account-scoped calls. */
  accountId?: string;
  /** Default HTTP request timeout in milliseconds (default 30_000). */
  timeoutMs?: number;
  /** Optional custom `fetch` implementation for tests. */
  fetchImpl?: typeof globalThis.fetch;
}

export interface RelayApiModelEntry {
  id: string;
  name?: string;
  owned_by?: string;
  root?: string | null;
  type?: string;
  arch?: string;
  state?: string;
  status?: { value?: string; failed?: boolean; args?: string[] };
  contextWindow?: number;
  context_window?: number;
  context_length?: number;
  loaded_context_length?: number;
  max_model_len?: number;
  max_context_length?: number;
  n_ctx?: number;
  maxTokens?: number;
  max_output_tokens?: number;
  max_completion_tokens?: number;
  max_tokens?: number;
  reasoning?: boolean | { supported?: boolean; efforts?: string[]; allowed_options?: unknown[] };
  reasoning_efforts?: string[];
  supported_reasoning_efforts?: string[];
  supported_reasoning_levels?: string[];
  reasoning_levels?: string[];
  reasoning_effort_levels?: string[];
  reasoning_effort?: string[];
  thinking_levels?: string[];
  thinkingLevelMap?: Record<string, string | null>;
  thinking_level_map?: Record<string, string | null>;
  thinking_format?: string;
  supported_parameters?: string[];
  capabilities?:
    | string[]
    | {
        reasoning?: boolean | { supported?: boolean; efforts?: string[]; allowed_options?: unknown[] };
        thinking?: boolean;
        vision?: boolean;
        reasoning_efforts?: string[];
      };
  meta?: { n_ctx?: number; n_ctx_train?: number; multimodal?: boolean };
  limits?: {
    context_length?: number;
    context_window?: number;
    max_output_tokens?: number;
    max_completion_tokens?: number;
    max_tokens?: number;
  };
  top_provider?: { context_length?: number; max_completion_tokens?: number };
  architecture?: { input_modalities?: string[]; output_modalities?: string[] };
  compat?: Record<string, unknown>;
}

export class RelayApiError extends Error {
  readonly status: number;
  readonly body: string;

  constructor(status: number, message: string, body: string) {
    super(`ModelRelay API ${status}: ${message}`);
    this.name = "RelayApiError";
    this.status = status;
    this.body = body;
  }
}

/** Normalize a relay base URL to its origin without trailing `/v1` or `/`. */
export function normalizeRelayOrigin(rawUrl: string): string {
  const trimmed = rawUrl.trim().replace(/\/+$/, "");
  if (trimmed.endsWith("/v1")) {
    return trimmed.slice(0, -3);
  }
  return trimmed;
}

/** Normalize a relay base URL to its `/v1` root without trailing slash. */
export function normalizeRelayV1BaseUrl(rawUrl: string): string {
  return `${normalizeRelayOrigin(rawUrl)}/v1`;
}

function encodeModelPath(modelId: string): string {
  return modelId
    .split("/")
    .map((segment) => encodeURIComponent(segment))
    .join("/");
}

export class RelayClient {
  readonly originUrl: string;
  readonly v1BaseUrl: string;
  readonly apiKey: string;
  readonly internalSecret: string | undefined;
  readonly accountId: string | undefined;
  private readonly timeoutMs: number;
  private readonly fetchImpl: typeof globalThis.fetch;

  constructor(options: RelayClientOptions) {
    this.originUrl = normalizeRelayOrigin(options.baseUrl);
    this.v1BaseUrl = `${this.originUrl}/v1`;
    this.apiKey = options.apiKey ?? "";
    this.internalSecret = options.internalSecret?.trim() || undefined;
    this.accountId = options.accountId?.trim() || undefined;
    this.timeoutMs = options.timeoutMs ?? 30_000;
    this.fetchImpl = options.fetchImpl ?? globalThis.fetch;
  }

  get isAdminMode(): boolean {
    return Boolean(this.internalSecret);
  }

  /** Create an account-scoped view sharing this admin client's internal secret. */
  forAccount(accountId: string): RelayClient {
    return new RelayClient({
      baseUrl: this.originUrl,
      apiKey: this.apiKey,
      internalSecret: this.internalSecret,
      accountId,
      timeoutMs: this.timeoutMs,
      fetchImpl: this.fetchImpl,
    });
  }

  /** OpenAI-compatible base URL for inference requests (`/v1` or `/admin/inference/<accountId>/v1`). */
  inferenceBaseUrl(): string {
    if (this.internalSecret && this.accountId) {
      return `${this.originUrl}/admin/inference/${encodeURIComponent(this.accountId)}/v1`;
    }
    return this.v1BaseUrl;
  }

  private headers(extra?: Record<string, string>): Record<string, string> {
    const out: Record<string, string> = {
      Accept: "application/json",
      [INTERNAL_AGENT_HEADER]: "1",
      ...extra,
    };
    const bearer = this.internalSecret || this.apiKey;
    if (bearer) {
      out.Authorization = `Bearer ${bearer}`;
    }
    return out;
  }

  /** Build URL for an account-scoped management endpoint (`/v1/...` or `/admin/...?account_id=...`). */
  private scopedUrl(path: string, extraQuery?: Record<string, string>): string {
    const params = new URLSearchParams(extraQuery);
    if (this.internalSecret) {
      if (!this.accountId) {
        throw new Error(`accountId is required for admin-scoped call to ${path}`);
      }
      params.set("account_id", this.accountId);
      const qs = params.toString();
      return `${this.originUrl}/admin${path}${qs ? `?${qs}` : ""}`;
    }
    const qs = params.toString();
    return `${this.v1BaseUrl}${path}${qs ? `?${qs}` : ""}`;
  }

  /** Build URL for a relay-wide admin endpoint (`/admin/...`). */
  private adminGlobalUrl(path: string, extraQuery?: Record<string, string>): string {
    if (!this.internalSecret) {
      throw new Error(`internalSecret is required for global admin call to ${path}`);
    }
    const params = new URLSearchParams(extraQuery);
    const qs = params.toString();
    return `${this.originUrl}/admin${path}${qs ? `?${qs}` : ""}`;
  }

  private async requestUrlJson<T>(
    method: string,
    url: string,
    options?: { body?: unknown; signal?: AbortSignal; timeoutMs?: number },
  ): Promise<T> {
    const timeout = AbortSignal.timeout(options?.timeoutMs ?? this.timeoutMs);
    const signal = options?.signal ? AbortSignal.any([options.signal, timeout]) : timeout;

    const init: RequestInit = {
      method,
      headers: this.headers(
        options?.body !== undefined ? { "Content-Type": "application/json" } : undefined,
      ),
      signal,
    };
    if (options?.body !== undefined) {
      init.body = JSON.stringify(options.body);
    }

    const res = await this.fetchImpl(url, init);
    const text = await res.text();
    if (!res.ok) {
      let message = res.statusText || `HTTP ${res.status}`;
      try {
        const parsed = JSON.parse(text) as { error?: { message?: string } | string };
        if (typeof parsed.error === "string") {
          message = parsed.error;
        } else if (parsed.error && typeof parsed.error.message === "string") {
          message = parsed.error.message;
        }
      } catch {
        if (text.trim()) {
          message = text.trim().slice(0, 300);
        }
      }
      throw new RelayApiError(res.status, message, text);
    }

    if (!text.trim()) {
      return undefined as T;
    }
    return JSON.parse(text) as T;
  }

  async getWorkloadSnapshot(signal?: AbortSignal): Promise<WorkloadSnapshot> {
    return this.requestUrlJson<WorkloadSnapshot>("GET", this.scopedUrl("/workload/snapshot"), {
      signal,
    });
  }

  async getModels(signal?: AbortSignal): Promise<RelayApiModelEntry[]> {
    const url = `${this.inferenceBaseUrl()}/models`;
    const res = await this.requestUrlJson<{ data?: RelayApiModelEntry[] }>("GET", url, {
      signal,
    });
    return Array.isArray(res?.data) ? res.data : [];
  }

  async getFleetSettings(signal?: AbortSignal): Promise<FleetSettings> {
    return this.requestUrlJson<FleetSettings>("GET", this.scopedUrl("/fleet/settings"), { signal });
  }

  async getAgentStatus(signal?: AbortSignal): Promise<AgentStatusView> {
    return this.requestUrlJson<AgentStatusView>("GET", this.scopedUrl("/workload/agent/status"), {
      signal,
    });
  }

  async postAgentReport(report: AgentStatusReport, signal?: AbortSignal): Promise<void> {
    await this.requestUrlJson<void>("POST", this.scopedUrl("/workload/agent/report"), {
      body: report,
      signal,
      timeoutMs: 10_000,
    });
  }

  async listAgenticAccounts(signal?: AbortSignal): Promise<AgenticAccountEntry[]> {
    const res = await this.requestUrlJson<AgenticAccountsResponse>(
      "GET",
      this.adminGlobalUrl("/workload/accounts"),
      { signal },
    );
    return Array.isArray(res?.data) ? res.data : [];
  }

  async postHostedDaemonHeartbeat(signal?: AbortSignal): Promise<void> {
    await this.requestUrlJson<void>(
      "POST",
      this.adminGlobalUrl("/workload/agent/daemon-heartbeat"),
      { signal, timeoutMs: 10_000 },
    );
  }

  async triggerAgent(reason?: string, signal?: AbortSignal): Promise<void> {
    await this.requestUrlJson<void>("POST", this.scopedUrl("/workload/agent/trigger"), {
      body: reason ? { reason } : {},
      signal,
    });
  }

  async requestCompact(instructions?: string, signal?: AbortSignal): Promise<void> {
    await this.requestUrlJson<void>("POST", this.scopedUrl("/workload/agent/compact"), {
      body: instructions ? { instructions } : {},
      signal,
    });
  }

  async searchOffers(
    constraints: ResourceConstraints,
    signal?: AbortSignal,
  ): Promise<OffersResponse> {
    return this.requestUrlJson<OffersResponse>("POST", this.scopedUrl("/fleet/offers"), {
      body: constraints,
      signal,
      timeoutMs: 45_000,
    });
  }

  async launchInstance(
    req: LaunchInstanceRequest,
    signal?: AbortSignal,
  ): Promise<InstanceView> {
    return this.requestUrlJson<InstanceView>("POST", this.scopedUrl("/fleet/instances"), {
      body: req,
      signal,
      timeoutMs: 60_000,
    });
  }

  async getInstance(instanceId: string, signal?: AbortSignal): Promise<InstanceView> {
    return this.requestUrlJson<InstanceView>(
      "GET",
      this.scopedUrl(`/fleet/instances/${encodeURIComponent(instanceId)}`),
      { signal },
    );
  }

  async listInstances(
    options?: { includeTerminated?: boolean; limit?: number },
    signal?: AbortSignal,
  ): Promise<InstanceView[]> {
    const extra: Record<string, string> = {};
    if (options?.includeTerminated !== undefined) {
      extra.include_ended = String(options.includeTerminated);
    }
    if (options?.limit !== undefined) {
      extra.limit = String(options.limit);
    }
    const res = await this.requestUrlJson<InstancesResponse>(
      "GET",
      this.scopedUrl("/fleet/instances", extra),
      { signal },
    );
    return res.data;
  }

  async drainInstance(
    instanceId: string,
    reason?: string,
    signal?: AbortSignal,
  ): Promise<InstanceView> {
    const body: InstanceActionRequest | undefined = reason ? { reason } : undefined;
    return this.requestUrlJson<InstanceView>(
      "POST",
      this.scopedUrl(`/fleet/instances/${encodeURIComponent(instanceId)}/drain`),
      { body: body ?? {}, signal },
    );
  }

  async reallocateInstance(
    instanceId: string,
    req: ReallocateInstanceRequest,
    signal?: AbortSignal,
  ): Promise<InstanceView> {
    return this.requestUrlJson<InstanceView>(
      "POST",
      this.scopedUrl(`/fleet/instances/${encodeURIComponent(instanceId)}/reallocate`),
      { body: req, signal, timeoutMs: 60_000 },
    );
  }

  async parkInstanceStandby(
    instanceId: string,
    reason?: string,
    signal?: AbortSignal,
  ): Promise<InstanceView> {
    const body: InstanceActionRequest | undefined = reason ? { reason } : undefined;
    return this.requestUrlJson<InstanceView>(
      "POST",
      this.scopedUrl(`/fleet/instances/${encodeURIComponent(instanceId)}/standby`),
      { body: body ?? {}, signal },
    );
  }

  async terminateInstance(
    instanceId: string,
    reason?: string,
    signal?: AbortSignal,
  ): Promise<void> {
    const extra: Record<string, string> | undefined = reason ? { reason } : undefined;
    await this.requestUrlJson<void>(
      "DELETE",
      this.scopedUrl(`/fleet/instances/${encodeURIComponent(instanceId)}`, extra),
      { signal },
    );
  }

  async clearModelHold(modelId: string, signal?: AbortSignal): Promise<VirtualModelView> {
    return this.requestUrlJson<VirtualModelView>(
      "POST",
      this.scopedUrl("/fleet/models/clear-hold"),
      { body: { model_id: modelId }, signal },
    );
  }

  async listEvents(limit = 50, signal?: AbortSignal): Promise<FleetEventsResponse["data"]> {
    const res = await this.requestUrlJson<FleetEventsResponse>(
      "GET",
      this.scopedUrl("/fleet/events", { limit: String(limit) }),
      { signal },
    );
    return res.data;
  }

  async getVirtualModel(modelId: string, signal?: AbortSignal): Promise<VirtualModelView> {
    return this.requestUrlJson<VirtualModelView>(
      "GET",
      this.scopedUrl(`/virtual-models/${encodeModelPath(modelId)}`),
      { signal },
    );
  }

  async updateVirtualModel(
    modelId: string,
    spec: VirtualModelSpec,
    signal?: AbortSignal,
  ): Promise<VirtualModelView> {
    return this.requestUrlJson<VirtualModelView>(
      "PUT",
      this.scopedUrl(`/virtual-models/${encodeModelPath(modelId)}`),
      { body: spec, signal },
    );
  }

  async getRoutingState(signal?: AbortSignal): Promise<RoutingStateResponse> {
    return this.requestUrlJson<RoutingStateResponse>("GET", this.scopedUrl("/routing"), {
      signal,
    });
  }

  async updateRoutingConfig(
    config: TenantRoutingConfig,
    signal?: AbortSignal,
  ): Promise<RoutingStateResponse> {
    return this.requestUrlJson<RoutingStateResponse>("PUT", this.scopedUrl("/routing"), {
      body: { config },
      signal,
    });
  }

  /**
   * Stream real-time workload events for this account (`GET /v1/workload/events`
   * or `GET /admin/workload/events?account_id=...`).
   */
  streamWorkloadEvents(signal: AbortSignal, onOpen?: () => Promise<void>): AsyncGenerator<WorkloadStreamEvent> {
    return this.streamEventsFromUrl(this.scopedUrl("/workload/events"), signal, onOpen);
  }

  /**
   * Stream real-time workload events across ALL accounts (`GET /admin/workload/events?scope=all`).
   * Requires `internalSecret`.
   */
  streamAllWorkloadEvents(signal: AbortSignal, onOpen?: () => Promise<void>): AsyncGenerator<WorkloadStreamEvent> {
    return this.streamEventsFromUrl(
      this.adminGlobalUrl("/workload/events", { scope: "all" }),
      signal,
      onOpen,
    );
  }

  private async *streamEventsFromUrl(
    url: string,
    signal: AbortSignal,
    onOpen?: () => Promise<void>,
  ): AsyncGenerator<WorkloadStreamEvent> {
    const res = await this.fetchImpl(url, {
      method: "GET",
      headers: this.headers({ Accept: "text/event-stream" }),
      signal,
    });

    if (!res.ok) {
      const body = await res.text().catch(() => "");
      throw new RelayApiError(res.status, res.statusText || "SSE connection failed", body);
    }
    if (!res.body) {
      throw new Error("SSE response had no body stream");
    }

    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let dataLines: string[] = [];

    const flushEvent = (): WorkloadStreamEvent | undefined => {
      if (dataLines.length === 0) return undefined;
      const raw = dataLines.join("\n").trim();
      dataLines = [];
      if (!raw) return undefined;
      let event;
      try {
        event = JSON.parse(raw);
      } catch {
        return undefined;
      }
      // Re-subscription recovers current fleet decisions and waiting clients.
      if (event?.type === "lagged") throw new Error("Workload event stream fell behind");
      return event as WorkloadStreamEvent;
    };

    try {
      // The relay has subscribed by this point. Settings changed during
      // discovery are buffered on the stream and delivered afterwards.
      await onOpen?.();
      while (!signal.aborted) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });

        let newlineIdx: number;
        while ((newlineIdx = buffer.indexOf("\n")) !== -1) {
          const line = buffer.slice(0, newlineIdx).replace(/\r$/, "");
          buffer = buffer.slice(newlineIdx + 1);

          if (line === "") {
            const event = flushEvent();
            if (event) yield event;
          } else if (line.startsWith(":")) {
            // SSE keepalive comment
          } else if (line.startsWith("data:")) {
            dataLines.push(line.slice(5).trimStart());
          }
        }
      }
      const trailing = flushEvent();
      if (trailing) yield trailing;
    } finally {
      try {
        await reader.cancel();
      } catch {
        // ignore cancel errors on shutdown
      }
    }
  }
}
