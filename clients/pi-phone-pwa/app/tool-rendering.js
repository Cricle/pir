import { TOOL_LANGUAGE_LABELS } from "./constants.js";
import { state } from "./state.js";
import {
  asRecord,
  assistantParts,
  contentToText,
  countTextLines,
  escapeAttribute,
  escapeHtml,
  formatBytes,
  formatDuration,
  friendlyProviderError,
  normalizeNewlines,
  renderTerminalHtml,
} from "./formatters.js";
import { highlightCode } from "./highlight.js";
import { icon, toolIcon } from "./icons.js";
import { renderMarkdownLite } from "./markdown.js";

/**
 * Shorten a long single-line label (a shell command, a path) so it cannot push
 * the rest of the summary row out of view. The full text stays available in the
 * panel body once expanded.
 */
export function truncateLabel(value, max = 90) {
  const text = String(value ?? "").replace(/\s+/g, " ").trim();
  if (text.length <= max) return text;
  return text.slice(0, max - 1).trimEnd() + "\u2026";
}

/**
 * Format a shell command for a one-line summary.
 *
 * Commands are often long (`cd ... && npm run build --a --b --c`). Showing the
 * whole thing pushed the status badge off screen, and truncating mid-word made
 * it unreadable. Instead:
 *
 *  - multi-line commands collapse to the first line plus a "(+N lines)" marker
 *  - the leading program name is split out so it can be emphasized
 *  - the remainder is truncated once, with an ellipsis
 */
export function summarizeCommand(rawCommand, max = 72) {
  const text = String(rawCommand ?? "").replace(/\r/g, "").replace(/\s+$/, "");
  if (!text) return { program: "", rest: "", extraLines: 0 };

  const lines = text.split("\n");
  const firstLine = lines[0].trim();
  const extraLines = lines.length - 1;

  const match = firstLine.match(/^(sudo\s+)?(\S+)([\s\S]*)$/);
  let program = firstLine;
  let rest = "";
  if (match) {
    program = `${match[1] || ""}${match[2] || ""}`.trim();
    rest = (match[3] || "").trim();
  }

  const suffix = extraLines > 0 ? `  (+${extraLines} line${extraLines === 1 ? "" : "s"})` : "";
  const budget = Math.max(16, max - program.length - suffix.length);
  const trimmedRest = rest.length > budget
    ? rest.slice(0, Math.max(4, budget - 1)).trimEnd() + "\u2026"
    : rest;

  return { program, rest: trimmedRest, extraLines };
}

function normalizedToolName(name = "") {
  return String(name || "").trim().split(" · ")[0].toLowerCase();
}

function detectLanguageLabel(filePath = "") {
  const normalized = String(filePath || "").trim().toLowerCase();
  const match = normalized.match(/\.([a-z0-9]+)$/);
  if (!match) return "";
  return TOOL_LANGUAGE_LABELS[match[1]] || match[1].toUpperCase();
}

export function getToolPath(item) {
  return typeof item?.args?.path === "string" ? item.args.path : "";
}

export function parseNumberedDiffLines(diffText = "") {
  const normalized = normalizeNewlines(diffText);
  if (!normalized.trim()) return [];

  return normalized
    .split("\n")
    .map((line) => {
      const match = line.match(/^([+\-\s])(\s*\d*)\s(.*)$/);
      if (!match) {
        return { kind: "meta", prefix: "", lineNumber: "", text: line };
      }

      const prefix = match[1];
      return {
        kind: prefix === "+" ? "added" : prefix === "-" ? "removed" : "context",
        prefix,
        lineNumber: match[2].trim(),
        text: match[3] || "",
      };
    })
    .filter((line) => line.kind !== "meta" || line.text.trim());
}

