import { el, state } from "./state.js";
import {
  assistantParts,
  contentToRawText,
  contentToText,
  countImages,
  escapeAttribute,
  escapeHtml,
  formatDuration,
  formatTimestamp,
  friendlyProviderError,
  stripTerminalControlSequences,
} from "./formatters.js";
import { icon, toolIcon } from "./icons.js";
import { renderMarkdownLite } from "./markdown.js";
import { getToolPath, isToolPanelOpen, rememberToolPanelState, renderRichToolContent, renderToolBadge, summarizeCommand, truncateLabel } from "./tool-rendering.js";
import { scrollMessagesToBottom, showToast, updateJumpToLatestButton } from "./ui.js";

const INLINE_USER_CUSTOM_TYPES = new Set(["phone-inline-user-message"]);

function userContentDisplayText(content) {
  const imageCount = countImages(content);
  if (!Array.isArray(content)) return contentToText(content);

  const text = content
    .filter((part) => part?.type === "text")
    .map((part) => part.text || "")
    .join("")
    .trim();

  if (text) return text;
  if (imageCount === 1) return "[1 image attached]";
  if (imageCount > 1) return `[${imageCount} images attached]`;
  return contentToText(content);
}

function imageSource(part) {
  if (!part || part.type !== "image") return "";
  let source = "";
  if (typeof part.previewUrl === "string" && part.previewUrl) source = part.previewUrl;
  else if (typeof part.url === "string" && part.url) source = part.url;
  else if (
    typeof part.data === "string" &&
    part.data &&
    typeof part.mimeType === "string" &&
    /^image\/(?:png|jpeg|gif|webp|avif|svg\+xml)$/i.test(part.mimeType)
  ) {
    source = `data:${part.mimeType};base64,${part.data}`;
  }
  if (!source) return "";
  try {
    const url = new URL(source, window.location.href);
    const allowed = url.protocol === "https:" || url.protocol === "blob:" ||
      (url.protocol === "data:" && url.pathname.toLowerCase().startsWith("image/"));
    return allowed ? source : "";
  } catch {
    return "";
  }
}

function renderUserContent(content, fallbackText = "") {
  if (!Array.isArray(content)) {
    return {
      html: renderMarkdownLite(typeof content === "string" ? content : fallbackText),
      renderedImages: 0,
    };
  }

  const blocks = [];
  let imageIndex = 0;

  for (const part of content) {
    if (part?.type === "text") {
      const text = String(part.text || "");
      // Empty text parts are dropped, but a text part still counts as content:
      // image-only messages must not fall through to the fallback below, or
      // the attached images would disappear from the transcript.
      blocks.push(`<div class="user-message-text-block">${renderMarkdownLite(text)}</div>`);
      continue;
    }

    if (part?.type !== "image") continue;
    const src = imageSource(part);
    if (!src) continue;
    imageIndex += 1;
    const alt = part.name || `Attached image ${imageIndex}`;
    blocks.push(`
      <div class="user-message-image-wrap">
        <img class="user-message-image" src="${escapeAttribute(src)}" alt="${escapeAttribute(alt)}" loading="lazy" />
      </div>
    `);
  }

  if (!blocks.length) {
    return {
      html: renderMarkdownLite(fallbackText),
      renderedImages: 0,
    };
  }

  return {
    html: `<div class="user-message-inline-content">${blocks.join("")}</div>`,
    renderedImages: imageIndex,
  };
}

export function transformMessage(message, index) {
  if (!message || typeof message !== "object") return [];

  if (message.role === "user") {
    const display = userContentDisplayText(message.content);
    // The mode plugin injects transitions as a user-role message ("MODE
    // CHANGED to X by lane selection…"). It is an automation directive, not
    // something the user typed, so a right-aligned user bubble misattributes
    // it; render it as a centered system note instead.
    if (/^MODE CHANGED to\b/.test(String(display || "").trim())) {
      return [{
        id: `notice-${message.timestamp || index}`,
        kind: "notice",
        meta: formatTimestamp(message.timestamp),
        text: display,
      }];
    }
    return [{
      id: `user-${message.timestamp || index}`,
      kind: "user",
      meta: formatTimestamp(message.timestamp),
      text: display,
      rawContent: message.content,
      imageCount: countImages(message.content),
    }];
  }

  if (message.role === "assistant") {
    const parts = assistantParts(message.content);
    return [{
      id: `assistant-${message.timestamp || index}`,
      // `message.timestamp` is preserved through the live -> committed swap, so
      // the thinking section keeps its expanded state when the answer starts.
      key: `assistant-${message.timestamp || index}`,
      kind: "assistant",
      meta: [message.model, formatTimestamp(message.timestamp)].filter(Boolean).join(" · "),
      text: parts.text,
      thinking: parts.thinking,
      toolCalls: parts.toolCalls,
      images: parts.images,
      // A provider failure can finalize with `content: []` and only
      // `errorMessage` (a pre-content 429/5xx), so the error is the only
      // evidence the turn happened. Keep it on the item: the transcript
      // filters below must not mistake this terminal for empty plumbing.
      error: typeof message.errorMessage === "string" ? message.errorMessage : "",
      stopReason: typeof message.stopReason === "string" ? message.stopReason : "",
      details: message.usage || message.stopReason ? {
        usage: message.usage,
        stopReason: message.stopReason,
      } : undefined,
    }];
  }

  if (message.role === "toolResult") {
    return [{
      id: `tool-${message.toolCallId || message.timestamp || index}`,
      // Stable disclosure key: the tool-call id is the one identifier that is
      // identical for the live tool and for its committed transcript entry.
      key: `tool-${message.toolCallId || message.timestamp || index}`,
      kind: "tool",
      toolCallId: message.toolCallId,
      toolName: message.toolName || "tool",
      title: message.toolName || "tool",
      status: message.isError ? "error" : "done",
      text: contentToText(message.content),
      rawText: contentToRawText(message.content),
      rawContent: message.content,
      meta: formatTimestamp(message.timestamp),
      details: message.details,
      durationMs: Number.isFinite(message.durationMs) ? message.durationMs : null,
    }];
  }

  if (message.role === "bashExecution") {
    return [{
      id: `bash-${message.timestamp || index}`,
      key: `bash-${message.timestamp || index}`,
      kind: "tool",
      toolName: "bash",
      title: `bash · ${message.command || ""}`,
      command: message.command || "",
      args: { command: message.command || "" },
      status: message.cancelled ? "cancelled" : "done",
      text: message.output || "",
      rawText: message.output || "",
      meta: formatTimestamp(message.timestamp),
      details: {
        exitCode: message.exitCode,
        truncated: message.truncated,
        fullOutputPath: message.fullOutputPath,
      },
    }];
  }

  if (message.role === "custom") {
    if (message.display === false) return [];

    if (INLINE_USER_CUSTOM_TYPES.has(message.customType || "")) {
      return [{
        id: `custom-user-${message.timestamp || index}`,
        kind: "user",
        meta: formatTimestamp(message.timestamp),
        text: userContentDisplayText(message.content),
        rawContent: message.content,
        imageCount: countImages(message.content),
      }];
    }

    return [{
      id: `custom-${message.timestamp || index}`,
      kind: "custom",
      title: message.customType || "extension",
      text: contentToText(message.content),
      meta: formatTimestamp(message.timestamp),
      details: message.details,
      imageCount: countImages(message.content),
      images: Array.isArray(message.content)
        ? message.content.filter((part) => part?.type === "image")
        : [],
    }];
  }

  if (message.role === "branchSummary") {
    return [{
      id: `branch-summary-${message.timestamp || index}`,
      kind: "summary",
      title: "Branch summary",
      text: message.summary || "",
      meta: formatTimestamp(message.timestamp),
      details: { fromId: message.fromId },
    }];
  }

  if (message.role === "compactionSummary") {
    return [{
      id: `compaction-summary-${message.timestamp || index}`,
      kind: "summary",
      title: `Compaction summary${message.tokensBefore ? ` · ${message.tokensBefore.toLocaleString()} tokens` : ""}`,
      text: message.summary || "",
      meta: formatTimestamp(message.timestamp),
    }];
  }

  return [];
}

