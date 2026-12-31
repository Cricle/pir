import { contentToRawText, contentToText, friendlyProviderError } from "./formatters.js";
import {
  carryThinkingExpansionTo,
  clearSnapshotView,
  clearTransientState,
  handleAssistantEvent,
  prependEarlierMessages,
  renderMessages,
  renderWidgets,
  setHistoryWindow,
  transformMessage,
  upsertLiveTool,
} from "./messages.js";
import { closeSheet, clearReviewRequest, openSheet } from "./sheet-navigation.js";
import { renderSidebar, scheduleDeviceRefresh } from "./shell.js";
import { renderSheet } from "./sheets-view.js";
import { collectReviewItems } from "./review.js";
import { clearFullTranscript, completeFullTranscript, failFullTranscript } from "./full-transcript.js";
import { state } from "./state.js";
import { clearSessionCursor, hasPendingModeRequest, isInternalModeJson, readSessionCursor, refreshAll, refreshQuota, requestModeApprovals, requestModels, requestModes, sendRpc, takePendingModeRequest, trackPendingModeRequest, writeSessionCursor } from "./transport.js";
import {
  autoResizeTextarea,
  clearUiModal,
  openTokenModal,
  openUiModalForRequest,
  renderHeader,
  resetToken,
  scrollMessagesToBottom,
  setLoginBusy,
  setLoginError,
  showBanner,
  showToast,
} from "./ui.js";
import { renderCommandSuggestions } from "./autocomplete-controller.js";
import { renderAutocompleteItems } from "./autocomplete.js";
import { loadOfflineQueue, prepareSessionSelection, restoreDraftForSession, sessionSelectFrame } from "./commands.js";
import { notify } from "./notifications.js";
import { closeModelPicker, renderModelPicker } from "./picker.js";
import { closeSessionSwitcher, renderSessionSwitcher } from "./session-switcher.js";

let shellRenderTimer = 0;

/**
 * The supervisor logs provider retries to stderr (`HTTP 429 … retrying the
 * turn after a retryable provider error`). That turn already surfaces a
 * structured message-alert with human wording and a Retry button, so the raw
 * log line must not be echoed into the banner on top of it.
 */
const PROVIDER_RETRY_STDERR = /HTTP\s+429|concurrent_requests|rate.?limit|retrying the turn after a retryable provider error/i;

/**
 * Native slash commands sometimes return compact JSON (e.g. `/mode normal` →
 * `{"mode":"normal","approvals":[]}`). Do not dump that into a one-line toast;
 * show the mode as a sentence and pretty-print anything larger on the
 * command-result page. `--json` output is left verbatim by design.
 */
function commandDisplayText(text) {
  const raw = String(text || "").trim();
  if (!raw.startsWith("{") || /--json\b/.test(state.lastSlashCommand || "")) return raw;
  try {
    const value = JSON.parse(raw);
    if (value && typeof value === "object" && !Array.isArray(value)) {
      if (typeof value.mode === "string") return `Mode: ${value.mode}`;
      return JSON.stringify(value, null, 2);
    }
  } catch {
    // Not JSON after all: keep the original text.
  }
  return raw;
}

/** Stop the Tree page's request deadline once an answer (or error) lands. */
function clearTreeRequest() {
  if (!state.treeRequestTimer) return;
  clearTimeout(state.treeRequestTimer);
  state.treeRequestTimer = null;
}

/** Cancel a queued plan-execution follow-up (denied or failed decision). */
function clearPlanExecuteFollowUp() {
  if (!state.planExecuteTimer) return;
  clearTimeout(state.planExecuteTimer);
  state.planExecuteTimer = 0;
}

/**
 * The TUI starts a released plan's execution contract; the phone has to inject
 * the follow-up itself. Only call this after the agent CONFIRMED `/plan
 * approve` - sending it on a failed/expired/denied decision would instruct the
 * model to execute a plan nobody approved.
 */
function schedulePlanExecuteFollowUp() {
  clearPlanExecuteFollowUp();
  // The RPC targets whatever session is active when the timer fires. Capture
  // the session the approval belongs to; a switch inside the 1.5 s window must
  // never inject the execution prompt into another session's transcript.
  const sessionId = state.activeSessionId || "";
  state.planExecuteTimer = window.setTimeout(() => {
    state.planExecuteTimer = 0;
    if ((state.activeSessionId || "") !== sessionId) {
      showToast("Plan approved, but you switched sessions. Reopen that session and continue the plan there.", "error");
      return;
    }
    const sentFollowUp = sendRpc({
      type: "prompt",
      message: "The plan was approved. Execute it now under the plan contract, tick the steps as you complete them, and run the acceptance commands.",
    });
    if (!sentFollowUp) {
      showToast("Plan approved, but the execution follow-up could not be sent.", "error");
    }
  }, 1500);
}

/** Coalesce shell deltas into one page repaint and keep the tail visible. */
function scheduleShellRender() {
  if (shellRenderTimer) return;
  shellRenderTimer = setTimeout(() => {
    shellRenderTimer = 0;
    if (state.sheetMode !== "shell") return;
    renderSheet();
    const pre = document.querySelector("#shell-live-output");
    if (pre) pre.scrollTop = pre.scrollHeight;
  }, 60);
}

/**
 * A command will never answer (agent offline, session gone, relay timeout).
 * Clear the page latches that would otherwise spin forever; the matching
 * server/error carries the code and the original request id.
 */
function clearCommandLoaders(message = "The agent did not answer.") {
  state.modelsLoading = false;
  state.sessionsLoading = false;
  state.browseLoading = false;
  state.filesLoading = false;
  state.modesLoading = false;
  state.pendingModeRequests.length = 0;
  state.pendingModeRequest = null;
  if (state.treeLoading) {
    clearTreeRequest();
    state.treeLoading = false;
    state.treeError = message;
  }
  renderSheet();
  renderHeader();
}

export function handleAuthFailure() {
  resetToken({ clearInput: true });
  state.socket = null;
  // Stop the reconnect loop until the login view supplies a new token,
  // otherwise a rejected credential keeps retrying behind the modal.
  state.manuallyClosed = true;
  setLoginBusy(false);
  setLoginError("Access token required or no longer valid. Enter the current /phone-start token.");
  renderHeader();
  openTokenModal();
}

function activeLocalSessionId() {
  return state.activeSessionId ? String(state.activeSessionId).split(":").pop() : null;
}

/** Catalog row for the session worker (`parent-session` or `active-session-N`). */
function sessionForWorker(workerId) {
  if (!workerId) return null;
  const sessions = state.activeSessions || [];
  if (workerId === "parent-session") {
    const deviceId = String(state.activeSessionId || "").split(":")[0];
    return sessions.find((session) => session.kind === "parent" && (!deviceId || String(session.id).startsWith(`${deviceId}:`)))
      || sessions.find((session) => session.kind === "parent")
      || null;
  }
  return sessions.find((session) => session.localId === workerId) || null;
}

function sessionIdForWorker(workerId) {
  const session = sessionForWorker(workerId);
  if (session) return session.id;
  if (workerId === "parent-session") return null;
  const deviceId = String(state.activeSessionId || "").split(":")[0];
  return deviceId && workerId ? `${deviceId}:${workerId}` : null;
}

/**
 * Track the relay's `(epoch, seq)` replay cursor for the active session.
 * Returns true for a duplicate/old frame, which the caller must not render a
 * second time (replay + the resync snapshot intentionally overlap).
 */
function noteSessionFrame(event) {
  if (!Number.isFinite(event?.seq) || !Number.isFinite(event?.epoch)) return false;
  const sessionId = event.sessionWorkerId
    ? sessionIdForWorker(event.sessionWorkerId)
    : state.activeSessionId;
  if (!sessionId || sessionId !== state.activeSessionId) return false;
  const previous = readSessionCursor(sessionId);
  if (previous && previous.epoch === event.epoch && event.seq <= previous.seq) {
    return true;
  }
  writeSessionCursor(sessionId, event.epoch, event.seq);
  return false;
}

function removeUiRequest(id) {
  if (!id) return;
  state.uiRequests = (state.uiRequests || []).filter((item) => item.id !== id);
}

/**
 * Look up a dialog request by id: first among live events, then among catalog
 * rows whose `pendingUiRequest` summary survived a reload/reconnect.
 */
function uiRequestEntry(id) {
  if (!id) return null;
  const live = (state.uiRequests || []).find((item) => item.id === id);
  if (live) return live;
  for (const session of state.activeSessions || []) {
    if (session.pendingUiRequest?.id === id) {
      return {
        id,
        workerId: session.localId || "parent-session",
        method: session.pendingUiRequest.method || "confirm",
        session,
      };
    }
  }
  return null;
}

/**
 * Normalize a `select` option list to `[{value, label}]`: the wire may carry
 * plain strings (upstream parity) or `{value, label}` objects (a native
 * `UiService::select`, e.g. the foreman approval picker, whose answer is an
 * opaque value like `approve:p3`, not the display label).
 */