export function buildEditPreviewLines(oldText = "", newText = "") {
  const oldLines = normalizeNewlines(oldText).split("\n");
  const newLines = normalizeNewlines(newText).split("\n");

  if (oldLines.length === 1 && oldLines[0] === "" && newLines.length === 1 && newLines[0] === "") {
    return [];
  }

  let prefix = 0;
  while (prefix < oldLines.length && prefix < newLines.length && oldLines[prefix] === newLines[prefix]) {
    prefix += 1;
  }

  let suffix = 0;
  while (
    suffix < oldLines.length - prefix
    && suffix < newLines.length - prefix
    && oldLines[oldLines.length - 1 - suffix] === newLines[newLines.length - 1 - suffix]
  ) {
    suffix += 1;
  }

  const lines = [];

  for (let index = 0; index < prefix; index += 1) {
    lines.push({ kind: "context", prefix: " ", lineNumber: String(index + 1), text: oldLines[index] || "" });
  }

  for (let index = prefix; index < oldLines.length - suffix; index += 1) {
    lines.push({ kind: "removed", prefix: "-", lineNumber: String(index + 1), text: oldLines[index] || "" });
  }

  for (let index = prefix; index < newLines.length - suffix; index += 1) {
    lines.push({ kind: "added", prefix: "+", lineNumber: String(index + 1), text: newLines[index] || "" });
  }

  for (let index = suffix; index > 0; index -= 1) {
    const oldIndex = oldLines.length - index;
    const newIndex = newLines.length - index;
    lines.push({ kind: "context", prefix: " ", lineNumber: String(newIndex + 1), text: newLines[newIndex] || oldLines[oldIndex] || "" });
  }

  return lines;
}

export function computeDiffStats(lines = []) {
  return lines.reduce((stats, line) => {
    if (line.kind === "added") stats.added += 1;
    if (line.kind === "removed") stats.removed += 1;
    return stats;
  }, { added: 0, removed: 0 });
}

export function renderToolBadge(text, variant = "neutral") {
  if (!text) return "";
  return `<span class="tool-panel-badge ${variant}">${escapeHtml(text)}</span>`;
}

function renderDiffLine(line) {
  const prefix = line.prefix || (line.kind === "added" ? "+" : line.kind === "removed" ? "-" : " ");
  const gutter = `${prefix}${line.lineNumber || ""}`.trimEnd() || prefix || " ";
  const text = line.text === "" ? " " : line.text;

  return `
    <div class="tool-diff-line ${line.kind || "context"}">
      <span class="tool-diff-gutter mono">${escapeHtml(gutter)}</span>
      <span class="tool-diff-code mono">${escapeHtml(text)}</span>
    </div>
  `;
}

export function renderDiffPreview(lines, { limit = 80 } = {}) {
  if (!lines.length) {
    return '<div class="tool-panel-note">No diff preview available.</div>';
  }

  const visible = lines.slice(0, limit);
  const hiddenCount = Math.max(0, lines.length - visible.length);

  return `
    <div class="tool-diff-block">
      ${visible.map(renderDiffLine).join("")}
    </div>
    ${hiddenCount > 0 ? `<div class="tool-preview-truncated">… ${hiddenCount} more diff lines</div>` : ""}
  `;
}

function splitToolNotice(text = "") {
  const lines = normalizeNewlines(text).split("\n");
  while (lines.length && lines[lines.length - 1] === "") lines.pop();

  const lastLine = lines[lines.length - 1] || "";
  if (lastLine.startsWith("[") && /(Use offset=|limit reached|truncated|saved to temp file|full output)/i.test(lastLine)) {
    lines.pop();
    return { body: lines.join("\n"), notice: lastLine };
  }

  return { body: lines.join("\n"), notice: "" };
}

function renderCodePreview(text = "", { limit = 24, startLine = 1, emptyLabel = "Empty file.", lang = "" } = {}) {
  const { body, notice } = splitToolNotice(text);
  const allLines = normalizeNewlines(body).split("\n");
  if (allLines.length > 1 && allLines[allLines.length - 1] === "") {
    allLines.pop();
  }

  if (!allLines.length) {
    return `${notice ? `<div class="tool-panel-note">${escapeHtml(notice)}</div>` : ""}<div class="tool-panel-note">${escapeHtml(emptyLabel)}</div>`;
  }

  const visible = allLines.slice(0, limit);
  const hiddenCount = Math.max(0, allLines.length - visible.length);

  return `
    <div class="tool-code-block">
      ${visible.map((line, index) => `
        <div class="tool-code-line">
          <span class="tool-code-gutter mono">${escapeHtml(String(startLine + index))}</span>
          <span class="tool-code-content mono">${highlightCode(line === "" ? " " : line, lang)}</span>
        </div>
      `).join("")}
    </div>
    ${hiddenCount > 0 ? `<div class="tool-preview-truncated">… ${hiddenCount} more line${hiddenCount === 1 ? "" : "s"}</div>` : ""}
    ${notice ? `<div class="tool-panel-note">${escapeHtml(notice)}</div>` : ""}
  `;
}

