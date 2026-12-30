import assert from "node:assert/strict";
import { it } from "node:test";
import type { Message } from "@earendil-works/pi-ai";
import { summarizeFleetHistory } from "../compaction.js";

it("bounds the historical record, keeps recent fleet changes and omits raw tool payloads", () => {
  const messages: Message[] = [
    { role: "user", timestamp: 0, content: "Previous summary and stale policy" },
    ...Array.from({ length: 200 }, (_, i) => ({
      role: "toolResult" as const, timestamp: i, toolCallId: String(i), toolName: "spin_up_instance",
      isError: false, content: [{ type: "text" as const, text: JSON.stringify({
        id: `instance-${i}`, model_id: "acme/chat", gpu: "4090", hourly_usd: 0.5, log_tail: "internal logs",
      }) }],
    })),
    { role: "toolResult", timestamp: 201, toolCallId: "201", toolName: "drain_instance",
      isError: true, content: [{ type: "text", text: "raw provider error" }] },
    { role: "toolResult", timestamp: 202, toolCallId: "202", toolName: "inspect_system_snapshot",
      isError: false, content: [{ type: "text", text: "oversized snapshot" }] },
  ];
  for (const window of [8_192, 262_144]) {
    const summary = summarizeFleetHistory(messages, window, () => false);
    assert.ok(Buffer.byteLength(summary) < 100 + Math.min(window / 8, 6_144));
    assert.match(summary, /spin_up_instance succeeded id=instance-199 model_id=acme\/chat/);
    assert.match(summary, /drain_instance failed/);
    assert.doesNotMatch(summary, /summary and stale|internal logs|raw provider|snapshot|instance-0\b/);
  }
});
