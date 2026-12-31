export function escapeHtml(text = "") {
  return String(text)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#039;");
}

export function escapeAttribute(text = "") {
  return escapeHtml(text).replaceAll("`", "&#096;");
}

/**
 * Human-readable elapsed time for a tool call.
 * Sub-second calls show milliseconds; longer ones switch to s / m.
 */
export function formatDuration(ms) {
  if (!Number.isFinite(ms) || ms < 0) return "";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const seconds = ms / 1000;
  if (seconds < 60) return `${seconds < 10 ? seconds.toFixed(1) : Math.round(seconds)}s`;
  const minutes = Math.floor(seconds / 60);
  const rest = Math.round(seconds % 60);
  return rest ? `${minutes}m ${rest}s` : `${minutes}m`;
}

export function formatCwdDisplay(path = "") {
  const value = String(path || "").trim();
  if (!value) return "";

  const homeMatch = value.match(/^\/(?:home|Users)\/[^/]+(\/.*)?$/);
  if (homeMatch) {
    const suffix = homeMatch[1] || "";
    const parts = suffix.split("/").filter(Boolean);
    if (!parts.length) return "~";
    if (parts.length === 1) return `~/${parts[0]}`;
    return `~/…/${parts[parts.length - 1]}`;
  }

  if (value === "/") return value;

  const parts = value.split("/").filter(Boolean);
  if (parts.length <= 2) return value;
  return `/…/${parts[parts.length - 1]}`;
}