function renderMarkdownPreview(text = "", { limit = 80 } = {}) {
  const { body, notice } = splitToolNotice(text);
  const lines = normalizeNewlines(body).split("\n");
  const visible = lines.slice(0, limit).join("\n").trim();
  const hiddenCount = Math.max(0, lines.length - limit);

  return `
    <div class="tool-markdown-preview">
      ${renderMarkdownLite(visible || "(empty markdown file)")}
    </div>
    ${hiddenCount > 0 ? `<div class="tool-preview-truncated">… ${hiddenCount} more markdown line${hiddenCount === 1 ? "" : "s"}</div>` : ""}
    ${notice ? `<div class="tool-panel-note">${escapeHtml(notice)}</div>` : ""}
  `;
}

function renderTerminalPreview(text = "", { limit = 80 } = {}) {
  const { body, notice } = splitToolNotice(text);
  const lines = normalizeNewlines(body).split("\n");
  if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();

  const visible = lines.slice(0, limit);
  const hiddenCount = Math.max(0, lines.length - visible.length);
  const terminalText = visible.length ? visible.join("\n") : "(no output)";

  return `
    <div class="tool-terminal-head">
      <span class="tool-terminal-label">Output</span>
      <button type="button" class="code-copy" data-copy-code aria-label="Copy output" title="Copy output">${icon("copy")}</button>
    </div>
    <pre class="tool-terminal-block mono">${renderTerminalHtml(terminalText)}</pre>
    ${hiddenCount > 0 ? `<div class="tool-preview-truncated">… ${hiddenCount} more output line${hiddenCount === 1 ? "" : "s"}</div>` : ""}
    ${notice ? `<div class="tool-panel-note">${escapeHtml(notice)}</div>` : ""}
  `;
}

function summarizeRange(startLine, lineCount) {
  if (!lineCount) return "";
  const endLine = startLine + lineCount - 1;
  return startLine === endLine ? `L${startLine}` : `${startLine}-${endLine}`;
}

function isMarkdownPath(filePath = "") {
  return /\.(md|markdown|mdx)$/i.test(filePath);
}

function firstImagePart(content) {
  if (!Array.isArray(content)) return null;
  return content.find((part) => part?.type === "image" && part?.data && part?.mimeType) || null;
}

function renderImagePreview(content, alt = "Image preview") {
  const image = firstImagePart(content);
  if (!image) return "";
  return `
    <div class="tool-image-wrap">
      <img class="tool-image-preview" src="data:${escapeAttribute(image.mimeType)};base64,${escapeAttribute(image.data)}" alt="${escapeAttribute(alt)}" loading="lazy" />
    </div>
  `;
}

function parseGrepMatches(text = "") {
  const { body, notice } = splitToolNotice(text);
  const lines = normalizeNewlines(body).split("\n").filter((line) => line.trim());
  const entries = [];

  for (const line of lines) {
    let match = line.match(/^(.+?):(\d+):\s?(.*)$/);
    if (match) {
      entries.push({ path: match[1], lineNumber: Number(match[2]), text: match[3] || "", kind: "match" });
      continue;
    }

    match = line.match(/^(.+?)-(\d+)-\s?(.*)$/);
    if (match) {
      entries.push({ path: match[1], lineNumber: Number(match[2]), text: match[3] || "", kind: "context" });
      continue;
    }
  }

  const deduped = [];
  let previousKey = "";
  for (const entry of entries) {
    const key = `${entry.kind}:${entry.path}:${entry.lineNumber}:${entry.text}`;
    if (key === previousKey) continue;
    previousKey = key;
    deduped.push(entry);
  }

  return { entries: deduped, notice };
}