function renderMessageMeta(item, options = {}) {
  const pills = [];
  if (item.imageCount && !options.suppressImageCount) {
    pills.push(`<span class="inline-pill">${item.imageCount} image${item.imageCount === 1 ? "" : "s"}</span>`);
  }
  if (item.status) pills.push(`<span class="inline-pill">${escapeHtml(item.status)}</span>`);
  return pills.join("");
}

/*
 * Message-level disclosure state.
 *
 * Every render rebuilds the transcript HTML, so an open/closed <details> would
 * snap back to its default unless we remember it. Tool panels use
 * `data-tool-panel`; these are the same idea for the "Thinking" section.
 *
 * The key is written as TWO attributes rather than one concatenated string:
 * HTML attribute parsing normalises certain control characters (a NUL becomes
 * U+FFFD), so a single delimiter-packed key would not round-trip and the
 * lookup would miss. Ids and titles are plain text, so they survive intact.
 */
/**
 * Upper bound on remembered disclosure state.
 *
 * These maps are keyed per message / tool id, so a long session would otherwise
 * accumulate an entry for every panel ever rendered and never release them. The
 * oldest keys are dropped once the cap is reached; the only consequence is that
 * a very old panel returns to its default (collapsed) state.
 */
const DISCLOSURE_STATE_LIMIT = 500;

function rememberBounded(map, key, value) {
  map.set(key, value);
  if (map.size <= DISCLOSURE_STATE_LIMIT) return;
  // Map preserves insertion order, so the first key is the oldest.
  const oldest = map.keys().next();
  if (!oldest.done) map.delete(oldest.value);
}

export function detailStateKey(messageId, title) {
  return `${messageId}\u241f${title}`;
}

function isDetailOpen(messageId, title, defaultOpen = false) {
  const key = detailStateKey(messageId, title);
  // An explicit user toggle always wins, so the auto behaviour never fights
  // someone who opened or closed the section themselves.
  if (state.detailOpen.has(key)) return Boolean(state.detailOpen.get(key));
  return defaultOpen;
}

/**
 * Auto-open the live message's Thinking section while reasoning streams, then
 * collapse it once the answer starts.
 *
 * Keyed by message so the collapse is remembered: without recording it, the
 * next render would fall back to the default and re-open it.
 *
 * Once the user opens the section by hand we stop managing it entirely: the
 * auto-collapse fires on the first answer delta, which is exactly when a
 * reader starts scrolling the reasoning — fighting them here made the section
 * snap shut every few hundred milliseconds while streaming.
 */
function thinkingLabel() {
  return state.hiddenThinkingLabel || "Thinking";
}

function syncThinkingDisclosure(item) {
  const key = detailStateKey(item.id, thinkingLabel());

  // A manual toggle always wins: once the user opens or closes the section we
  // stop managing it.
  if (state.thinkingUserToggled?.has(key)) return;
  // The user opened this section and is reading it: stand down until they
  // collapse it themselves, no matter how many answer deltas arrive.
  if (userOpenedThinking(item)) return;

  if (item.live) {
    // While reasoning streams and no answer text exists yet, keep it open;
    // as soon as the answer starts, collapse it.
    rememberBounded(state.detailOpen, key, Boolean(item.thinking && !item.text));
    return;
  }

  // The message is finished. If the user never touched it, leave it collapsed
  // rather than storing an "open" state that would persist forever.
  if (state.detailOpen.get(key) === true) state.detailOpen.set(key, false);
}

function renderDetailSection(title, value, options = {}) {
  if (!value) return "";

  const body = options.markdown
    ? `<div class="detail-content detail-markdown">${renderMarkdownLite(value)}</div>`
    : `<pre class="detail-pre">${escapeHtml(value)}</pre>`;

  const messageId = options.messageId || "";
  const keyAttrs = messageId
    ? ` data-detail-message="${escapeAttribute(messageId)}" data-detail-title="${escapeAttribute(title)}"`
    : "";
  const open = messageId ? isDetailOpen(messageId, title, options.defaultOpen) : Boolean(options.defaultOpen);

  return `
    <details${keyAttrs}${open ? " open" : ""}>
      <summary>${escapeHtml(title)}</summary>
      ${body}
    </details>
  `;
}

/**
 * Secondary sections for an assistant message.
 *
 * Only "Thinking" is shown. A raw "Details" section dumped the message's usage
 * and stop-reason JSON, which is diagnostic noise rather than something worth
 * reading on a phone; "Tool calls" was redundant with the tool panels rendered
 * directly below the message.
 */
function renderAssistantDetails(item) {
  const messageId = item.id;
  const sections = [];
  if (state.showThinking && item.thinking) {
    syncThinkingDisclosure(item);
    sections.push(renderDetailSection(thinkingLabel(), item.thinking, {
      markdown: true,
      messageId,
      // Live reasoning starts expanded; the sync above records the collapse.
      defaultOpen: Boolean(item.live),
    }));
  }
  return sections.join("");
}

/**
 * True when the user has manually opened this message's Thinking section.
 *
 * Read AFTER the DOM sync but BEFORE the next auto-write, so the auto-collapse
 * can stand down for messages the user is reading. Lives outside the render
 * path state (detailOpen / thinkingUserToggled) because the user's open intent
 * may land between renders, where the toggle-based detection cannot see it.
 */
function userOpenedThinking(item) {
  if (!item?.id) return false;
  if (state.thinkingUserToggled?.has(detailStateKey(item.id, thinkingLabel()))) return true;
  const liveItem = item.live ? state.liveAssistant : null;
  const expandedId = state.userExpandedThinkingId;
  if (!expandedId) return false;
  return expandedId === item.id || (liveItem && expandedId === liveItem.id);
}

/**
 * Queued (not yet delivered) messages.
 *
 * When the phone sends a steer or follow-up while the agent is running, the
 * message is queued but pi has not consumed it yet. Previously the UI showed
 * nothing at all, so tapping Steer looked like it did nothing and there was no
 * way to take it back. These chips make the queue visible and cancellable.
 */
