import { loadOfflineQueue, prepareSessionSelection } from "./commands.js";
import { refreshDevices } from "./devices.js";
import { escapeHtml, formatDateTime, sessionDisplayLabel, sessionShortLabel } from "./formatters.js";
import { icon } from "./icons.js";
import { setPushEnabled } from "./notifications.js";
import { closeAllPages, openSheet } from "./sheet-navigation.js";
import { state } from "./state.js";
import { sendRpc } from "./transport.js";
import { openTokenModal, storeToken } from "./ui.js";

let deviceRefreshTimer = 0;
let lastDeviceRequestAt = 0;

export function scheduleDeviceRefresh(delayMs = 400) {
  clearTimeout(deviceRefreshTimer);
  deviceRefreshTimer = setTimeout(() => {
    deviceRefreshTimer = 0;
    void refreshDevices()
      .then(() => renderSidebar())
      .catch(() => {});
  }, delayMs);
}

export function initializeShell() {
  document.querySelector("#sidebar-sessions")?.addEventListener("click", (event) => {
    const target = event.target;
    if (!(target instanceof Element) || !target.closest("[data-sidebar-new-session]")) return;
    closeAllPages();
    openSheet("new-session");
    toggleSidebar(false);
  });
  document.querySelector("#sidebar-devices")?.addEventListener("click", (event) => {
    const target = event.target;
    if (!(target instanceof Element) || !target.closest("[data-sidebar-device]")) return;
    toggleSidebar(false);
    openSheet("devices");
  });
  document.querySelector("#sidebar-user")?.addEventListener("click", () => {
    toggleSidebar(false);
    openSheet("settings");
  });
  // The topbar title and the composer's model chip are wired in bindings.js
  // (they toggle popovers rather than opening pages).
  document.querySelector("#sidebar-close-button")?.addEventListener("click", () => toggleSidebar(false));
  document.querySelector("#sidebar-scrim")?.addEventListener("click", () => toggleSidebar(false));
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && state.sidebarOpen) toggleSidebar(false);
  });
  window.addEventListener("resize", () => toggleSidebar(state.sidebarOpen), { passive: true });
  window.addEventListener("pi-phone-connected", () => {
    loadOfflineQueue();
    scheduleDeviceRefresh(800);
  });
  window.addEventListener("pi-phone-disconnected", () => {
    loadOfflineQueue();
  });
  openSessionFromNotification();
  // Notification clicks: the service worker posts here when the app is already
  // open; an in-page Notification (fallback) dispatches the window event.
  window.addEventListener("pi-phone-open-session", (event) => {
    const sessionId = event.detail?.sessionId;
    if (sessionId) openSessionFromNotification(sessionId);
  });
  if (navigator.serviceWorker) {
    navigator.serviceWorker.addEventListener("message", (event) => {
      if (event.data?.type !== "pi-phone-notify-click") return;
      const sessionId = event.data.sessionId;
      if (!sessionId) return;
      openSessionFromNotification(sessionId);
    });
  }
  if (state.token) {
    void refreshDevices()
      .then(() => renderSidebar())
      .catch(() => {});
  }
  toggleSidebar(false);
  renderSidebar();
}

function openSessionFromNotification(explicitSessionId) {
  let sessionId = explicitSessionId || null;
  if (!sessionId) {
    try {
      sessionId = new URLSearchParams(window.location.search).get("session") || null;
      if (sessionId) {
        const url = new URL(window.location.href);
        url.searchParams.delete("session");
        window.history.replaceState(null, "", `${url.pathname}${url.search}${url.hash}`);
      }
    } catch {
      sessionId = null;
    }
  }
  if (!sessionId) return;
  closeAllPages();
  if (state.socket?.readyState === WebSocket.OPEN && state.activeSessions.some((session) => session.id === sessionId)) {
    prepareSessionSelection(sessionId);
    return;
  }
  // Cold start: the catalog handler opens it as soon as the row arrives.
  state.pendingOpenSessionId = sessionId;
}