function renderGrepPreview(text = "", { limitFiles = 8, limitLinesPerFile = 10 } = {}) {
  const { entries, notice } = parseGrepMatches(text);
  if (!entries.length) {
    return {
      html: text ? `<pre class="tool-terminal-block mono">${escapeHtml(text)}</pre>` : '<div class="tool-panel-note">No matches.</div>',
      matchCount: 0,
      fileCount: 0,
      notice,
    };
  }

  const groups = new Map();
  for (const entry of entries) {
    if (!groups.has(entry.path)) groups.set(entry.path, []);
    groups.get(entry.path).push(entry);
  }

  const fileEntries = [...groups.entries()];
  const hiddenFiles = Math.max(0, fileEntries.length - limitFiles);
  const visibleFiles = fileEntries.slice(0, limitFiles);

  const html = `
    <div class="tool-match-groups">
      ${visibleFiles.map(([path, items]) => {
        const visibleItems = items.slice(0, limitLinesPerFile);
        const hiddenLines = Math.max(0, items.length - visibleItems.length);
        return `
          <section class="tool-match-group">
            <div class="tool-match-group-header mono">${escapeHtml(path)}</div>
            <div class="tool-match-group-lines">
              ${visibleItems.map((entry) => `
                <div class="tool-match-line ${entry.kind}">
                  <span class="tool-match-gutter mono">${escapeHtml(String(entry.lineNumber))}</span>
                  <span class="tool-match-text mono">${escapeHtml(entry.text === "" ? " " : entry.text)}</span>
                </div>
              `).join("")}
            </div>
            ${hiddenLines > 0 ? `<div class="tool-preview-truncated">… ${hiddenLines} more line${hiddenLines === 1 ? "" : "s"} in ${escapeHtml(path)}</div>` : ""}
          </section>
        `;
      }).join("")}
    </div>
    ${hiddenFiles > 0 ? `<div class="tool-preview-truncated">… ${hiddenFiles} more matching file${hiddenFiles === 1 ? "" : "s"}</div>` : ""}
    ${notice ? `<div class="tool-panel-note">${escapeHtml(notice)}</div>` : ""}
  `;

  return { html, matchCount: entries.filter((entry) => entry.kind === "match").length, fileCount: fileEntries.length, notice };
}

function parseListEntries(text = "") {
  const { body, notice } = splitToolNotice(text);
  return {
    entries: normalizeNewlines(body).split("\n").filter((line) => line.trim()),
    notice,
  };
}

function renderListPreview(entries, { limit = 40 } = {}) {
  if (!entries.length) {
    return '<div class="tool-panel-note">No results.</div>';
  }

  const visible = entries.slice(0, limit);
  const hiddenCount = Math.max(0, entries.length - visible.length);

  return `
    <div class="tool-entry-list">
      ${visible.map((entry) => `
        <div class="tool-entry-row ${entry.endsWith("/") ? "directory" : "file"}">
          <span class="tool-entry-icon">${entry.endsWith("/") ? "📁" : "📄"}</span>
          <span class="tool-entry-text mono">${escapeHtml(entry)}</span>
        </div>
      `).join("")}
    </div>
    ${hiddenCount > 0 ? `<div class="tool-preview-truncated">… ${hiddenCount} more result${hiddenCount === 1 ? "" : "s"}</div>` : ""}
  `;
}

export function isToolPanelOpen(itemId, defaultOpen = false) {
  if (state.toolPanelOpen.has(itemId)) {
    return Boolean(state.toolPanelOpen.get(itemId));
  }
  return defaultOpen;
}

/**
 * Remember a tool panel's open state, capped so a long session cannot grow this
 * map without bound. Dropping the oldest entry only resets that old panel to
 * its default collapsed state.
 */
export function rememberToolPanelState(itemId, open) {
  state.toolPanelOpen.set(itemId, open);
  const LIMIT = 500;
  if (state.toolPanelOpen.size <= LIMIT) return;
  const oldest = state.toolPanelOpen.keys().next();
  if (!oldest.done) state.toolPanelOpen.delete(oldest.value);
}

/**
 * Duration badge for a finished tool call.
 *
 * The server measures elapsed time; this renders it as plain text. Shown as a
 * badge so a slow call is visible without expanding the panel.
 */
function durationBadge(item) {
  const ms = Number(item?.durationMs);
  if (!Number.isFinite(ms) || ms <= 0) return "";
  return renderToolBadge(formatDuration(ms), "neutral");
}

function renderToolPanel(item, {
  variant,
  eyebrow,
  path,
  pathHtml = "",
  badges = [],
  note = "",
  content = "",
  defaultOpen = false,
}) {
  const open = isToolPanelOpen(item.id, defaultOpen);

  return `
    <details class="tool-panel tool-panel-${escapeHtml(variant)}" data-tool-panel="${escapeHtml(item.id)}" ${open ? "open" : ""}>
      <summary class="tool-panel-summary">
        <div class="tool-panel-summary-copy">
          <div class="tool-panel-eyebrow">${escapeHtml(eyebrow)}</div>
          <div class="tool-panel-path mono">${pathHtml || escapeHtml(path)}</div>
        </div>
        <div class="tool-panel-badges">${badges.join("")}</div>
      </summary>
      <div class="tool-panel-body">
        ${note ? `<div class="tool-panel-note">${escapeHtml(note)}</div>` : ""}
        ${content}
      </div>
    </details>
  `;
}