export function normalizeUiOptions(options) {
  if (!Array.isArray(options)) return [];
  return options.map((option) => {
    if (option && typeof option === "object") {
      const value = option.value ?? option.label ?? "";
      const text = option.label ?? option.value ?? "";
      return { value: String(value), label: String(text) };
    }
    const text = String(option);
    return { value: text, label: text };
  });
}

/** Record a live dialog so the Approvals inbox can list and answer it. */
function recordUiRequest(request, workerId) {
  if (!request?.id) return null;
  if (!["select", "confirm", "input", "editor"].includes(request.method)) return null;
  const entry = {
    id: request.id,
    workerId: workerId || "parent-session",
    method: request.method,
    title: request.title || "",
    message: request.message || "",
    options: normalizeUiOptions(request.options),
    placeholder: request.placeholder || "",
    receivedAt: Date.now(),
  };
  state.uiRequests = [
    ...(state.uiRequests || []).filter((item) => item.id !== entry.id),
    entry,
  ].slice(-30);
  const targetSessionId = sessionIdForWorker(entry.workerId);
  const viewingTarget = !targetSessionId || targetSessionId === state.activeSessionId;
  if (document.visibilityState === "hidden" || !viewingTarget) {
    void notify(
      "Approval needed",
      `${entry.title || entry.message || `${entry.method} request`} · ${sessionForWorker(entry.workerId)?.label || "Pi"}`,
      { tag: `pi-ui-${entry.id}`, sessionId: targetSessionId },
    );
  }
  renderSheet();
  return entry;
}

function sendUiResponse(payload, entry = uiRequestEntry(payload.id)) {
  removeUiRequest(payload.id);
  clearUiModal();
  renderSheet();
  if (!entry) {
    sendRpc({ type: "extension_ui_response", ...payload });
    return;
  }
  const localId = activeLocalSessionId();
  const sameSession = entry.workerId === localId
    || (entry.workerId === "parent-session" && (localId === "parent-session" || !localId));
  if (sameSession) {
    sendRpc({ type: "extension_ui_response", ...payload });
    return;
  }
  // The agent routes a dialog answer to the session selected on this client,
  // so a request from another (parallel) session needs a select first.
  const targetSessionId = sessionIdForWorker(entry.workerId);
  if (targetSessionId && targetSessionId !== state.activeSessionId) {
    state.pendingUiAnswer = { workerId: entry.workerId, payload };
    prepareSessionSelection(targetSessionId);
    window.setTimeout(() => flushPendingUiAnswer(entry.workerId), 1_500);
    return;
  }
  sendRpc({ type: "extension_ui_response", ...payload });
}

/**
 * Answer a pendant request from the Approvals inbox. `response` is the
 * method-specific body (`confirmed`, `value`, `cancelled`, ...).
 */
export function answerUiRequest(requestId, response) {
  if (!requestId) return false;
  const entry = uiRequestEntry(requestId);
  if (!entry) return false;
  sendUiResponse({ id: requestId, ...response }, entry);
  return true;
}

function flushPendingUiAnswer(workerId) {
  const pending = state.pendingUiAnswer;
  if (!pending) return;
  if (workerId && pending.workerId && workerId !== pending.workerId) return;
  state.pendingUiAnswer = null;
  sendRpc({ type: "extension_ui_response", ...pending.payload });
  showToast("Answer sent.");
}

function handleExtensionUiRequest(request, workerId) {
  if (request.method === "notify") {
    const message = String(request.message || "");
    // Mode transitions also arrive as plugin notices ("Normal mode restored.",
    // "Foreman mode enabled…") without a slash-command result. Those are the
    // most reliable signal for the topbar when `/mode …` is typed.
    const modeNote = /^Normal mode restored/i.test(message)
      ? "normal"
      : /^Plan mode enabled/i.test(message)
        ? "plan"
        : /^Foreman mode enabled/i.test(message)
          ? "foreman"
          : null;
    if (modeNote && state.currentMode !== modeNote) {
      state.currentMode = modeNote;
      state.modeStatus = { ...(state.modeStatus || {}), mode: modeNote };
      state.modeUpdatedAt = Date.now();
      renderHeader();
    }
    showToast(message || "Notification");
    return;
  }

  if (request.method === "setStatus") {
    state.footerStatus = request.text ?? request.statusText ?? "";
    renderWidgets();
    return;
  }

  if (request.method === "setWidget") {
    const key = request.widgetKey || request.key || "widget";
    const content = request.content ?? request.widgetLines;
    const lines = Array.isArray(content)
      ? content.map((line) => typeof line === "string" ? line : JSON.stringify(line))
      : content == null
        ? []
        : [typeof content === "string" ? content : JSON.stringify(content)];
    if (lines.length) state.widgets.set(key, lines);
    else state.widgets.delete(key);
    renderWidgets();
    return;
  }

  if (request.method === "setTitle") {
    document.title = request.title || "Pi Phone";
    return;
  }

  if (request.method === "setWorkingMessage") {
    state.workingMessage = request.message || "";
    renderMessages();
    return;
  }

  if (request.method === "setWorkingVisible") {
    state.workingVisible = request.visible !== false;
    renderMessages();
    return;
  }

  if (request.method === "setWorkingIndicator") {
    state.workingFrames = request.options?.frames || null;
    renderMessages();
    return;
  }

  if (request.method === "setHiddenThinkingLabel") {
    state.hiddenThinkingLabel = request.label || "";
    renderMessages();
    return;
  }

  if (request.method === "setTheme") {
    document.documentElement.dataset.piTheme = request.theme || "";
    return;
  }

  if (request.method === "setFooter" || request.method === "setHeader") {
    // The compact web shell has no separate TUI footer/header slot; keep the
    // capability acknowledged without inventing chrome.
    return;
  }

  if (request.method === "setEditorText" || request.method === "set_editor_text") {
    const promptInput = document.querySelector("#prompt-input");
    if (promptInput) promptInput.value = request.text || "";
    autoResizeTextarea();
    renderCommandSuggestions();
    return;
  }

  if (!["select", "confirm", "input", "editor"].includes(request.method)) {
    showToast(`Unsupported UI request: ${request.method || "unknown"}`);
    return;
  }

  recordUiRequest(request, workerId);
  openUiModalForRequest(request, sendUiResponse);
}

/**
 * Parse the `/mode --json` payload the mode plugin returns. Anything else
 * (usage text, an error string, a switch notice) is not a catalogue.
 */
function parseModeInfo(text) {
  if (typeof text !== "string" || !text.trim().startsWith("{")) return null;
  try {
    const info = JSON.parse(text);
    if (!info || typeof info !== "object" || !Array.isArray(info.labels)) return null;
    const definitions = Array.isArray(info.definitions) ? info.definitions : [];
    const byLabel = new Map(
      definitions
        .filter((definition) => definition && typeof definition.label === "string")
        .map((definition) => [definition.label, definition]),
    );
    const modes = info.labels
      .filter((label) => typeof label === "string" && label.trim())
      .map((label) => {
        const definition = byLabel.get(label);
        return {
          label,
          readOnly: Boolean(definition?.readOnly),
          acceptsPlans: Boolean(definition?.acceptsPlans),
          initialPhase: typeof definition?.initialPhase === "string" ? definition.initialPhase : "",
        };
      });
    return {
      mode: typeof info.mode === "string" ? info.mode : "",
      modes,
    };
  } catch {
    return null;
  }
}

function parseApprovalInfo(text) {
  if (typeof text !== "string" || !text.trim().startsWith("{")) return null;
  try {
    const info = JSON.parse(text);
    if (!info || typeof info !== "object" || !Array.isArray(info.approvals)) return null;
    return {
      approvals: info.approvals.filter(
        (approval) => approval && typeof approval === "object" && typeof approval.id === "string",
      ),
    };
  } catch {
    return null;
  }
}

function isSlashCommandPayload(payload) {
  return payload.command === "slash_command" || payload.command === "slash-command";
}

/**
 * Queue kind that a failed slash-command reply may consume, derived from the
 * command that was last sent. Anything else (a typed `/todos`, an unknown
 * command, a bare `/mode`) owns no queue entry and must not eat one.
 */
function expectedFailureKind(lastSlashCommand) {
  const raw = String(lastSlashCommand || "").trim();
  if (/^\/(plan|approvals)\s+(approve|deny)\b/i.test(raw)) return "approval-decision";
  if (/^\/mode\s+--json\b/i.test(raw)) return "info";
  if (/^\/approvals\s+--json\b/i.test(raw)) return "approvals";
  if (/^\/mode\b/i.test(raw)) return "switch";
  return "";
}