export function renderPendingMessages() {
  const pending = Array.isArray(state.pendingMessages) ? state.pendingMessages : [];
  const offline = Array.isArray(state.offlineQueue) ? state.offlineQueue : [];
  if (!pending.length && !offline.length) {
    el.pendingStrip.classList.add("hidden");
    el.pendingStrip.innerHTML = "";
    return;
  }

  // Offline prompts are never auto-replayed after a reconnect: they are a
  // draft queue, and the user presses Send on the chip so a flaky network can
  // never run the same prompt twice.
  // A prompt is only routable after the relay acknowledged this socket's
  // session selection; a just-reopened socket that has not re-selected yet
  // would otherwise drop the chip on a no-session error.
  const online =
    state.socket?.readyState === WebSocket.OPEN && state.selectionSocket === state.socket;
  const offlineHtml = offline.map((entry) => {
    const text = entry.text || "";
    return `
      <div class="pending-chip pending-chip-offline">
        <span class="pending-chip-kind">Pending offline</span>
        <span class="pending-chip-text" title="${escapeAttribute(text)}">${escapeHtml(text)}</span>
        <button
          class="pending-chip-send"
          data-send-offline="${escapeHtml(entry.id)}"
          ${online ? "" : "disabled"}
          aria-label="Send saved message"
          title="${online ? "Send this message" : "Reconnect to send"}"
        >Send</button>
        <button
          class="pending-chip-cancel"
          data-cancel-offline="${escapeHtml(entry.id)}"
          aria-label="Discard saved message"
          title="Discard saved message"
        >×</button>
      </div>
    `;
  }).join("");

  const pendingHtml = pending.map((entry) => {
    const label = entry.kind === "steer" ? "steer" : "follow-up";
    const images = entry.imageCount > 0 ? `${entry.imageCount} image${entry.imageCount === 1 ? "" : "s"}` : "";
    // Image-only queued messages have no text; showing "(no text)" looked like
    // the message was lost, so the image count carries the description instead.
    const text = entry.text || "";
    const parts = [text, images].filter(Boolean).join(" · ");
    return `
      <div class="pending-chip">
        <span class="pending-chip-kind">${escapeHtml(label)}</span>
        <span class="pending-chip-text" title="${escapeAttribute(parts || "")}">${escapeHtml(parts || "(empty)")}</span>
        <button
          class="pending-chip-cancel"
          data-cancel-pending="${escapeHtml(entry.id)}"
          data-cancel-text="${escapeAttribute(text)}"
          aria-label="Cancel queued message"
          title="Cancel queued message"
        >×</button>
      </div>
    `;
  }).join("");
  el.pendingStrip.innerHTML = offlineHtml + pendingHtml;
  el.pendingStrip.classList.remove("hidden");
}

/**
 * Collapse consecutive tool results into a single group.
 *
 * A busy turn emits one tool item per call, so reading a file, grepping, then
 * editing produced a wall of near-identical rows that pushed the actual reply
 * off screen. Grouping them keeps the transcript scannable: consecutive tool
 * items become one row showing the tool names and a count, expandable to the
 * individual calls.
 *
 * Only *consecutive* tools merge, so an assistant reply between two tool runs
 * still separates them into distinct groups.
 */
/**
 * The most useful one-line target for a tool: a file path, else a command.
 *
 * Tool *results* keep their arguments under `args` (linked from the matching
 * tool call), while live tools set a top-level `command`. Checking only one of
 * those made grouped bash calls render as a bare count instead of the command.
 */
function toolTargetOf(tool) {
  if (String(tool.toolName || "").toLowerCase() === "subagent") {
    const agent = tool.args?.agent || tool.args?.tasks?.[0]?.agent || "subagent";
    const task = tool.args?.task || tool.args?.tasks?.[0]?.task || "";
    return { kind: "path", value: task ? `${agent} · ${task}` : String(agent) };
  }
  const path = getToolPath(tool);
  if (path) return { kind: "path", value: path };
  const command = tool.command || tool.args?.command || "";
  if (command) return { kind: "command", value: String(command) };
  return { kind: "none", value: "" };
}

function groupConsecutiveTools(items) {
  /**
   * Invisible assistant entries (toolCall blocks with no text/thinking) are
   * pure session plumbing and must never split a run — otherwise every call
   * renders as its own TOOL/PI/TOOL/PI sandwich, which is exactly why calls
   * never grouped on the phone.
   */
  const isInvisible = (item) =>
    item &&
    item.kind === "assistant" &&
    !String(item.text || "").trim() &&
    // A failed or aborted terminal has no content by design; it is still a
    // real turn and must keep its own row instead of vanishing into a group.
    !String(item.error || "").trim() &&
    item.stopReason !== "error" &&
    item.stopReason !== "aborted" &&
    !(state.showThinking && String(item.thinking || "").trim());

  /**
   * Items that always start a new group and always stay visible as-is.
   */
  /**
   * Does another tool call follow this index before the next hard break?
   *
   * Used for the live-streaming tail: narration deltas land BEFORE the next
   * tool call exists, so a naive rule would split the group at every sentence
   * and re-open a new group for the next call. When a tool DOES follow, the
   * live entry is narration mid-run and joins the group instead of breaking
   * it.
   */
  const toolFollows = (from) => {
    for (let i = from + 1; i < items.length; i += 1) {
      const item = items[i];
      if (item.kind === "tool") return true;
      if (item.kind === "assistant") continue;
      return false;
    }
    return false;
  };

  const isHardBreak = (item) =>
    item.kind === "user" ||
    item.kind === "summary" ||
    item.kind === "custom" ||
    (item.kind === "assistant" && item.live === true && !toolFollows(items.indexOf(item)));

  /**
   * Indices of the FINAL answer per turn: the last VISIBLE assistant item of
   * a turn, when at least one tool ran in that turn. That entry is the reply
   * the user is waiting for and must stay in the body — only narration
   * BEFORE the last call joins the group. The live streaming tail is never
   * the final answer (it is still being written).
   */
  const finalAnswerIndices = new Set();
  {
    let turnStart = -1;
    for (let i = 0; i <= items.length; i += 1) {
      const item = items[i];
      const endsTurn = !item || isHardBreak(item);
      if (!endsTurn) {
        if (turnStart === -1) turnStart = i;
        continue;
      }
      if (turnStart !== -1) {
        const turnHasTool = items
          .slice(turnStart, i)
          .some((entry) => entry.kind === "tool");
        if (turnHasTool) {
          for (let j = i - 1; j >= turnStart; j -= 1) {
            const candidate = items[j];
            if (candidate.kind !== "assistant" || isInvisible(candidate)) continue;
            // A live entry with a tool after it is mid-run narration, not the
            // answer (case: narration deltas streamed, next call started).
            if (candidate.live === true && toolFollows(j)) continue;
            finalAnswerIndices.add(j);
            break;
          }
        }
      }
      turnStart = item && !isHardBreak(item) ? turnStart : -1;
      if (item && !isHardBreak(item)) turnStart = i;
    }
  }

  const out = [];
  let run = [];
  let runNotes = [];

  const continuesRun = (previous, item) => {
    if (!previous || previous.kind !== "tool" || item.kind !== "tool") return false;
    // A duplicate pair (same call committed + still live) starts its own run:
    // the committed entry wins for display, and the duplicate is dropped by
    // the caller before grouping.
    if (previous.toolCallId && item.toolCallId && previous.toolCallId === item.toolCallId) return false;
    return true;
  };

  const flush = () => {
    if (!run.length) {
      out.push(...runNotes);
      runNotes = [];
      return;
    }
    if (run.length === 1) {
      // Single call: prose stays prose, nothing is folded into a group. The
      // absorbed narration must be released too, not dropped.
      out.push(...runNotes, run[0]);
    } else {
      // Keyed by the first tool in the run, and deliberately NOT prefixed with
      // the item kind: a run that starts as a single tool and grows into a
      // group must keep the same disclosure key, or the panel collapses the
      // instant the second call arrives.
      const { key: groupKey } = run[0];
      out.push({
        id: `toolgroup-${groupKey || run[0].id}`,
        panelKey: groupKey || run[0].id,
        kind: "toolgroup",
        tools: run.slice(),
        notes: runNotes.slice(),
        live: run.some((tool) => tool.live),
        errorCount: run.reduce((n, tool) => n + (tool.status === "error" ? 1 : 0), 0),
      });
    }
    run = [];
    runNotes = [];
  };

  /**
   * TURN-SCOPED grouping.
   *
   * One assistant turn = one group: every tool call from the first to the
   * last joins the same group, and narration between calls is carried as
   * group notes. This is deliberate over a stricter "only while another call
   * follows" rule: during STREAMING a narration delta lands BEFORE the next
   * tool call exists, so a lookahead-based rule would split the group at
   * every sentence and re-open a new group for the next call — the exact
   * "merges keep breaking apart" churn. With a turn boundary the group's
   * first tool never changes, so the panel key (and its open state) stays
   * stable no matter how the deltas arrive.
   *
   * The turn's final answer (last visible assistant entry, after the last
   * call) is exempted above and renders as normal body text.
   */
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    if (isInvisible(item)) continue;
    if (finalAnswerIndices.has(i) || isHardBreak(item)) {
      flush();
      out.push(item);
      continue;
    }
    if (item.kind === "tool") {
      const previous = run[run.length - 1] || null;
      if (!continuesRun(previous, item)) flush();
      run.push(item);
      continue;
    }
    if (item.kind === "assistant" && run.length) {
      // Narration between calls: carried inside the group as notes.
      runNotes.push(item);
      continue;
    }
    flush();
    out.push(item);
  }
  flush();

  return out;
}