export function toggleSidebar(force) {  const sidebar = document.querySelector("#app-sidebar");
  const scrim = document.querySelector("#sidebar-scrim");
  const trigger = document.querySelector("#session-sidebar-button");
  if (!sidebar) return;
  const mobile = window.matchMedia("(max-width: 900px)").matches;
  const open = typeof force === "boolean" ? force : !sidebar.classList.contains("open");
  sidebar.classList.toggle("open", open);
  scrim?.classList.toggle("hidden", !open);
  trigger?.setAttribute("aria-expanded", String(open));
  if (mobile) {
    sidebar.inert = !open;
    sidebar.setAttribute("aria-hidden", String(!open));
    document.body.classList.toggle("sidebar-open", open);
  } else {
    sidebar.inert = false;
    sidebar.removeAttribute("aria-hidden");
    document.body.classList.remove("sidebar-open");
  }
  state.sidebarOpen = open;
}

export async function logout() {
  // Unsubscribe BEFORE clearing the credential: the DELETE needs the token.
  // Best effort and bounded by the push helper's own error handling, so a
  // browser without a service worker (or an offline relay) still logs out.
  await setPushEnabled(false).catch(() => {});
  closeAllPages();
  state.manuallyClosed = true;
  try {
    state.socket?.close();
  } catch {
    // ignore
  }
  state.socket = null;
  state.token = "";
  storeToken("", state.serverBase);
  toggleSidebar(false);
  openTokenModal();
}

function filterSidebarSessions(sessions, query) {
  const needle = String(query || "").trim().toLowerCase();
  if (!needle) return sessions;
  return sessions.filter((session) =>
    [sessionDisplayLabel(session), session.label, session.localId, session.model?.name]
      .filter(Boolean)
      .join(" ")
      .toLowerCase()
      .includes(needle));
}

function sidebarSessionRows(sessions, activeSessionId) {
  const devices = state.devices || [];
  // A reload can render the first catalog before the device list arrives; ask
  // for it once instead of falling through to a nameless meta line.
  if (sessions.some((session) => {
    const deviceId = String(session.deviceId || String(session.id || "").split(":")[0]);
    return deviceId && !devices.some((device) => device.id === deviceId);
  }) && Date.now() - lastDeviceRequestAt > 5000) {
    lastDeviceRequestAt = Date.now();
    scheduleDeviceRefresh(200);
  }
  return sessions.map((session) => {
    const offline = session.online === false;
    const deviceId = String(session.deviceId || String(session.id || "").split(":")[0]);
    const device = devices.find((entry) => entry.id === deviceId);
    const status = offline
      ? "offline"
      : session.isStreaming
        ? "working"
        : session.hasPendingUiRequest
          ? "needs input"
          : "";
    const fullLabel = sessionDisplayLabel(session);
    const shortLabel = sessionShortLabel(session);
    const deviceLabel = device?.name && device.name !== shortLabel ? device.name : "";
    const meta = [deviceLabel, status || session.model?.name || ""]
      .filter(Boolean)
      .join(" · ");
    return `
    <button type="button" class="sidebar-session${session.id === activeSessionId ? " current" : ""}" data-sidebar-session="${escapeHtml(session.id)}" title="${escapeHtml(fullLabel)}">
      <span class="sidebar-session-dot ${offline ? "offline" : session.hasPendingUiRequest ? "attention" : "online"}" aria-hidden="true"></span>
      <span class="sidebar-session-title">${escapeHtml(shortLabel)}</span>
      <span class="sidebar-session-meta">${escapeHtml(meta)}</span>
    </button>`;
  }).join("");
}

function bindSidebarSessionRows(node) {
  for (const button of node.querySelectorAll("[data-sidebar-session]")) {
    button.addEventListener("click", () => {
      closeAllPages();
      prepareSessionSelection(button.dataset.sidebarSession);
      if (window.matchMedia("(max-width: 900px)").matches) toggleSidebar(false);
    });
  }
}

