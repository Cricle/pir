import { encodeWsToken, storeStoredToken } from "./config.js";
import { renderLoadEarlier } from "./messages.js";
import { state } from "./state.js";
import { openTokenModal, renderHeader, renderQuota, showBanner, showToast } from "./ui.js";

/**
 * Absolute URL of the phone server. The PWA default is same-origin; a
 * `?server=` deep link or the saved server setting can point it at a central
 * relay instead.
 */
export function apiUrl(path) {
  return `${state.serverBase}${path}`;
}

export function wsUrl(path) {
  const url = new URL(apiUrl(path));
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  return url;
}

export function clearReconnectTimer() {
  if (!state.reconnectTimer) return;
  clearTimeout(state.reconnectTimer);
  state.reconnectTimer = null;
}

const SESSION_CURSOR_PREFIX = "pi-phone-cursor:";

/** Last applied (epoch, seq) for one catalog session, from localStorage. */
export function readSessionCursor(sessionId) {
  if (!sessionId) return null;
  try {
    const raw = localStorage.getItem(SESSION_CURSOR_PREFIX + sessionId);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    if (!Number.isFinite(parsed?.epoch) || !Number.isFinite(parsed?.seq)) return null;
    return { epoch: Number(parsed.epoch), seq: Number(parsed.seq) };
  } catch {
    return null;
  }
}

export function writeSessionCursor(sessionId, epoch, seq) {
  if (!sessionId || !Number.isFinite(epoch) || !Number.isFinite(seq)) return;
  try {
    localStorage.setItem(SESSION_CURSOR_PREFIX + sessionId, JSON.stringify({ epoch, seq }));
  } catch {
    // Private mode may reject storage; replay simply falls back to snapshots.
  }
}

export function clearSessionCursor(sessionId) {
  if (!sessionId) return;
  try {
    localStorage.removeItem(SESSION_CURSOR_PREFIX + sessionId);
  } catch {
    // ignore
  }
}

export function sendRpc(command) {
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Not connected to Pi.", "error");
    return false;
  }
  state.socket.send(JSON.stringify({ kind: "rpc", command }));
  return true;
}

/**
 * Ask the active session for its model catalogue. Tracks loading/error state
 * so the Models page can explain an empty list instead of showing
 * "Loading available models…" forever.
 */
export function requestModels() {
  if (state.socket?.readyState !== WebSocket.OPEN || !state.activeSessionId) return false;
  state.modelsLoading = true;
  state.modelsError = null;
  const sent = sendRpc({ type: "get_available_models" });
  if (!sent) state.modelsLoading = false;
  return sent;
}

/**
 * Ask the active session for its mode catalogue. Modes come from plugins
 * (`/mode` is a plugin command), so the request is a slash-command and the
 * reply is the `/mode --json` payload. On a device without the mode plugin
 * this is a no-op: sending it anyway would submit an ordinary prompt.
 */
export function requestModes() {
  if (state.socket?.readyState !== WebSocket.OPEN || !state.activeSessionId) {
    state.modesLoading = false;
    state.pendingModeRequest = null;
    return false;
  }
  if (!(state.commands || []).some((command) => command.name === "mode")) {
    state.modes = [];
    state.modesLoading = false;
    state.modesError = null;
    state.pendingModeRequest = null;
    return false;
  }
  state.modesLoading = true;
  state.modesError = null;
  state.pendingModeRequest = { kind: "info" };
  const sent = sendRpc({ type: "slash-command", text: "/mode --json" });
  if (!sent) {
    state.pendingModeRequest = null;
    state.modesLoading = false;
  }
  return sent;
}

/** Switch the active session's mode through `/mode <label>`. */
export function requestModeSwitch(label, { silent = false } = {}) {
  if (state.socket?.readyState !== WebSocket.OPEN || !state.activeSessionId) {
    showToast("Not connected to Pi.", "error");
    return false;
  }
  const target = String(label || "").trim().toLowerCase();
  if (!target) return false;
  state.pendingModeRequest = { kind: "switch", label: target, silent };
  const sent = sendRpc({ type: "slash-command", text: `/mode ${target}` });
  if (!sent) state.pendingModeRequest = null;
  return sent;
}

/**
 * Native plan/worker approval queue (mode plugin). The TUI owns an interactive
 * panel; a phone has only slash commands, so `/approvals --json` is the
 * machine-readable list and `/approvals approve|deny <id>` the decision.
 */