/** Distinct tool names in a group, in first-seen order. */
function groupToolNames(group) {
  const seen = [];
  for (const tool of group.tools) {
    const name = String(tool.toolName || tool.title || "tool").trim().split(" \u00b7 ")[0].toLowerCase();
    if (name && !seen.includes(name)) seen.push(name);
  }
  return seen;
}

/**
 * Body for a tool inside an expanded group.
 *
 * The group row above already names the tool and shows its target, so a nested
 * panel's own summary line just repeats it. Shell calls therefore show only
 * their output; other tools keep their normal rich rendering with the summary
 * stripped.
 */
function renderGroupedToolBody(tool) {
  const rich = renderRichToolContent(tool);
  if (rich) {
    // The group row above already names the tool and its target, so a nested
    // collapsible panel would just repeat it. Unwrap the panel entirely and
    // keep only its body: leaving a <details> without a <summary> makes the
    // browser draw its own "Details" label.
    const body = rich.match(/<div class="tool-panel-body">([\s\S]*)<\/div>\s*<\/details>\s*$/);
    return body ? body[1] : rich;
  }
  const text = String(tool.text || "").slice(0, 4000);
  if (!text.trim()) return "";
  return `<pre class="tool-terminal-block">${escapeHtml(text)}</pre>`;
}

/**
 * One-line digest for a live tail: tool name, target, status badge. Rendered
 * under the group/single summary while the call runs — like appending a
 * single tool row, never the full output block.
 */
function livetailDigest(tool) {
  const label = String(tool.toolName || tool.title || "tool").trim().split(" · ")[0];
  const targetInfo = toolTargetOf(tool);
  const target = targetInfo.kind === "command"
    ? (() => {
        const c = summarizeCommand(targetInfo.value, 64);
        return `<span class="cmd-program">${escapeHtml(c.program)}</span>${c.rest ? " " + escapeHtml(c.rest) : ""}`;
      })()
    : targetInfo.value
      ? escapeHtml(truncateLabel(targetInfo.value, 80))
      : "";
  const badge = tool.status === "error"
    ? renderToolBadge("failed", "removed")
    : renderToolBadge("running", "accent");
  return `
    <div class="livetail-digest">
      <span class="livetail-spinner" aria-hidden="true"></span>
      <span class="livetail-name">${escapeHtml(label)}</span>
      ${target ? `<span class="livetail-target mono">${target}</span>` : ""}
      ${badge}
    </div>
  `;
}

/**
 * One-line rendering for a standalone tool call.
 *
 * Previously a tool produced a two-line block: a "TOOL <time>" header and then
 * a "SHELL COMMAND <cmd>" row. That wasted vertical space and made a single
 * call look different from a group. Now it is one row — tool name, target,
 * duration — with the detail available on expand.
 */
function renderSingleTool(item) {
  const targetInfo = toolTargetOf(item);
  const label = String(item.toolName || item.title || "tool").trim().split(" · ")[0].toUpperCase();
  const isOpen = isToolPanelOpen(item.panelKey || item.key || item.id, false);

  const target = targetInfo.kind === "command"
    ? (() => {
        const c = summarizeCommand(targetInfo.value, 60);
        return `<span class="cmd-program">${escapeHtml(c.program)}</span>${c.rest ? " " + escapeHtml(c.rest) : ""}`;
      })()
    : targetInfo.value
      ? escapeHtml(truncateLabel(targetInfo.value, 68))
      : "";

  const statusBadge = item.status === "error"
    ? renderToolBadge("failed", "removed")
    : item.status === "running"
      ? renderToolBadge("running", "accent")
      : item.status === "done"
        ? renderToolBadge("done", "added")
        : "";
  const ms = Number(item.durationMs);
  const duration = Number.isFinite(ms) && ms > 0 ? renderToolBadge(formatDuration(ms), "neutral") : "";

  /**
   * Live tail BELOW the summary row: a compact digest line (tool + target +
   * status + duration) for the running call — not the full output block.
   * Same visual as a single-tool row, so the running step reads as one line.
   */
  const liveTail = item.live || item.status === "running"
    ? `<div class="tool-group-livetail" data-livetail-key="${escapeHtml(item.key || item.id || "")}">${livetailDigest(item)}</div>`
    : "";

  return `
    <div class="toolgroup-wrap">
      <details class="tool-panel tool-panel-single" data-tool-panel="${escapeHtml(item.panelKey || item.key || item.id)}" ${isOpen ? "open" : ""}>
        <summary class="tool-panel-summary">
          <div class="tool-panel-summary-copy">
            <div class="tool-panel-eyebrow"><span class="tool-icon">${icon(toolIcon(item.toolName || item.title || ""))}</span>${escapeHtml(label)}</div>
            <div class="tool-panel-path mono">${target}</div>
          </div>
          <div class="tool-panel-badges">${statusBadge}${duration}</div>
        </summary>
        <div class="tool-panel-body">
          ${renderGroupedToolBody(item)}
        </div>
      </details>
      ${liveTail}
    </div>
  `;
}

