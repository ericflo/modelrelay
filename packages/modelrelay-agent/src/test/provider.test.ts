import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { computeCompactionPolicy } from "../manager.js";
import {
  buildModelRelayModel,
  createModelRelayModels,
  MODELRELAY_PROVIDER_ID,
} from "../provider.js";
import { INTERNAL_AGENT_HEADER } from "../relay-client.js";

describe("ModelRelay pi-ai provider", () => {
  it("extracts context windows, reasoning metadata, and internal-agent headers across backends", () => {
    const qwen = buildModelRelayModel("http://localhost:8080/v1", {
      id: "Qwen/Qwen3-32B",
      max_model_len: 131072,
    });
    assert.equal(qwen.contextWindow, 131072);
    assert.equal(qwen.reasoning, true);
    assert.equal(qwen.compat?.thinkingFormat, "qwen-chat-template");
    assert.equal(qwen.compat?.sendSessionAffinityHeaders, true);
    assert.equal(qwen.headers?.[INTERNAL_AGENT_HEADER], "1");

    const gptOss = buildModelRelayModel("http://localhost:8080/v1", {
      id: "openai/gpt-oss-120b",
      context_length: 65536,
    });
    assert.equal(gptOss.reasoning, true);
    assert.equal(gptOss.compat?.supportsReasoningEffort, true);
    assert.equal(gptOss.contextWindow, 65536);

    const plain = buildModelRelayModel("http://localhost:8080/v1", {
      id: "meta-llama/Llama-3.1-8B-Instruct",
      meta: { n_ctx: 32768 },
    });
    assert.equal(plain.reasoning, false);
    assert.equal(plain.contextWindow, 32768);
  });

  it("syncs virtual, real, and grouped models and pins cold selected models", async () => {
    const controller = createModelRelayModels({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: "mr_live_test",
    });

    const pinned = controller.syncModels({
      pinnedModelId: "cold-virtual-brain",
      relayModels: [
        { id: "real-worker-model", context_window: 32768 },
        { id: "embed-model", type: "embedding" },
      ],
      catalogEntries: [
        {
          model_id: "unified-pool-brain",
          kind: "grouped",
          state: "ready",
          ready_workers: 2,
          total_slots: 8,
          in_flight: 0,
          pool_targets: ["real-worker-model", "cold-virtual-brain"],
          context_window: 65536,
          reasoning: true,
        },
      ],
    });

    assert.ok(pinned);
    assert.equal(pinned.id, "cold-virtual-brain");
    assert.ok(controller.models.getModel(MODELRELAY_PROVIDER_ID, "real-worker-model"));
    assert.ok(controller.models.getModel(MODELRELAY_PROVIDER_ID, "unified-pool-brain"));
    assert.ok(controller.models.getModel(MODELRELAY_PROVIDER_ID, "cold-virtual-brain"));
    assert.equal(controller.models.getModel(MODELRELAY_PROVIDER_ID, "embed-model"), undefined);

    const auth = await controller.models.getAuth(MODELRELAY_PROVIDER_ID);
    assert.equal(auth?.auth.apiKey, "mr_live_test");
    assert.equal(auth?.auth.headers?.[INTERNAL_AGENT_HEADER], "1");
  });

  it("preserves discovered context window and reasoning metadata when /v1/models temporarily fails", () => {
    const controller = createModelRelayModels({
      baseUrl: "http://127.0.0.1:8080",
      apiKey: "mr_live_test",
    });

    const first = controller.syncModels({
      pinnedModelId: "Qwen4-35B-A3B",
      relayModels: [
        {
          id: "Qwen4-35B-A3B",
          context_window: 262_144,
          reasoning: true,
          supported_reasoning_efforts: ["off", "low", "high", "xhigh"],
        },
      ],
    });
    assert.equal(first?.contextWindow, 262_144);
    assert.equal(first?.reasoning, true);
    assert.equal(first?.thinkingLevelMap?.xhigh, "xhigh");

    // Simulate transient `/v1/models` outage while snapshot catalog still lists the model
    // without context_window metadata — must NOT downgrade back to 65_536!
    const afterTransient = controller.syncModels({
      pinnedModelId: "Qwen4-35B-A3B",
      relayModels: undefined,
      catalogEntries: [
        {
          model_id: "Qwen4-35B-A3B",
          kind: "real",
          state: "ready",
          ready_workers: 1,
          total_slots: 1,
          in_flight: 0,
        },
      ],
    });
    assert.equal(afterTransient?.contextWindow, 262_144);
    assert.equal(afterTransient?.reasoning, true);
    assert.equal(afterTransient?.thinkingLevelMap?.xhigh, "xhigh");
  });

  it("scales compaction thresholds safely across small and large context windows", () => {
    for (const ctx of [8_192, 32_768, 131_072, 262_144]) {
      const policy = computeCompactionPolicy(ctx);
      assert.equal(policy.enabled, true);
      assert.ok(policy.reserveTokens >= 1_024);
      assert.ok(policy.keepRecentTokens >= 1_024);
      assert.ok(policy.reserveTokens + policy.keepRecentTokens < ctx);
      assert.ok(policy.backgroundTokens < ctx - policy.reserveTokens);
    }
  });
});
