import type { Message } from "@earendil-works/pi-ai";

const FLEET_CHANGES = new Set([
  "spin_up_instance", "reallocate_instance", "park_instance_standby", "drain_instance",
  "terminate_instance", "update_virtual_model", "update_routing_config", "clear_model_hold",
]);

function excerpt(text: string, limit: number): string {
  const line = text.replace(/\s+/g, " ").replace(/[<>]/g, "").trim();
  return line.length <= limit ? line : line.slice(0, limit - 1) + "…";
}

/** Extract only known scalar fields. Tool results can contain large logs and snapshots. */
function outcome(message: Extract<Message, { role: "toolResult" }>): string {
  const status = message.isError ? "failed" : "succeeded";
  const result = message.content.find((part) => part.type === "text");
  if (!result || message.isError) return status;
  try {
    const data = JSON.parse(result.text);
    const fields = ["id", "instance_id", "model_id", "cloud", "gpu", "hourly_usd", "state", "reassign_to"];
    return [status, ...fields.flatMap((key) => {
      const value = data?.[key];
      return typeof value === "string" || typeof value === "number" ? [`${key}=${value}`] : [];
    })].join(" ");
  } catch {
    return status;
  }
}

/**
 * Summarize only the prefix selected by pi-durable. The kept tail, current
 * briefing and durable notes supply the rest. Never recursively copy an old
 * summary, reasoning, tool arguments, operator commands or historical policies.
 */
export function summarizeFleetHistory(
  messages: readonly Message[],
  contextWindow: number,
  skipDecision: (text: string) => boolean,
): string {
  const records: string[] = [];
  let remaining = Math.min(6_144, Math.max(512, Math.floor(contextWindow / 8)));
  for (let i = messages.length - 1; i >= 0; i--) {
    const message = messages[i]!;
    let detail: string;
    if (message.role === "toolResult" && FLEET_CHANGES.has(message.toolName)) {
      detail = `${message.toolName} ${excerpt(outcome(message), 240)}`;
    } else if (message.role === "assistant" && message.stopReason === "stop") {
      const text = message.content.flatMap((p) => p.type === "text" ? [p.text] : []).join(" ").trim();
      if (!text || skipDecision(text)) continue;
      detail = `Decision ${JSON.stringify(excerpt(text, 320))}`;
    } else {
      continue;
    }
    const at = new Date(message.timestamp);
    const line = `- ${Number.isFinite(at.getTime()) ? at.toISOString() : ""} ${detail}`;
    remaining -= Buffer.byteLength(line) + 1;
    if (remaining < 0) break;
    records.push(line);
  }
  return [
    "Historical fleet activity. Use the current briefing for live state and operator policy.",
    ...records.reverse(),
  ].join("\n");
}