function renderToolGroup(group) {
  const count = group.tools.length;
  const names = groupToolNames(group);
  const isOpen = isToolPanelOpen(group.panelKey || group.id, false);

  // Collapsed view shows what the group is doing NOW: the LAST call's target,
  // with the program emphasized, plus that call's own duration. The right-side
  // badges still carry the whole-group rollup (count / failed / total time).
  const targets = group.tools.map((tool) => toolTargetOf(tool)).filter((t) => t.value);
  const lastTarget = targets[targets.length - 1];
  const earlierCount = Math.max(0, targets.length - 1);
  const lastTool = group.tools[group.tools.length - 1];
  const lastMs = Number(lastTool?.durationMs);
  const lastDuration = Number.isFinite(lastMs) && lastMs > 0 ? formatDuration(lastMs) : "";
  const digestHtml = lastTarget
    ? (lastTarget.kind === "command"
        ? (() => {
            const c = summarizeCommand(lastTarget.value, 48);
            return `<span class="cmd-program">${escapeHtml(c.program)}</span>${c.rest ? " " + escapeHtml(c.rest) : ""}`;
          })()
        : escapeHtml(truncateLabel(lastTarget.value, 60)))
      + (earlierCount > 0 ? `<span class="cmd-more">  +${earlierCount}</span>` : "")
    : "";
  // When the tail call is still running, its live badge (below) says so; the
  // collapsed title never hides an in-flight call behind an old duration.
  const running = group.tools.some((tool) => tool.status === "running" || tool.live);

  const badges = [`${count} call${count === 1 ? "" : "s"}`];
  if (group.errorCount) badges.push(`${group.errorCount} failed`);
  if (running) badges.push("running");
  // Total elapsed for the group, so a long batch is visible when collapsed.
  const totalMs = group.tools.reduce((sum, tool) => sum + (Number(tool.durationMs) || 0), 0);
  if (totalMs > 0) badges.push(formatDuration(totalMs));

  /**
   * Narration absorbed between calls. When a note carries only reasoning
   * (`thinking` with no visible text), keep it collapsed like the turn's
   * Thinking block instead of pasting internal reasoning into the transcript
   * as ordinary assistant prose.
   */
  const noteRows = (group.notes || []).map((note) => {
    const narration = String(note.text || "").trim();
    const thinking = String(note.thinking || "").trim();
    if (!narration && thinking) {
      return `<details class="group-note thinking-note"><summary>Thinking</summary>${renderMarkdownLite(thinking)}</details>`;
    }
    return `
      <article class="message assistant group-note">${assistantTerminalNotice(note)}${renderMarkdownLite(narration || thinking)}</article>
    `;
  }).join("");

  const rows = group.tools.map((tool) => {
    const label = String(tool.toolName || tool.title || "tool").trim().split(" \u00b7 ")[0];
    // Commands get the same program/args split as the dedicated bash panel so
    // a grouped run stays readable instead of showing a wall of flags.
    const targetInfo = toolTargetOf(tool);
    const target = targetInfo.kind === "command" ? summarizeCommand(targetInfo.value, 64) : null;
    const targetText = targetInfo.kind === "path" ? truncateLabel(targetInfo.value, 80) : "";
    const badge = tool.status === "error"
      ? renderToolBadge("failed", "removed")
      : tool.status === "running"
        ? renderToolBadge("running", "accent")
        : renderToolBadge("done", "added");
    const ms = Number(tool.durationMs);
    const duration = Number.isFinite(ms) && ms > 0 ? renderToolBadge(formatDuration(ms), "neutral") : "";

    // Each child row toggles its own output. Collapsed by default: opening a
    // group should show the list of calls, not every byte of their output.
    const childKey = `child-${tool.key || tool.id}`;
    const childOpen = isToolPanelOpen(childKey, false);

    return `
      <details class="tool-group-item" data-tool-panel="${escapeHtml(childKey)}" ${childOpen ? "open" : ""}>
        <summary class="tool-group-row">
          <span class="tool-group-chevron" aria-hidden="true"></span>
          <span class="tool-icon">${icon(toolIcon(label))}</span>
          <span class="tool-group-name">${escapeHtml(label)}</span>
          ${target
            ? `<span class="tool-group-target mono" title="${escapeAttribute(targetInfo.value)}"><span class="cmd-program">${escapeHtml(target.program)}</span>${target.rest ? " " + escapeHtml(target.rest) : ""}</span>`
            : targetText ? `<span class="tool-group-target mono" title="${escapeAttribute(targetInfo.value)}">${escapeHtml(targetText)}</span>` : ""}
          ${badge}
          ${duration}
        </summary>
        <div class="tool-group-detail">${renderGroupedToolBody(tool)}</div>
      </details>
    `;
  }).join("");

  const summaryText = names.join(", ") || "tools";

  /**
   * Live tail: the LAST call's output, rendered OUTSIDE the collapsed
   * details so it is always visible — even when the group is folded. This is
   * what "what is Pi doing right now" means: the current call's full detail
   * (command + streaming output) sitting directly under the group header,
   * exactly like the CLI transcript. Only shown while that call is running;
   * finished calls collapse back into the group.
   */
  /**
   * Live tail: a compact digest line for the group's LAST call while the
   * turn is ongoing — running or just-finished — positioned BELOW the
   * collapsible group. When call N finishes it keeps showing N's digest;
   * when call N+1 starts, the same line swaps to N+1. Disappears once the
   * whole turn settles.
   */
  const liveTail = lastTool && (group.live || lastTool.live || lastTool.status === "running")
    ? `<div class="tool-group-livetail" data-livetail-key="${escapeHtml(lastTool.key || lastTool.id || "")}">${livetailDigest(lastTool)}</div>`
    : "";

  // Narration first (real prose), then the collapsible tool block. The group
  // renders as one compact unit: text, calls, text, calls — without ever
  // splitting the run into separate TOOL/PI bubbles.
  return `
    <div class="toolgroup-wrap">
      ${noteRows}
      <details class="tool-group" data-tool-panel="${escapeHtml(group.panelKey || group.id)}" ${isOpen ? "open" : ""}>
        <summary class="tool-group-head">
          <span class="tool-group-chevron" aria-hidden="true"></span>
          <span class="tool-group-icon" aria-hidden="true">
            <svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round">
              <path d="M2 4h12M2 8h8M2 12h10" />
            </svg>
          </span>
          <span class="tool-group-head-main">
            <span class="tool-group-head-title">${escapeHtml(summaryText)}</span>
            <span class="tool-group-head-sub mono">${digestHtml || escapeHtml(`${count} call${count === 1 ? "" : "s"}`)}${!digestHtml && lastDuration ? ` · ${escapeHtml(lastDuration)}` : ""}</span>
          </span>
          <span class="tool-group-head-badges">${badges.map((b) => renderToolBadge(b, b.includes("failed") ? "removed" : b === "running" ? "accent" : "neutral")).join("")}</span>
        </summary>
        <div class="tool-group-body">
          ${rows}
        </div>
      </details>
      ${liveTail}
    </div>
  `;
}

/**
 * Visible row for an assistant terminal that carries no content.
 *
 * A provider failure can finalize with `content: []` and only an
 * `errorMessage`; an abort can finalize the same way. Their transcript entry
 * is real, so dropping it would make the prompt look like it was never sent.
 * The row reuses the message layout instead of inventing a new surface.
 */
function assistantTerminalNotice(item, retryText = "") {
  if (item.kind !== "assistant") return "";
  const error = String(item.error || "").trim();
  if (error || item.stopReason === "error") {
    // A retry pressed while Pi is busy must not look like a dead button: render
    // it disabled with an explanation instead of silently swallowing the tap.
    // Manual retry is also blocked while an automatic (backoff) retry is in
    // flight, since that turn is already being re-driven by the host.
    const retryBusy = Boolean(
      state.retrying
      || state.workingUntilSettled
      || state.status?.isStreaming
      || state.snapshotState?.isStreaming
    );
    const retry = String(retryText || "").trim()
      ? `<button type="button" class="message-retry" data-retry-prompt="${escapeAttribute(retryText)}"${retryBusy ? ` disabled aria-disabled="true" title="Pi is still working"` : ""}>Retry</button>`
      : "";
    return `<div class="message-alert"><span>${escapeHtml(friendlyProviderError(error || "Agent error"))}</span>${retry}</div>`;
  }
  const hasContent = String(item.text || "").trim()
    || (state.showThinking && String(item.thinking || "").trim());
  if (item.stopReason === "aborted" && !hasContent) {
    return `<div class="message-alert aborted">Operation aborted</div>`;
  }
  return "";
}