export function requestModeApprovals() {
  if (state.socket?.readyState !== WebSocket.OPEN || !state.activeSessionId) {
    state.modeApprovalsLoading = false;
    return false;
  }
  if (!(state.commands || []).some((command) => command.name === "approvals")) {
    state.modeApprovals = [];
    state.modeApprovalsLoading = false;
    state.modeApprovalsError = null;
    return false;
  }
  state.modeApprovalsLoading = true;
  state.modeApprovalsError = null;
  state.pendingModeRequest = { kind: "approvals" };
  const sent = sendRpc({ type: "slash-command", text: "/approvals --json" });
  if (!sent) {
    state.modeApprovalsLoading = false;
    state.pendingModeRequest = null;
  }
  return sent;
}

export function requestModeApprovalDecision(id, approved, feedback = "") {
  if (state.socket?.readyState !== WebSocket.OPEN || !state.activeSessionId) {
    showToast("Not connected to Pi.", "error");
    return false;
  }
  const target = String(id || "").trim();
  if (!target) return false;
  const note = String(feedback || "").trim();
  if (!approved && note && (state.commands || []).some((command) => command.name === "plan")) {
    // `/plan deny` accepts reviewer feedback; `/approvals deny` does not.
    const sent = sendRpc({
      type: "slash-command",
      text: `/plan deny ${target} ${note.replace(/\s+/g, " ")}`,
    });
    if (sent) window.setTimeout(() => requestModeApprovals(), 800);
    return sent;
  }
  state.pendingModeRequest = { kind: "approval-decision", id: target, approved: Boolean(approved) };
  const sent = sendRpc({
    type: "slash-command",
    text: `/approvals ${approved ? "approve" : "deny"} ${target}`,
  });
  if (!sent) state.pendingModeRequest = null;
  return sent;
}

export function sendLocalCommand(command) {
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Not connected to Pi.", "error");
    return false;
  }

  if (command && typeof command === "object" && command.type === "slash-command") {
    state.lastSlashCommand = String(command.text || "");
  }
  state.socket.send(JSON.stringify({ kind: "local-command", command }));
  return true;
}

export function requestReload() {
  if (state.status?.isStreaming || state.snapshotState?.isStreaming) {
    showToast("Wait for the current response to finish before reloading.", "error");
    return false;
  }

  if (state.snapshotState?.isCompacting) {
    showToast("Wait for compaction to finish before reloading.", "error");
    return false;
  }

  return sendLocalCommand("reload");
}

export async function refreshQuota({ force = false } = {}) {
  const model = state.snapshotState?.model;
  const currentModel = model && typeof model === "object"
    ? {
        provider: typeof model.provider === "string" ? model.provider : "",
        modelId: typeof model.id === "string" ? model.id : "",
      }
    : null;

  if (!currentModel || currentModel.provider !== "openai-codex" || !/^gpt-/i.test(currentModel.modelId || "")) {
    state.quota = null;
    renderQuota();
    return;
  }

  const requestId = ++state.quotaRequestId;

  try {
    const url = new URL(apiUrl("/api/quota"));
    url.searchParams.set("provider", currentModel.provider);
    url.searchParams.set("modelId", currentModel.modelId);
    if (force) url.searchParams.set("force", "1");

    const response = await fetch(url, {
      cache: "no-store",
      headers: state.token ? { Authorization: `Bearer ${state.token}` } : {},
    });
    if (!response.ok) throw new Error(`Quota request failed (${response.status})`);

    const quota = await response.json();
    if (requestId !== state.quotaRequestId) return;
    state.quota = quota;
  } catch {
    if (requestId !== state.quotaRequestId) return;
    if (!state.quota?.visible) {
      state.quota = null;
    }
  }

  renderQuota();
}

/** Request a page of older messages (windowing keeps snapshots small). */
export function requestEarlierMessages(count = 60) {
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Not connected to Pi.", "error");
    return false;
  }
  if (state.loadingEarlier) return false;

  state.loadingEarlier = true;
  renderLoadEarlier();

  const requestId = Date.now();
  state.socket.send(JSON.stringify({
    kind: "load-earlier-messages",
    // The server slices by absolute index in the full transcript.
    before: Math.max(0, state.totalMessageCount - state.loadedMessageCount),
    count: Math.max(1, Math.min(200, Math.floor(count) || 60)),
    requestId,
  }));
  return true;
}

export function refreshAll(options = {}) {
  const { forceQuota = false } = options;

  if (state.socket?.readyState === WebSocket.OPEN && state.activeSessionId) {
    state.socket.send(JSON.stringify({ kind: "refresh" }));
    sendRpc({ type: "get_commands" });
    requestModels();
  }

  void refreshQuota({ force: forceQuota });
}

