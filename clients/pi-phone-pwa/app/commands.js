import { buildPromptPayload, clearAttachments, syncAttachmentsWithPrompt } from "./attachments.js";
import { replacePromptRange } from "./autocomplete.js";
import { renderCommandSuggestions } from "./autocomplete-controller.js";
import { LOCAL_COMMAND_NAMES, THINKING_LEVELS } from "./constants.js";
import { openModelPicker } from "./picker.js";
import { el, state } from "./state.js";
import { openSheet } from "./sheet-navigation.js";
import { readSessionCursor, refreshAll, requestModels, requestReload, sendLocalCommand, sendRpc } from "./transport.js";
import { autoResizeTextarea, renderHeader, setFollowLatest, showToast, updateComposerState } from "./ui.js";
import { clearSnapshotView, renderMessages, renderPendingMessages } from "./messages.js";

const DRAFT_PREFIX = "pi-phone-draft:";
const OFFLINE_QUEUE_PREFIX = "pi-phone-offline:";
let draftTimer = null;

function draftKey(sessionId) {
  return `${DRAFT_PREFIX}${sessionId || "none"}`;
}

/** Debounced draft save; bound to composer input. */
export function scheduleDraftSave() {
  if (draftTimer) clearTimeout(draftTimer);
  // Capture the session now: switching within the debounce window must not
  // write the old composer text into the new session's draft key.
  const sessionId = state.activeSessionId;
  draftTimer = window.setTimeout(() => {
    draftTimer = null;
    saveDraftNow(sessionId);
  }, 250);
}

/** Persist the composer text for the active session (localStorage). */
export function saveDraftNow(sessionId = state.activeSessionId) {
  if (!el.promptInput) return;
  try {
    const text = el.promptInput.value;
    if (text.trim()) localStorage.setItem(draftKey(sessionId), text);
    else localStorage.removeItem(draftKey(sessionId));
  } catch {
    // Storage full or disabled: drafts are a convenience, never an error.
  }
}

/** Restore a saved draft when switching sessions (optionally only if empty). */
export function restoreDraftForSession(sessionId, { onlyIfEmpty = false } = {}) {
  if (!el.promptInput) return false;
  let text = "";
  try {
    text = localStorage.getItem(draftKey(sessionId)) || "";
  } catch {
    return false;
  }
  if (!text) return false;
  // Attachments live in memory only. A draft restored after a reload can
  // contain image tokens whose files are gone; never send those literally.
  const validTokens = new Set((state.attachments || []).map((attachment) => attachment.token));
  text = text.replace(/⟦img\d+⟧|\{img\d*\}/g, (token) => (validTokens.has(token) ? token : ""));
  text = text.replace(/[ 	]{2,}/g, " ").trimStart();
  if (!text) return false;
  if (onlyIfEmpty && el.promptInput.value.trim()) return false;
  el.promptInput.value = text;
  autoResizeTextarea();
  renderCommandSuggestions();
  return true;
}

export function clearDraft(sessionId = state.activeSessionId) {
  try {
    localStorage.removeItem(draftKey(sessionId));
  } catch {
    // ignore
  }
}

function offlineQueueKey(sessionId) {
  return `${OFFLINE_QUEUE_PREFIX}${sessionId || "none"}`;
}

function readOfflineQueue(sessionId) {
  try {
    const raw = localStorage.getItem(offlineQueueKey(sessionId));
    const parsed = raw ? JSON.parse(raw) : [];
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((entry) => entry && typeof entry.text === "string" && entry.text.trim())
      .map((entry) => ({
        id: typeof entry.id === "string" && entry.id ? entry.id : `offline-${Math.random().toString(36).slice(2, 10)}`,
        text: entry.text,
        createdAt: Number(entry.createdAt) || 0,
      }));
  } catch {
    return [];
  }
}

function writeOfflineQueue(sessionId, queue) {
  try {
    if (queue.length) localStorage.setItem(offlineQueueKey(sessionId), JSON.stringify(queue));
    else localStorage.removeItem(offlineQueueKey(sessionId));
    return true;
  } catch {
    // Storage full or disabled: report failure so the caller keeps the draft
    // instead of clearing the composer for a message that was not saved.
    return false;
  }
}

