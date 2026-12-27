import {
  buildEditPreviewLines,
  computeDiffStats,
  parseNumberedDiffLines,
} from "./tool-rendering.js";

/**
 * Aggregate `edit` / `write` tool calls from one transcript into per-file
 * review entries. Pure data: the page renderer owns the HTML.
 *
 * The tool call carries the requested change (`arguments`); the matching
 * `toolResult.details.diff` is authoritative when the engine recorded one, so
 * an edit that was rebased/partially applied shows what actually happened.
 */
export function collectReviewItems(rawMessages = []) {
  const calls = new Map();
  const results = new Map();

  for (const message of rawMessages) {
    if (!message || typeof message !== "object") continue;
    if (message.role === "assistant" && Array.isArray(message.content)) {
      for (const block of message.content) {
        if (block?.type !== "toolCall") continue;
        const name = String(block.name || "");
        if (name !== "edit" && name !== "write") continue;
        const id = String(block.id || "");
        if (!id) continue;
        calls.set(id, {
          name,
          args: block.arguments && typeof block.arguments === "object" ? block.arguments : {},
          timestamp: message.timestamp,
        });
      }
    }
    if (message.role === "toolResult" && message.toolCallId) {
      results.set(String(message.toolCallId), message);
    }
  }

  const entries = [];
  for (const [id, call] of calls) {
    const result = results.get(id);
    const args = call.args || {};
    const path = String(args.path || "").trim();
    if (!path) continue;

    let lines = [];
    if (call.name === "edit") {
      const diff = result?.details?.diff;
      lines = typeof diff === "string"
        ? parseNumberedDiffLines(diff)
        : buildEditPreviewLines(args.oldText || "", args.newText || "");
    } else {
      const content = String(args.content || "");
      lines = content.split("\n").map((text, index) => ({
        kind: "added",
        prefix: "+",
        lineNumber: String(index + 1),
        text,
      }));
    }
    if (!lines.length) continue;

    const stats = computeDiffStats(lines);
    entries.push({
      id,
      messageId: `tool-${id}`,
      toolName: call.name,
      path,
      added: stats.added,
      removed: stats.removed,
      lines,
    });
  }

  const files = new Map();
  for (const entry of entries) {
    if (!files.has(entry.path)) {
      files.set(entry.path, { path: entry.path, added: 0, removed: 0, entries: [] });
    }
    const file = files.get(entry.path);
    file.added += entry.added;
    file.removed += entry.removed;
    file.entries.push(entry);
  }
  return [...files.values()];
}
