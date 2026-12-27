import { pageSubtitleFor, pageTitleFor, renderSheet } from "./sheets-view.js";
import { el, state } from "./state.js";
import { refreshAll, requestModeApprovals, requestModels, requestModes, sendRpc } from "./transport.js";
import { renderHeader } from "./ui.js";
import { requestFullTranscript } from "./full-transcript.js";

let chatScrollY = 0;
if ("scrollRestoration" in history) history.scrollRestoration = "manual";

/**
 * Pages replace the old modal sheets: the sidebar stays put and the center
 * column swaps between transcript and settings/devices/session views.
 */
export function openSheet(mode = "settings") {
  const wasHidden = el.pageView.classList.contains("hidden");
  if (wasHidden) chatScrollY = window.scrollY;
  enter(mode, true);
  if (wasHidden) {
    history.pushState({ piPhonePage: mode }, "");
  }
}

export function backPage() {
  if (state.pageStack.length > 0) {
    closeSheet();
    return;
  }
  history.back();
}

export function closeAllPages() {
  state.pageStack = [];
  chatScrollY = 0;
  closeSheet();
}

export function closeSheet() {
  const previous = state.pageStack.pop();
  if (previous) {
    enter(previous, false);
    return;
  }
  state.sheetMode = null;
  state.pageTitle = "";
  el.pageView.classList.add("hidden");
  el.pageBackButton.classList.add("hidden");
  el.chatView.classList.remove("hidden");
  document.body.classList.remove("page-open");
  renderHeader();
  // Returning from a page should land where the reader left the transcript,
  // not at the top of a long conversation. The chat view has to be laid out
  // first; restoring in the same frame can clamp the scroll to 0.
  const restoreChatScroll = () => {
    if (!el.chatView.classList.contains("hidden")) {
      window.scrollTo({ top: chatScrollY, behavior: "auto" });
    }
  };
  requestAnimationFrame(() => requestAnimationFrame(restoreChatScroll));
  window.setTimeout(restoreChatScroll, 120);
}

window.addEventListener("popstate", () => {
  if (!el.pageView.classList.contains("hidden")) {
    state.pageStack = [];
    closeSheet();
  }
});

function enter(mode, push) {
  const pageVisible = !el.pageView.classList.contains("hidden");
  if (push && pageVisible && state.sheetMode && state.sheetMode !== mode) {
    state.pageStack.push(state.sheetMode);
  }
  if (!pageVisible && push) {
    state.pageStack = [];
  }
  state.sheetMode = mode;
  el.chatView.classList.add("hidden");
  el.pageView.classList.remove("hidden");
  el.pageBackButton.classList.remove("hidden");
  document.body.classList.add("page-open");
  renderSheet();
  el.pageSubtitle.textContent = pageSubtitleFor(mode);
  state.pageTitle = pageTitleFor(mode);
  renderHeader();
  window.scrollTo({ top: 0, behavior: "auto" });
  requestAnimationFrame(() => {
    if (!el.pageView.classList.contains("hidden")) window.scrollTo({ top: 0, behavior: "auto" });
  });

  if (mode === "actions") sendRpc({ type: "get_session_stats" });
  if (mode === "tasks" || mode === "approvals") refreshAll();
  if (mode === "approvals") requestModeApprovals();
  if (mode === "actions" || mode === "mode") {
    if (!state.modes.length && state.socket?.readyState === WebSocket.OPEN) requestModes();
  }
  if (mode === "new-session") {
    // Only show "Loading…" while a request can actually complete; offline
    // pages explain that nothing is connected instead of spinning forever.
    if (state.socket?.readyState !== WebSocket.OPEN) {
      state.modelsLoading = false;
      state.modelsError = "Not connected to Pi.";
    } else if (!state.activeSessionId) {
      state.modelsLoading = false;
      state.modelsError = null;
    } else {
      requestModels();
    }
    renderSheet();
  }
  if (mode === "new-session") {
    if (!state.newSessionWorkspace) {
      const activeDeviceId = String(state.activeSessionId || "").split(":")[0];
      const workspaces = (state.workspaces || []).filter((workspace) =>
        !activeDeviceId || String(workspace.deviceId || "") === activeDeviceId);
      state.newSessionWorkspace = state.snapshotState?.cwd ||
        workspaces.find((workspace) => workspace.isDefault)?.path ||
        workspaces[0]?.path ||
        "";
    }
    if (!state.modes.length && state.socket?.readyState === WebSocket.OPEN) requestModes();
    renderSheet();
  }
  if (mode === "commands") sendRpc({ type: "get_commands" });
  if (mode === "files") {
    state.filesLoading = true;
    state.filesRead = null;
    state.filesError = null;
    sendRpc({ type: "phone_list_dir", path: state.filesPath || "" });
    renderSheet();
  }
  if (mode === "shell") renderSheet();
  if (mode === "background") {
    state.backgroundLoading = true;
    state.backgroundError = null;
    renderSheet();
    sendRpc({ type: "background_calls" });
  }
  if (mode === "sessions" || mode === "active-sessions") {
    // Reset the unified panel's transient state on each open so a previous
    // search does not silently hide sessions.
    state.sessionsLoading = true;
    state.sessionQuery = "";
    state.sessionListLimit = 12;
    renderSheet();
    if (!sendRpc({ type: "phone_list_sessions", includeSubagents: Boolean(state.showSubagents) })) {
      state.sessionsLoading = false;
      renderSheet();
    }
  }
  if (mode === "tree") requestTree();
  if (mode === "review") requestReview();
  if (mode === "search") {
    const stale = !state.fullTranscript || state.fullTranscriptSessionId !== state.activeSessionId || (state.totalMessageCount > 0 && state.fullTranscript.length !== state.totalMessageCount);
    if (stale && !state.fullTranscriptLoading) {
      requestFullTranscript("search");
      renderSheet();
    }
  }
}