function renderEditToolContent(item) {
  const details = asRecord(item.details);
  const path = getToolPath(item);
  if (!path) return "";

  const diffLines = typeof details?.diff === "string"
    ? parseNumberedDiffLines(details.diff)
    : buildEditPreviewLines(item.args?.oldText || "", item.args?.newText || "");

  if (!diffLines.length) return "";

  const stats = computeDiffStats(diffLines);
  const badges = [];
  if (stats.added) badges.push(renderToolBadge(`+${stats.added}`, "added"));
  if (stats.removed) badges.push(renderToolBadge(`-${stats.removed}`, "removed"));
  if (!stats.added && !stats.removed) badges.push(renderToolBadge(item.live ? "editing" : "updated"));
  if (typeof details?.firstChangedLine === "number") badges.push(renderToolBadge(`L${details.firstChangedLine}`, "neutral"));
  if (durationBadge(item)) badges.push(durationBadge(item));

  return renderToolPanel(item, {
    variant: "edit",
    eyebrow: item.live ? "Editing file" : "Edit diff",
    path: truncateLabel(path),
    badges,
    note: typeof details?.diff === "string" ? "" : "Preview from the requested replacement block.",
    content: renderDiffPreview(diffLines, { limit: item.live ? 120 : 80 }),
    defaultOpen: false,
  });
}

function renderWriteToolContent(item) {
  const path = getToolPath(item);
  const content = typeof item.args?.content === "string" ? item.args.content : "";
  if (!path || !content) return "";

  const lineCount = countTextLines(content);
  const byteCount = typeof TextEncoder === "function" ? new TextEncoder().encode(content).length : content.length;
  const languageLabel = detectLanguageLabel(path);

  const badges = [];
  if (lineCount) badges.push(renderToolBadge(`${lineCount} line${lineCount === 1 ? "" : "s"}`, "neutral"));
  if (byteCount) badges.push(renderToolBadge(formatBytes(byteCount), "neutral"));
  if (languageLabel) badges.push(renderToolBadge(languageLabel, "accent"));

  return renderToolPanel(item, {
    variant: "write",
    eyebrow: item.live ? "Writing file" : "File preview",
    path: truncateLabel(path),
    badges,
    note: "Preview from the content sent to write.",
    content: renderCodePreview(content, { limit: item.live ? 30 : 24, lang: languageLabel }),
    defaultOpen: false,
  });
}

function renderReadToolContent(item) {
  const path = getToolPath(item);
  const text = item.text || "";
  const rawContent = item.rawContent;
  if (!path) return "";

  const imageHtml = renderImagePreview(rawContent, path);
  const languageLabel = detectLanguageLabel(path);
  const startLine = Number.isFinite(Number(item.args?.offset)) && Number(item.args?.offset) > 0 ? Number(item.args.offset) : 1;
  const { body } = splitToolNotice(text);
  const visibleLineCount = countTextLines(body);
  const rangeLabel = summarizeRange(startLine, visibleLineCount);
  const badges = [];
  if (rangeLabel) badges.push(renderToolBadge(rangeLabel, "neutral"));
  if (languageLabel) badges.push(renderToolBadge(languageLabel, "accent"));
  if (imageHtml) badges.push(renderToolBadge("image", "accent"));
  if (durationBadge(item)) badges.push(durationBadge(item));

  const content = imageHtml
    || (isMarkdownPath(path)
      ? renderMarkdownPreview(text, { limit: 90 })
      : renderCodePreview(text, {
          limit: item.live ? 60 : 32,
          startLine,
          emptyLabel: "No readable text returned.",
          lang: languageLabel,
        }));

  return renderToolPanel(item, {
    variant: "read",
    eyebrow: item.live ? "Reading file" : "Read result",
    path: truncateLabel(path),
    badges,
    content,
    defaultOpen: Boolean(imageHtml),
  });
}