function renderMessage(item, options = {}) {
  if (item.kind === "toolgroup") return renderToolGroup(item);
  if (item.kind === "tool") return renderSingleTool(item);
  const richTool = "";
  const roleLabel = {
    assistant: "Pi",
    custom: item.title || "Extension",
    notice: "Mode",
    summary: item.title || "Summary",
    system: "System",
    tool: richTool ? "Tool" : item.title || "Tool",
    user: "You",
  }[item.kind] || "Message";

  const renderedUser = item.kind === "user"
    ? renderUserContent(item.rawContent, item.text || "")
    : { html: "", renderedImages: 0 };

  const bodyMain = richTool || (item.kind === "tool"
    ? `<pre>${escapeHtml(item.text || "")}</pre>`
    : item.kind === "user"
      ? `${renderedUser.html}${item.retried ? '<span class="retried-pill" title="This message was retried">retried</span>' : ""}`
      : item.kind === "assistant"
        ? `${assistantTerminalNotice(item, options.retryText)}${renderMarkdownLite(item.text || "")}`
        : renderMarkdownLite(item.text || ""));

  // Images attached to assistant / extension messages (content parts the
  // text-only path used to drop entirely).
  const messageImages = item.kind !== "user" && Array.isArray(item.images) && item.images.length
    ? `<div class="message-images">${item.images.map((part, imageIndex) => {
        const src = imageSource(part);
        if (!src) return "";
        const alt = part?.name || `Image ${imageIndex + 1}`;
        return `<div class="user-message-image-wrap"><img class="user-message-image" src="${escapeAttribute(src)}" alt="${escapeAttribute(alt)}" loading="lazy" /></div>`;
      }).join("")}</div>`
    : "";

  // Only assistant messages carry a secondary section (Thinking). Tool results
  // and summaries no longer render a raw "Details" JSON dump.
  const extraDetails = item.kind === "assistant" ? renderAssistantDetails(item) : "";

  // A body that renders to nothing (empty user text, assistant turn with only
  // tool calls) must not leave an empty padded shell in the transcript — but a
  // reasoning-only turn still has its Thinking block to show.
  const bodyHasContent = Boolean(String(bodyMain).trim()) || Boolean(messageImages) || Boolean(extraDetails);

  // Assistant output shows the "Pi / model · time" line only on its FIRST
  // message after a user turn. Repeating it before every assistant message was
  // noise; showing it once delimits the reply from what came before.
  const showHeader = item.kind !== "user" && item.kind !== "notice" && (item.kind !== "assistant" || options.firstOfTurn === true);
  const header = showHeader
    ? `<div class="message-header">
        <div class="role-badge">${escapeHtml(roleLabel)}${item.live ? " · live" : ""}</div>
        <div class="meta">${escapeHtml(item.meta || "")}</div>
      </div>`
    : "";

  const actions = (item.kind === "user" || (item.kind === "assistant" && !item.live))
    ? `<div class="message-actions">
        <button type="button" class="message-copy" data-copy-message aria-label="Copy message" title="Copy message">${icon("copy")}</button>
      </div>`
    : "";

  return `
    <article class="message ${item.kind}" data-message-id="${escapeAttribute(item.id)}">
      ${header}
      ${bodyHasContent ? `
      <div class="message-body">
        ${bodyMain}
        ${messageImages}
        ${richTool ? "" : renderMessageMeta(item, { suppressImageCount: renderedUser.renderedImages > 0 })}
        ${extraDetails}
        ${actions}
      </div>
      ` : ""}
    </article>
  `;
}

function enrichToolItems(items) {
  const toolCalls = new Map();

  for (const item of items) {
    if (item.kind !== "assistant" || !Array.isArray(item.toolCalls)) continue;
    for (const toolCall of item.toolCalls) {
      if (!toolCall?.id) continue;
      toolCalls.set(toolCall.id, toolCall);
    }
  }

  const enriched = items.map((item) => {
    if (item.kind !== "tool" || item.args || !item.toolCallId) return item;
    const linked = toolCalls.get(item.toolCallId);
    if (!linked) return item;
    return { ...item, args: linked.arguments || {} };
  });

  // Assistant entries whose only content is toolCall blocks are pure session
  // plumbing: pi writes assistant(toolCall) -> toolResult for every single
  // call, so keeping the empty shells (a) split every consecutive tool run
  // into TOOL/PI/TOOL/PI — calls never grouped — and (b) rendered as blank
  // bubbles. Their call metadata has already been merged onto the matching
  // tool items above, so they are dropped here for good.
  //
  // Error and abort terminals are the exception: a pre-content 429/5xx (or an
  // abort) has no text, no thinking and no tool calls, yet it is the only
  // record that the user's prompt failed. Drop it and the failed turn looks
  // like it was never sent.
  return enriched.filter((item) => {
    if (item.kind !== "assistant") return true;
    if (String(item.text || "").trim()) return true;
    if (String(item.error || "").trim()) return true;
    if (item.stopReason === "error" || item.stopReason === "aborted") return true;
    if (state.showThinking && String(item.thinking || "").trim()) return true;
    // No text, no thinking, no terminal: the entry carries nothing a reader
    // can see (an empty tool-call shell or a live item still awaiting its
    // first delta), so it is dropped.
    return false;
  });
}

function currentItems() {
  const items = [...state.messages];

  // A snapshot carries both the committed toolResult and the still-remembered
  // live tool for the same call. Rendering both duplicated the call and made
  // the surrounding group split and rejoin on every push, which is what made
  // an open panel flicker shut. The committed entry wins: its key is stable.
  const committedToolCallIds = new Set();
  for (const item of items) {
    if (item.kind === "tool" && item.toolCallId) committedToolCallIds.add(item.toolCallId);
  }

  for (const tool of state.liveTools.values()) {
    if (tool?.toolCallId && committedToolCallIds.has(tool.toolCallId)) continue;
    items.push(tool);
  }
  if (state.liveAssistant) items.push(state.liveAssistant);
  return groupConsecutiveTools(enrichToolItems(items));
}

function hasLiveItems() {
  if (state.liveAssistant?.live) return true;
  for (const tool of state.liveTools.values()) {
    if (tool?.live) return true;
  }
  return false;
}

export function clearTransientState() {
  state.liveAssistant = null;
  state.liveTools.clear();
  state.userExpandedThinkingId = null;
  lastRenderSignature = "";
  lastRenderIds = [];
}

let streamRenderQueued = false;
let streamRenderTimer = null;
let lastStreamFlushAt = 0;
let lastRenderSignature = "";
let lastRenderIds = [];
const STREAM_RENDER_MIN_MS = 80;

function renderSignature(items) {
  const pending = (state.pendingMessages || [])
    .map((message) => `${message.id || ""}:${(message.text || "").length}`)
    .join(",");
  return [
    state.showThinking ? "1" : "0",
    state.hiddenThinkingLabel || "",
    pending,
    ...items.map((item) => {
      const text = String(item.text || "");
      const groupDigest = item.kind === "toolgroup"
        ? (item.tools || []).map((tool) => [
            tool.id || "",
            tool.status || "",
            tool.durationMs || 0,
            String(tool.text || "").length,
          ].join(",")).join(";")
          + `#${item.errorCount || 0}#${(item.notes || []).length}`
        : "";
      return [
        item.id || "",
        item.kind || "",
        item.status || "",
        item.live ? "1" : "0",
        text.length,
        text ? text.charCodeAt(text.length - 1) : 0,
        (item.thinking || "").length,
        String(item.error || "").length,
        item.stopReason || "",
        item.toolCalls?.length || 0,
        item.images?.length || 0,
        item.durationMs || 0,
        item.firstOfTurn ? "1" : "0",
        item.meta || "",
        item.title || "",
        groupDigest,
      ].join(":");
    }),
  ].join("|");
}

/**
 * Coalesce streaming re-renders to a bounded cadence.
 *
 * Each text/thinking delta and tool update used to rebuild the entire
 * transcript (innerHTML over up to 60 messages, tool groups included). At
 * token rates that is dozens of full DOM rebuilds per second on a phone —
 * visible jank and battery burn. One flush per ~80ms keeps the stream smooth
 * and cuts client CPU sharply; `renderMessages` additionally skips the rebuild
 * when the transcript signature did not change.
 */
export function scheduleStreamRender() {
  if (streamRenderQueued) return;
  streamRenderQueued = true;
  const wait = Math.max(0, STREAM_RENDER_MIN_MS - (performance.now() - lastStreamFlushAt));
  const flush = () => {
    streamRenderTimer = null;
    streamRenderQueued = false;
    lastStreamFlushAt = performance.now();
    renderMessages();
  };
  streamRenderTimer = setTimeout(flush, wait);
}