export function renderSidebar() {
  const user = state.serverStatus?.user || state.status?.user || state.health?.user || null;
  const userNode = document.querySelector("#sidebar-user");
  if (userNode) {
    const username = user?.displayName || user?.username || "Not signed in";
    const server = (() => {
      try {
        return new URL(state.serverBase).host;
      } catch {
        return "";
      }
    })();
    const initial = escapeHtml(String(username).trim().charAt(0).toUpperCase() || "?");
    userNode.innerHTML = `
      <span class="sidebar-user-avatar ${state.socket?.readyState === WebSocket.OPEN ? "online" : ""}" aria-hidden="true">${initial}</span>
      <span class="sidebar-user-copy">
        <strong>${escapeHtml(username)}</strong>
        <small>${escapeHtml(server)}</small>
      </span>
    `;
  }

  const navNode = document.querySelector("#sidebar-nav");
  if (navNode) {
    const sessions = state.activeSessions || [];
    // Catalog rows keep their last reported flags when a device goes offline;
    // an offline session cannot be working or waiting for input, so the
    // Activity counters only consider live rows.
    const liveSessions = sessions.filter((session) => session.online !== false);
    const pendingIds = new Set(
      liveSessions.filter((session) => session.hasPendingUiRequest).map((session) => session.id),
    );
    for (const request of state.uiRequests || []) {
      const match = request.workerId === "parent-session"
        ? liveSessions.find((session) => session.kind === "parent")
        : liveSessions.find((session) => session.localId === request.workerId);
      if (match) pendingIds.add(match.id);
    }
    const pending = pendingIds.size;
    const modePending = [...(state.modeApprovalsBySession || new Map())]
      .filter(([sessionId]) => liveSessions.some((session) => session.id === sessionId))
      .reduce((count, [, approvals]) => count + (approvals?.length || 0), 0);
    const totalPending = pending + modePending;
    const working = liveSessions.filter((session) => session.isStreaming && !session.hasPendingUiRequest).length;
    const meta = [totalPending ? `${totalPending} waiting` : "", working ? `${working} working` : ""]
      .filter(Boolean)
      .join(" · ");
    navNode.innerHTML = `
      <div class="sidebar-section-head"><span>Activity</span></div>
      <div class="sidebar-list">
        <button type="button" class="sidebar-session" data-sidebar-page="tasks">
          <span class="sidebar-session-title">Tasks</span>
          <span class="sidebar-session-meta sidebar-nav-meta">${escapeHtml(meta || "All clear")}</span>
        </button>
        <button type="button" class="sidebar-session${totalPending ? " attention" : ""}" data-sidebar-page="approvals">
          <span class="sidebar-session-title">Approvals</span>
          ${totalPending
            ? `<span class="sidebar-badge" aria-label="${totalPending} waiting">${totalPending}</span>`
            : '<span class="sidebar-session-meta">None pending</span>'}
        </button>
      </div>
    `;
    for (const button of navNode.querySelectorAll("[data-sidebar-page]")) {
      button.addEventListener("click", () => {
        closeAllPages();
        openSheet(button.dataset.sidebarPage);
        if (window.matchMedia("(max-width: 900px)").matches) toggleSidebar(false);
      });
    }
  }

  const sessionsNode = document.querySelector("#sidebar-sessions");
  if (sessionsNode) {
    // The sidebar re-renders on every catalog/snapshot push; keep the filter
    // input focused across those rebuilds.
    const filterWasFocused = document.activeElement?.id === "sidebar-session-filter";
    const filterSelection = filterWasFocused
      ? { start: document.activeElement.selectionStart, end: document.activeElement.selectionEnd }
      : null;
    // The sidebar is the live-session list. A device that is not resident
    // (stopped via /phone-stop or simply not running) belongs on the Devices
    // page; its offline rows must not crowd the five-slot live list. The one
    // exception is the session being viewed: dropping it would leave the
    // drawer with no `current` row while the topbar still names it.
    const offlineCount = (state.activeSessions || []).filter((session) => session.online === false).length;
    const sortedSessions = [...(state.activeSessions || [])]
      .filter((session) => session.online !== false || session.id === state.activeSessionId)
      .sort((left, right) => {
        const leftCurrent = left.id === state.activeSessionId ? 1 : 0;
        const rightCurrent = right.id === state.activeSessionId ? 1 : 0;
        if (leftCurrent !== rightCurrent) return rightCurrent - leftCurrent;
        return String(left.label || "").localeCompare(String(right.label || ""));
      });
    const renderList = (node, query) => {
      const matched = filterSidebarSessions(sortedSessions, query);
      node.innerHTML = !sortedSessions.length
        ? `<div class="sidebar-empty">No live sessions.${offlineCount ? `<br />${offlineCount} offline — open the Devices page.` : ""}<br />Run <code>/phone-start</code> on your computer.</div>`
        : matched.length
          ? sidebarSessionRows(matched, state.activeSessionId)
          : '<div class="sidebar-empty">No sessions match this filter.</div>';
      bindSidebarSessionRows(node);
    };
    const previousList = sessionsNode.querySelector("#sidebar-session-list");
    const previousScroll = previousList?.scrollTop || 0;
    sessionsNode.innerHTML = `
      <div class="sidebar-section-head">
        <span>Sessions</span>
        <button type="button" class="sidebar-plus" data-sidebar-new-session="1" aria-label="New session" title="New session">${icon("plus")}</button>
      </div>
      <label class="sidebar-filter">
        <input id="sidebar-session-filter" class="sidebar-filter-input" type="search"
          value="${escapeHtml(state.sidebarSessionQuery || "")}" placeholder="Filter sessions…"
          autocomplete="off" autocapitalize="none" spellcheck="false" />
      </label>
      <div class="sidebar-list" id="sidebar-session-list"></div>
      ${
        state.catalogHasMore
          ? '<button type="button" class="sidebar-more" data-sidebar-more="1">Load more sessions</button>'
          : ""
      }
    `;
    const listNode = sessionsNode.querySelector("#sidebar-session-list");
    if (listNode) {
      renderList(listNode, state.sidebarSessionQuery);
      listNode.scrollTop = previousScroll;
    }
    if (filterWasFocused) {
      const next = sessionsNode.querySelector("#sidebar-session-filter");
      if (next instanceof HTMLInputElement) {
        next.focus();
        const start = filterSelection?.start ?? next.value.length;
        const end = filterSelection?.end ?? start;
        try { next.setSelectionRange(start, end); } catch { /* search inputs may reject it */ }
      }
    }
    sessionsNode.querySelector("[data-sidebar-more]")?.addEventListener("click", () => {
      if (state.socket?.readyState === WebSocket.OPEN && state.catalogNextCursor) {
        state.catalogAppending = true;
        state.socket.send(
          JSON.stringify({
            kind: "sessions/list",
            cursor: state.catalogNextCursor,
            limit: 50,
          }),
        );
      }
    });
    // Filtering re-renders only the list, so the input keeps focus and caret.
    sessionsNode.querySelector("#sidebar-session-filter")?.addEventListener("input", (event) => {
      const value = event.target.value;
      state.sidebarSessionQuery = value;
      try {
        localStorage.setItem("pi-phone-sidebar-filter", value);
      } catch {
        // ignore storage failures
      }
      if (listNode) renderList(listNode, value);
    });
  }

  const devicesNode = document.querySelector("#sidebar-devices");
  if (devicesNode) {
    const devices = state.devices || [];
    const online = devices.filter((device) => device.online).length;
    devicesNode.innerHTML = `
      <details class="sidebar-devices" ${state.devicesExpanded ? "open" : ""}>
        <summary class="sidebar-section-head">
          <span>Devices</span>
          <span class="sidebar-count">${online}/${devices.length}</span>
        </summary>
        <div class="sidebar-list">
          ${
            devices.length
              ? devices
                  .map(
                    (device) => `
                <button type="button" class="sidebar-device" data-sidebar-device="${escapeHtml(device.id)}">
                  <span class="sidebar-device-main">
                    <strong>${escapeHtml(device.name || device.id)}</strong>
                    <small>${escapeHtml(device.platform || "unknown")}${device.lastSeenAt ? ` · ${escapeHtml(formatDateTime(device.lastSeenAt))}` : ""}</small>
                  </span>
                  <span class="sidebar-device-state ${device.online ? "online" : "offline"}">${device.online ? "online" : "offline"}</span>
                </button>`,
                  )
                  .join("")
              : '<div class="sidebar-empty">No devices yet.</div>'
          }
        </div>
      </details>
    `;
    devicesNode.querySelector("details")?.addEventListener("toggle", (event) => {
      state.devicesExpanded = event.target.open;
    });
  }
}
