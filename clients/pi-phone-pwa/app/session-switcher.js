// Topbar session switcher: a searchable popover over live sessions and the
// project's saved sessions, so switching a session never leaves the transcript.
// The full Sessions page stays one tap away in the footer.

import { prepareSessionSelection } from "./commands.js";
import { escapeHtml, sessionDisplayLabel, sessionSavedLabel, sessionShortLabel } from "./formatters.js";
import { icon } from "./icons.js";
import { closeAllPages, openSheet } from "./sheet-navigation.js";
import { el, state } from "./state.js";
import { sendRpc } from "./transport.js";
import { showToast } from "./ui.js";

function node() {
  return el.sessionSwitcher || document.getElementById("session-switcher");
}

function isOpen() {
  return Boolean(state.sessionSwitcherOpen && node() && !node().classList.contains("hidden"));
}

function matches(session, query) {
  if (!query) return true;
  return [session.name, session.label, session.firstMessage, session.id, session.model?.name]
    .filter(Boolean)
    .join(" ")
    .toLowerCase()
    .includes(query);
}

function relativeTime(value) {
  const timestamp = Number(value);
  if (!Number.isFinite(timestamp) || timestamp <= 0) return "";
  const delta = Math.max(0, Date.now() - timestamp);
  if (delta < 60_000) return "just now";
  if (delta < 3_600_000) return `${Math.floor(delta / 60_000)}m ago`;
  if (delta < 86_400_000) return `${Math.floor(delta / 3_600_000)}h ago`;
  return `${Math.floor(delta / 86_400_000)}d ago`;
}

function liveRow(session) {
  const current = session.id === state.activeSessionId;
  // Offline rows keep the flags from their last live status; showing those as
  // "needs input"/"working" would be stale, so offline wins.
  const offline = session.online === false;
  const status = offline
    ? "offline"
    : session.hasPendingUiRequest
      ? "needs input"
      : session.isStreaming
        ? "working"
        : session.model?.name || "idle";
  const deviceId = String(session.id || "").split(":")[0];
  const device = (state.devices || []).find((entry) => entry.id === deviceId);
  const shortLabel = sessionShortLabel(session);
  const deviceLabel = device?.name && device.name !== shortLabel ? device.name : "";
  return `
    <button type="button" class="switcher-row${current ? " is-current" : ""}"
      data-switch-live="${escapeHtml(session.id)}" role="option" aria-selected="${current}" title="${escapeHtml(sessionDisplayLabel(session))}">
      <span class="switcher-dot ${offline ? "offline" : session.hasPendingUiRequest ? "attention" : "online"}" aria-hidden="true"></span>
      <span class="switcher-main">
        <span class="switcher-title">${escapeHtml(shortLabel)}</span>
        <span class="switcher-meta">${escapeHtml([deviceLabel, status, session.kind === "parent" ? "cli" : "parallel"].filter(Boolean).join(" · "))}</span>
      </span>
      <span class="switcher-check">${current ? icon("check") : ""}</span>
    </button>
  `;
}

function savedRow(session) {
  const meta = [relativeTime(session.modified), session.sizeBytes ? `${Math.round(session.sizeBytes / 1024)}K` : ""]
    .filter(Boolean).join(" · ");
  return `
    <button type="button" class="switcher-row" data-switch-saved="${escapeHtml(session.path)}">
      <span class="switcher-dot saved" aria-hidden="true"></span>
      <span class="switcher-main">
        <span class="switcher-title">${escapeHtml(sessionSavedLabel(session))}</span>
        <span class="switcher-meta">${escapeHtml(meta)}</span>
      </span>
    </button>
  `;
}

export function renderSessionSwitcher() {
  const root = node();
  if (!root) return;
  const query = String(state.sessionSwitcherQuery || "").trim().toLowerCase();
  // Same rule as the sidebar (app/shell.js): a session whose device is gone is
  // not live. Keep only the session being viewed, even if it reads offline.
  const live = (state.activeSessions || [])
    .filter((session) => session.online !== false || session.id === state.activeSessionId)
    .filter((session) => matches(session, query));
  const saved = (state.sessions || []).filter((session) => matches(session, query)).slice(0, 8);

  const list = el.sessionSwitcherList || root.querySelector("#session-switcher-list");
  if (!list) return;
  list.innerHTML = `
    <div class="switcher-group">
      <div class="switcher-group-head">Live</div>
      ${live.length
        ? live.map(liveRow).join("")
        : '<div class="switcher-note">No live sessions. Run <code>/phone-start</code> on your computer.</div>'}
    </div>
    <div class="switcher-group">
      <div class="switcher-group-head">Saved</div>
      ${state.sessionsLoading
        ? '<div class="switcher-note">Loading…</div>'
        : saved.length
          ? saved.map(savedRow).join("")
          : '<div class="switcher-note">No saved sessions for this project.</div>'}
    </div>
  `;
}

export function openSessionSwitcher() {
  const root = node();
  if (!root) return;
  state.sessionSwitcherOpen = true;
  el.sessionMenuButton?.setAttribute("aria-expanded", "true");
  state.sessionSwitcherQuery = "";
  root.classList.remove("hidden");
  document.body.classList.add("switcher-open");
  renderSessionSwitcher();
  const search = el.sessionSwitcherSearch || root.querySelector("#session-switcher-search");
  search && (search.value = "", search.focus({ preventScroll: true }));
  if (!(state.sessions || []).length && !state.sessionsLoading && state.socket?.readyState === WebSocket.OPEN) {
    state.sessionsLoading = true;
    if (!sendRpc({ type: "phone_list_sessions", includeSubagents: Boolean(state.showSubagents) })) {
      state.sessionsLoading = false;
    }
    renderSessionSwitcher();
  }
}

export function closeSessionSwitcher({ restoreFocus = false } = {}) {
  const root = node();
  state.sessionSwitcherOpen = false;
  el.sessionMenuButton?.setAttribute("aria-expanded", "false");
  state.sessionSwitcherQuery = "";
  root?.classList.add("hidden");
  document.body.classList.remove("switcher-open");
  if (restoreFocus) el.sessionMenuButton?.focus({ preventScroll: true });
}

export function toggleSessionSwitcher() {
  if (isOpen()) closeSessionSwitcher({ restoreFocus: true });
  else openSessionSwitcher();
}

export function handleSessionSwitcherClick(event) {
  const root = node();
  if (!root || !root.contains(event.target)) return false;
  const target = event.target.closest("button");
  if (!target) return false;

  const liveId = target.getAttribute("data-switch-live");
  if (liveId) {
    if (prepareSessionSelection(liveId) !== false) {
      closeSessionSwitcher();
      closeAllPages();
    }
    return true;
  }
  const path = target.getAttribute("data-switch-saved");
  if (path) {
    if (sendRpc({ type: "switch_session", sessionPath: path })) {
      // The snapshot for the incoming session must land on its latest message.
      state.pendingLatestScroll = true;
      state.pendingLatestSessionId = null;
      closeSessionSwitcher();
      closeAllPages();
    }
    return true;
  }
  const action = target.getAttribute("data-switch-action");
  if (action === "all") {
    closeSessionSwitcher();
    openSheet("sessions");
    return true;
  }
  if (action === "actions") {
    closeSessionSwitcher();
    openSheet("actions");
    return true;
  }
  if (action === "new") {
    if (state.socket?.readyState !== WebSocket.OPEN) {
      showToast("Not connected to Pi.", "error");
      return true;
    }
    closeSessionSwitcher();
    openSheet("new-session");
    return true;
  }
  return false;
}

export function sessionSwitcherIsOpen() {
  return isOpen();
}