function handleRpcPayload(payload, workerId = null) {
  if (payload && payload.type != null && typeof payload.type !== "string") return;
  if (!payload) return;
  // A late response/event for a session the user has already left must not
  // paint into the newly selected session (the relay routes it back by its
  // original pending id even after the client switched subscriptions). Dialog
  // requests are exempt: the approvals inbox is deliberately cross-session.
  if (
    payload.type !== "extension_ui_request" &&
    workerId &&
    state.activeSessionId
  ) {
    const target = sessionIdForWorker(workerId);
    if (target && target !== state.activeSessionId) return;
  }

  if (payload.type === "response") {
    if (!payload.success) {
      if (payload.command === "phone_delete_saved_session") {
        state.sessionDeleteBusy = false;
        state.sessionDeleteTarget = null;
        state.pendingSessionDeletePath = null;
        renderSheet();
        showToast(payload.error || "Could not delete the session.", "error");
        return;
      }
      if (payload.command === "get_messages" && state.fullTranscriptLoading) {
        failFullTranscript(payload.error || "Could not load the transcript.");
        renderSheet();
        return;
      }
      if (payload.command === "get_messages" && state.sheetMode === "review") {
        clearReviewRequest();
        state.reviewLoading = false;
        state.reviewError = payload.error || "Could not load the transcript.";
        renderSheet();
        return;
      }
      if (payload.command === "background_calls") {
        state.backgroundLoading = false;
        state.backgroundError = payload.error || "Could not load background calls.";
        renderSheet();
        return;
      }
      if (payload.command === "path_suggestions") {
        renderAutocompleteItems([]);
        return;
      }
      if (isSlashCommandPayload(payload)) {
        const request = takePendingModeRequest("", {
          failed: true,
          expectKind: expectedFailureKind(state.lastSlashCommand),
        });
        if (request) {
          if (request.kind === "info") {
            state.modesLoading = false;
            state.modesError = payload.error || "Could not load modes from the device.";
            renderSheet();
            return;
          }
          if (request.kind === "switch") {
            if (!request.silent || payload.error) {
              showToast(payload.error ? friendlyProviderError(payload.error) : "Could not change mode.", "error");
            }
            return;
          }
          if (request.kind === "approvals") {
            state.modeApprovalsLoading = false;
            state.modeApprovals = [];
            state.modeApprovalsError = payload.error || "Could not load mode approvals.";
            renderSheet();
            return;
          }
          if (request.kind === "approval-decision") {
            // A failed/rejected decision must never let a still-pending
            // "plan approved, execute it" follow-up reach the model.
            clearPlanExecuteFollowUp();
            showToast(payload.error ? friendlyProviderError(payload.error) : "Could not record the approval decision.", "error");
            renderSheet();
            return;
          }
        }
      }
      if (payload.command === "get_available_models") {
        state.modelsLoading = false;
        state.modelsError = payload.error === "no-session"
          ? null
          : (payload.error || "Could not load models from the agent.");
        renderSheet();
        renderModelPicker();
        return;
      }
      if (payload.command === "phone_browse_dirs") {
        state.browseLoading = false;
        state.browseResult = {
          ...(state.browseResult || {}),
          error: payload.error || "Could not read this folder.",
        };
        renderSheet();
        return;
      }
      if (payload.command === "phone_list_sessions") {
        // Child sessions used to be spawned without `builtin:phone`, making
        // this RPC unknown there. The agent now forwards the plugin and its
        // /phone-start is refused in child mode; an old binary still answers
        // Unknown command, so explain it instead of retrying a channel that
        // the relay routes to the same child.
        state.sessionsLoading = false;
        state.sessionsError = /unknown command/i.test(payload.error || "")
          ? "Saved sessions need the updated agent (restart the phone host)."
          : (payload.error ? friendlyProviderError(payload.error) : "");
        renderSessionSwitcher();
        renderSheet();
      }
      if (payload.command === "phone_get_tree") {
        clearTreeRequest();
        state.treeLoading = false;
        state.treeError = payload.error || "Could not load the session tree.";
        renderSheet();
      }
      if (
        payload.command === "set_model" ||
        payload.command === "cycle_model" ||
        payload.command === "set_thinking_level" ||
        payload.command === "cycle_thinking_level"
      ) {
        // The optimistic patch in the picker is the only thing showing the new
        // value; ask the session for its real state so the chip/checkmark do
        // not keep a rejected model or level.
        if (payload.command.startsWith("set_thinking") || payload.command.startsWith("cycle_thinking")) {
          state.pendingThinkingLevel = null;
        }
        refreshAll();
        renderModelPicker();
      }
      showToast(payload.error ? friendlyProviderError(payload.error) : `Command failed: ${payload.command}`, "error");
      return;
    }

    if (payload.command === "get_state") {
      state.snapshotState = payload.data || state.snapshotState;
      renderHeader();
      void refreshQuota();
      return;
    }

    if (payload.command === "get_messages") {
      const rawMessages = payload.data?.messages;
      if (state.sheetMode === "review" && state.reviewLoading) {
        clearReviewRequest();
        state.reviewLoading = false;
        state.reviewError = null;
        state.review = collectReviewItems(Array.isArray(rawMessages) ? rawMessages : []);
        renderSheet();
        return;
      }
      if (state.fullTranscriptLoading) {
        completeFullTranscript(rawMessages);
        renderSheet();
        return;
      }
      state.messages = (Array.isArray(rawMessages) ? rawMessages : []).flatMap(transformMessage);
      clearTransientState();
      renderMessages();
      return;
    }

    if (payload.command === "get_commands") {
      const commands = payload.data?.commands;
      state.commands = Array.isArray(commands) ? commands : [];
      renderCommandSuggestions();
      // Opening the mode sections before the catalogue arrived would have made
      // requestModes() decline; once the catalogue is here it can ask.
      if (
        (state.sheetMode === "new-session" || state.sheetMode === "mode") &&
        !state.modes.length &&
        !state.modesLoading &&
        !state.modesError
      ) {
        requestModes();
      }
      // The same catalogue race hits the Approvals page: opening it right
      // after a session switch ran the initial `/approvals --json` against the
      // previous session's command list, when this session's `/approvals` was
      // not known yet (the request then declined silently). Now that the real
      // catalogue is here, ask for the queue.
      if (
        state.sheetMode === "approvals" &&
        !state.modeApprovalsLoading &&
        !(state.modeApprovals || []).length &&
        !hasPendingModeRequest("approvals") &&
        state.commands.some((command) => command.name === "approvals")
      ) {
        requestModeApprovals();
      }
      renderSheet();
      return;
    }

    if (payload.command === "path_suggestions") {
      const context = state.autocompleteContext;
      if (!context || context.type !== "path") return;
      if (Number(payload.data?.requestId) !== state.autocompleteRemoteRequestId) return;
      if (payload.data?.mode !== context.mode) return;
      if ((payload.data?.query || "") !== context.query) return;

      const suggestions = Array.isArray(payload.data?.suggestions) ? payload.data.suggestions : [];
      renderAutocompleteItems(suggestions.map((suggestion) => ({
        kind: "path",
        label: context.mode === "mention" ? `@${suggestion.value}` : suggestion.value,
        badge: suggestion.kind === "previous" ? "recent" : suggestion.isDirectory ? "dir" : "file",
        description: suggestion.description || suggestion.value,
        value: suggestion.value,
        isDirectory: Boolean(suggestion.isDirectory),
        title: suggestion.description || suggestion.value,
      })));
      return;
    }

    if (payload.command === "get_available_models") {
      state.modelsLoading = false;
      state.modelsError = null;
      const responseModels = payload.data?.models;
      const models = Array.isArray(responseModels) ? responseModels : [];
      state.models = models;
      state.modelsFetchedAt = Date.now();
      // Preselect the session's current model on the New session page so the
      // picker shows a check mark instead of an unselected list.
      if (!state.preferredModel) {
        const current = state.snapshotState?.model;
        const match = current?.provider && current?.id
          ? models.find((model) => model.provider === current.provider && model.id === current.id)
          : null;
        if (match) {
          state.preferredModel = { provider: match.provider, id: match.id, name: match.name || match.id };
        }
      }
      renderSheet();
      renderModelPicker();
      return;
    }

    if (payload.command === "phone_browse_dirs") {
      state.browseLoading = false;
      state.browseResult = payload.data || null;
      renderSheet();
      return;
    }

    if (payload.command === "get_session_stats") {
      state.stats = payload.data || null;
      renderSheet();
      return;
    }

    if (payload.command === "phone_list_sessions") {
      const sessions = payload.data?.sessions;
      state.sessions = Array.isArray(sessions) ? sessions : [];
      state.subagentCount = Number(payload.data?.subagentCount || 0);
      state.sessionsLoading = false;
      state.sessionsError = "";
      renderSheet();
      renderSessionSwitcher();
      return;
    }

    if (payload.command === "phone_delete_saved_session") {
      const target = state.sessionDeleteTarget;
      state.sessionDeleteBusy = false;
      state.sessionDeleteTarget = null;
      state.pendingSessionDeletePath = null;
      if (target) {
        state.sessions = (state.sessions || []).filter((session) => session.path !== target);
      }
      showToast(payload.data?.method === "trash" ? "Session moved to trash." : "Session deleted.");
      renderSheet();
      return;
    }

    if (payload.command === "phone_get_tree") {
      clearTreeRequest();
      state.tree = payload.data || null;
      state.treeLoading = false;
      state.treeError = null;
      renderSheet();
      return;
    }

    if (payload.command === "new_session") {
      clearTransientState();
      refreshAll();
      showToast("Started a new Pi session.");
      return;
    }

    if (payload.command === "compact") {
      showToast("Compaction triggered.");
      refreshAll();
      return;
    }

    if (payload.command === "phone_list_dir") {
      state.filesLoading = false;
      if (payload.data?.error) {
        state.filesError = payload.data.error;
        state.filesListing = null;
      } else {
        state.filesError = null;
        state.filesListing = payload.data || null;
        if (payload.data?.path) state.filesPath = payload.data.path;
      }
      renderSheet();
      return;
    }

    if (payload.command === "phone_read_file") {
      if (payload.data?.error) {
        state.filesError = payload.data.error;
        state.filesRead = null;
        showToast(payload.data.error, "error");
      } else {
        state.filesError = null;
        state.filesRead = payload.data || null;
      }
      renderSheet();
      return;
    }

    if (payload.command === "bash") {
      state.shellRunning = false;
      state.shellResult = payload.data || null;
      if (payload.data?.exitCode && payload.data.exitCode !== 0) {
        showToast(`Shell command exited ${payload.data.exitCode}.`, "error");
      }
      renderSheet();
      return;
    }

    if (payload.command === "abort_bash") {
      state.shellRunning = false;
      renderSheet();
      return;
    }

    if (payload.command === "cycle_model" || payload.command === "set_model") {
      refreshAll();
      renderSheet();
      renderModelPicker();
      return;
    }

    if (payload.command === "set_steering_mode" || payload.command === "set_follow_up_mode") {
      const mode = payload.data?.mode;
      if (typeof mode === "string") {
        state.snapshotState = {
          ...(state.snapshotState || {}),
          [payload.command === "set_steering_mode" ? "steeringMode" : "followUpMode"]: mode,
        };
      }
      renderSheet();
      return;
    }

    if (payload.command === "abort_retry") {
      state.retrying = false;
      showToast("Retry cancelled.");
      renderSheet();
      return;
    }

    if (payload.command === "background_calls") {
      state.backgroundLoading = false;
      state.backgroundError = null;
      state.backgroundCalls = Array.isArray(payload.data) ? payload.data : [];
      renderSheet();
      return;
    }

    if (payload.command === "abort_background" || payload.command === "abort_all_background") {
      state.backgroundLoading = true;
      sendRpc({ type: "background_calls" });
      renderSheet();
      return;
    }

    if (payload.command === "cycle_thinking_level" || payload.command === "set_thinking_level") {
      // The agent clamps levels the model cannot use (a non-reasoning model
      // always answers `off`). Apply what it actually set and say so instead
      // of leaving the optimistic chip selected until the next snapshot.
      const applied = payload.data?.level;
      if (typeof applied === "string" && applied) {
        state.snapshotState = { ...(state.snapshotState || {}), thinkingLevel: applied };
        state.status = { ...(state.status || {}), thinkingLevel: applied };
        if (
          payload.command === "set_thinking_level" &&
          state.pendingThinkingLevel &&
          state.pendingThinkingLevel !== applied
        ) {
          showToast(
            `This model does not support the "${state.pendingThinkingLevel}" thinking level; staying at "${applied}".`,
            "error",
          );
        }
      }
      state.pendingThinkingLevel = null;
      renderHeader();
      refreshAll();
      renderSheet();
      renderModelPicker();
      return;
    }

    if (payload.command === "set_auto_compaction" || payload.command === "set_auto_retry") {
      const enabled = payload.data?.enabled !== false;
      if (payload.command === "set_auto_retry") {
        state.autoRetryEnabled = enabled;
        state.snapshotState = { ...(state.snapshotState || {}), autoRetryEnabled: enabled };
      } else {
        state.snapshotState = { ...(state.snapshotState || {}), autoCompactionEnabled: enabled };
      }
      refreshAll();
      renderSheet();
      return;
    }

    if (isSlashCommandPayload(payload)) {
      const text = typeof payload.data?.text === "string" ? payload.data.text : "";
      const request = takePendingModeRequest(text);
      if (request) {
        if (request.kind === "info") {
          const info = parseModeInfo(text);
          state.modesLoading = false;
          if (info) {
            state.modes = info.modes;
            state.currentMode = info.mode;
            state.modeUpdatedAt = Date.now();
            state.modesError = null;
            if (state.newSessionMode && !info.modes.some((mode) => mode.label === state.newSessionMode)) {
              state.newSessionMode = "";
            }
          } else {
            state.modesError = "The mode plugin did not return a mode list.";
          }
          // The topbar mode/phase chip reads currentMode; without this a
          // `/mode normal` typed in the composer left it on the old lane until
          // some unrelated status frame happened to repaint the header.
          renderHeader();
          renderSheet();
          return;
        }
        if (request.kind === "switch") {
          if (request.label) state.currentMode = request.label;
          if (!request.silent) showToast(text || `Mode set to ${request.label}.`);
          renderHeader();
          renderSheet();
          requestModes();
          refreshAll({ forceQuota: true });
          return;
        }
        if (request.kind === "approvals") {
          state.modeApprovalsLoading = false;
          const info = parseApprovalInfo(text);
          if (info) {
            const previous = state.activeSessionId
              ? state.modeApprovalsBySession.get(state.activeSessionId) || []
              : [];
            state.modeApprovals = info.approvals;
            state.modeApprovalsError = null;
            if (state.activeSessionId) {
              state.modeApprovalsBySession.set(state.activeSessionId, info.approvals);
              if (info.approvals.length > previous.length) {
                const session = (state.activeSessions || []).find((row) => row.id === state.activeSessionId);
                const label = session?.label || session?.localId || "Session";
                void notify("Approval needed", `${label}: ${info.approvals.length} plan/worker approval${info.approvals.length === 1 ? "" : "s"} waiting`, {
                  tag: `pi-mode-approval-${state.activeSessionId}`,
                  sessionId: state.activeSessionId,
                });
              }
            }
            renderHeader();
            renderSidebar();
          } else {
            state.modeApprovalsError = "The mode plugin did not return an approval list.";
          }
          renderSheet();
          return;
        }
        if (request.kind === "approval-decision") {
          showToast(request.approved ? "Approval granted." : "Approval denied.");
          // An approved plan releases plan mode for normal immediately. The
          // `/mode --json` refresh below can race the switch and report the
          // pre-approval mode, which left the topbar on PLAN while the plan
          // was already executing; set the known outcome first.
          if (request.approved && request.plan) {
            state.currentMode = "normal";
            state.modeStatus = { ...(state.modeStatus || {}), mode: "normal", mode_phase: "" };
            state.modeUpdatedAt = Date.now();
            // Confirmed `/plan approve`: only this branch may ask the model to
            // start executing. The decision failed/expired paths never call it.
            schedulePlanExecuteFollowUp();
          } else {
            clearPlanExecuteFollowUp();
          }
          renderHeader();
          renderSheet();
          requestModeApprovals();
          requestModes();
          refreshAll({ forceQuota: true });
          return;
        }
      }
      // A `--json` refresh whose queue entry was lost (late reply after a
      // session switch, or a request pruned by the TTL) is still OUR internal
      // payload. Consume it quietly: it must never render the command-result
      // sheet or schedule another pair of refreshes.
      if (isInternalModeJson(text)) {
        const modeInfo = parseModeInfo(text);
        const approvalInfo = modeInfo ? null : parseApprovalInfo(text);
        if (modeInfo) {
          state.modes = modeInfo.modes;
          state.currentMode = modeInfo.mode;
          state.modeUpdatedAt = Date.now();
          state.modesLoading = false;
          state.modesError = null;
          renderHeader();
          renderSheet();
          return;
        }
        if (approvalInfo) {
          state.modeApprovals = approvalInfo.approvals;
          state.modeApprovalsLoading = false;
          state.modeApprovalsError = null;
          if (state.activeSessionId) {
            state.modeApprovalsBySession.set(state.activeSessionId, approvalInfo.approvals);
          }
          renderHeader();
          renderSidebar();
          renderSheet();
        }
        return;
      }
      const slashText = commandDisplayText(payload.data?.text || "");
      if (slashText) {
        // A `/mode …` typed in the composer runs as a remote slash command, so
        // it never goes through the pendingModeRequest branch. Parse its reply
        // ("Mode: normal", "Already in plan mode.") and repaint the topbar now;
        // the `/mode --json` refresh below can be declined or race the switch.
        if (/^\/mode\b/i.test(state.lastSlashCommand || "")) {
          const modeMatch = slashText.match(/^Mode:\s*([A-Za-z][\w-]*)/i)
            || slashText.match(/Already in\s+([A-Za-z][\w-]*)\s+mode/i)
            || slashText.match(/MODE CHANGED to\s+([A-Za-z][\w-]*)/i);
          if (modeMatch) {
            state.currentMode = modeMatch[1].toLowerCase();
            state.modeStatus = { ...(state.modeStatus || {}), mode: state.currentMode };
            state.modeUpdatedAt = Date.now();
            renderHeader();
          }
        }
        state.commandResult = { text: slashText, command: state.lastSlashCommand || payload.command || "slash command", at: Date.now() };
        if (slashText.length > 120 || slashText.includes("\n")) {
          openSheet("command-result");
        } else {
          showToast(slashText);
        }
        // Only mode-related native commands can change the mode or the
        // approval queue. Both refreshes now own separate queue entries, so
        // their replies are consumed above and can never re-enter this generic
        // branch (which used to spawn another pair of requests every round).
        if (/^\/(mode|plan|approvals)\b/i.test(state.lastSlashCommand || "")) {
          requestModes();
          requestModeApprovals();
        }
        renderHeader();
        return;
      }
      if (state.lastSlashCommand === "/todos") {
        showToast("No todos.");
      }
      if (payload.data?.source === "extension") {
        refreshAll({ forceQuota: true });
      }
      return;
    }

    if (payload.command === "reload") {
      clearTransientState();
      showToast("Reloaded extensions, skills, prompts, and themes.");
      refreshAll({ forceQuota: true });
      return;
    }

    if (payload.command === "set_model") {
      showToast("Model updated.");
      refreshAll();
      return;
    }

    if (payload.command === "set_thinking_level") {
      showToast("Thinking level updated.");
      refreshAll();
      return;
    }

    if (payload.command === "set_session_name") {
      // The host replies with no payload; the new name arrives in the snapshot
      // it publishes right after renaming, so refresh rather than echoing the
      // draft the user just typed.
      showToast("Session renamed.");
      refreshAll();
      return;
    }

    if (payload.command === "switch_session") {
      showToast("Session switched.");
      refreshAll();
      closeSheet();
      return;
    }

    if (payload.command === "fork") {
      showToast("Fork created.");
      refreshAll();
      closeSheet();
      return;
    }

    if (payload.command === "phone_open_branch_path") {
      showToast("Opened selected branch path as a new session.");
      refreshAll();
      closeSheet();
      return;
    }

    return;
  }

  if (payload.type?.startsWith("phone.custom.")) {
    const event = { type: payload.type, payload, receivedAt: Date.now() };
    state.customEvents.push(event);
    if (state.customEvents.length > 100) state.customEvents.shift();
    window.dispatchEvent(new CustomEvent("pi-phone-custom", { detail: event }));
    return;
  }

  if (payload.type === "agent_start") {
    state.status = { ...(state.status || {}), isStreaming: true };
    // Latch the working indicator for the WHOLE turn: snapshots that land
    // between tool calls carry no live items and used to blink it off while
    // the next call was still coming. It stays on until agent_end clears it.
    state.workingUntilSettled = true;
    renderHeader();
    renderMessages();
    return;
  }

  if (payload.type === "agent_end") {
    state.status = { ...(state.status || {}), isStreaming: false };
    // Turn fully settled (pi will not auto-continue): only now may the
    // spinner go away.
    state.workingUntilSettled = false;
    renderHeader();
    renderMessages();
    refreshAll({ forceQuota: true });
    return;
  }

  // Pool sessions settle with agent_settled instead of agent_end; same latch.
  if (payload.type === "agent_settled") {
    state.status = { ...(state.status || {}), isStreaming: false };
    state.workingUntilSettled = false;
    renderHeader();
    renderMessages();
    refreshAll({ forceQuota: true });
    return;
  }

  if (payload.type === "message_update") {
    // The server slims this envelope to role + timestamp: the deltas carry the
    // content, and the timestamp is all that is needed to key the live item
    // identically to the message it will become once committed.
    handleAssistantEvent(payload.assistantMessageEvent, payload.message);
    return;
  }

  if (payload.type === "message_end" && payload.message?.role === "assistant") {
    const transformed = transformMessage(payload.message, Date.now())[0];
    if (transformed) {
      // Keep the live item's id: `transformMessage` keys on the same timestamp,
      // and reusing it means the thinking section keeps its state here rather
      // than being treated as a brand new section.
      const previousId = state.liveAssistant?.id;
      carryThinkingExpansionTo(previousId, transformed.id);
      state.liveAssistant = { ...transformed, id: previousId || transformed.id, live: false };
      renderMessages();
    }
    return;
  }

  if (payload.type === "tool_execution_start") {
    upsertLiveTool(payload.toolCallId, {
      id: `tool-live-${payload.toolCallId}`,
      key: `tool-${payload.toolCallId}`,
      kind: "tool",
      toolCallId: payload.toolCallId,
      toolName: payload.toolName || "tool",
      args: payload.args || {},
      command: payload.args?.command || "",
      live: true,
      title: payload.toolName || "tool",
      text: JSON.stringify(payload.args || {}, null, 2),
      meta: "Running…",
      status: "running",
      rawContent: null,
    });
    return;
  }

  if (payload.type === "tool_execution_update") {
    upsertLiveTool(payload.toolCallId, {
      ...(state.liveTools.get(payload.toolCallId) || {}),
      id: `tool-live-${payload.toolCallId}`,
      key: `tool-${payload.toolCallId}`,
      kind: "tool",
      toolCallId: payload.toolCallId,
      toolName: payload.toolName || "tool",
      args: payload.args || state.liveTools.get(payload.toolCallId)?.args || {},
      command: payload.args?.command || state.liveTools.get(payload.toolCallId)?.command || "",
      live: true,
      title: payload.toolName || "tool",
      text: contentToText(payload.partialResult?.content) || JSON.stringify(payload.args || {}, null, 2),
      rawText: contentToRawText(payload.partialResult?.content) || JSON.stringify(payload.args || {}, null, 2),
      meta: "Running…",
      status: "running",
      details: payload.partialResult?.details,
      rawContent: payload.partialResult?.content || state.liveTools.get(payload.toolCallId)?.rawContent || null,
    });
    return;
  }

  if (payload.type === "tool_execution_end") {
    upsertLiveTool(payload.toolCallId, {
      ...(state.liveTools.get(payload.toolCallId) || {}),
      id: `tool-live-${payload.toolCallId}`,
      key: `tool-${payload.toolCallId}`,
      kind: "tool",
      toolCallId: payload.toolCallId,
      toolName: payload.toolName || "tool",
      args: payload.args || state.liveTools.get(payload.toolCallId)?.args || {},
      command: payload.args?.command || state.liveTools.get(payload.toolCallId)?.command || "",
      live: false,
      title: payload.toolName || "tool",
      text: contentToText(payload.result?.content),
      rawText: contentToRawText(payload.result?.content),
      meta: payload.isError ? "Failed" : "Done",
      status: payload.isError ? "error" : "done",
      // Measured server-side between tool_execution_start/end.
      durationMs: Number.isFinite(Number(payload.durationMs)) ? Number(payload.durationMs) : null,
      details: payload.result?.details,
      rawContent: payload.result?.content || state.liveTools.get(payload.toolCallId)?.rawContent || null,
    });
    return;
  }

  if (payload.type === "bash_execution_update") {
    // Streamed stdout/stderr of a phone-initiated `bash` command. The id is
    // the one the Shell page sent, so a stale command's late deltas cannot
    // leak into a newer run.
    if (!state.shellRunning) return;
    const id = typeof payload.id === "string" ? payload.id : "";
    if (id) {
      // The relay replaces the command id with its own forwarding id before
      // sending to the agent, so the event id is not the one the Shell page
      // sent. Adopt the first one and ignore only a different run's events.
      if (!state.shellEventId) state.shellEventId = id;
      else if (id !== state.shellEventId) return;
    }
    state.shellLiveOutput = `${state.shellLiveOutput || ""}${String(payload.delta || "")}`;
    scheduleShellRender();
    return;
  }

  if (payload.type === "background_tool_end") {
    // The detached call's real result arrived; drop the placeholder row and
    // repaint the Background page (or tell the user when they are elsewhere).
    const callId = typeof payload.callId === "string" ? payload.callId : "";
    const finished = (state.backgroundCalls || []).find((call) => call.callId === callId) || {};
    if (callId) {
      state.backgroundCalls = (state.backgroundCalls || []).filter((call) => call.callId !== callId);
      state.backgroundRecent = [{
        ...finished,
        callId,
        toolName: payload.toolName || finished.toolName || "tool",
        isError: Boolean(payload.isError || finished.isError),
        endedAt: Date.now(),
        result: payload.result || null,
      }, ...(state.backgroundRecent || [])].slice(0, 12);
    }
    if (state.sheetMode === "background") {
      renderSheet();
    } else {
      showToast(`${payload.toolName || "Background tool"} finished.`);
    }
    return;
  }

  if (payload.type === "extension_ui_request") {
    // A blocking approval must not be hidden behind (or cancelled by) an open
    // popover; close them and give the modal Escape.
    closeModelPicker();
    closeSessionSwitcher();
    handleExtensionUiRequest(payload, workerId);
    return;
  }

  if (payload.type === "compaction_start") {
    // Parallel sessions reach the phone through the rpc channel and already
    // delivered these; ignoring them left the compacting indicator stale.
    state.snapshotState = { ...(state.snapshotState || {}), isCompacting: true };
    renderHeader();
    showBanner("Compacting conversation…");
    return;
  }

  if (payload.type === "compaction_end") {
    state.snapshotState = { ...(state.snapshotState || {}), isCompacting: false };
    renderHeader();
    if (payload.errorMessage) {
      showBanner(`Compaction failed: ${payload.errorMessage}`, "error");
    } else if (payload.aborted) {
      showToast("Compaction cancelled.");
    } else {
      showBanner("");
      // The transcript was rewritten, so pull the compacted view.
      refreshAll();
    }
    return;
  }

  if (payload.type === "queue_update") {
    // Two senders, two semantics:
    //  - Parallel sessions: the child rpc forwards pi's OWN queue — fully
    //    authoritative, replace the chip list wholesale.
    //  - Parent sessions: the mirror only sees phone-queued messages (pi's
    //    internal queue is invisible to extensions). Two modes therefore:
    //    "replace" on send/cancel (the mirror is exactly right at that
    //    moment), and "delivery" on turn end/delivery — REMOVE chips whose
    //    mirror entry disappeared (delivered), keep everything else,
    //    including CLI-queued chips the mirror cannot see.
    const steering = Array.isArray(payload.steering) ? payload.steering : [];
    const followUp = Array.isArray(payload.followUp) ? payload.followUp : [];
    const toChip = (text, kind, i) => ({
      id: `piq-${kind}-${i}-${hashText(String(text || ""))}`,
      text: String(text || ""),
      imageCount: 0,
      kind,
      timestamp: Date.now(),
    });
    const nextPending = [
      ...steering.map((text, i) => toChip(text, "steer", i)),
      ...followUp.map((text, i) => toChip(text, "followUp", i)),
    ];

    let merged;
    if (payload.mode !== "delivery") {
      merged = nextPending;
    } else {
      const norm = (s) => String(s || "").replace(/\s+/g, " ").trim();
      const keepKeys = new Set(nextPending.map((c) => `${c.kind}:${norm(c.text)}`));
      merged = (state.pendingMessages || []).filter((chip) => keepKeys.has(`${chip.kind}:${norm(chip.text)}`));
    }

    const changed = JSON.stringify(merged.map((p) => p.id)) !== JSON.stringify((state.pendingMessages || []).map((p) => p.id));
    state.pendingMessages = merged;
    if (changed) renderMessages();
    return;
  }

  if (payload.type === "auto_retry_start") {
    state.retrying = true;
    showBanner(friendlyProviderError(payload.errorMessage, { retrying: true }));
    if (state.sheetMode === "actions") renderSheet();
    return;
  }

  if (payload.type === "auto_retry_end") {
    state.retrying = false;
    showBanner(payload.success ? "" : friendlyProviderError(payload.finalError), payload.success ? "info" : "error");
    if (state.sheetMode === "actions") renderSheet();
  }
}