// When the lazy markdown parser arrives, repaint the transcript once: early
// frames rendered with the escaped-text fallback, and this upgrades them to
// real markdown (code fences, lists, tables…) without any user action. The
// render signature must be invalidated first, or the identical item text
// would be skipped as "nothing changed".
document.addEventListener("pi-phone:markdown-ready", () => {
  lastRenderSignature = "";
  scheduleStreamRender();
});

/**
 * The live assistant item is about to become its committed transcript entry.
 * The ids are identical by design, so the "user is reading this Thinking
 * section" marker carries over instead of being dropped at the swap.
 */
export function carryThinkingExpansionTo(previousId, nextId) {
  if (!state.userExpandedThinkingId) return;
  if (previousId && state.userExpandedThinkingId === previousId) {
    state.userExpandedThinkingId = nextId || previousId;
  }
}

export function clearSnapshotView() {
  state.snapshotState = null;
  state.snapshotWorkerId = null;
  state.messages = [];
  state.pendingMessages = [];
  state.tree = null;
  // The footer falls back to `state.stats.tokens` when the snapshot has no
  // usage; without this an empty new session showed the previous session's
  // ↑20.5k numbers until a new stats frame arrived.
  state.stats = null;
  state.backgroundCalls = [];
  state.backgroundRecent = [];
  // Windowing bookkeeping resets with the transcript.
  state.historyTruncated = false;
  state.totalMessageCount = 0;
  state.loadedMessageCount = 0;
  state.loadingEarlier = false;
  clearTransientState();
}

export function handleAssistantEvent(event, providerMessage) {
  if (!event) return;
  if (!state.liveAssistant) {
    // Key the live item by the provider message's timestamp when it is known:
    // that is exactly what `transformMessage` uses once the message is
    // committed, so the id survives the live -> committed swap and the thinking
    // section keeps its expanded state instead of snapping shut when the answer
    // begins. The fallback keeps successive turns from sharing one detail key.
    const stableId = providerMessage?.timestamp
      ? `assistant-${providerMessage.timestamp}`
      : `assistant-live-${Date.now()}`;
    state.liveAssistant = {
      id: stableId,
      key: stableId,
      kind: "assistant",
      live: true,
      text: "",
      thinking: "",
      toolCalls: [],
      meta: "Streaming…",
    };
  }

  if (event.type === "text_delta") state.liveAssistant.text += stripTerminalControlSequences(event.delta || "");
  if (event.type === "thinking_delta") state.liveAssistant.thinking += stripTerminalControlSequences(event.delta || "");
  if (event.type === "toolcall_end" && event.toolCall) {
    state.liveAssistant.toolCalls.push({ id: event.toolCall.id || "", name: event.toolCall.name || "tool", arguments: event.toolCall.arguments || {} });
  }
  if (event.type === "error") {
    // The wire event is `{type:"error", reason, error: AssistantMessage}`;
    // `event.message` never exists there, so reading it alone always fell back
    // to the generic label.
    showToast(friendlyProviderError(event.error?.errorMessage || event.message || "Agent error"), "error");
  }
  scheduleStreamRender();
}

export function upsertLiveTool(toolId, value) {
  state.liveTools.set(toolId, value);
  scheduleStreamRender();
}

export function renderLoadEarlier() {
  if (!el.loadEarlierButton) return;
  const hasItems = state.messages.length > 0;
  const show = hasItems && (state.historyTruncated || state.loadedMessageCount < state.totalMessageCount) && !state.loadingEarlier;
  el.loadEarlierButton.classList.toggle("hidden", !show);
  if (show) {
    const remaining = Math.max(0, state.totalMessageCount - state.loadedMessageCount);
    el.loadEarlierButton.textContent = remaining > 0
      ? `Load earlier messages (${remaining} older)`
      : "Load earlier messages";
    el.loadEarlierButton.disabled = false;
  }
  if (state.loadingEarlier && !el.loadEarlierButton.classList.contains("hidden")) {
    el.loadEarlierButton.textContent = "Loading…";
    el.loadEarlierButton.disabled = true;
  }
}

/**
 * Prepend a page of older messages, preserving scroll position so the view
 * does not jump when history is inserted above the fold.
 */
export function prependEarlierMessages(olderItems) {
  if (!Array.isArray(olderItems) || olderItems.length === 0) return;

  const before = el.messages.getBoundingClientRect().height;
  const scrollY = window.scrollY;

  state.messages = [...olderItems, ...state.messages];
  state.loadedMessageCount = state.messages.length;
  renderMessages({ forceFull: true });

  // Restore the reading position: keep the message the user was looking at
  // in place by offsetting by however much the list grew.
  const after = el.messages.getBoundingClientRect().height;
  const grew = after - before;
  if (grew > 0) window.scrollTo({ top: scrollY + grew, behavior: "auto" });
}

export function setHistoryWindow({ truncated, total, loaded }) {
  if (typeof truncated === "boolean") state.historyTruncated = truncated;
  if (Number.isFinite(total)) state.totalMessageCount = total;
  if (Number.isFinite(loaded)) state.loadedMessageCount = loaded;
  renderLoadEarlier();
}

/**
 * Read open/closed state straight out of the live DOM before we replace it.
 *
 * The `toggle` listener alone is not enough: toggle events are dispatched
 * asynchronously, so a re-render that lands in the same task as the tap would
 * still see stale state and collapse the panel the user just opened. Reading
 * the DOM synchronously at render time removes that race entirely.
 */
/**
 * Read open/closed state out of the live DOM before we replace it.
 *
 * Toggle events are dispatched asynchronously, so a re-render landing in the
 * same task as a tap would otherwise see stale state and close what the user
 * just opened. Reading the DOM synchronously removes that race.
 *
 * Only sections the user actually toggled are read back. The auto thinking
 * behaviour writes its own value to the same map (open while reasoning, closed
 * once the answer starts); copying every node back would overwrite that with
 * the previous render's state and the auto-collapse would never take effect.
 */
function syncDetailStateFromDom() {
  const thinkingTitle = thinkingLabel();
  for (const details of el.messages.querySelectorAll("details[data-detail-message]")) {
    const messageId = details.getAttribute("data-detail-message");
    const title = details.getAttribute("data-detail-title");
    if (!messageId || !title) continue;
    const key = detailStateKey(messageId, title);

    // A section the user opened between renders (their tap landed after the
    // last DOM sync but before this one) must register as user intent even if
    // it matches a value the auto behaviour wrote earlier — otherwise the
    // streaming auto-collapse would close it right back.
    if (title === thinkingTitle && details.open && state.detailOpen.get(key) !== true) {
      state.userExpandedThinkingId = messageId;
    }
    // The user collapsed the section themselves: reading is over, so the
    // auto behaviour may manage the message again.
    if (title === thinkingTitle && !details.open && state.userExpandedThinkingId === messageId) {
      state.userExpandedThinkingId = null;
    }

    // Distinguish a real user toggle from the DOM churn of re-rendering.
    // Replacing innerHTML makes the browser fire `toggle` events for the nodes
    // that changed, so trusting every event would permanently mark sections as
    // "user managed" and the auto thinking behaviour could never collapse them.
    // A genuine toggle is one where the DOM disagrees with what we last wrote.
    const known = state.detailOpen.get(key);
    if (known === undefined || known === details.open) continue;

    rememberBounded(state.detailOpen, key, details.open);
    state.thinkingUserToggled.add(key);
  }
  for (const panel of el.messages.querySelectorAll("details[data-tool-panel]")) {
    const key = panel.getAttribute("data-tool-panel");
    if (key) rememberToolPanelState(key, panel.open);
  }
}