/**
 * Load the full transcript once for the Review page. `get_messages` is the
 * only RPC that returns the whole transcript (the chat's snapshot is a
 * 60-message window), so the response handler hands it to review.js and does
 * not replace the chat transcript while the Review page is open.
 */
const REVIEW_REQUEST_TIMEOUT_MS = 15000;

export function clearReviewRequest() {
  if (!state.reviewRequestTimer) return;
  clearTimeout(state.reviewRequestTimer);
  state.reviewRequestTimer = null;
}

export function requestReview() {
  clearReviewRequest();
  state.reviewLoading = true;
  state.reviewError = null;
  if (!sendRpc({ type: "get_messages" })) {
    state.reviewLoading = false;
    state.reviewError = "Not connected to Pi.";
    renderSheet();
    return false;
  }
  state.reviewRequestTimer = setTimeout(() => {
    state.reviewRequestTimer = null;
    if (!state.reviewLoading) return;
    state.reviewLoading = false;
    state.reviewError = "The agent did not answer in 15s. It may be busy; retry when it is responsive.";
    renderSheet();
  }, REVIEW_REQUEST_TIMEOUT_MS);
  renderSheet();
  return true;
}

/**
 * Load the session tree, with a client-side deadline.
 *
 * The relay answers a forwarded RPC with `server/error` only after ~90s, and a
 * wedged/very busy agent never answers at all. Without this timer the Tree
 * page would say "Loading tree…" forever; after `TREE_REQUEST_TIMEOUT_MS` it
 * shows the error and a retry button instead.
 */
const TREE_REQUEST_TIMEOUT_MS = 15000;

export function requestTree() {
  if (state.treeRequestTimer) {
    clearTimeout(state.treeRequestTimer);
    state.treeRequestTimer = null;
  }
  state.treeLoading = true;
  state.treeError = null;
  if (!sendRpc({ type: "phone_get_tree" })) {
    state.treeLoading = false;
    state.treeError = "Not connected to Pi.";
    renderSheet();
    return false;
  }
  state.treeRequestTimer = setTimeout(() => {
    state.treeRequestTimer = null;
    if (!state.treeLoading) return;
    state.treeLoading = false;
    state.treeError = "The agent did not answer in 15s. It may be busy; retry when it is responsive.";
    renderSheet();
  }, TREE_REQUEST_TIMEOUT_MS);
  renderSheet();
  return true;
}
