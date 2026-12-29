/**
 * Market offer cache keeping cloud GPU prices and availability as recently
 * refreshed as reasonably possible without hammering cloud provider APIs.
 *
 * Groups virtual models by their normalized `ResourceConstraints` signature so
 * multiple models sharing e.g. "1x >=24GB GPU, 80GB disk" share one quote call.
 */

import type { RelayClient } from "./relay-client.js";
import type {
  MarketOfferSnapshot,
  ResourceConstraints,
  VirtualModelView,
} from "./types.js";

interface CacheEntry {
  key: string;
  constraints: ResourceConstraints;
  fetchedAtMs: number;
  offers: MarketOfferSnapshot["offers"];
  skipped: MarketOfferSnapshot["skipped"];
  error?: string;
}

export interface MarketCacheOptions {
  /** Maximum quote age before refreshing (default 90s). */
  ttlMs?: number;
  /** Maximum concurrent cloud offer queries during refresh (default 3). */
  maxConcurrency?: number;
  /** Clock function (injectable for tests). */
  now?: () => number;
}

export function constraintProfileKey(constraints: ResourceConstraints): string {
  const clouds = [...(constraints.clouds ?? [])].sort().join(",");
  const gpus = [...(constraints.gpu_models ?? [])]
    .map((g) => g.trim().toLowerCase())
    .sort()
    .join(",");
  return JSON.stringify({
    g: constraints.gpu_count,
    v: constraints.min_vram_gb,
    gm: gpus,
    c: constraints.min_cpu_cores,
    r: constraints.min_ram_gb,
    d: constraints.disk_gb,
    h: constraints.max_hourly_usd ?? null,
    cl: clouds,
    regions: (constraints.regions ?? []).map((r) => r.trim().toUpperCase()).sort(),
    cuda: constraints.min_cuda_version ?? null,
  });
}

export class MarketCache {
  private readonly relay: RelayClient;
  private readonly ttlMs: number;
  private readonly maxConcurrency: number;
  private readonly now: () => number;
  private readonly entries = new Map<string, CacheEntry>();

  constructor(relay: RelayClient, options?: MarketCacheOptions) {
    this.relay = relay;
    this.ttlMs = options?.ttlMs ?? 90_000;
    this.maxConcurrency = Math.max(1, options?.maxConcurrency ?? 3);
    this.now = options?.now ?? Date.now;
  }

  /**
   * Refresh cloud quotes for virtual models (all enabled models on manual checks,
   * or a prioritized subset on on-demand wakes) and return snapshots with freshness age.
   */
  async getSnapshotsForModels(
    models: readonly VirtualModelView[],
    options?: {
      /** Model IDs to refresh immediately even if recently cached (or prioritize). */
      focusModelIds?: readonly string[];
      /** Force refresh every profile regardless of TTL. */
      forceRefresh?: boolean;
      /** On latency-sensitive on-demand wakes, only refresh stale focus models and reuse cache for others. */
      refreshOnlyFocus?: boolean;
      signal?: AbortSignal;
    },
  ): Promise<MarketOfferSnapshot[]> {
    const enabled = models.filter((m) => m.enabled);
    if (enabled.length === 0) return [];

    const profiles = new Map<
      string,
      { constraints: ResourceConstraints; modelIds: string[] }
    >();
    for (const model of enabled) {
      const key = constraintProfileKey(model.constraints);
      const group = profiles.get(key);
      if (group) {
        group.modelIds.push(model.model_id);
      } else {
        profiles.set(key, {
          constraints: model.constraints,
          modelIds: [model.model_id],
        });
      }
    }

    const focusSet = new Set(options?.focusModelIds ?? []);
    for (const model of enabled) {
      if (model.additional_models?.some((id) => focusSet.has(id)) ||
          Object.keys(model.lora_modules ?? {}).some((id) => focusSet.has(id))) {
        focusSet.add(model.model_id);
      }
    }
    const nowMs = this.now();
    const toFetch: Array<{ key: string; constraints: ResourceConstraints }> = [];

    for (const [key, group] of profiles) {
      const cached = this.entries.get(key);
      const isFocus = group.modelIds.some((id) => focusSet.has(id));
      const stale = !cached || nowMs - cached.fetchedAtMs >= this.ttlMs;

      if (options?.forceRefresh) {
        toFetch.push({ key, constraints: group.constraints });
      } else if (options?.refreshOnlyFocus) {
        if (isFocus && stale) {
          toFetch.push({ key, constraints: group.constraints });
        }
      } else if (stale || (isFocus && nowMs - cached.fetchedAtMs >= Math.min(30_000, this.ttlMs))) {
        toFetch.push({ key, constraints: group.constraints });
      }
    }

    // Fetch stale profiles with bounded concurrency.
    if (toFetch.length > 0) {
      const queue = [...toFetch];
      const workers = Array.from(
        { length: Math.min(this.maxConcurrency, queue.length) },
        async () => {
          while (queue.length > 0) {
            const next = queue.shift();
            if (!next) break;
            await this.fetchProfile(next.key, next.constraints, options?.signal);
          }
        },
      );
      await Promise.all(workers);
    }

    const fetchedAtNow = this.now();
    const out: MarketOfferSnapshot[] = [];
    for (const [key, group] of profiles) {
      const cached = this.entries.get(key);
      if (!cached) {
        out.push({
          model_ids: group.modelIds,
          constraints: group.constraints,
          fetched_at_ms: 0,
          age_secs: -1,
          offers: [],
          skipped: [],
          error: "Not yet queried (call search_cloud_offers to query live quotes)",
        });
      } else {
        out.push({
          model_ids: group.modelIds,
          constraints: group.constraints,
          fetched_at_ms: cached.fetchedAtMs,
          age_secs: Math.max(0, Math.round((fetchedAtNow - cached.fetchedAtMs) / 1000)),
          offers: cached.offers,
          skipped: cached.skipped,
          ...(cached.error ? { error: cached.error } : {}),
        });
      }
    }
    return out;
  }

  /** Force a live cloud offers query for arbitrary constraints (used by `search_cloud_offers` tool). */
  async queryLive(
    constraints: ResourceConstraints,
    signal?: AbortSignal,
  ): Promise<MarketOfferSnapshot> {
    const key = constraintProfileKey(constraints);
    const entry = await this.fetchProfile(key, constraints, signal);
    return {
      model_ids: [],
      constraints,
      fetched_at_ms: entry.fetchedAtMs,
      age_secs: 0,
      offers: entry.offers,
      skipped: entry.skipped,
      ...(entry.error ? { error: entry.error } : {}),
    };
  }

  private async fetchProfile(
    key: string,
    constraints: ResourceConstraints,
    signal?: AbortSignal,
  ): Promise<CacheEntry> {
    try {
      const res = await this.relay.searchOffers(constraints, signal);
      const entry: CacheEntry = {
        key,
        constraints,
        fetchedAtMs: this.now(),
        offers: res.data,
        skipped: res.skipped,
      };
      this.entries.set(key, entry);
      return entry;
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      const existing = this.entries.get(key);
      if (existing) {
        const updated: CacheEntry = {
          ...existing,
          error: `Refresh failed (${message}); showing cached quote`,
        };
        this.entries.set(key, updated);
        return updated;
      }
      const entry: CacheEntry = {
        key,
        constraints,
        fetchedAtMs: this.now(),
        offers: [],
        skipped: [],
        error: message,
      };
      this.entries.set(key, entry);
      return entry;
    }
  }
}