export function renderMessages({ forceScroll = false, forceFull = false, streaming = hasLiveItems() } = {}) {
  const items = currentItems();
  if (!items.length) {
    renderPendingMessages();
    el.messages.innerHTML = `
      <article class="empty-state">
        <div class="empty-mark" aria-hidden="true">π</div>
        <h2>How can Pi help?</h2>
        <p>Ask about your code, run a command, or pick up an earlier session.</p>
        <div class="empty-actions">
          <button type="button" data-empty-action="new-session">New session</button>
          <button type="button" data-empty-action="sessions">Browse sessions</button>
          <button type="button" data-empty-action="files">Files</button>
          <button type="button" data-empty-action="search">Search</button>
        </div>
      </article>
    `;
    lastRenderIds = [];
    updateJumpToLatestButton();
    renderLoadEarlier();
    renderWorkingIndicator();
    return;
  }

  renderPendingMessages();
  syncDetailStateFromDom();
  // Flag the first assistant message in each turn so only that one gets the
  // role/model header.
  let seenUserSinceAssistant = true;
  // A manual Retry re-sends the failed prompt, so the backend keeps the failed
  // user message and appends an identical one. Mark the older copy so two
  // identical bubbles stay distinguishable without hiding either.
  const normalizeUserText = (value) => String(value || "").replace(/\s+/g, " ").trim();
  const retriedUserIds = new Set();
  for (let i = 0; i < items.length; i += 1) {
    const first = items[i];
    if (first.kind !== "user") continue;
    let sawError = false;
    for (let j = i + 1; j < items.length; j += 1) {
      const next = items[j];
      if (next.kind === "user") {
        if (sawError && first.id && normalizeUserText(next.text) === normalizeUserText(first.text)) {
          retriedUserIds.add(first.id);
        }
        break;
      }
      if (next.kind === "assistant" && (String(next.error || "").trim() || next.stopReason === "error")) {
        sawError = true;
      }
    }
  }
  let lastUserText = "";
  const decorated = items.map((item) => {
    if (item.kind === "user") {
      seenUserSinceAssistant = true;
      lastUserText = String(item.text || "");
      return retriedUserIds.has(item.id) ? { ...item, retried: true } : item;
    }
    if (item.kind !== "assistant") return item;
    const firstOfTurn = seenUserSinceAssistant;
    seenUserSinceAssistant = false;
    return { ...item, firstOfTurn, retryText: lastUserText };
  });

  // Streaming deltas fire faster than the DOM can usefully rebuild; skip the
  // whole-transcript replacement when nothing visible changed.
  const signature = renderSignature(decorated);
  if (!forceFull && !forceScroll && signature === lastRenderSignature) {
    updateJumpToLatestButton();
    renderWorkingIndicator();
    return;
  }
  lastRenderSignature = signature;

  const nextIds = decorated.map((item) => item.id);
  const sameStructure =
    nextIds.length === lastRenderIds.length &&
    nextIds.every((id, index) => id === lastRenderIds[index]) &&
    el.messages.querySelectorAll(".message").length === decorated.length;
  const rendered = decorated.map((item) => renderMessage(item, { firstOfTurn: item.firstOfTurn, retryText: item.retryText }));

  if (!forceFull && !forceScroll && sameStructure) {
    // A streaming delta changes one live item, not the whole transcript.
    // Replacing only that node keeps the user's text selection and scroll
    // position in every other message intact.
    const nodes = [...el.messages.querySelectorAll(".message")];
    for (let index = 0; index < rendered.length; index += 1) {
      if (nodes[index]?.outerHTML !== rendered[index]) {
        nodes[index].outerHTML = rendered[index];
      }
    }
  } else {
    el.messages.innerHTML = rendered.join("");
    lastRenderIds = nextIds;
  }
  updateJumpToLatestButton();
  renderLoadEarlier();
  renderWorkingIndicator();
  scheduleCodeScrollState();
  scrollMessagesToBottom({ force: forceScroll, streaming, behavior: "smooth" });
}

// Code blocks only earn their right-edge shadow when a line actually runs past
// the visible width; painting it on every block read as a dirty edge.
let codeScrollFrame = 0;

function syncCodeScrollState() {
  codeScrollFrame = 0;
  const blocks = el.messages && el.messages.querySelectorAll("pre.message-code-block");
  if (!blocks || !blocks.length) return;
  blocks.forEach((pre) => {
    pre.dataset.scrollable = pre.scrollWidth > pre.clientWidth + 1 ? "true" : "false";
  });
}

function scheduleCodeScrollState() {
  if (typeof window === "undefined") return;
  if (codeScrollFrame) return;
  if (!scheduleCodeScrollState.bound) {
    scheduleCodeScrollState.bound = true;
    window.addEventListener("resize", scheduleCodeScrollState, { passive: true });
  }
  codeScrollFrame = window.requestAnimationFrame(syncCodeScrollState);
}

/**
 * "Working" spinner pinned to the bottom of the transcript.
 *
 * Shown exactly while a response is streaming or tools are running; hidden
 * the moment the agent settles. Lives OUTSIDE the #messages innerHTML rebuild
 * so it never flickers or resets across the per-frame re-renders.
 */
let workingFrameTimer = 0;
let workingFrameIndex = 0;
let workingFramesKey = "";

function renderWorkingIndicator() {
  if (!el.workingIndicator) return;
  // Latched for the whole turn: agent_start sets it, agent_end clears it.
  // hasLiveItems() alone blinks off during inter-call snapshot gaps, and the
  // queued-before-first-message window has no live items at all.
  const working = state.workingUntilSettled === true && state.workingVisible !== false;
  const frames = Array.isArray(state.workingFrames) && state.workingFrames.length
    ? state.workingFrames
    : null;
  const label = el.workingIndicator.querySelector(".working-label");
  if (label) {
    label.textContent = frames
      ? frames[workingFrameIndex % frames.length]
      : state.workingMessage || "Working";
  }
  el.workingIndicator.classList.toggle("hidden", !working);
  const framesKey = frames ? frames.join("") : "";
  if (!working || !frames || frames.length < 2) {
    if (workingFrameTimer) {
      window.clearInterval(workingFrameTimer);
      workingFrameTimer = 0;
    }
    workingFramesKey = framesKey;
    return;
  }
  // Streaming renders happen every ~80ms; restarting the interval on every
  // render would mean the frames never advance.
  if (workingFramesKey !== framesKey) {
    workingFramesKey = framesKey;
    workingFrameIndex = 0;
    if (workingFrameTimer) window.clearInterval(workingFrameTimer);
    workingFrameTimer = window.setInterval(() => {
      workingFrameIndex = (workingFrameIndex + 1) % frames.length;
      const current = el.workingIndicator?.querySelector(".working-label");
      if (current) current.textContent = frames[workingFrameIndex];
    }, 900);
  }
}

export function renderWidgets() {
  const widgets = [...state.widgets.entries()];
  if (!widgets.length && !state.footerStatus) {
    el.widgetStack.classList.add("hidden");
    el.widgetStack.innerHTML = "";
    return;
  }

  const cards = widgets.map(([key, lines]) => `
    <article class="widget-card">
      <h3>${escapeHtml(key)}</h3>
      <ul>${lines.map((line) => `<li>${escapeHtml(line)}</li>`).join("")}</ul>
    </article>
  `);

  if (state.footerStatus) {
    cards.unshift(`
      <article class="widget-card">
        <h3>Extension status</h3>
        <div>${escapeHtml(state.footerStatus)}</div>
      </article>
    `);
  }

  el.widgetStack.innerHTML = cards.join("");
  el.widgetStack.classList.remove("hidden");
}