/** Load the active session's saved offline prompts into the composer strip. */
export function loadOfflineQueue(sessionId = state.activeSessionId) {
  state.offlineQueue = sessionId ? readOfflineQueue(sessionId) : [];
  renderPendingMessages();
}

/** Save a prompt that could not be sent because the relay socket was down. */
function queueOfflinePrompt(text, sessionId = state.activeSessionId) {
  if (!sessionId || !String(text || "").trim()) return false;
  const queue = readOfflineQueue(sessionId);
  queue.push({
    id: `offline-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
    text: String(text),
    createdAt: Date.now(),
  });
  if (!writeOfflineQueue(sessionId, queue)) return false;
  if (sessionId === state.activeSessionId) {
    state.offlineQueue = queue;
    renderPendingMessages();
  }
  return true;
}

/** Drop one saved offline prompt (explicit user action). */
export function removeOfflinePrompt(id, sessionId = state.activeSessionId) {
  if (!sessionId) return;
  const queue = readOfflineQueue(sessionId).filter((entry) => entry.id !== id);
  if (!writeOfflineQueue(sessionId, queue)) {
    showToast("The saved-message queue could not be updated.", "error");
    return;
  }
  if (sessionId === state.activeSessionId) {
    state.offlineQueue = queue;
    renderPendingMessages();
  }
}

/**
 * Send one saved offline prompt after a reconnect. Never called automatically:
 * reconnecting must not run a prompt the user has not confirmed.
 */
export function sendOfflinePrompt(id, sessionId = state.activeSessionId) {
  if (!sessionId || sessionId !== state.activeSessionId) {
    showToast("Select the session that owns this message first.", "error");
    return;
  }
  const entry = readOfflineQueue(sessionId).find((item) => item.id === id);
  if (!entry) return;
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Still offline. Reconnect before sending.", "error");
    return;
  }
  if (state.selectionSocket !== state.socket) {
    showToast("Still reconnecting to this session. Try again in a moment.", "error");
    return;
  }
  const message = entry.text.trim();
  const sent = sendRpc({ type: "prompt", message });
  if (!sent) {
    showToast("Could not send. The message is still saved.", "error");
    return;
  }
  removeOfflinePrompt(id, sessionId);

  const streaming = Boolean(state.status?.isStreaming || state.snapshotState?.isStreaming);
  if (!streaming) {
    state.messages.push({
      id: `local-user-${Date.now()}`,
      kind: "user",
      meta: "just now",
      text: message,
      rawContent: message,
      imageCount: 0,
    });
    setFollowLatest(true);
    renderMessages({ forceScroll: true });
  } else {
    renderPendingMessages();
  }
  showToast("Sent saved message.");
}

function parseLocalCommandInput(text) {
  const match = String(text || "").match(/^\/(\S+)(?:\s+([\s\S]*))?$/);
  if (!match) return null;
  return {
    name: match[1] || "",
    args: match[2] || "",
  };
}

function parseSlashCommandText(text) {
  const value = String(text || "").trim();
  if (!value.startsWith("/")) return null;

  const body = value.slice(1).trim();
  if (!body) return null;

  const spaceIndex = body.indexOf(" ");
  const name = spaceIndex === -1 ? body : body.slice(0, spaceIndex);

  return {
    text: `/${body}`,
    name,
  };
}

function findRemoteSlashCommand(text) {
  const parsed = parseSlashCommandText(text);
  if (!parsed) return null;

  const match = state.commands.find((command) => command.name === parsed.name);
  if (!match) return null;

  return {
    ...parsed,
    source: match.source || "extension",
  };
}

function sendRemoteSlashCommand(command, { images = [], steer = false } = {}) {
  if (command.source === "extension" && images.length > 0) {
    showToast("Extension slash commands do not support image attachments.", "error");
    return "blocked";
  }

  const streaming = Boolean(state.status?.isStreaming || state.snapshotState?.isStreaming);
  const sent = sendLocalCommand({
    type: "slash-command",
    text: command.text,
    ...(images.length ? { images } : {}),
    ...(command.source !== "extension"
      ? steer
        ? { streamingBehavior: "steer" }
        : streaming
          ? { streamingBehavior: "followUp" }
          : {}
      : {}),
  });

  return sent ? "handled" : false;
}

const INLINE_IMAGE_TOKEN_PATTERN = /⟦img\d+⟧|\{img\d*\}/g;

function buildInlineDisplayContent(text, images = []) {
  const value = String(text || "");
  if (!images.length) return value;

  INLINE_IMAGE_TOKEN_PATTERN.lastIndex = 0;
  const matches = [...value.matchAll(INLINE_IMAGE_TOKEN_PATTERN)];
  if (!matches.length) return value;

  const content = [];
  let lastIndex = 0;
  let imageIndex = 0;

  for (const match of matches) {
    const token = match[0] || "";
    const index = match.index ?? -1;
    if (index < 0) continue;

    const before = value.slice(lastIndex, index);
    if (before) {
      content.push({ type: "text", text: before });
    }

    const image = images[imageIndex];
    if (image?.type === "image" && image.data && image.mimeType) {
      content.push({
        type: "image",
        data: image.data,
        mimeType: image.mimeType,
      });
      imageIndex += 1;
    } else {
      content.push({ type: "text", text: token });
    }

    lastIndex = index + token.length;
  }

  const after = value.slice(lastIndex);
  if (after) {
    content.push({ type: "text", text: after });
  }

  while (imageIndex < images.length) {
    const image = images[imageIndex];
    if (image?.type === "image" && image.data && image.mimeType) {
      content.push({
        type: "image",
        data: image.data,
        mimeType: image.mimeType,
      });
    }
    imageIndex += 1;
  }

  return content;
}

export function insertSlashCommand(commandName) {
  el.promptInput.value = `/${commandName} `;
  autoResizeTextarea();
  renderCommandSuggestions();
  el.promptInput.focus();
}

export function tryHandleLocalCommand(text, { hasAttachments = false } = {}) {
  if (!text.startsWith("/")) return false;
  const parsed = parseLocalCommandInput(text);
  if (!parsed?.name) return false;
  const { name, args } = parsed;

  if (hasAttachments && LOCAL_COMMAND_NAMES.has(name)) {
    showToast("Local phone commands do not support image attachments.", "error");
    return "blocked";
  }

  // TUI panels that have no phone overlay: route to the nearest useful
  // surface instead of leaving a silent no-op (the composer used to clear and
  // nothing happened).
  if (name === "todos") {
    openSheet("todos");
    return "handled";
  }
  if (name === "subagents") {
    showToast("Subagent runs are shown as tool cards in the transcript; the TUI list is not available on the phone.", "error");
    return "handled";
  }
  if (name === "plan" && args.trim() === "panel") {
    sendLocalCommand({ type: "slash-command", text: "/plan status" });
    return "handled";
  }
  if (name === "foreman" && args.trim() === "panel") {
    sendLocalCommand({ type: "slash-command", text: "/foreman status" });
    return "handled";
  }

  if (name === "new") {
    sendRpc({ type: "new_session" });
    return "handled";
  }
  if (name === "compact") {
    sendRpc({ type: "compact" });
    return "handled";
  }
  if (name === "reload") {
    return requestReload() ? "handled" : "blocked";
  }
  if (name === "refresh") {
    refreshAll();
    return "handled";
  }
  if (name === "stats" || name === "cost") {
    openSheet("actions");
    sendRpc({ type: "get_session_stats" });
    return "handled";
  }
  if (name === "commands") {
    openSheet("commands");
    return "handled";
  }
  if (name === "help") {
    // /help is a terminal command in pir; on the phone the equivalent is the
    // commands page. Keep it local so it never costs a model turn.
    openSheet("commands");
    return "handled";
  }
  if (name === "sessions") {
    openSheet("sessions");
    return "handled";
  }
  if (name === "tree") {
    openSheet("tree");
    return "handled";
  }
  if (name === "thinking") {
    if (args && THINKING_LEVELS.includes(args)) {
      sendRpc({ type: "set_thinking_level", level: args });
    } else {
      openModelPicker();
    }
    return "handled";
  }
  if (name === "model") {
    if (args) {
      const [provider, modelId] = args.includes("/") ? args.split("/", 2) : [null, args];
      const match = state.models.find((model) => (provider ? model.provider === provider && model.id === modelId : model.id === modelId || model.name === modelId));
      if (match) {
        sendRpc({ type: "set_model", provider: match.provider, modelId: match.id });
      } else {
        openModelPicker();
        showToast("Model not found locally. Pick one from the list.", "error");
      }
    } else {
      openModelPicker();
    }
    return "handled";
  }
  return false;
}

export function applyAutocompleteItem(item) {
  const context = state.autocompleteContext;
  if (!item) return;

  if (item.kind === "local-command-run") {
    const result = tryHandleLocalCommand(`/${item.name}`, { hasAttachments: state.attachments.length > 0 });
    if (result === "handled") {
      el.promptInput.value = "";
      autoResizeTextarea();
      renderCommandSuggestions();
    }
    return;
  }

  if (item.kind === "local-command-insert" || item.kind === "remote-command-insert") {
    insertSlashCommand(item.name);
    return;
  }

  if (!context || context.type !== "path") return;

  if (context.mode === "mention") {
    const suffix = item.isDirectory ? "" : " ";
    replacePromptRange(context.replaceStart, context.replaceEnd, `@${item.value}${suffix}`);
    renderCommandSuggestions();
    return;
  }

  const suffix = item.isDirectory ? "" : " ";
  replacePromptRange(context.replaceStart, context.replaceEnd, `${item.value}${suffix}`);
  renderCommandSuggestions();
}

export async function submitPrompt({ steer = false } = {}) {
  syncAttachmentsWithPrompt();

  const rawPrompt = el.promptInput.value;
  const commandText = rawPrompt.trim();
  if (!commandText && state.attachments.length === 0) return;

  const localCommandResult = !steer && commandText
    ? tryHandleLocalCommand(commandText, { hasAttachments: state.attachments.length > 0 })
    : false;

  if (localCommandResult) {
    if (localCommandResult === "handled") {
      el.promptInput.value = "";
      autoResizeTextarea();
      renderCommandSuggestions();
      clearDraft();
    }
    return;
  }

  let promptPayload = { message: rawPrompt, images: [] };
  state.composerBusy = true;
  updateComposerState();
  try {
    promptPayload = await buildPromptPayload(rawPrompt);
  } catch (error) {
    showToast(error instanceof Error ? error.message : "Failed to read images", "error");
    return;
  } finally {
    state.composerBusy = false;
    updateComposerState();
  }

  const message = promptPayload.message.trim();
  const images = promptPayload.images;
  const remoteSlashCommand = message ? findRemoteSlashCommand(message) : null;
  if (remoteSlashCommand) {
    const remoteCommandResult = sendRemoteSlashCommand(remoteSlashCommand, { images, steer });
    if (remoteCommandResult) {
      if (remoteCommandResult === "handled") {
        el.promptInput.value = "";
        autoResizeTextarea();
        renderCommandSuggestions();
        clearAttachments();
        clearDraft();
      }
      return;
    }
  }

  // A slash word is a command, never prose. Sending an unrecognised one as a
  // prompt let the model answer "Plan mode enabled" while the mode plugin had
  // not switched anything — a dangerous illusion. Wait for the catalogue after
  // a reload and reject unknown names instead of forwarding them.
  const slashWord = message.match(/^\/([A-Za-z][\w-]*)(?:\s|$)/);
  if (slashWord && !steer) {
    if (!(state.commands || []).length) {
      sendRpc({ type: "get_commands" });
      showToast("The command list is still loading. Try again in a moment.", "info");
      return;
    }
    showToast(`Unknown command /${slashWord[1]}. Type /help to see the command list.`, "error");
    return;
  }

  const streaming = Boolean(state.status?.isStreaming || state.snapshotState?.isStreaming);
  // A queued message will be echoed back by the server (both as a pending chip
  // and, once delivered, as a real message). Inserting it optimistically here
  // as well would show it twice.
  const willQueue = steer || streaming;
  // The relay only accepts a prompt after it has acknowledged this socket's
  // selection (`sessions/selected`). Sending before that is rejected as
  // `no-session`, so keep the text in the offline queue instead.
  const selectedOnSocket = state.selectionSocket === state.socket;
  const sent = selectedOnSocket && sendRpc({
    type: "prompt",
    message,
    ...(steer ? { streamingBehavior: "steer" } : streaming ? { streamingBehavior: "followUp" } : {}),
    ...(images.length ? { images } : {}),
  });
  // A disconnected socket means the prompt never left. Keep it as an explicit
  // "Pending offline" chip instead of silently dropping it; attachments and
  // remote slash commands stay in the draft because they need a live socket.
  if (!sent) {
    if (!steer && images.length === 0 && message && !remoteSlashCommand) {
      if (queueOfflinePrompt(message, state.activeSessionId)) {
        el.promptInput.value = "";
        autoResizeTextarea();
        renderCommandSuggestions();
        clearDraft();
        showToast("You're offline. Saved as Pending offline.");
      } else {
        showToast("Offline, and the saved-message queue is unavailable. Your draft was kept.", "error");
      }
    } else {
      showToast("Not connected to Pi. Your draft was kept.", "error");
    }
    return;
  }

  if (!willQueue) {
    state.messages.push({
      id: `local-user-${Date.now()}`,
      kind: "user",
      meta: "just now",
      text: message || "(image prompt)",
      rawContent: buildInlineDisplayContent(rawPrompt, images),
      imageCount: images.length,
    });
  }
  setFollowLatest(true);
  renderMessages({ forceScroll: true });
  el.promptInput.value = "";
  autoResizeTextarea();
  renderCommandSuggestions();
  clearAttachments();
  clearDraft();
}

/** One session-select envelope, carrying the replay cursor when one exists. */
export function sessionSelectFrame(sessionId) {
  const frame = { kind: "session-select", sessionId };
  const cursor = readSessionCursor(sessionId);
  if (cursor) {
    frame.afterSeq = cursor.seq;
    frame.epoch = cursor.epoch;
  }
  return frame;
}

export function prepareSessionSelection(sessionId) {
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Not connected to Pi.", "error");
    return false;
  }
  const target = (state.activeSessions || []).find((session) => session.id === sessionId);
  if (target && target.online === false) {
    // Keep the current transcript: blanking it for a selection the relay will
    // reject leaves the phone with an empty view and a stale offline banner.
    showToast("This session's device is offline. Reconnect it with /phone-start.", "error");
    return false;
  }

  // Persist the outgoing session's text, then clear the composer so the
  // incoming session's draft can restore once the relay acknowledges the
  // switch (`sessions/selected`). The active id is deliberately NOT set here:
  // a rejected select would otherwise leave the UI stuck on a dead session.
  if (draftTimer) {
    clearTimeout(draftTimer);
    draftTimer = null;
  }
  saveDraftNow();
  el.promptInput.value = "";
  autoResizeTextarea();
  renderCommandSuggestions();
  clearSnapshotView();
  setFollowLatest(true);
  // Mode approvals belong to the outgoing session: their ids are meaningless
  // to the incoming one, and a card left on screen would send its decision to
  // the newly selected session. Drop the queue and any in-flight approvals
  // request; the incoming session's get_commands fills it again.
  state.modeApprovals = [];
  state.modeApprovalsError = null;
  state.modeApprovalsLoading = false;
  state.pendingSessionDeletePath = null;
  state.sessionDeleteBusy = false;
  state.sessionDeleteTarget = null;
  state.review = null;
  state.reviewLoading = false;
  state.reviewError = null;
  if (state.reviewRequestTimer) {
    clearTimeout(state.reviewRequestTimer);
    state.reviewRequestTimer = null;
  }
  if (
    state.pendingModeRequest?.kind === "approvals" ||
    state.pendingModeRequest?.kind === "approval-decision"
  ) {
    state.pendingModeRequest = null;
  }
  renderHeader();
  renderMessages({ forceScroll: true });
  state.pendingLatestScroll = true;
  state.pendingLatestSessionId = sessionId;
  state.socket.send(JSON.stringify(sessionSelectFrame(sessionId)));
  // The relay only proxies RPCs once a session is selected, so ask for the
  // command/model catalog after the select rather than only on socket open.
  sendRpc({ type: "get_commands" });
  requestModels();
  return true;
}

/**
 * Start a new parallel session in the folder chosen on the phone. The relay
 * routes `session-spawn` through the currently selected session's device; the
 * agent's pool spawns the child in `workspacePath`. The PWA selects the newly
 * announced catalog row once the agent upserts it.
 */
export function startNewSessionTask(workspacePath, model, mode) {
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Not connected to Pi.", "error");
    return false;
  }
  if (!state.activeSessionId) {
    showToast("Connect a device and select a session first.", "error");
    return false;
  }
  const workspace = String(workspacePath || "").trim();
  if (!workspace) {
    showToast("Choose a workspace folder first.", "error");
    return false;
  }
  state.pendingNewSession = true;
  state.pendingSpawnedLocalId = null;
  state.pendingPreferredModel = model?.provider && model?.id
    ? { provider: model.provider, id: model.id, name: model.name || model.id }
    : null;
  const modeLabel = String(mode || "").trim().toLowerCase();
  state.pendingPreferredMode = modeLabel && modeLabel !== "normal" ? modeLabel : null;
  state.socket.send(JSON.stringify({ kind: "session-spawn", workspace }));
  // The relay's spawn acknowledgement can race the catalog upsert: the
  // `session-spawned` handler then finds no row and keeps waiting, and the
  // catalog path could clear its pending flag without a confirmed selection.
  // Watch the catalog briefly and select the newest session this device added,
  // so Start task lands in the new session instead of staying on the old one.
  const before = new Set((state.activeSessions || []).map((session) => session.id));
  const deviceId = String(state.activeSessionId || "").split(":")[0];
  let attempts = 0;
  const watcher = window.setInterval(() => {
    attempts += 1;
    const added = (state.activeSessions || []).filter((session) =>
      !before.has(session.id) &&
      (!deviceId || String(session.id).startsWith(`${deviceId}:`)) &&
      session.online !== false);
    const target = added.slice(-1)[0];
    if (target) {
      window.clearInterval(watcher);
      if (target.id !== state.activeSessionId) {
        state.pendingNewSession = false;
        state.pendingSpawnedLocalId = null;
        prepareSessionSelection(target.id);
      }
      return;
    }
    if (attempts >= 10) window.clearInterval(watcher);
  }, 800);
  window.setTimeout(() => {
    if (!state.pendingNewSession) return;
    state.pendingNewSession = false;
    state.pendingSpawnedLocalId = null;
    state.pendingPreferredModel = null;
    state.pendingPreferredMode = null;
  }, 12_000);
  showToast(`Starting a new session in ${workspace}…`);
  return true;
}

export function prepareParentSessionNew() {
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Not connected to Pi.", "error");
    return false;
  }

  clearSnapshotView();
  setFollowLatest(true);
  renderHeader();
  renderMessages({ forceScroll: true });
  showToast("Starting new parent session…");
  state.socket.send(JSON.stringify({ kind: "session-parent-new" }));
  return true;
}

export function prepareSessionSpawn() {
  if (state.socket?.readyState !== WebSocket.OPEN) {
    showToast("Not connected to Pi.", "error");
    return false;
  }

  clearSnapshotView();
  setFollowLatest(true);
  renderHeader();
  renderMessages({ forceScroll: true });
  showToast("Opening new parallel session…");
  state.socket.send(JSON.stringify({ kind: "session-spawn" }));
  return true;
}
