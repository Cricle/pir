import { renderCommandSuggestions } from "./autocomplete-controller.js";
import { createDeviceToken, phoneStartCommand, refreshDevices, revokeDevice } from "./devices.js";
import { answerUiRequest } from "./handlers.js";
import { notificationsEnabled, pushEnabled, setNotificationsEnabled, setPushEnabled } from "./notifications.js";
import { logout } from "./shell.js";
import {
  insertSlashCommand,
  prepareParentSessionNew,
  prepareSessionSelection,
  prepareSessionSpawn,
  startNewSessionTask,
  tryHandleLocalCommand,
} from "./commands.js";
import { renderMessages, transformMessage } from "./messages.js";
import { requestFullTranscript } from "./full-transcript.js";
import { openModelPicker } from "./picker.js";
import { el, state } from "./state.js";
import { closeAllPages, closeSheet, openSheet, requestReview, requestTree } from "./sheet-navigation.js";
import { newSessionWorkspacePath, renderSheet } from "./sheets-view.js";
import { refreshAll, requestEarlierMessages, requestModeApprovalDecision, requestModeApprovals, requestModeSwitch, requestModels, requestModes, sendLocalCommand, sendRpc } from "./transport.js";
import { applyTheme } from "./theme.js";
import { autoResizeTextarea, copyText, showToast } from "./ui.js";

function findMessageNode(messageId) {
  return [...document.querySelectorAll("[data-message-id]")]
    .find((node) => node.getAttribute("data-message-id") === messageId);
}

function scrollToMessageNode(node) {
  if (!node) return;
  const messageId = node.getAttribute("data-message-id");
  const focus = () => {
    const target = messageId ? findMessageNode(messageId) : node;
    if (!target) return;
    target.scrollIntoView({ behavior: "smooth", block: "center" });
    target.classList.add("message-jump-target");
    window.setTimeout(() => target.classList.remove("message-jump-target"), 1800);
  };
  focus();
  // A late snapshot/resize can adjust scroll anchoring after the first jump;
  // re-apply once the layout settles.
  window.setTimeout(focus, 400);
  window.setTimeout(focus, 1100);
}