/**
 * Short content hash for queue chips: same text always gets the same id, so a
 * chip survives re-renders and the cancel request can find its entry in pi's
 * queue even after reconnects.
 */
function hashText(text) {
  let h = 5381;
  for (let i = 0; i < text.length; i += 1) {
    h = ((h << 5) + h + text.charCodeAt(i)) >>> 0;
  }
  return h.toString(36);
}

export async function handleEnvelope(event) {
  if (noteSessionFrame(event)) return;
  // Explicit selection ack from the relay. The catalog frame does not repeat
  // it, so without this branch a switched session never became "active" in the
  // PWA: the title, model chip and prompt routing all stayed on the old one.
  if (event.channel === "sessions" && event.event === "selected") {
    const selectedId = event.data?.sessionId;
    if (typeof selectedId === "string" && selectedId) {
      state.activeSessionId = selectedId;
      state.selectionSocket = state.socket;
      // A selection (switcher live/saved, catalog row) must land on the latest
      // message: saved switches bypass prepareSessionSelection, so without this
      // the snapshot renders at scrollY=0.
      state.pendingLatestScroll = true;
      state.pendingLatestSessionId = selectedId;
      state.modeApprovals = state.modeApprovalsBySession.get(selectedId) || [];
      state.modeStatus = {};
      clearFullTranscript();
      // A previous "device offline" banner is stale once a selection succeeds.
      state.offlineBannerDeviceId = null;
      showBanner("");
      restoreDraftForSession(selectedId, { onlyIfEmpty: true });
      loadOfflineQueue(selectedId);
      renderSidebar();
      renderHeader();
    }
    return;
  }
  if (event.channel === "sessions" && event.event === "catalog") {
    const previousSessions = new Map((state.activeSessions || []).map((session) => [session.id, session]));
    const sessions = Array.isArray(event.data?.sessions) ? event.data.sessions : [];
    const previousIds = new Set(previousSessions.keys());
    const appending = state.catalogAppending;
    state.workspaces = Array.isArray(event.data?.workspaces) ? event.data.workspaces : [];
    let nextActiveSessionId = event.data?.activeSessionId || state.activeSessionId || sessions[0]?.id || null;
    let spawnedSessionId = null;
    let openedSessionId = null;
    if (state.pendingNewSession) {
      const activeDevice = String(state.activeSessionId || "").split(":")[0];
      // The agent reports the local id it just spawned. Prefer it: a restarted
      // agent reuses `active-session-N`, whose old row may still be in the
      // catalog, so a "new row" diff alone can miss the replacement.
      const spawnedLocalId = state.pendingSpawnedLocalId;
      if (spawnedLocalId) {
        const target = sessions.find((session) =>
          String(session.id).endsWith(`:${spawnedLocalId}`) &&
          (!activeDevice || String(session.id).startsWith(`${activeDevice}:`)));
        if (target) {
          spawnedSessionId = target.id;
          nextActiveSessionId = spawnedSessionId;
          state.pendingNewSession = false;
          state.pendingSpawnedLocalId = null;
        }
      }
      if (!spawnedSessionId) {
        const added = sessions.filter((session) => !previousIds.has(session.id));
        if (added.length) {
          const sameDevice = activeDevice
            ? added.filter((session) => String(session.id).startsWith(`${activeDevice}:`))
            : [];
          const chosen = (sameDevice.length ? sameDevice : added).slice(-1)[0];
          spawnedSessionId = chosen?.id || null;
          if (spawnedSessionId) {
            nextActiveSessionId = spawnedSessionId;
            state.pendingNewSession = false;
            state.pendingSpawnedLocalId = null;
          }
        }
      }
    }
    if (state.pendingOpenSessionId) {
      if (sessions.some((session) => session.id === state.pendingOpenSessionId)) {
        openedSessionId = state.pendingOpenSessionId;
        nextActiveSessionId = openedSessionId;
      }
      state.pendingOpenSessionId = null;
    }
    const activeSessionChanged = nextActiveSessionId !== state.activeSessionId;

    state.activeSessions = appending
      ? [...state.activeSessions, ...sessions]
      : sessions;
    state.catalogAppending = false;
    // The reconnect banner is about one device; once that device is back in
    // the catalog, leaving "X is offline" on screen contradicts the green
    // status dot and the Devices list.
    if (
      state.offlineBannerDeviceId &&
      sessions.some((session) =>
        session.deviceId === state.offlineBannerDeviceId && session.online !== false)
    ) {
      state.offlineBannerDeviceId = null;
      showBanner("");
    }
    // Device presence lives on a different endpoint; refresh it when a
    // session's online flag actually changes so the Devices list doesn't keep
    // saying "offline" long after the agent reconnected (or vice versa).
    if (sessions.some((session) => {
      const before = previousSessions.get(session.id);
      return !before || before.online !== session.online;
    })) {
      scheduleDeviceRefresh(500);
    }
    state.catalogHasMore = Boolean(event.data?.hasMore);
    state.catalogNextCursor = event.data?.nextCursor || null;
    state.activeSessionId = nextActiveSessionId;
    if (activeSessionChanged) {
      // Any selection change (switcher, Sessions page, catalog row) should land
      // on the latest message, including saved switches that bypass
      // prepareSessionSelection.
      state.pendingLatestScroll = true;
      state.pendingLatestSessionId = nextActiveSessionId;
    }
    // An agent process that dies mid-turn never sends agent_end, and the relay
    // socket stays open, so the working indicator used to latch forever with
    // no error. The catalog's `online:false` is the only signal we get: clear
    // the working state and say why instead of pretending the turn is alive.
    const activeRow = sessions.find((session) => session.id === nextActiveSessionId);
    if (activeRow?.online === false && state.workingUntilSettled) {
      state.workingUntilSettled = false;
      state.status = { ...(state.status || {}), isStreaming: false };
      state.snapshotState = { ...(state.snapshotState || {}), isStreaming: false };
      state.offlineBannerDeviceId = activeRow.deviceId || String(nextActiveSessionId || "").split(":")[0];
      showBanner("The agent went offline mid-turn. Reconnect it with /phone-start; its last output is kept here.", "error");
      renderHeader();
      renderMessages();
    } else if (activeRow && activeRow.online !== false && activeRow.isStreaming === false && state.workingUntilSettled) {
      // Catalog is the server-truth fallback when the terminal event is
      // agent_settled rather than agent_end.
      state.workingUntilSettled = false;
      state.status = { ...(state.status || {}), isStreaming: false };
      renderHeader();
      renderMessages();
    }
    if (activeSessionChanged) clearFullTranscript();
    // A switched session restores its own saved draft (only when the composer
    // is still empty, so text typed while waiting is never clobbered).
    if (activeSessionChanged && nextActiveSessionId) {
      restoreDraftForSession(nextActiveSessionId, { onlyIfEmpty: true });
      loadOfflineQueue(nextActiveSessionId);
    }
    // Status transitions reach the phone through the catalog: turn them into
    // system notifications (approval needed, background task finished).
    if (!appending) {
      for (const session of sessions) {
        const before = previousSessions.get(session.id);
        if (!before) continue;
        const label = session.label || session.localId || "Session";
        if (!before.hasPendingUiRequest && session.hasPendingUiRequest) {
          const pending = session.pendingUiRequest || {};
          const knownLive = pending.id && (state.uiRequests || []).some((item) => item.id === pending.id);
          if (!knownLive) {
            void notify("Approval needed", `${label}: ${pending.title || pending.message || "waiting for your input"}`, {
              tag: `pi-pending-${session.id}`,
              sessionId: session.id,
            });
          }
        }
        if (before.isStreaming && !session.isStreaming && session.id !== state.activeSessionId) {
          void notify("Task finished", `${label} stopped working.`, {
            tag: `pi-done-${session.id}`,
            sessionId: session.id,
          });
        }
      }
    }
    // The central server fans out only the selected session. Follow the first
    // session automatically after login, re-select after a reconnect, and
    // switch straight to a session spawned from the new-session page.
    const socket = state.socket;
    if (socket?.readyState === WebSocket.OPEN) {
      const target = nextActiveSessionId
        ? sessions.find((session) => session.id === nextActiveSessionId)
        : null;
      // Never ask the relay to select a row it already reports offline: it
      // rejects the select and no ack follows, so the next catalog would not
      // retry. `selectionSocket` is only set by the `sessions/selected` ack.
      const targetSelectable = target?.online !== false;
      const needsSelection = targetSelectable && (
        Boolean(spawnedSessionId) ||
        Boolean(openedSessionId) ||
        (!event.data?.activeSessionId &&
          Boolean(nextActiveSessionId) &&
          state.selectionSocket !== socket));
      if (needsSelection && nextActiveSessionId) {
        socket.send(JSON.stringify(sessionSelectFrame(nextActiveSessionId)));
        const preferred = spawnedSessionId ? state.pendingPreferredModel : null;
        if (spawnedSessionId) state.pendingPreferredModel = null;
        if (preferred) {
          socket.send(JSON.stringify({
            kind: "rpc",
            command: { type: "set_model", provider: preferred.provider, modelId: preferred.id },
          }));
        }
        const preferredMode = spawnedSessionId ? state.pendingPreferredMode : null;
        if (spawnedSessionId) state.pendingPreferredMode = null;
        if (preferredMode) {
          trackPendingModeRequest({ kind: "switch", label: preferredMode, silent: true });
          socket.send(JSON.stringify({
            kind: "rpc",
            command: { type: "slash-command", text: `/mode ${preferredMode}` },
          }));
        }
        sendRpc({ type: "get_commands" });
        requestModels();
      }
    }

    if (activeSessionChanged && state.snapshotWorkerId && state.snapshotWorkerId !== state.activeSessionId) {
      clearSnapshotView();
      renderMessages();
    }

    renderHeader();
    renderSheet();
    renderSidebar();
    scheduleDeviceRefresh(500);
    return;
  }

  if (event.channel === "snapshot") {
    // Catalog ids are `device_id:local_session_id`; pool worker ids are the
    // local suffix (`active-session-N`). Compare the local suffix.
    const activeLocalId = state.activeSessionId?.split(":").pop();
    if (
      event.sessionWorkerId &&
      activeLocalId &&
      event.sessionWorkerId !== activeLocalId &&
      event.sessionWorkerId !== state.activeSessionId
    ) {
      return;
    }

    // Paged-in older history: prepend rather than replace.
    if (event.event === "earlier-messages") {
      state.loadingEarlier = false;
      const olderMessages = Array.isArray(event.messages) ? event.messages : [];
      const olderItems = olderMessages.flatMap((message, index) =>
        transformMessage(message, `earlier-${event.startIndex ?? 0}-${index}`),
      );
      setHistoryWindow({
        truncated: event.hasMore !== false,
        total: event.totalMessageCount,
        loaded: state.messages.length + olderItems.length,
      });
      prependEarlierMessages(olderItems);
      return;
    }

    state.snapshotState = event.state || null;
    state.snapshotWorkerId = event.sessionWorkerId || state.activeSessionId || null;
    if (state.pendingUiAnswer && (
      !state.pendingUiAnswer.workerId || event.sessionWorkerId === state.pendingUiAnswer.workerId
    )) {
      flushPendingUiAnswer(event.sessionWorkerId || null);
    }
    state.status = { ...(state.status || {}), isStreaming: Boolean(event.state?.isStreaming) };
    // Re-latch the spinner from server truth: after a reconnect or refresh the
    // latch may be stale, and a mid-turn snapshot must keep it spinning.
    state.workingUntilSettled = Boolean(event.state?.isStreaming) || state.workingUntilSettled && Boolean(state.status?.isStreaming);
    const snapshotMessages = Array.isArray(event.messages) ? event.messages : [];
    const previousMessages = state.messages;
    const previousTotal = state.totalMessageCount;
    const incoming = snapshotMessages.flatMap(transformMessage);
    const incomingTotal = Number.isFinite(event.totalMessageCount)
      ? event.totalMessageCount
      : incoming.length;
    // A snapshot is only the tail window. If the reader already loaded older
    // pages, keep them and merge the fresh tail by id instead of throwing the
    // history away (get_messages/refresh can trigger a snapshot at any time).
    const preserveOlder = previousMessages.length > incoming.length
      && previousTotal > 0
      && incomingTotal >= previousTotal
      && event.historyTruncated;
    if (preserveOlder) {
      const incomingIds = new Set(incoming.map((item) => item.key || item.id));
      const older = previousMessages.filter((item) => !incomingIds.has(item.key || item.id));
      state.messages = [...older, ...incoming];
    } else {
      state.messages = incoming;
    }
    setHistoryWindow({
      truncated: Boolean(event.historyTruncated),
      total: incomingTotal,
      loaded: state.messages.length,
    });
    // Bandwidth: the server omits `commands` when the catalogue is unchanged
    // since the last snapshot; an explicit empty array still clears it.
    if (Array.isArray(event.commands)) state.commands = event.commands;
    clearTransientState();

    if (event.liveAssistantMessage?.role === "assistant") {
      const assistant = transformMessage(event.liveAssistantMessage, Date.now())[0];
      if (assistant) {
        state.liveAssistant = { ...assistant, id: "assistant-live", live: true };
      }
    }

    const liveTools = Array.isArray(event.liveTools) ? event.liveTools : [];
    for (const tool of liveTools) {
      const text =
        contentToText(tool.result?.content)
        || contentToText(tool.partialResult?.content)
        || JSON.stringify(tool.args || {}, null, 2);

      state.liveTools.set(tool.toolCallId, {
        id: `tool-live-${tool.toolCallId}`,
        // Matches the committed toolResult's key so the disclosure state (and
        // the grouping) stays stable across a snapshot.
        key: `tool-${tool.toolCallId}`,
        kind: "tool",
        toolCallId: tool.toolCallId,
        toolName: tool.toolName || "tool",
        args: tool.args || {},
        command: tool.args?.command || "",
        live: !tool.result,
        title: tool.toolName || "tool",
        text,
        meta: tool.result ? (tool.isError ? "Failed" : "Done") : "Running…",
        // The snapshot carries the server-measured duration for finished tools.
        durationMs: Number.isFinite(Number(tool.durationMs)) ? Number(tool.durationMs) : null,
        details: tool.result?.details || tool.partialResult?.details,
        status: tool.isError ? "error" : (tool.result ? "done" : "running"),
        rawContent: tool.result?.content || tool.partialResult?.content || null,
      });
    }

    renderHeader();
    renderMessages();
    if (state.pendingLatestScroll && (state.pendingLatestSessionId === null || state.pendingLatestSessionId === state.activeSessionId)) {
      state.pendingLatestScroll = false;
      state.pendingLatestSessionId = null;
      // Direct scroll, not the guarded auto-follow helper: a newly selected
      // session must land at its latest message even if a page/modal is still
      // closing, and again after fonts/tool cards settle.
      const jumpLatest = () => {
        const root = document.scrollingElement || document.documentElement;
        state.followLatest = true;
        window.scrollTo({ top: root.scrollHeight, behavior: "auto" });
      };
      jumpLatest();
      requestAnimationFrame(jumpLatest);
      window.setTimeout(jumpLatest, 120);
    }
    renderSheet();
    renderCommandSuggestions();
    void refreshQuota();
    return;
  }

  if (event.channel === "server") {
    if (event.event === "status") {
      if (event.data?.serverVersion || event.data?.user) {
        state.serverStatus = event.data;
      }
      state.status = { ...(state.status || {}), ...event.data };
      if (event.data?.statusCells && typeof event.data.statusCells === "object") {
        state.modeStatus = event.data.statusCells;
        // A status frame produced before a just-typed `/mode` can arrive after
        // the command result and repaint the old mode (observed: topbar stayed
        // FOREMAN while `/mode` reported normal). Trust the explicit command
        // for a short settling window; later frames win again.
        const modeJustSet = Date.now() - (state.modeUpdatedAt || 0) < 8000;
        if (typeof event.data.statusCells.mode === "string" && event.data.statusCells.mode && !modeJustSet) {
          state.currentMode = event.data.statusCells.mode;
        }
        const foreman = String(event.data.statusCells.foreman_approvals || "").trim();
        if (foreman && foreman !== state.lastForemanApprovals) {
          state.lastForemanApprovals = foreman;
          const pending = !/^(0|none|no)/i.test(foreman);
          if (pending && state.activeSessionId && (state.commands || []).some((c) => c.name === "approvals")) {
            // Surface a plan/worker approval without waiting for the user to
            // open the Approvals page; the response updates the badge/count.
            requestModeApprovals();
          } else if (!pending && state.activeSessionId) {
            state.modeApprovalsBySession.set(state.activeSessionId, []);
            state.modeApprovals = [];
            renderHeader();
            renderSidebar();
          }
        }
      }
      // Status is the authoritative fallback for a lost agent_end: without
      // this the working spinner would stay latched until the next snapshot.
      if (event.data?.isStreaming === false) state.workingUntilSettled = false;
      // `ctx.ui.setStatus(key, text)` arrives as a status event with key/text.
      if (event.data?.key) {
        state.footerStatus = event.data.text || "";
        renderWidgets();
      }
      // Queued steer / follow-up messages ride along with status so the
      // composer can show and cancel them.
      const nextPending = Array.isArray(event.data?.pendingMessages) ? event.data.pendingMessages : [];
      const changed = JSON.stringify(nextPending.map((p) => p.id)) !== JSON.stringify((state.pendingMessages || []).map((p) => p.id));
      state.pendingMessages = nextPending;
      renderHeader();
      renderSidebar();
      if (changed) renderMessages();
      return;
    }
    if (event.event === "queue-update") {
      // PARENT-session queue push. The parent's mirror only sees phone-queued
      // messages; pi's real queue (invisible to extensions) may also hold
      // CLI-queued entries. Mode field decides semantics:
      //  - "replace" (send/cancel from the phone): mirror is exactly right →
      //    replace wholesale.
      //  - "delivery" (turn end / a message landed): REMOVE chips whose
      //    mirror entry is gone, keep everything else — CLI-queued chips
      //    survive, delivered ones drop in the same frame as the transcript.
      const steering = Array.isArray(event.data?.steering) ? event.data.steering : [];
      const followUp = Array.isArray(event.data?.followUp) ? event.data.followUp : [];
      const toChip = (text, kind, i) => ({
        id: `piq-${kind}-${i}-${hashText(text)}`,
        text: String(text || ""),
        imageCount: 0,
        kind,
        timestamp: Date.now(),
      });
      const incoming = [
        ...steering.map((text, i) => toChip(text, "steer", i)),
        ...followUp.map((text, i) => toChip(text, "followUp", i)),
      ];
      const norm = (s) => String(s || "").replace(/\s+/g, " ").trim();

      let merged;
      if (event.data?.mode === "delivery") {
        const keepKeys = new Set(incoming.map((c) => `${c.kind}:${norm(c.text)}`));
        merged = (state.pendingMessages || []).filter((chip) => keepKeys.has(`${chip.kind}:${norm(chip.text)}`));
      } else {
        merged = incoming;
      }

      const changed = JSON.stringify(merged.map((p) => p.id)) !== JSON.stringify((state.pendingMessages || []).map((p) => p.id));
      state.pendingMessages = merged;
      if (changed) renderMessages();
      return;
    }
    if (event.event === "stderr") {
      const text = event.data?.text?.trim() || "";
      if (!text) return;
      // Rate-limit/retry noise is already covered by the message-alert banner
      // (human wording + Retry); echoing the raw log line only repeats it.
      if (PROVIDER_RETRY_STDERR.test(text)) return;
      // Real connection/protocol failures still show, but drop the `error=…`
      // prefix and reuse the provider translator when the line carries one.
      const errorAt = text.search(/\berror=/i);
      const detail = errorAt >= 0 ? friendlyProviderError(text.slice(errorAt + "error=".length)) : text;
      showBanner(detail, "error");
      return;
    }
    if (event.event === "reloading") {
      showBanner(event.data?.message || "");
      return;
    }
    if (event.event === "session-spawned") {
      const localId = event.data?.sessionId;
      if (typeof localId === "string" && localId) {
        state.pendingSpawnedLocalId = localId;
        const deviceId = String(state.activeSessionId || "").split(":")[0];
        const row = (state.activeSessions || []).find((session) =>
          String(session.id).endsWith(`:${localId}`) &&
          (!deviceId || String(session.id).startsWith(`${deviceId}:`)));
        if (row && state.pendingNewSession && row.online !== false) {
          // The row can still carry the old offline flag here: the spawn
          // event races the catalog upsert that flips it online. Keep the
          // pending id so the next catalog selects it instead of dropping
          // the spawn on the floor.
          if (prepareSessionSelection(row.id) !== false) {
            state.pendingNewSession = false;
            state.pendingSpawnedLocalId = null;
          }
        }
      }
      showToast(event.data?.message || "Opened new parallel session.");
      return;
    }
    if (event.event === "single-client-replaced") {
      showBanner(event.data?.message || "This phone session was replaced by another client.", "error");
      return;
    }
    if (event.event === "idle-timeout") {
      showBanner(event.data?.message || "Pi Phone stopped because it was idle.", "error");
      return;
    }
    if (["startup-error", "snapshot-error", "client-error"].includes(event.event)) {
      showToast(event.data?.message || "Server error", "error");
      return;
    }
    if (event.event === "agent-exit") {
      showBanner(event.data?.message || "Pi rpc exited.", "error");
      return;
    }
    if (event.event === "device-offline") {
      state.offlineBannerDeviceId = event.data?.deviceId || null;
      clearCommandLoaders("The device is offline.");
      showBanner(
        `${event.data?.name || "Device"} is offline. Reconnect it with /phone-start.`,
        "error",
      );
      return;
    }
    if (event.event === "session-gone") {
      clearCommandLoaders("This session is no longer available.");
      showBanner("This session is no longer available.", "error");
      return;
    }
    if (event.event === "resync-required") {
      if (state.socket?.readyState === WebSocket.OPEN) {
        state.socket.send(JSON.stringify({ kind: "refresh" }));
      }
      return;
    }
    if (event.event === "error") {
      const code = event.data?.code || "";
      if (code === "no-session") {
        // Before the first/next `sessions/selected` ack the relay legitimately
        // has no session (boot probes, reconnect); the catalog auto-select
        // resolves that. Once the selection is acknowledged, no-session means
        // the relay dropped it: surface it and let the next catalog re-select
        // instead of silently discarding requests.
        if (state.selectionSocket === state.socket) {
          state.selectionSocket = null;
          showToast("The relay lost the session selection. The next refresh reconnects it.", "error");
        }
        return;
      }
      if (code === "resume-gap") {
        clearSessionCursor(state.activeSessionId);
        if (state.socket?.readyState === WebSocket.OPEN) {
          state.socket.send(JSON.stringify({ kind: "refresh" }));
        }
        return;
      }
      if (["command-timeout", "agent-offline", "session-gone", "session-not-found"].includes(code)) {
        clearCommandLoaders(event.data?.message || "The agent did not answer.");
      }
      showToast(event.data?.message || "Phone server error", "error");
      return;
    }
  }

  if (event.channel === "rpc") {
    handleRpcPayload(event.payload, event.sessionWorkerId || null);
  }
}