export function formatTimestamp(timestamp) {
  if (!timestamp) return "";
  const date = new Date(timestamp);
  return date.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

export function formatDateTime(value) {
  if (!value) return "";
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleString([], { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
}

export function formatBytes(bytes) {
  if (!Number.isFinite(bytes)) return "";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export function formatTokenCount(count) {
  if (!Number.isFinite(count) || count <= 0) return "";
  if (count < 1000) return String(Math.round(count));
  if (count < 10000) return `${(count / 1000).toFixed(1)}k`;
  if (count < 1000000) return `${Math.round(count / 1000)}k`;
  if (count < 10000000) return `${(count / 1000000).toFixed(1)}M`;
  return `${Math.round(count / 1000000)}M`;
}

export function normalizeNewlines(text = "") {
  return String(text ?? "").replace(/\r\n?/g, "\n");
}

export function stripTerminalControlSequences(text = "") {
  return String(text ?? "")
    .replace(/\u001B\][^\u0007\u001B]*(?:\u0007|\u001B\\)/g, "")
    .replace(/\u009D[^\u009C]*\u009C/g, "")
    .replace(/\u001B\[[0-?]*[ -/]*[@-~]/g, "")
    .replace(/\u009B[0-?]*[ -/]*[@-~]/g, "")
    .replace(/\u001B[@-_]/g, "")
    .replace(/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F-\u009F]/g, "");
}

const ANSI_BASIC = [
  "#484848", "#ff5f56", "#27c93f", "#ffbd2e", "#3b82f6", "#c678dd", "#2dd4bf", "#e5e7eb",
];
const ANSI_BRIGHT = [
  "#9ca3af", "#ff7b72", "#3fb950", "#e3b341", "#79c0ff", "#d2a8ff", "#56d4dd", "#f0f6fc",
];

function ansi256Color(index) {
  const n = Number(index);
  if (!Number.isFinite(n)) return "";
  if (n < 8) return ANSI_BASIC[n];
  if (n < 16) return ANSI_BRIGHT[n - 8];
  if (n < 232) {
    const value = n - 16;
    const steps = [0, 95, 135, 175, 215, 255];
    const r = steps[Math.floor(value / 36) % 6];
    const g = steps[Math.floor(value / 6) % 6];
    const b = steps[value % 6];
    return `rgb(${r},${g},${b})`;
  }
  if (n < 256) {
    const level = 8 + (n - 232) * 10;
    return `rgb(${level},${level},${level})`;
  }
  return "";
}

/**
 * Render terminal output with SGR colors/bold/dim instead of stripping ANSI.
 * Unknown escape sequences are skipped; every text chunk is escaped.
 */
export function renderTerminalHtml(text = "") {
  const source = normalizeNewlines(text);
  const out = [];
  const style = { fg: "", bg: "", bold: false, dim: false, italic: false, underline: false };
  const flush = (chunk) => {
    if (!chunk) return;
    const css = [];
    if (style.fg) css.push(`color:${style.fg}`);
    if (style.bg) css.push(`background:${style.bg}`);
    if (style.bold) css.push("font-weight:700");
    if (style.dim) css.push("opacity:0.65");
    if (style.italic) css.push("font-style:italic");
    if (style.underline) css.push("text-decoration:underline");
    const html = escapeHtml(chunk);
    out.push(css.length ? `<span style="${css.join(";")}">${html}</span>` : html);
  };
  const applySgr = (params) => {
    const codes = params ? params.split(";").map((part) => Number(part || 0)) : [0];
    for (let index = 0; index < codes.length; index += 1) {
      const code = codes[index];
      if (code === 0) Object.assign(style, { fg: "", bg: "", bold: false, dim: false, italic: false, underline: false });
      else if (code === 1) style.bold = true;
      else if (code === 2) style.dim = true;
      else if (code === 3) style.italic = true;
      else if (code === 4) style.underline = true;
      else if (code === 22) { style.bold = false; style.dim = false; }
      else if (code === 23) style.italic = false;
      else if (code === 24) style.underline = false;
      else if (code >= 30 && code <= 37) style.fg = ANSI_BASIC[code - 30];
      else if (code === 39) style.fg = "";
      else if (code >= 40 && code <= 47) style.bg = ANSI_BASIC[code - 40];
      else if (code === 49) style.bg = "";
      else if (code >= 90 && code <= 97) style.fg = ANSI_BRIGHT[code - 90];
      else if (code >= 100 && code <= 107) style.bg = ANSI_BRIGHT[code - 100];
      else if ((code === 38 || code === 48) && codes[index + 1] === 5) {
        const color = ansi256Color(codes[index + 2]);
        if (code === 38) style.fg = color; else style.bg = color;
        index += 2;
      } else if ((code === 38 || code === 48) && codes[index + 1] === 2) {
        const color = `rgb(${codes[index + 2] || 0},${codes[index + 3] || 0},${codes[index + 4] || 0})`;
        if (code === 38) style.fg = color; else style.bg = color;
        index += 4;
      }
    }
  };

  let index = 0;
  let last = 0;
  while (index < source.length) {
    if (source[index] !== "\u001B") {
      index += 1;
      continue;
    }
    flush(source.slice(last, index));
    if (source[index + 1] === "[") {
      const match = source.slice(index).match(/^\u001B\[([0-9;]*)m/);
      if (match) {
        applySgr(match[1]);
        index += match[0].length;
        last = index;
        continue;
      }
      const skip = source.slice(index).match(/^\u001B\[[0-9;?]*[ -/]*[@-~]/);
      index += skip ? skip[0].length : 1;
      last = index;
      continue;
    }
    if (source[index + 1] === "]") {
      const end = source.slice(index).search(/(?:\u0007|\u001B\\)/);
      index = end === -1 ? source.length : index + end + 2;
      last = index;
      continue;
    }
    index += 2;
    last = index;
  }
  flush(source.slice(last));
  return out.join("");
}

/**
 * Display label for a catalog row. Pool children arrive as "Session active-s"
 * (the backend shortens the local id to 8 chars); show "Session 1" instead so
 * the sidebar is readable without changing the wire label.
 */
export function sessionDisplayLabel(session) {
  const label = String(session?.label || session?.localId || session?.sessionId || "Session");
  const localId = String(session?.localId || "");
  const match = localId.match(/^active-session-(\d+)$/);
  if (match && label.startsWith("Session ")) return `Session ${match[1]}`;
  return label;
}

const GENERIC_PATH_TAILS = new Set([
  "workspace", "workspaces", "src", "app", "repo", "project", "projects", "code",
]);

/**
 * A short, human label for a session: the folder name for a workspace path,
 * never the full `C:\...` string. The full label stays available in title
 * tooltips and the Sessions page; two devices on the same folder read the same
 * here and are told apart by the device name beside it.
 */
export function sessionShortLabel(session) {
  const explicit = String(session?.name || session?.sessionName || "").trim();
  if (explicit) return explicit;
  const label = sessionDisplayLabel(session).replace(/[\\/]+$/, "");
  const parts = label.split(/[\\/]+/).filter(Boolean);
  if (parts.length < 2) return label;
  const base = parts[parts.length - 1];
  const parent = parts[parts.length - 2];
  if (GENERIC_PATH_TAILS.has(base.toLowerCase()) && parent) return parent;
  return base;
}

const PATH_LIKE = /^[A-Za-z]:[\\/]|^\\\\|^\//;

/**
 * Label for a saved session. Saved sessions are named after their first user
 * message, which can be a bare "undefined" (an old send bug) or a whole
 * `C:\...` workspace path; neither belongs on a phone row.
 */
export function sessionSavedLabel(session) {
  const raw = String(session?.name || session?.firstMessage || "").trim();
  if (!raw || /^undefined$/i.test(raw)) return "Untitled session";
  if (PATH_LIKE.test(raw)) {
    const parts = raw.replace(/[\\/]+$/, "").split(/[\\/]+/).filter(Boolean);
    return parts[parts.length - 1] || "Saved session";
  }
  return raw.slice(0, 90);
}

/**
 * Provider failures arrive as raw `HTTP 429: {"error":…}` strings. The banner
 * is one line and the transcript is read on a phone, so translate the common
 * cases and leave the raw text out of both places.
 */
export function friendlyProviderError(message, { retrying = false } = {}) {
  const text = String(message || "").trim();
  if (!text) return retrying ? "Retrying after a temporary failure…" : "Agent error";
  if (/concurrent_requests|并发已达上限|rate.?limit/i.test(text)) {
    return retrying
      ? "Provider rate limit reached — retrying shortly…"
      : "Provider rate limit reached — wait a moment, then try again.";
  }
  // Transport/TLS failures arrive as libcurl/schannel text (and sometimes a
  // Windows `os error`); the URL and error code are noise on a phone.
  if (/error sending request|os error|\u63a5\u6536\u5230\u7684\u6d88\u606f\u5f02\u5e38|dns error|connection (refused|reset)|handshake|tls|certificate/i.test(text)) {
    return retrying
      ? "Provider connection failed — retrying…"
      : "Provider connection failed — check the gateway/network, then retry.";
  }
  if (/timed out after \d+\s*ms/i.test(text)) {
    return "The command timed out. Try again.";
  }
  const status = text.match(/HTTP\s+(\d{3})/i)?.[1];
  if (status) {
    return retrying
      ? `Provider error (HTTP ${status}) — retrying…`
      : `Provider error (HTTP ${status}) — the turn stopped.`;
  }
  return text.length > 160 ? `${text.slice(0, 157)}…` : text;
}

export function countTextLines(text = "") {
  const normalized = normalizeNewlines(text);
  if (!normalized.length) return 0;
  return normalized.split("\n").length;
}

export function asRecord(value) {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  return value;
}

export function contentToText(content) {
  if (typeof content === "string") return stripTerminalControlSequences(content);
  if (!Array.isArray(content)) return "";
  return stripTerminalControlSequences(content
    .map((part) => {
      if (part.type === "text") return part.text || "";
      if (part.type === "image") return "[image]";
      if (part.type === "thinking") return "";
      if (part.type === "toolCall") return "";
      return "";
    })
    .join(" ")
    .trim());
}

/**
 * Like `contentToText`, but keeps terminal escape sequences so tool panels can
 * render ANSI colors. Everything else in the UI uses the stripped variant.
 */
export function contentToRawText(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .map((part) => {
      if (part.type === "text") return part.text || "";
      if (part.type === "image") return "[image]";
      if (part.type === "thinking") return "";
      if (part.type === "toolCall") return "";
      return "";
    })
    .join(" ")
    .trim();
}

export function countImages(content) {
  if (!Array.isArray(content)) return 0;
  return content.filter((part) => part.type === "image").length;
}

export function assistantParts(content) {
  const parts = { text: "", thinking: "", toolCalls: [], images: [] };
  if (!Array.isArray(content)) return parts;

  for (const block of content) {
    if (block.type === "text") parts.text += stripTerminalControlSequences(block.text || "");
    if (block.type === "thinking") parts.thinking += stripTerminalControlSequences(block.thinking || "");
    if (block.type === "toolCall") {
      parts.toolCalls.push({ id: block.id || "", name: block.name || "tool", arguments: block.arguments || {} });
    }
    if (block.type === "image") parts.images.push(block);
  }

  return parts;
}