async function waitForMessageNode(messageId, timeoutMs = 1500) {
  const started = Date.now();
  // Check once more after the deadline: a large history render can block the
  // event loop longer than the timeout, and the target is present by the time
  // the timer finally resumes.
  while (true) {
    const node = findMessageNode(messageId);
    if (node) return node;
    if (Date.now() - started >= timeoutMs) return null;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

async function jumpToMessage(messageId) {
  // The search/review pages are opened from the Actions page, so a plain
  // closeSheet() would pop back to Actions instead of the transcript.
  closeAllPages();
  await new Promise((resolve) => setTimeout(resolve, 0));
  const immediate = findMessageNode(messageId);
  if (immediate) {
    scrollToMessageNode(immediate);
    return true;
  }
  if (!state.historyTruncated) {
    showToast("That message is not in the loaded transcript.", "error");
    return false;
  }

  showToast("Loading earlier messages…");
  // The history render can take long enough that a polling wait misses it;
  // watch the transcript itself and scroll as soon as the target appears.
  const jumpObserver = new MutationObserver(() => {
    const target = findMessageNode(messageId);
    if (target) scrollToMessageNode(target);
  });
  jumpObserver.observe(el.messages, { childList: true, subtree: true });
  window.setTimeout(() => jumpObserver.disconnect(), 45000);
  // Late snapshot/scroll anchoring can move the page again after the first
  // jump. Keep the target in view while the history settles.
  const watchStarted = Date.now();
  const keepTargetVisible = () => {
    const target = findMessageNode(messageId);
    if (target) target.scrollIntoView({ block: "center", behavior: "auto" });
    if (Date.now() - watchStarted < 12000) window.setTimeout(keepTargetVisible, 400);
  };
  keepTargetVisible();
  const deadline = Date.now() + 45000;
  for (let attempt = 0; attempt < 40 && state.historyTruncated && Date.now() < deadline; attempt += 1) {
    requestEarlierMessages(200);
    await new Promise((resolve) => {
      const started = Date.now();
      const poll = () => {
        if (!state.loadingEarlier || Date.now() - started > 1200) resolve();
        else window.setTimeout(poll, 120);
      };
      poll();
    });
    const target = await waitForMessageNode(messageId, 5000);
    if (target) {
      scrollToMessageNode(target);
      return true;
    }
  }
  const finalTarget = await waitForMessageNode(messageId, 5000);
  if (finalTarget) {
    scrollToMessageNode(finalTarget);
    return true;
  }
  showToast("The message is outside the history this agent can load.", "error");
  return false;
}

function downloadText(body, { mime, extension, label }) {
  const safe = String(label).replace(/[^\w.-]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 60) || "session";
  const stamp = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
  try {
    const blob = new Blob([body], { type: `${mime};charset=utf-8` });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = `${safe}-${stamp}.${extension}`;
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 1000);
    return true;
  } catch (error) {
    showToast(`Export failed: ${error?.message || error}`, "error");
    return false;
  }
}

function exportFullTranscript(rawMessages, format) {
  const raw = Array.isArray(rawMessages) ? rawMessages : [];
  if (!raw.length) {
    showToast("The full transcript is empty.", "error");
    return false;
  }
  const label = state.snapshotState?.sessionName || state.activeSessionId || "session";
  if (format === "json") {
    const body = JSON.stringify({
      session: state.activeSessionId,
      name: label,
      exportedAt: new Date().toISOString(),
      totalMessages: raw.length,
      messages: raw,
    }, null, 2);
    const ok = downloadText(body, { mime: "application/json", extension: "json", label });
    if (ok) showToast(`Exported all ${raw.length} raw messages.`);
    return ok;
  }

  const items = raw.flatMap((message, index) => transformMessage(message, index));
  const lines = [`# ${label}`, "", `Exported ${new Date().toISOString()} · ${raw.length} messages`, ""];
  for (const item of items) {
    if (item.kind === "user") {
      lines.push("## User", "", item.text || "", "");
    } else if (item.kind === "assistant") {
      lines.push("## Assistant", "", item.text || "");
      if (item.thinking) {
        lines.push("", "<details><summary>Thinking</summary>", "", item.thinking, "", "</details>", "");
      } else {
        lines.push("");
      }
    } else if (item.kind === "tool") {
      lines.push(`### Tool · ${item.toolName || "tool"}`, "", "```", item.text || "", "```", "");
    } else if (item.kind === "summary") {
      lines.push(`## ${item.title || "Summary"}`, "", item.text || "", "");
    }
  }
  const ok = downloadText(lines.join("\n"), { mime: "text/markdown", extension: "md", label });
  if (ok) showToast(`Exported all ${raw.length} messages.`);
  return ok;
}

function exportTranscript(format) {
  const cached = Array.isArray(state.fullTranscript)
    && state.fullTranscriptSessionId === state.activeSessionId
    && (!state.totalMessageCount || state.totalMessageCount === state.fullTranscript.length)
    ? state.fullTranscript
    : null;
  if (cached?.length) return exportFullTranscript(cached, format);
  const started = requestFullTranscript(
    "export",
    (raw) => exportFullTranscript(raw, format),
    (message) => showToast(message || "Could not load the full transcript.", "error"),
  );
  if (!started) {
    showToast(state.fullTranscriptError || "Could not load the full transcript.", "error");
    return false;
  }
  showToast("Loading the full transcript…");
  return true;
}

export function sheetButtonActionKey(button) {
  return [
    button.getAttribute("data-sheet-action") || "",
    button.getAttribute("data-active-session-id") || "",
    button.getAttribute("data-session-path") || "",
    button.getAttribute("data-open-branch-entry") || "",
    button.getAttribute("data-fork-entry") || "",
    button.getAttribute("data-run-command") || "",
    button.getAttribute("data-run-local-command") || "",
    button.getAttribute("data-device-id") || "",
    button.getAttribute("data-call-id") || "",
    button.getAttribute("data-theme-choice") || "",
    button.getAttribute("data-show-thinking") || "",
    button.getAttribute("data-pick-workspace") || "",
    button.getAttribute("data-browse-path") || "",
    button.getAttribute("data-newtask-model-provider") || "",
    button.getAttribute("data-newtask-model-id") || "",
    button.getAttribute("data-newtask-mode") || "",
    button.getAttribute("data-set-session-mode") || "",
    button.getAttribute("data-ui-answer-id") || "",
    button.getAttribute("data-ui-answer-confirm") || "",
    button.getAttribute("data-ui-answer-value") || "",
    button.getAttribute("data-ui-answer-submit") || "",
    button.getAttribute("data-ui-answer-cancel") || "",
    button.getAttribute("data-mode-approval-id") || "",
    button.getAttribute("data-mode-approval-approve") || "",
    button.getAttribute("data-mode-approval-deny") || "",
    button.getAttribute("data-run-command") || "",
    button.getAttribute("data-delete-session-path") || "",
    button.getAttribute("data-review-jump") || "",
    button.getAttribute("data-search-jump") || "",
  ].join("|");
}

export function handleSheetButtonAction(button) {
  const panelCommand = button.getAttribute("data-run-command");
  if (panelCommand) {
    // TUI panels (/todos, /plan status, /foreman status) are native commands;
    // send the slash-command directly and let the command-result page render
    // the text, instead of routing it through the model.
    state.lastSlashCommand = panelCommand;
    if (!sendLocalCommand({ type: "slash-command", text: panelCommand })) {
      showToast("Not connected to Pi.", "error");
    }
    return true;
  }
  const reviewJump = button.getAttribute("data-review-jump");
  if (reviewJump) {
    jumpToMessage(reviewJump);
    return true;
  }
  const searchJump = button.getAttribute("data-search-jump");
  if (searchJump) {
    jumpToMessage(searchJump);
    return true;
  }
  const deletePath = button.getAttribute("data-delete-session-path");
  if (deletePath) {
    if (state.pendingSessionDeletePath !== deletePath) {
      state.pendingSessionDeletePath = deletePath;
      renderSheet();
      return true;
    }
    state.pendingSessionDeletePath = null;
    state.sessionDeleteBusy = true;
    state.sessionDeleteTarget = deletePath;
    renderSheet();
    if (!sendRpc({ type: "phone_delete_saved_session", path: deletePath })) {
      state.sessionDeleteBusy = false;
      state.sessionDeleteTarget = null;
      showToast("Not connected to Pi.", "error");
      renderSheet();
    }
    return true;
  }
  const modeApprovalId = button.getAttribute("data-mode-approval-id");
  if (modeApprovalId) {
    const approve = button.getAttribute("data-mode-approval-approve") === "true";
    const deny = button.getAttribute("data-mode-approval-deny") === "true";
    if (approve || deny) {
      button.disabled = true;
      const feedback = deny
        ? document.querySelector(`[data-approval-feedback="${CSS.escape(modeApprovalId)}"]`)?.value || ""
        : "";
      requestModeApprovalDecision(modeApprovalId, approve, feedback);
      return true;
    }
  }
  const themeChoice = button.getAttribute("data-theme-choice");
  if (themeChoice) {
    applyTheme(themeChoice);
    renderSheet();
    return true;
  }
  if (button.hasAttribute("data-show-thinking")) {
    state.showThinking = !state.showThinking;
    try {
      localStorage.setItem("pi-phone-show-thinking", String(state.showThinking));
    } catch {
      // Private mode may reject storage; keep the in-memory choice.
    }
    renderMessages();
    renderSheet();
    return true;
  }
  const action = button.getAttribute("data-sheet-action");
  if (action === "refresh") return refreshSheet(), true;
  if (action === "refresh-approvals") return requestModeApprovals(), true;
  if (action === "tasks") return openSheet("tasks"), true;
  if (action === "approvals") return openSheet("approvals"), true;
  if (action === "refresh-tasks") return refreshAll(), renderSheet(), true;
  if (action === "abort-active") return sendRpc({ type: "abort" }), true;
  if (action === "toggle-local-commands") {
    state.showLocalCommands = !state.showLocalCommands;
    try {
      localStorage.setItem("pi-phone-local-commands", String(state.showLocalCommands));
    } catch {
      // storage may be unavailable; the in-memory choice still applies
    }
    renderSheet();
    renderCommandSuggestions();
    return true;
  }
  if (action === "toggle-push") {
    void setPushEnabled(!pushEnabled()).then(() => renderSheet());
    return true;
  }
  if (action === "toggle-notifications") {
    void setNotificationsEnabled(!notificationsEnabled()).then((enabled) => {
      state.notificationsEnabled = enabled;
      renderSheet();
      if (enabled) showToast("System notifications enabled.");
      else if (typeof Notification !== "undefined" && Notification.permission === "denied") {
        showToast("Notifications are blocked for this site. Allow them in the browser settings first.", "error");
      }
    });
    return true;
  }
  if (action === "new-session") return sendRpc({ type: "new_session" }), true;
  if (action === "compact") return sendRpc({ type: "compact" }), true;
  if (action === "stats") return sendRpc({ type: "get_session_stats" }), true;
  if (action === "models" || action === "thinking") return openModelPicker(), true;
  if (action === "mode") return openSheet("mode"), true;
  if (action === "todos") return openSheet("todos"), true;
  if (action === "commands") return openSheet("commands"), true;
  if (action === "sessions") return openSheet("sessions"), true;
  if (action === "devices") {
    void refreshDevices()
      .then(() => openSheet("devices"))
      .catch((error) => showToast(error instanceof Error ? error.message : "Failed to load devices", "error"));
    return true;
  }
  if (action === "create-device") {
    const input = document.querySelector("#device-name-input");
    const name = input instanceof HTMLInputElement ? input.value.trim() : "";
    if (!name) {
      showToast("Enter a device name first.", "error");
      return true;
    }
    void createDeviceToken(name)
      .then(() => {
        renderSheet();
        showToast("Device token created. Copy it now — it will not be shown again.", "success");
      })
      .catch((error) => showToast(error instanceof Error ? error.message : "Failed to create device", "error"));
    return true;
  }
  if (action === "revoke-device") {
    const deviceId = button.getAttribute("data-device-id");
    if (!deviceId) return true;
    if (state.pendingDeviceRevoke !== deviceId) {
      state.pendingDeviceRevoke = deviceId;
      renderSheet();
      showToast("Click Confirm revoke to finish.", "info");
      return true;
    }
    state.pendingDeviceRevoke = null;
    void revokeDevice(deviceId)
      .then(() => renderSheet())
      .catch((error) => showToast(error instanceof Error ? error.message : "Failed to revoke device", "error"));
    return true;
  }
  if (action === "logout") {
    // `logout` unsubscribes push first (it needs the credential), so it is
    // async; the sheet closes immediately and the cleanup finishes behind it.
    void logout();
    return true;
  }
  if (action === "copy-device-token") {
    const command = phoneStartCommand();
    void copyText(command).then((ok) => {
      showToast(ok ? "Start command copied." : "Copy failed. Select the command manually.", ok ? undefined : "error");
    });
    return true;
  }
  if (action === "copy-device-token-raw") {
    const token = state.lastDeviceToken || "";
    void copyText(token).then((ok) => {
      showToast(ok ? "Device token copied." : "Copy failed. Select the token manually.", ok ? undefined : "error");
    });
    return true;
  }
  if (action === "new-parent-session") return handleNewParentSession(), true;
  if (action === "new-parallel-session") return openSheet("new-session"), true;
  if (action === "browse-workspace") {
    state.newSessionBrowsing = true;
    state.browseResult = null;
    state.browseLoading = true;
    sendRpc({ type: "phone_browse_dirs", path: newSessionWorkspacePath() });
    renderSheet();
    return true;
  }
  if (action === "browse-parent") {
    const parent = state.browseResult?.parent;
    if (parent) {
      state.browseLoading = true;
      state.browseResult = { ...(state.browseResult || {}), path: parent };
      sendRpc({ type: "phone_browse_dirs", path: parent });
      renderSheet();
    }
    return true;
  }
  if (action === "use-folder") {
    if (state.browseResult?.path) {
      state.newSessionWorkspace = state.browseResult.path;
      state.newSessionBrowsing = false;
      state.browseResult = null;
      state.browseLoading = false;
      renderSheet();
    }
    return true;
  }
  if (action === "start-new-task") {
    if (startNewSessionTask(newSessionWorkspacePath(), state.preferredModel, state.newSessionMode || "normal")) closeSheet();
    return true;
  }
  if (action === "refresh-models") {
    requestModels();
    renderSheet();
    return true;
  }
  if (action === "refresh-modes") {
    requestModes();
    renderSheet();
    return true;
  }
  if (action === "tree") return openSheet("tree"), true;
  if (action === "review") return openSheet("review"), true;
  if (action === "review-refresh") return requestReview();
  if (action === "search") return openSheet("search"), true;
  if (action === "load-full-transcript") return requestFullTranscript("search"), true;
  if (action === "export-markdown") return exportTranscript("markdown");
  if (action === "export-json") return exportTranscript("json");
  if (action === "tree-refresh") return requestTree();
  if (action === "files") return openSheet("files"), true;
  if (action === "shell") return openSheet("shell"), true;
  if (action === "files-refresh") return sendRpc({ type: "phone_list_dir", path: state.filesPath || "" }), true;
  if (action === "files-up") {
    const path = state.filesListing?.parent || "";
    state.filesPath = path;
    state.filesRead = null;
    state.filesError = null;
    state.filesLoading = true;
    sendRpc({ type: "phone_list_dir", path });
    renderSheet();
    return true;
  }
  if (action === "files-close-file") {
    state.filesRead = null;
    renderSheet();
    return true;
  }
  if (action === "shell-run") {
    const input = document.querySelector("#shell-command-input");
    const command = input instanceof HTMLInputElement ? input.value.trim() : "";
    if (!command) {
      showToast("Enter a command first.", "error");
      return true;
    }
    state.shellCommand = command;
    state.shellRunning = true;
    state.shellResult = null;
    state.shellLiveOutput = "";
    state.shellEventId = "";
    state.shellRunId = `shell-${Date.now()}`;
    sendRpc({ type: "bash", command, id: state.shellRunId });
    renderSheet();
    return true;
  }
  if (action === "shell-abort") {
    sendRpc({ type: "abort_bash" });
    return true;
  }
  if (action === "toggle-auto-compaction") {
    // Undefined means the agent never reported the flag; the default is on.
    const enabled = state.snapshotState?.autoCompactionEnabled !== false;
    sendRpc({ type: "set_auto_compaction", enabled: !enabled });
    return true;
  }
  if (action === "toggle-auto-retry") {
    const enabled = (state.snapshotState?.autoRetryEnabled ?? state.autoRetryEnabled) !== false;
    sendRpc({ type: "set_auto_retry", enabled: !enabled });
    return true;
  }
  if (action === "cycle-steering-mode") {
    const current = state.snapshotState?.steeringMode === "all" ? "all" : "one-at-a-time";
    sendRpc({ type: "set_steering_mode", mode: current === "all" ? "one-at-a-time" : "all" });
    return true;
  }
  if (action === "cycle-follow-up-mode") {
    const current = state.snapshotState?.followUpMode === "all" ? "all" : "one-at-a-time";
    sendRpc({ type: "set_follow_up_mode", mode: current === "all" ? "one-at-a-time" : "all" });
    return true;
  }
  if (action === "abort-retry") {
    sendRpc({ type: "abort_retry" });
    return true;
  }
  if (action === "background") {
    openSheet("background");
    return true;
  }
  if (action === "refresh-background") {
    state.backgroundLoading = true;
    state.backgroundError = null;
    sendRpc({ type: "background_calls" });
    renderSheet();
    return true;
  }
  if (action === "abort-background") {
    const callId = button.getAttribute("data-call-id");
    if (callId) sendRpc({ type: "abort_background", callId });
    return true;
  }
  if (action === "abort-all-background") {
    sendRpc({ type: "abort_all_background" });
    return true;
  }
  if (action === "cycle-model") return sendRpc({ type: "cycle_model" }), true;
  if (action === "cycle-thinking") return sendRpc({ type: "cycle_thinking_level" }), true;
  if (action === "rename-session") {
    state.renamingSession = true;
    state.sessionNameDraft = state.snapshotState?.sessionName || "";
    renderSheet();
    focusSessionNameInput();
    return true;
  }
  if (action === "cancel-session-name") {
    state.renamingSession = false;
    state.sessionNameDraft = "";
    renderSheet();
    return true;
  }
  if (action === "save-session-name") return saveSessionName(), true;
  if (action === "catalog-more") {
    if (state.socket?.readyState === WebSocket.OPEN && state.catalogNextCursor) {
      state.catalogAppending = true;
      state.socket.send(JSON.stringify({
        kind: "sessions/list",
        cursor: state.catalogNextCursor,
        limit: 50,
      }));
    }
    return true;
  }
  if (action === "more-sessions") {
    state.sessionListLimit = Math.min((state.sessionListLimit || 12) + 25, 500);
    renderSheet();
    return true;
  }
  if (action === "show-subagents") {
    state.showSubagents = true;
    sendRpc({ type: "phone_list_sessions", includeSubagents: true });
    return true;
  }
  if (action === "refresh-sessions") {
    sendRpc({ type: "phone_list_sessions", includeSubagents: Boolean(state.showSubagents) });
    return true;
  }

  const pickWorkspace = button.getAttribute("data-pick-workspace");
  if (pickWorkspace !== null) {
    state.newSessionWorkspace = pickWorkspace;
    state.newSessionBrowsing = false;
    state.browseResult = null;
    state.browseLoading = false;
    renderSheet();
    return true;
  }

  const browsePath = button.getAttribute("data-browse-path");
  if (browsePath) {
    state.browseLoading = true;
    state.browseResult = { ...(state.browseResult || {}), path: browsePath };
    sendRpc({ type: "phone_browse_dirs", path: browsePath });
    renderSheet();
    return true;
  }

  const preferredProvider = button.getAttribute("data-newtask-model-provider");
  const preferredId = button.getAttribute("data-newtask-model-id");
  if (preferredProvider && preferredId) {
    const match = (state.models || []).find((model) => model.provider === preferredProvider && model.id === preferredId);
    state.preferredModel = match
      ? { provider: match.provider, id: match.id, name: match.name || match.id }
      : { provider: preferredProvider, id: preferredId };
    renderSheet();
    return true;
  }

  const newTaskMode = button.getAttribute("data-newtask-mode");
  if (newTaskMode !== null) {
    state.newSessionMode = newTaskMode && newTaskMode !== "normal" ? newTaskMode : "";
    renderSheet();
    return true;
  }

  const sessionMode = button.getAttribute("data-set-session-mode");
  if (sessionMode !== null) {
    if (requestModeSwitch(sessionMode)) showToast(`Switching mode to ${sessionMode}…`);
    return true;
  }

  const thinkingLevel = button.getAttribute("data-thinking-level");
  if (thinkingLevel) return sendRpc({ type: "set_thinking_level", level: thinkingLevel }), true;

  const answerId = button.getAttribute("data-ui-answer-id");
  if (answerId) {
    const confirm = button.getAttribute("data-ui-answer-confirm");
    const cancelled = button.getAttribute("data-ui-answer-cancel") === "true";
    const submit = button.getAttribute("data-ui-answer-submit") === "true";
    let ok;
    if (cancelled) {
      ok = answerUiRequest(answerId, { cancelled: true });
    } else if (submit) {
      // The input/editor field in the same card carries the text.
      const field = document.querySelector(`[data-ui-answer-input="${CSS.escape(answerId)}"]`);
      ok = answerUiRequest(answerId, { value: field ? field.value : "" });
    } else if (confirm !== null) {
      ok = answerUiRequest(answerId, { confirmed: confirm === "true" });
    } else {
      ok = answerUiRequest(answerId, { value: button.getAttribute("data-ui-answer-value") || "" });
    }
    if (!ok) showToast("This request is no longer waiting.", "error");
    else showToast(cancelled ? "Cancelled." : confirm === "false" ? "Denied." : "Answer sent.");
    return true;
  }

  const fileDir = button.getAttribute("data-file-dir");
  if (fileDir !== null) {
    state.filesPath = fileDir;
    state.filesRead = null;
    state.filesError = null;
    state.filesLoading = true;
    sendRpc({ type: "phone_list_dir", path: fileDir });
    renderSheet();
    return true;
  }
  const fileOpen = button.getAttribute("data-file-open");
  if (fileOpen !== null) {
    state.filesError = null;
    sendRpc({ type: "phone_read_file", path: fileOpen });
    return true;
  }

  const modelProvider = button.getAttribute("data-model-provider");
  const modelId = button.getAttribute("data-model-id");
  if (modelProvider && modelId) return sendRpc({ type: "set_model", provider: modelProvider, modelId }), true;

  const runLocalCommand = button.getAttribute("data-run-local-command");
  if (runLocalCommand) return handleRunLocalCommand(runLocalCommand), true;

  const runCommand = button.getAttribute("data-run-command");
  if (runCommand) return handleInsertRunCommand(runCommand), true;

  const activeSessionId = button.getAttribute("data-active-session-id");
  if (activeSessionId) return handleSelectActiveSession(activeSessionId), true;

  const sessionPath = button.getAttribute("data-session-path");
  if (sessionPath) {
    if (sendRpc({ type: "switch_session", sessionPath })) {
      state.pendingLatestScroll = true;
      state.pendingLatestSessionId = null;
      closeAllPages();
    }
    return true;
  }

  const openBranchEntry = button.getAttribute("data-open-branch-entry");
  if (openBranchEntry) return sendRpc({ type: "phone_open_branch_path", entryId: openBranchEntry }), true;

  const forkEntry = button.getAttribute("data-fork-entry");
  if (forkEntry) return sendRpc({ type: "fork", entryId: forkEntry }), true;

  return false;
}

function refreshSheet() {
  refreshAll();
}

function handleNewParentSession() {
  if (!prepareParentSessionNew()) return;
  closeSheet();
}

function handleSpawnActiveSession() {
  if (!prepareSessionSpawn()) return;
  closeSheet();
}

function handleRunLocalCommand(runLocalCommand) {
  const result = tryHandleLocalCommand(`/${runLocalCommand}`, { hasAttachments: state.attachments.length > 0 });
  if (result === "handled") {
    el.promptInput.value = "";
    autoResizeTextarea();
    renderCommandSuggestions();
  }
}

function handleInsertRunCommand(runCommand) {
  const commandName = runCommand.replace(/^\//, "").trim();
  if (commandName) {
    insertSlashCommand(commandName);
  } else {
    el.promptInput.value = `${runCommand} `;
    autoResizeTextarea();
    renderCommandSuggestions();
    el.promptInput.focus();
  }
  closeSheet();
}

function handleSelectActiveSession(activeSessionId) {
  if (!prepareSessionSelection(activeSessionId)) return showToast("Not connected to Pi.", "error");
  closeAllPages();
}

/**
 * Focus the rename field and select the existing name, so the common case
 * ("replace it") needs no second gesture.
 *
 * The input is re-created on every `renderSheet()`, so this must run after the
 * render rather than being wired at construction time.
 */
function focusSessionNameInput() {
  const input = el.sheetContent.querySelector("#session-name-input");
  if (!(input instanceof HTMLInputElement)) return;
  input.focus();
  input.select();
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      saveSessionName();
    } else if (event.key === "Escape") {
      event.preventDefault();
      state.renamingSession = false;
      state.sessionNameDraft = "";
      renderSheet();
    }
  });
}

/**
 * Send the rename and close the composer.
 *
 * Choosing the same name is a no-op rather than a round trip, and an empty name
 * is refused here because the host errors on it anyway — the local message is
 * the one that keeps the field open so the user can fix it.
 */
function saveSessionName() {
  // Enter in the name field and the Save button both dispatch this; without a
  // guard the same rename went out twice and produced two toasts.
  if (state.sessionNameSaving) return;
  const input = el.sheetContent.querySelector("#session-name-input");
  const name = input instanceof HTMLInputElement ? input.value.trim() : "";
  if (!name) {
    showToast("Enter a session name first.", "error");
    return;
  }
  if (name === (state.snapshotState?.sessionName || "").trim()) {
    state.renamingSession = false;
    state.sessionNameDraft = "";
    renderSheet();
    return;
  }
  state.sessionNameSaving = true;
  sendRpc({ type: "set_session_name", name });
  window.setTimeout(() => { state.sessionNameSaving = false; }, 800);
  state.renamingSession = false;
  state.sessionNameDraft = "";
  renderSheet();
}