/**
 * Reconnect delay for the periodic probe while the app is hidden.
 * Long: a backgrounded tab keeps burning battery and mobile data otherwise.
 */
const BACKGROUND_RETRY_MS = 10_000;
/** Reconnect delay for the foreground probe (visible + focused). */
const FOREGROUND_RETRY_MS = 1_200;
/** Reset the probe backoff after the connection has been stable this long. */
const STABLE_CONNECTION_MS = 20_000;
/** The relay pings every 60 s; this long without any frame means half-open. */
const PING_WATCHDOG_MS = 150_000;
const WATCHDOG_TICK_MS = 15_000;

let retryDelayMs = 0;
let retryAttempt = 0;
let lastConnectedAt = 0;
let lastFrameAt = 0;

export function isAppVisible() {
  return typeof document === "undefined" || document.visibilityState !== "hidden";
}

function baseRetryDelay() {
  return isAppVisible() ? FOREGROUND_RETRY_MS : BACKGROUND_RETRY_MS;
}

/** True while the socket is open or actively handshaking. */
function socketBusy() {
  return state.socket && (state.socket.readyState === WebSocket.OPEN || state.socket.readyState === WebSocket.CONNECTING);
}

/**
 * Distinguish "the relay rejected this token" (401/403) from "the link went
 * away" after an abnormal WebSocket close. The WebSocket API hides the HTTP
 * status of a failed upgrade, so only a credential probe can tell them apart.
 */
async function probeCredentials(handleAuthFailure) {
  if (!state.token) return;
  try {
    const response = await fetch(apiUrl("/api/me"), {
      cache: "no-store",
      headers: { Authorization: `Bearer ${state.token}` },
    });
    if (response.status === 401 || response.status === 403) handleAuthFailure();
  } catch {
    // Relay unreachable: the reconnect loop keeps trying.
  }
}

/**
 * Kick a reconnect attempt right now, unless one is already in flight.
 * Used by the visibility handler: coming back from the background should not
 * wait out the remaining backoff timer before the user sees fresh data.
 */
export function pokeConnection({ handleEnvelope, handleAuthFailure }) {
  if (state.manuallyClosed) return;
  if (socketBusy()) return;
  clearReconnectTimer();
  connectSocket({ handleEnvelope, handleAuthFailure });
}

function scheduleReconnect({ handleEnvelope, handleAuthFailure }) {
  if (state.manuallyClosed) return;
  clearReconnectTimer();
  retryAttempt = Math.min(retryAttempt + 1, 8);
  const base = baseRetryDelay();
  const exponential = Math.min(base * 2 ** (retryAttempt - 1), 30_000);
  // Jitter avoids every phone hammering a restarted relay in lockstep.
  retryDelayMs = Math.round(exponential * (0.8 + Math.random() * 0.4));
  state.reconnectTimer = setTimeout(() => {
    state.reconnectTimer = null;
    if (state.manuallyClosed || socketBusy()) return;
    connectSocket({ handleEnvelope, handleAuthFailure });
  }, retryDelayMs);
}