function renderBashToolContent(item) {
  const details = asRecord(item.details);
  const rawCommand = String(item.command || item.args?.command || item.title?.replace(/^bash\s*·\s*/, "") || item.title || "bash").trim();
  if (!rawCommand) return "";
  const command = summarizeCommand(rawCommand);
  const commandHtml = command.program
    ? `<span class="cmd-program">${escapeHtml(command.program)}</span>${command.rest ? " " + escapeHtml(command.rest) : ""}${command.extraLines > 0 ? `<span class="cmd-more">  (+${command.extraLines} line${command.extraLines === 1 ? "" : "s"})</span>` : ""}`
    : escapeHtml(rawCommand);

  const badges = [];
  if (item.status === "running" || item.live) badges.push(renderToolBadge("running", "accent"));
  else if (item.status === "error") badges.push(renderToolBadge("failed", "removed"));
  else if (item.status === "cancelled") badges.push(renderToolBadge("cancelled", "neutral"));
  else badges.push(renderToolBadge("done", "added"));
  if (typeof item.args?.timeout === "number") badges.push(renderToolBadge(`${item.args.timeout}s timeout`, "neutral"));
  if (details?.fullOutputPath) badges.push(renderToolBadge("full log saved", "neutral"));
  if (durationBadge(item)) badges.push(durationBadge(item));

  const note = typeof details?.fullOutputPath === "string" ? `Full output: ${details.fullOutputPath}` : "";

  return renderToolPanel(item, {
    variant: "bash",
    eyebrow: "SHELL",
    path: rawCommand,
    pathHtml: commandHtml,
    badges,
    note,
    // The summary line is truncated, so repeat the verbatim command here where
    // there is room to wrap it.
    content: `<pre class="tool-command-full">${escapeHtml(rawCommand)}</pre>`
      + renderTerminalPreview(item.rawText ?? item.text ?? "", { limit: item.live ? 140 : 100 }),
    defaultOpen: false,
  });
}

function renderGrepToolContent(item) {
  const pattern = typeof item.args?.pattern === "string" ? item.args.pattern : "";
  const searchPath = typeof item.args?.path === "string" && item.args.path.trim() ? item.args.path : ".";
  const preview = renderGrepPreview(item.text || "", { limitFiles: 10, limitLinesPerFile: 8 });
  const badges = [];
  if (pattern) badges.push(renderToolBadge(truncateLabel(pattern, 32), "accent"));
  if (preview.matchCount) badges.push(renderToolBadge(`${preview.matchCount} match${preview.matchCount === 1 ? "" : "es"}`, "neutral"));
  if (preview.fileCount) badges.push(renderToolBadge(`${preview.fileCount} file${preview.fileCount === 1 ? "" : "s"}`, "neutral"));
  if (durationBadge(item)) badges.push(durationBadge(item));

  return renderToolPanel(item, {
    variant: "grep",
    eyebrow: item.live ? "Searching files" : "Search results",
    path: truncateLabel(searchPath),
    badges,
    content: preview.html,
    defaultOpen: false,
  });
}

function renderFindToolContent(item) {
  const { entries, notice } = parseListEntries(item.text || "");
  const searchPath = typeof item.args?.path === "string" && item.args.path.trim() ? item.args.path : ".";
  const badges = [];
  if (typeof item.args?.pattern === "string") badges.push(renderToolBadge(truncateLabel(item.args.pattern, 32), "accent"));
  if (entries.length) badges.push(renderToolBadge(`${entries.length} result${entries.length === 1 ? "" : "s"}`, "neutral"));
  if (durationBadge(item)) badges.push(durationBadge(item));

  return renderToolPanel(item, {
    variant: "find",
    eyebrow: item.live ? "Finding paths" : "Find results",
    path: truncateLabel(searchPath),
    badges,
    note: notice,
    content: renderListPreview(entries, { limit: 60 }),
    defaultOpen: false,
  });
}

function renderLsToolContent(item) {
  const { entries, notice } = parseListEntries(item.text || "");
  const listPath = typeof item.args?.path === "string" && item.args.path.trim() ? item.args.path : ".";
  const badges = [];
  if (entries.length) badges.push(renderToolBadge(`${entries.length} entr${entries.length === 1 ? "y" : "ies"}`, "neutral"));
  const dirCount = entries.filter((entry) => entry.endsWith("/")).length;
  if (dirCount) badges.push(renderToolBadge(`${dirCount} dir${dirCount === 1 ? "" : "s"}`, "accent"));
  if (durationBadge(item)) badges.push(durationBadge(item));

  return renderToolPanel(item, {
    variant: "ls",
    eyebrow: item.live ? "Listing directory" : "Directory listing",
    path: truncateLabel(listPath),
    badges,
    note: notice,
    content: renderListPreview(entries, { limit: 80 }),
    defaultOpen: false,
  });
}