export function connectSocket({ handleEnvelope, handleAuthFailure }) {
  clearReconnectTimer();
  if (state.socket && (state.socket.readyState === WebSocket.OPEN || state.socket.readyState === WebSocket.CONNECTING)) {
    return;
  }

  const url = wsUrl("/ws");
  const protocols = state.token
    ? ["pi-phone.v1", `bearer.${encodeWsToken(state.token)}`]
    : ["pi-phone.v1"];
  const socket = new WebSocket(url, protocols);
  let watchdog = 0;
  state.socket = socket;
  state.selectionSocket = null;
  renderHeader();

  socket.addEventListener("open", () => {
    clearReconnectTimer();
    lastConnectedAt = Date.now();
    lastFrameAt = Date.now();
    clearInterval(watchdog);
    watchdog = setInterval(() => {
      if (state.socket !== socket || socket.readyState !== WebSocket.OPEN) return;
      if (Date.now() - lastFrameAt <= PING_WATCHDOG_MS) return;
      // The relay pings every 60 s. Silence for this long is a half-open link
      // (NAT drop, sleeping peer); a fresh socket is the only recovery.
      retryAttempt = 0;
      state.socket = null;
      state.selectionSocket = null;
      try { socket.close(); } catch { /* already gone */ }
      scheduleReconnect({ handleEnvelope, handleAuthFailure });
    }, WATCHDOG_TICK_MS);
    showBanner("");
    renderHeader();
    window.dispatchEvent(new CustomEvent("pi-phone-connected"));
    refreshAll();
  });

  socket.addEventListener("message", (event) => {
    lastFrameAt = Date.now();
    let frame;
    try {
      frame = JSON.parse(event.data);
    } catch {
      showToast("Received malformed data from server.", "error");
      return;
    }
    // handleEnvelope is async; a rejection must not become an unhandled
    // rejection that silently half-applies a frame.
    void Promise.resolve(handleEnvelope(frame)).catch(() => {
      showToast("Received malformed data from server.", "error");
    });
  });

  socket.addEventListener("close", (event) => {
    clearInterval(watchdog);
    if (state.socket === socket) {
      state.socket = null;
      state.selectionSocket = null;
    }
    // A request in flight when the socket drops will never answer; clear the
    // latches so the next open can retry instead of showing "Loading…" forever.
    state.sessionsLoading = false;
    state.modelsLoading = false;
    state.browseLoading = false;
    state.filesLoading = false;
    renderHeader();
    // Offline-queue chips disable Send while the socket is down and enable it
    // after a reconnect; both transitions need a re-render.
    window.dispatchEvent(new CustomEvent("pi-phone-disconnected"));
    if (event.code === 4001) {
      handleAuthFailure();
      return;
    }
    if (event.code === 4002) {
      showBanner("The selected device is offline. Reconnect it with /phone-start.", "error");
      return;
    }
    if (event.code === 1008) {
      handleAuthFailure();
      return;
    }
    if (event.code === 1006) {
      showBanner("Connection lost. Retrying…", "error");
      // An invalid/revoked user token fails the upgrade with HTTP 401, which
      // the browser reports as the same 1006 as a network drop. Ask an
      // authenticated endpoint so a bad token reopens the login view instead
      // of retrying forever.
      void probeCredentials(handleAuthFailure);
    }
    // Only a link that stayed up long enough resets the exponential backoff;
    // a connect/drop loop keeps escalating.
    if (lastConnectedAt && Date.now() - lastConnectedAt >= STABLE_CONNECTION_MS) {
      retryAttempt = 0;
    }
    scheduleReconnect({ handleEnvelope, handleAuthFailure });
  });

  socket.addEventListener("error", () => {
    renderHeader();
  });
}

export async function loadHealth() {
  const response = await fetch(apiUrl("/api/health"), {
    cache: "no-store",
    headers: state.token ? { Authorization: `Bearer ${state.token}` } : {},
  });
  if (response.status === 401) {
    state.token = "";
    storeStoredToken("", state.serverBase);
    openTokenModal();
    throw new Error("Access token rejected. Enter it again.");
  }
  if (!response.ok) throw new Error(`Health check failed (${response.status})`);
  state.health = await response.json();
  state.status = state.health;
  renderHeader();
}

export async function boot({ handleEnvelope, handleAuthFailure }) {
  try {
    await loadHealth();
  } catch (error) {
    // Health is metadata, not the transport. Keep booting: the WebSocket may
    // still connect (or show its own auth/offline error) instead of leaving
    // the app stuck on "Connecting…" after a transient HTTP failure.
    showBanner(error instanceof Error ? error.message : "Failed to reach server.", "error");
  }

  // First frame is ready (DOM parsed, real stylesheet applied): reveal the
  // shell. The inline critical CSS keeps the pre-removal paint dark.
  document.querySelector(".app-shell")?.classList.add("ready");

  if (!state.token) openTokenModal();
  else connectSocket({ handleEnvelope, handleAuthFailure });

  // Mobile browsers throttle timers and kill sockets while backgrounded, so
  // the app comes back to a dead socket. Handle the wake-up here: reconnect
  // immediately and pull a fresh snapshot instead of waiting out the probe.
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState !== "visible") return;
    lastConnectedAt = 0;
    pokeConnection({ handleEnvelope, handleAuthFailure });
    if (state.socket?.readyState === WebSocket.OPEN) {
      state.socket.send(JSON.stringify({ kind: "refresh" }));
      void refreshQuota({ force: true });
    }
  });
  window.addEventListener("focus", () => {
    pokeConnection({ handleEnvelope, handleAuthFailure });
  });
  window.addEventListener("online", () => {
    pokeConnection({ handleEnvelope, handleAuthFailure });
  });

  if ("serviceWorker" in navigator) {
    navigator.serviceWorker.register("./sw.js").catch(() => {});
  }
}