function renderSubagentMessage(message) {
  if (!message || typeof message !== "object") return "";
  const role = String(message.role || "message");
  if (role === "system") return "";
  const parts = role === "assistant" ? assistantParts(message.content) : null;
  const text = parts ? parts.text : contentToText(message.content);
  const toolCalls = parts?.toolCalls || [];
  const toolResultText = role === "toolResult" ? contentToText(message.content) : "";
  const pieces = [];
  if (text.trim()) pieces.push(`<div class="subagent-message-text">${renderMarkdownLite(text)}</div>`);
  for (const call of toolCalls) {
    pieces.push(`<div class="subagent-tool-call"><span>${escapeHtml(call.name || "tool")}</span><code>${escapeHtml(JSON.stringify(call.arguments || {}).slice(0, 600))}</code></div>`);
  }
  if (toolResultText.trim()) {
    pieces.push(`<pre class="subagent-tool-result">${escapeHtml(toolResultText.slice(0, 4000))}</pre>`);
  }
  if (!pieces.length) return "";
  const label = role === "user" ? "User" : role === "assistant" ? "Assistant" : role === "toolResult" ? "Tool result" : role;
  return `<div class="subagent-message subagent-message-${escapeHtml(role)}"><div class="subagent-message-role">${escapeHtml(label)}</div>${pieces.join("")}</div>`;
}

function renderSubagentToolContent(item) {
  const details = asRecord(item.details);
  const results = Array.isArray(details?.results) ? details.results : [];
  if (!results.length) return "";
  const resultRows = results.map((result, index) => {
    const record = asRecord(result) || {};
    const pending = record.pending === true || record.exitCode === -1;
    const failed = record.exitCode === 1 || Boolean(record.errorMessage);
    const messages = Array.isArray(record.messages) ? record.messages : [];
    const transcript = messages.map(renderSubagentMessage).filter(Boolean).join("");
    const usage = asRecord(record.usage);
    const status = pending ? "running" : failed ? "failed" : "done";
    return `
      <details class="subagent-result" ${pending ? "open" : ""}>
        <summary class="subagent-result-head">
          <span class="subagent-agent">${escapeHtml(record.agent || `subagent ${index + 1}`)}</span>
          <span class="subagent-task" title="${escapeAttribute(String(record.task || ""))}">${escapeHtml(String(record.task || "").slice(0, 180))}</span>
          <span class="subagent-status ${status}">${status}</span>
        </summary>
        <div class="subagent-result-body">
          ${record.errorMessage ? `<div class="subagent-error">${escapeHtml(friendlyProviderError(record.errorMessage))}</div>` : ""}
          ${transcript || '<div class="subagent-empty">No child messages captured.</div>'}
          ${usage ? `<div class="subagent-usage">${Number(usage.input || 0).toLocaleString()} in · ${Number(usage.output || 0).toLocaleString()} out · ${Number(usage.turns || 0)} turns</div>` : ""}
        </div>
      </details>
    `;
  }).join("");
  return renderToolPanel(item, {
    variant: "subagent",
    eyebrow: `${String(details?.mode || "subagent")} subagent`,
    path: results.length === 1
      ? String(asRecord(results[0])?.agent || "subagent")
      : `${results.length} child agents`,
    badges: [renderToolBadge(`${results.length} task${results.length === 1 ? "" : "s"}`, "accent")],
    content: `<div class="subagent-results">${resultRows}</div>`,
    defaultOpen: results.some((result) => {
      const record = asRecord(result) || {};
      // Failed children keep their raw child transcript collapsed; the
      // humanized error line above the transcript is enough until the reader
      // chooses to expand.
      return record.pending === true || record.exitCode === -1;
    }),
  });
}

export function renderRichToolContent(item) {
  const toolName = normalizedToolName(item.toolName || item.title || "");

  if (toolName === "subagent") return renderSubagentToolContent(item);
  if (toolName === "edit") return renderEditToolContent(item);
  if (toolName === "write") return renderWriteToolContent(item);
  if (toolName === "read") return renderReadToolContent(item);
  if (toolName === "bash") return renderBashToolContent(item);
  if (toolName === "grep") return renderGrepToolContent(item);
  if (toolName === "find") return renderFindToolContent(item);
  if (toolName === "ls") return renderLsToolContent(item);
  return "";
}
