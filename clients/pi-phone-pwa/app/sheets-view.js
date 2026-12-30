import { commandCategoryLabel, groupedCommands, selectedCommandCategory, sortCommandCategories, visibleCommandCatalog } from "./command-catalog.js";
import { phoneStartCommand } from "./devices.js";
import { escapeHtml, formatDateTime, formatTokenCount, renderTerminalHtml, sessionDisplayLabel, sessionSavedLabel, sessionShortLabel } from "./formatters.js";
import { hydrateIcons } from "./icons.js";
import { notificationPermission, pushEnabled, pushSupported } from "./notifications.js";
import { transformMessage } from "./messages.js";
import { el, state } from "./state.js";
import { THEME_OPTIONS } from "./theme.js";
import { renderDiffPreview } from "./tool-rendering.js";

function renderStatsSection() {
  if (!state.stats) return '<div class="label">Session stats will appear here after refresh.</div>';
  const tokens = state.stats.tokens || {};

  // Cache economics: providers bill the non-cached input at full price, a
  // cache READ at ~10%, and a cache WRITE at ~125%. The hit rate is the
  // single number that explains why one session costs pennies and another
  // dollars at the same output volume.
  const uncachedInput = Number(tokens.input) || 0;
  const cacheRead = Number(tokens.cacheRead) || 0;
  const cacheWrite = Number(tokens.cacheWrite) || 0;
  const cacheTotal = cacheRead + cacheWrite;
  const hitRate = cacheTotal > 0 ? (cacheRead / cacheTotal) * 100 : null;

  return `
    <div class="stat-grid">
      <div class="stat-chip"><span>Cache hit rate</span><strong>${hitRate != null ? `${hitRate.toFixed(1)}%` : "—"}</strong></div>
      <div class="stat-chip"><span>Input (uncached)</span><strong>${escapeHtml(uncachedInput.toLocaleString())}</strong></div>
      <div class="stat-chip"><span>Cache read</span><strong>${escapeHtml(cacheRead.toLocaleString())}</strong></div>
      <div class="stat-chip"><span>Cache write</span><strong>${escapeHtml(cacheWrite.toLocaleString())}</strong></div>
      <div class="stat-chip"><span>Output</span><strong>${escapeHtml((Number(tokens.output) || 0).toLocaleString())}</strong></div>
      <div class="stat-chip"><span>Output total</span><strong>${escapeHtml(((Number(tokens.output) || 0) + (Number(tokens.reasoning) || 0)).toLocaleString())}</strong></div>
      <div class="stat-chip"><span>Tool calls</span><strong>${escapeHtml(String(state.stats.toolCalls || 0))}</strong></div>
      <div class="stat-chip"><span>Messages</span><strong>${escapeHtml(String(state.stats.totalMessages || 0))}</strong></div>
      <div class="stat-chip"><span>Cost</span><strong>${escapeHtml(state.stats.cost != null ? `$${Number(state.stats.cost).toFixed(4)}` : "—")}</strong></div>
    </div>
  `;
}

/**
 * Inline session rename.
 *
 * The plugin has had `set_session_name` for as long as it has had `fork`, but
 * the PWA never sent it: the name was display-only in three places, so the only
 * way to rename a session was from the machine running it. This is the sender,
 * kept inline in the details block rather than behind another page — the name
 * is right there, and a rename is one field plus one button.
 */
function renderRenameRow(session) {
  const current = String(session.sessionName || "").trim();

  if (!state.renamingSession) {
    return `
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="rename-session">${current ? "Rename session" : "Name this session"}</button>
      </div>
    `;
  }

  // A snapshot can land while the field is open, and `renderSheet` rebuilds this
  // markup from the string. Reading the live input first means an in-progress
  // edit survives that rebuild instead of snapping back to the stored name.
  const live = el.sheetContent?.querySelector("#session-name-input");
  const typed = live instanceof HTMLInputElement ? live.value : null;
  const draft = typed ?? state.sessionNameDraft ?? current;
  return `
    <div class="device-create">
      <input
        id="session-name-input"
        type="text"
        value="${escapeHtml(draft)}"
        placeholder="Session name"
        autocomplete="off"
        autocapitalize="off"
        spellcheck="false"
      />
      <button class="secondary" data-sheet-action="save-session-name">Save</button>
      <button class="secondary" data-sheet-action="cancel-session-name">Cancel</button>
    </div>
    <div class="label">Renames the session for every client, and writes it into the session file.</div>
  `;
}

function renderActionsSheet() {
  const session = state.snapshotState || {};
  const status = state.status || state.health || {};
  const streaming = Boolean(status.isStreaming || session.isStreaming);
  // Runtime toggles: the parent session reports all four in its status and
  // snapshot state; a pool child reports the upstream `get_state` fields, so
  // `autoRetryEnabled` falls back to the locally tracked value. Undefined
  // means "the agent never said otherwise" — the default is on.
  const autoCompactionOn = session.autoCompactionEnabled !== false;
  const autoRetryOn = (session.autoRetryEnabled ?? state.autoRetryEnabled) !== false;
  const steeringMode = session.steeringMode || "one-at-a-time";
  const followUpMode = session.followUpMode || "one-at-a-time";
  const backgroundCount = (state.backgroundCalls || []).length;
  const todoCount = latestTodoTasks().length;

  // Context window + cache rate, from the last usage entry: the numbers that
  // actually explain spend, without opening the stats sheet.
  const contextUsage = session.contextUsage;
  const contextText = contextUsage && Number.isFinite(contextUsage.percent)
    ? `${contextUsage.percent.toFixed(1)}% · ${formatTokenCount(contextUsage.tokens)} / ${formatTokenCount(contextUsage.contextWindow)}`
    : "—";
  const t = state.stats?.tokens || {};
  const cacheTotal = (Number(t.cacheRead) || 0) + (Number(t.cacheWrite) || 0);
  const cacheText = cacheTotal > 0
    ? `${((Number(t.cacheRead) || 0) / cacheTotal * 100).toFixed(1)}% (${formatTokenCount(t.cacheRead)} read)`
    : "—";

  const server = (() => {
    try {
      return new URL(state.serverBase || window.location.origin).host;
    } catch {
      return state.serverBase || "—";
    }
  })();

  // One compact details block replaces the old top-bar info popover.
  const detailRows = [
    ["Directory", status.cwd || "—"],
    ["Session", session.sessionName || session.sessionId || "Current session"],
    ["Model", session.model?.name || session.model?.id || "Default"],
    ["Mode", state.currentMode || state.modeStatus.mode || "—"],
    ["Phase", state.modeStatus.mode_phase || "—"],
    ["Approvals", state.modeStatus.foreman_approvals || "—"],
    ["Thinking", session.thinkingLevel || "—"],
    ["Context", contextText],
    ["Cache hit", cacheText],
    ["State", `${streaming ? "Streaming" : "Idle"} · ${status.controlOwner || "cli"}`],
    ["Server", server],
  ];

  const modelSummary = session.model?.name || session.model?.id || "Default";
  const modeSummary = state.currentMode || "—";
  const thinkingSummary = session.thinkingLevel || "—";
  const savedCount = (state.sessions || []).length;
  const commandCount = visibleCommandCatalog().length;

  const quickActions = [
    ["new-parallel-session", "New session", "plus"],
    ["files", "Files", "folder"],
    ["shell", "Shell", "terminal"],
    ["review", "Review", "edit"],
    ["search", "Search", "search"],
    ["tree", "Tree", "sparkle"],
    ["tasks", "Tasks", "clock"],
    ["approvals", "Approvals", "alert"],
  ];

  return `
    <section class="sheet-section">
      <h3>Quick actions</h3>
      <div class="quick-action-grid">
        ${quickActions.map(([action, label, iconName]) => `
          <button type="button" class="quick-action" data-sheet-action="${action}">
            <span class="quick-action-icon" data-icon="${iconName}" aria-hidden="true"></span>
            <span>${escapeHtml(label)}</span>
          </button>
        `).join("")}
      </div>
      <div class="label">Session: ${escapeHtml(renderTaskCounts())} · Approvals: ${pendingApprovalCount() ? `${pendingApprovalCount()} waiting` : "none"} · Background: ${backgroundCount || "none"}</div>
    </section>

    <section class="sheet-section">
      <h3>Session</h3>
      <div class="detail-list">
        ${detailRows.map(([k, v]) => `
          <div class="detail-row">
            <span class="detail-key">${escapeHtml(k)}</span>
            <span class="detail-val mono">${escapeHtml(v)}</span>
          </div>
        `).join("")}
      </div>
      ${renderRenameRow(session)}
    </section>

    <section class="sheet-section">
      <h3>Runtime</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="compact"${streaming ? " disabled" : ""}>Compact session</button>
        <button class="secondary" data-sheet-action="background">Background calls<span class="action-value">${backgroundCount ? `${backgroundCount}` : "None"}</span></button>
        <button class="secondary" data-sheet-action="toggle-auto-compaction">Auto-compaction<span class="action-value">${autoCompactionOn ? "on" : "off"}</span></button>
        <button class="secondary" data-sheet-action="toggle-auto-retry">Auto-retry<span class="action-value">${autoRetryOn ? "on" : "off"}</span></button>
        <button class="secondary" data-sheet-action="cycle-steering-mode">Steering queue<span class="action-value">${escapeHtml(steeringMode)}</span></button>
        <button class="secondary" data-sheet-action="cycle-follow-up-mode">Follow-up queue<span class="action-value">${escapeHtml(followUpMode)}</span></button>
        <button class="secondary" data-sheet-action="abort-retry"${state.retrying ? "" : " disabled"}>Abort retry${state.retrying ? '<span class="action-value">waiting</span>' : ""}</button>
      </div>
    </section>

    <section class="sheet-section">
      <h3>Agent panels</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="todos">Todos<span class="action-value">${todoCount ? `${todoCount}` : "None"}</span></button>
        <button class="secondary" data-run-command="/plan status">Plan status</button>
        <button class="secondary" data-run-command="/foreman status">Foreman status</button>
      </div>
    </section>

    <section class="sheet-section">
      <h3>Configure</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="models">Model<span class="action-value">${escapeHtml(modelSummary)}</span></button>
        <button class="secondary" data-sheet-action="mode">Mode<span class="action-value">${escapeHtml(modeSummary)}</span></button>
        <button class="secondary" data-sheet-action="thinking">Thinking level<span class="action-value">${escapeHtml(thinkingSummary)}</span></button>
        <button class="secondary" data-sheet-action="commands">Commands &amp; skills<span class="action-value">${commandCount ? `${commandCount}` : ""}</span></button>
        <button class="secondary" data-sheet-action="sessions">Saved sessions<span class="action-value">${savedCount ? `${savedCount}` : ""}</span></button>
      </div>
    </section>

    <section class="sheet-section">
      <h3>Transcript</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="refresh">Refresh snapshot</button>
        <button class="secondary" data-sheet-action="export-markdown">Export .md</button>
        <button class="secondary" data-sheet-action="export-json">Export .json</button>
      </div>
    </section>

    <section class="sheet-section">
      <h3>Usage</h3>
      ${renderStatsSection()}
    </section>
  `;
}

function renderSettingsSheet() {
  const user = state.serverStatus?.user || state.status?.user || state.health?.user || null;
  const devices = state.devices || [];
  const online = devices.filter((device) => device.online).length;
  const server = (() => {
    try {
      return new URL(state.serverBase || window.location.origin).host;
    } catch {
      return state.serverBase || "—";
    }
  })();
  const rows = [
    ["User", user?.displayName || user?.username || "Signed in"],
    ["Server", server],
    ["Devices", `${online} online · ${devices.length} total`],
    ["Version", state.serverStatus?.serverVersion || "—"],
  ];

  return `
    <section class="sheet-section">
      <h3>Account</h3>
      <div class="detail-list">
        ${rows.map(([key, value]) => `
          <div class="detail-row">
            <span class="detail-key">${escapeHtml(key)}</span>
            <span class="detail-val mono">${escapeHtml(value)}</span>
          </div>
        `).join("")}
      </div>
    </section>

    <section class="sheet-section">
      <h3>Appearance</h3>
      <div class="theme-options" role="group" aria-label="Appearance">
        ${THEME_OPTIONS.map((option) => `
          <button
            type="button"
            class="theme-option${state.themePreference === option.value ? " selected" : ""}"
            data-theme-choice="${option.value}"
            aria-pressed="${state.themePreference === option.value}"
          >
            <span>${option.label}</span>
            <small>${option.hint}</small>
          </button>
        `).join("")}
      </div>
      <button type="button" class="pref-row" data-show-thinking="1" aria-pressed="${state.showThinking}">
        <span>Thinking</span>
        <small>${state.showThinking ? "Shown" : "Hidden"}</small>
      </button>
    </section>

    <section class="sheet-section">
      <h3>Composer</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="toggle-local-commands">CLI-only commands<span class="action-value">${state.showLocalCommands ? "shown" : "hidden"}</span></button>
      </div>
      <div class="label">The phone UI already exposes new/compact/models/sessions/tree; these slash commands, plus desktop-only /phone-* bridge commands, only clutter the “/” suggestions. Typing one still runs it.</div>
    </section>

    <section class="sheet-section">
      <h3>Notifications</h3>
      <button type="button" class="pref-row" data-sheet-action="toggle-notifications" aria-pressed="${state.notificationsEnabled}">
        <span>System notifications</span>
        <small>${notificationPermission() === "denied"
          ? "Blocked · browser"
          : state.notificationsEnabled
            ? (notificationPermission() === "granted" ? "On" : `On · browser: ${notificationPermission()}`)
            : "Off"}</small>
      </button>
      <div class="label">Alerts when a session needs approval or a background task finishes. Delivered while this tab or installed PWA is running.${notificationPermission() === "denied" ? " The browser has blocked notifications for this site." : ""}${notificationPermission() === "unsupported" ? " This browser does not support notifications." : ""}</div>
      <button type="button" class="pref-row" data-sheet-action="toggle-push" aria-pressed="${pushEnabled()}">
        <span>Push notifications</span>
        <small>${pushSupported()
          ? notificationPermission() === "denied"
            ? "Blocked · browser"
            : pushEnabled()
              ? "On · lock screen"
              : "Off"
          : "Unsupported"}</small>
      </button>
      <div class="label">${pushSupported()
        ? `The relay encrypts approval, reply and background events to this browser, so they arrive even when the PWA is closed. Requires permission and a relay with VAPID configured.${notificationPermission() === "denied" ? " The browser has blocked notifications for this site; allow them in the browser settings, then enable push again." : ""}`
        : "This browser does not expose Web Push; local system notifications above still work while the tab is running."}</div>
    </section>

    <section class="sheet-section">
      <h3>Manage</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="devices">Devices &amp; tokens</button>
        <button class="secondary" data-sheet-action="logout">Log out</button>
      </div>
    </section>
  `;
}

/** Workspaces reported by the device that owns the active session. */
function activeDeviceWorkspaces() {
  const workspaces = state.workspaces || [];
  const activeDeviceId = String(state.activeSessionId || "").split(":")[0];
  if (!activeDeviceId) return workspaces;
  return workspaces.filter((workspace) => String(workspace.deviceId || "") === activeDeviceId);
}

function modeTitle(label) {
  const value = String(label || "").trim();
  if (!value) return "";
  return value.charAt(0).toUpperCase() + value.slice(1);
}

function modeDescription(mode) {
  if (!mode) return "";
  if (mode.label === "normal") return "Baseline mode: every tool is available.";
  if (mode.label === "plan") return "Read-only planning; a submitted plan needs approval before edits.";
  if (mode.label === "foreman") return "Routes the work to worker agents and reviews the result.";
  const bits = [];
  if (mode.readOnly) bits.push("read-only");
  if (mode.acceptsPlans) bits.push("plan approval");
  if (mode.initialPhase) bits.push(`starts ${mode.initialPhase}`);
  return bits.length ? bits.join(" · ") : "Mode registered by a plugin";
}

function modeStatusText(emptyText) {
  if (state.modesLoading) return "Loading modes…";
  return escapeHtml(state.modesError || emptyText);
}

/**
 * Mode rows shared by the session Mode page and the New session page.
 * `attribute` is the data attribute carrying the chosen label.
 */
function renderModeRows(attribute, selectedLabel) {
  const modes = state.modes || [];
  if (!modes.length) {
    const emptyText = state.activeSessionId
      ? "No mode plugin is loaded on this device (or the session has no mode support)."
      : "Select a session first.";
    return `<div class="label">${modeStatusText(emptyText)}</div>`;
  }
  return modes.map((mode) => {
    const selected = selectedLabel && mode.label === selectedLabel;
    return `
      <button class="secondary${selected ? " is-selected" : ""}" ${attribute}="${escapeHtml(mode.label)}" aria-pressed="${selected}">
        <div><strong>${escapeHtml(modeTitle(mode.label))}</strong></div>
        <div class="label">${escapeHtml(modeDescription(mode))}</div>
      </button>
    `;
  }).join("");
}

/** The workspace folder the new-session page will use. */
export function newSessionWorkspacePath() {
  const workspaces = activeDeviceWorkspaces();
  return state.newSessionWorkspace ||
    state.snapshotState?.cwd ||
    workspaces.find((workspace) => workspace.isDefault)?.path ||
    workspaces[0]?.path ||
    "";
}

function renderNewSessionSheet() {
  const workspaces = activeDeviceWorkspaces();
  const selected = newSessionWorkspacePath();
  const models = state.models || [];
  const preferred = state.preferredModel;
  const selectedMode = state.newSessionMode || "normal";
  const browsing = Boolean(state.newSessionBrowsing);
  const browse = state.browseResult || null;
  const workspaceRows = workspaces.length
    ? workspaces.map((workspace) => {
        const path = String(workspace.path || workspace.id || "");
        const isSelected = Boolean(path) && path === selected;
        return `
          <button class="secondary${isSelected ? " is-selected" : ""}" data-pick-workspace="${escapeHtml(path)}" aria-pressed="${isSelected}">
            <div><strong>${escapeHtml(workspace.label || path)}</strong></div>
            <div class="label mono">${escapeHtml(path)}${workspace.deviceName ? ` · ${escapeHtml(workspace.deviceName)}` : ""}</div>
          </button>
        `;
      }).join("")
    : '<div class="label">No workspaces reported yet. Run /phone-start on a device to connect one.</div>';
  const modelRows = models.length
    ? models.map((model) => {
        const isSelected = Boolean(preferred) && preferred.provider === model.provider && preferred.id === model.id;
        return `
          <button class="secondary${isSelected ? " is-selected" : ""}" data-newtask-model-provider="${escapeHtml(model.provider)}" data-newtask-model-id="${escapeHtml(model.id)}" aria-pressed="${isSelected}">
            <div><strong>${escapeHtml(model.name || model.id)}</strong></div>
            <div class="label">${escapeHtml(`${model.provider}/${model.id}`)}</div>
          </button>
        `;
      }).join("")
    : state.modelsLoading
      ? '<div class="label">Loading available models…</div>'
      : `<div class="label">${escapeHtml(state.modelsError || "No models available yet. Connect a device and make sure a provider is signed in.")}</div>`;
  const dirs = browse?.dirs || [];
  const browseSection = browsing
    ? `
      <section class="sheet-section">
        <h3>Folders</h3>
        <div class="detail-row">
          <span class="detail-key">Folder</span>
          <span class="detail-val mono">${escapeHtml(browse?.path || selected || "—")}</span>
        </div>
        <div class="button-row compact">
          <button class="secondary" data-sheet-action="browse-parent"${browse?.parent ? "" : " disabled"}>Up</button>
          <button class="secondary" data-sheet-action="use-folder"${browse?.path ? "" : " disabled"}>Use this folder</button>
        </div>
        <div class="sheet-list">
          ${state.browseLoading
            ? '<div class="label">Loading folders…</div>'
            : browse?.error
              ? `<div class="label">${escapeHtml(browse.error)}</div>`
              : dirs.length
                ? dirs.map((dir) => `
                    <button class="secondary" data-browse-path="${escapeHtml(dir.path)}">${escapeHtml(dir.name)}/</button>
                  `).join("")
                : '<div class="label">No subfolders here.</div>'}
        </div>
      </section>
    `
    : "";

  return `
    <section class="sheet-section">
      <h3>Workspace</h3>
      <div class="detail-row">
        <span class="detail-key">Selected</span>
        <span class="detail-val mono">${escapeHtml(selected || "—")}</span>
      </div>
      <div class="sheet-list">${workspaceRows}</div>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="browse-workspace"${state.activeSessionId ? "" : " disabled"}>Browse folders…</button>
      </div>
    </section>
    ${browseSection}

    <section class="sheet-section">
      <h3>Model</h3>
      <div class="sheet-list">${modelRows}</div>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="refresh-models"${state.activeSessionId ? "" : " disabled"}>Refresh models</button>
      </div>
    </section>

    <section class="sheet-section">
      <h3>Mode</h3>
      <div class="sheet-list">${renderModeRows("data-newtask-mode", selectedMode)}</div>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="refresh-modes"${state.activeSessionId ? "" : " disabled"}>Refresh modes</button>
      </div>
    </section>

    <section class="sheet-section">
      <h3>Start</h3>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="start-new-task"${selected && state.activeSessionId ? "" : " disabled"}>Start task</button>
      </div>
      <div class="label">Creates a new session in the selected folder${preferred ? ` with ${escapeHtml(preferred.name || preferred.id)}` : ""}${selectedMode && selectedMode !== "normal" ? ` in ${escapeHtml(modeTitle(selectedMode))} mode` : ""}.</div>
    </section>
  `;
}

function renderModeSheet() {
  return `
    <section class="sheet-section">
      <h3>Mode for this session</h3>
      <div class="sheet-list">${renderModeRows("data-set-session-mode", state.currentMode || "normal")}</div>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="refresh-modes"${state.activeSessionId ? "" : " disabled"}>Refresh modes</button>
      </div>
      <div class="label">Switches the active session with <code>/mode</code>. Some switches are refused while the session is running.</div>
    </section>
  `;
}

/** Catalog row for one session worker (`parent-session` or `active-session-N`). */
function sessionForWorker(workerId) {
  if (!workerId) return null;
  if (workerId === "parent-session") {
    const deviceId = String(state.activeSessionId || "").split(":")[0];
    return (state.activeSessions || []).find((session) =>
      session.kind === "parent" && (!deviceId || String(session.id).startsWith(`${deviceId}:`)))
      || (state.activeSessions || []).find((session) => session.kind === "parent")
      || null;
  }
  return (state.activeSessions || []).find((session) => session.localId === workerId) || null;
}

function deviceNameFor(session) {
  if (!session) return "—";
  const id = session.deviceId || String(session.id || "").split(":")[0];
  return (state.devices || []).find((device) => device.id === id)?.name || id || "Device";
}

function pendingApprovalItems() {
  const items = [];
  const seen = new Set();
  for (const session of state.activeSessions || []) {
    // Catalog rows keep their last flags when a device goes offline; an
    // approval on an offline session cannot be answered, so it must not sit in
    // the inbox forever.
    if (session.online === false) continue;
    if (!session.hasPendingUiRequest) continue;
    const pending = session.pendingUiRequest || {};
    const id = pending.id || "";
    const key = id || `session:${session.id}`;
    if (seen.has(key)) continue;
    seen.add(key);
    const live = (state.uiRequests || []).find((request) => request.id && request.id === id);
    items.push({
      id,
      method: live?.method || pending.method || "confirm",
      title: live?.title || pending.title || "",
      message: live?.message || pending.message || "",
      options: live?.options?.length
        ? live.options
        : (Array.isArray(pending.options) ? pending.options : []),
      prefill: live?.prefill || pending.prefill || "",
      placeholder: live?.placeholder || pending.placeholder || "",
      receivedAt: live?.receivedAt || 0,
      session,
      live: Boolean(live),
    });
  }
  for (const request of state.uiRequests || []) {
    if (request.id && seen.has(request.id)) continue;
    const session = sessionForWorker(request.workerId);
    if (!session) continue;
    seen.add(request.id);
    items.push({ ...request, session, live: true });
  }
  return items;
}

function pendingApprovalCount() {
  const items = pendingApprovalItems();
  const sessionIds = new Set(items.filter((item) => item.session).map((item) => item.session.id));
  const extras = items.filter((item) => !item.session).length;
  // Mode approvals are loaded lazily by the Approvals page; count the cached
  // per-session lists (the active one included) so a visible card never sits
  // next to "None".
  const cachedMode = [...(state.modeApprovalsBySession || new Map()).values()]
    .reduce((count, approvals) => count + (approvals?.length || 0), 0);
  const modeExtras = cachedMode || (Array.isArray(state.modeApprovals) ? state.modeApprovals.length : 0);
  return sessionIds.size + extras + modeExtras;
}

function renderTaskCounts() {
  const sessions = state.activeSessions || [];
  const pending = pendingApprovalCount();
  const working = sessions.filter((session) => session.isStreaming && !session.hasPendingUiRequest).length;
  const bits = [
    pending ? `${pending} waiting` : "",
    working ? `${working} working` : "",
  ].filter(Boolean);
  return bits.length ? bits.join(" · ") : "All clear";
}

function sessionStateLabel(session) {
  if (session.hasPendingUiRequest) return "Needs input";
  if (session.isStreaming) return "Working";
  if (session.isCompacting) return "Compacting";
  return "Idle";
}

/**
 * Task center: every live session on every online device, most urgent first
 * (waiting for input → working → compacting → idle).
 */
function renderTasksSheet() {
  // Task center is for work that can be acted on: offline catalog rows keep
  // their last-reported flags, which must not count as working/needs input.
  const sessions = [...(state.activeSessions || [])]
    .filter((session) => session.online !== false)
    .sort((left, right) => {
      const score = (session) =>
        session.hasPendingUiRequest ? 0 : session.isStreaming ? 1 : session.isCompacting ? 2 : 3;
      const diff = score(left) - score(right);
      if (diff) return diff;
      return (right.lastActivityAt || 0) - (left.lastActivityAt || 0);
    });
  const pending = pendingApprovalCount();
  const working = sessions.filter((session) => session.isStreaming && !session.hasPendingUiRequest).length;
  const compacting = sessions.filter((session) => session.isCompacting).length;
  const activeStreaming = sessions.some((session) => session.id === state.activeSessionId && session.isStreaming);
  const rows = sessions.map((session) => {
    const current = session.id === state.activeSessionId;
    const pendingRequest = session.pendingUiRequest || {};
    const modeCount = (state.modeApprovalsBySession.get(session.id) || []).length;
    const meta = [
      relativeTime(session.lastActivityAt),
      session.model?.name || session.model?.id || "",
      session.cwd ? String(session.cwd).split(/[\\/]/).filter(Boolean).slice(-1)[0] : "",
      modeCount ? `${modeCount} approval${modeCount === 1 ? "" : "s"}` : "",
    ].filter(Boolean).join(" · ");
    return `
      <button class="session-row task-row${current ? " current" : ""}" data-active-session-id="${escapeHtml(session.id)}">
        <span class="session-row-main">
          <span class="session-row-title">${escapeHtml(session.label || session.localId || "Session")}</span>
          <span class="session-row-meta">${escapeHtml(deviceNameFor(session))}${meta ? ` · ${escapeHtml(meta)}` : ""}</span>
          ${session.hasPendingUiRequest
            ? `<span class="session-row-pending">${escapeHtml(pendingRequest.title || pendingRequest.message || "Waiting for your input")}</span>`
            : modeCount
              ? `<span class="session-row-pending">${modeCount} plan/worker approval${modeCount === 1 ? "" : "s"} waiting</span>`
              : ""}
        </span>
        <span class="session-row-tag${session.hasPendingUiRequest || modeCount ? " attention" : ""}">${escapeHtml(current ? "active" : sessionStateLabel(session))}</span>
      </button>
    `;
  }).join("");

  return `
    <section class="sheet-section">
      <h3>Overview</h3>
      <div class="stat-grid">
        <div class="stat-chip"><span>Needs input</span><strong>${pending}</strong></div>
        <div class="stat-chip"><span>Working</span><strong>${working}</strong></div>
        <div class="stat-chip"><span>Compacting</span><strong>${compacting}</strong></div>
        <div class="stat-chip"><span>Live sessions</span><strong>${sessions.length}</strong></div>
      </div>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="refresh-tasks">Refresh</button>
        <button class="secondary" data-sheet-action="approvals">Approvals${pending ? ` (${pending})` : ""}</button>
        ${activeStreaming ? '<button class="secondary danger" data-sheet-action="abort-active">Stop active session</button>' : ""}
      </div>
    </section>

    <section class="sheet-section">
      <h3>Live sessions</h3>
      <div class="session-rows">
        ${rows || '<div class="label">No live sessions. Connect a device with /phone-start.</div>'}
      </div>
    </section>
  `;
}

function approvalMethodLabel(method) {
  if (method === "confirm") return "Approval";
  if (method === "select") return "Choice";
  if (method === "input" || method === "editor") return "Input";
  return "Request";
}

function approvalOptionValue(option) {
  if (option && typeof option === "object") return String(option.value ?? option.label ?? "");
  return String(option);
}

function approvalOptionLabel(option) {
  if (option && typeof option === "object") return String(option.label ?? option.value ?? "");
  return String(option);
}

function renderApprovalCard(item) {
  const session = item.session;
  const label = session?.label || session?.localId || "Session";
  const buttons = [];
  let input = "";
  if (item.id && item.method === "confirm") {
    buttons.push(`<button class="secondary" data-ui-answer-id="${escapeHtml(item.id)}" data-ui-answer-confirm="true">Approve</button>`);
    buttons.push(`<button class="secondary" data-ui-answer-id="${escapeHtml(item.id)}" data-ui-answer-confirm="false">Deny</button>`);
  } else if (item.id && item.method === "select" && item.options?.length) {
    for (const option of item.options) {
      buttons.push(`<button class="secondary" data-ui-answer-id="${escapeHtml(item.id)}" data-ui-answer-value="${escapeHtml(approvalOptionValue(option))}">${escapeHtml(approvalOptionLabel(option))}</button>`);
    }
  } else if (item.id && (item.method === "input" || item.method === "editor")) {
    const placeholder = item.placeholder || (item.method === "editor" ? "Enter text" : "Type a reply");
    input = `<div class="approval-input-row"><input class="approval-input" data-ui-answer-input="${escapeHtml(item.id)}" type="text" placeholder="${escapeHtml(placeholder)}" value="${escapeHtml(item.prefill || "")}" /></div>`;
    buttons.push(`<button class="secondary" data-ui-answer-id="${escapeHtml(item.id)}" data-ui-answer-submit="true">Submit</button>`);
  }
  if (item.id) {
    buttons.push(`<button class="secondary" data-ui-answer-id="${escapeHtml(item.id)}" data-ui-answer-cancel="true">Cancel</button>`);
  }
  if (session && session.id !== state.activeSessionId) {
    buttons.push(`<button class="secondary" data-active-session-id="${escapeHtml(session.id)}">Open session</button>`);
  }
  return `
    <div class="approval-card">
      <div class="approval-head">
        <strong>${escapeHtml(item.title || `${approvalMethodLabel(item.method)} requested`)}</strong>
        <span class="label">${escapeHtml(approvalMethodLabel(item.method))}${item.receivedAt ? ` · ${escapeHtml(relativeTime(item.receivedAt))}` : ""}</span>
      </div>
      <div class="label">${escapeHtml(label)} · ${escapeHtml(deviceNameFor(session))}${session?.model?.name ? ` · ${escapeHtml(session.model.name)}` : ""}</div>
      ${item.message ? `<div class="approval-message">${escapeHtml(item.message)}</div>` : ""}
      ${input}
      ${buttons.length ? `<div class="button-row compact">${buttons.join("")}</div>` : '<div class="label">Open this session to answer in the transcript.</div>'}
    </div>
  `;
}

function renderModeApprovalCard(approval) {
  const id = typeof approval.id === "string" ? approval.id : "";
  const kind = String(approval.kind || "approval");
  const label = kind === "plan" ? "Plan" : kind === "worker" ? "Worker delegation" : kind;
  const plan = typeof approval.plan === "string" ? approval.plan : "";
  const tasks = Array.isArray(approval.tasks) ? approval.tasks : [];
  const verification = Array.isArray(approval.verification)
    ? approval.verification.join("\n")
    : typeof approval.verification === "string"
      ? approval.verification
      : Array.isArray(approval.verification?.commands)
        ? approval.verification.commands.join("\n")
        : "";
  const created = Number(approval.createdAtMs || approval.createdAt || 0);
  const meta = [
    created ? formatDateTime(created) : "",
    approval.state ? String(approval.state) : "",
    approval.call ? `call ${approval.call}` : "",
  ].filter(Boolean).join(" · ");
  const planBlock = plan.length > 520
    ? `<details class="approval-plan-details"><summary>Plan (${plan.length} chars)</summary><pre class="approval-plan mono">${escapeHtml(plan)}</pre></details>`
    : plan ? `<pre class="approval-plan mono">${escapeHtml(plan)}</pre>` : "";
  return `
    <div class="approval-card approval-${escapeHtml(kind)}">
      <div class="approval-head">
        <strong>${escapeHtml(label)}</strong>
        <span class="label mono">${escapeHtml(id)}</span>
      </div>
      ${meta ? `<div class="label mono">${escapeHtml(meta)}</div>` : ""}
      ${approval.summary ? `<div class="approval-message">${escapeHtml(approval.summary)}</div>` : ""}
      ${tasks.length ? `
        <ul class="approval-tasks">
          ${tasks.map((task) => `
            <li class="${String(task.status || "") === "done" ? "done" : ""}">
              <span aria-hidden="true">${String(task.status || "") === "done" ? "✓" : "○"}</span>
              ${escapeHtml(task.subject || task.label || `Step ${task.id || ""}`)}
            </li>
          `).join("")}
        </ul>
      ` : ""}
      ${verification ? `<div class="approval-label">Verification</div><pre class="approval-plan mono">${escapeHtml(verification)}</pre>` : ""}
      ${planBlock}
      ${kind === "plan" ? `
        <label class="approval-feedback">
          <span class="label">Deny feedback (optional)</span>
          <textarea data-approval-feedback="${escapeHtml(id)}" rows="2" placeholder="Why this plan should change…"></textarea>
        </label>
      ` : ""}
      <div class="button-row compact">
        <button class="secondary" data-mode-approval-id="${escapeHtml(id)}" data-mode-approval-approve="true">Approve</button>
        <button class="secondary danger" data-mode-approval-id="${escapeHtml(id)}" data-mode-approval-deny="true">Deny</button>
      </div>
    </div>
  `;
}

/**
 * Approval inbox: pending dialog-class UI requests across every live session,
 * plus the mode plugin's plan/worker queue (which the TUI exposes in its own
 * panel and the phone reaches through `/approvals --json`).
 */
function renderApprovalsSheet() {
  const items = pendingApprovalItems();
  const modeApprovals = Array.isArray(state.modeApprovals) ? state.modeApprovals : [];
  const supportsModeApprovals = (state.commands || []).some((command) => command.name === "approvals");
  const showModeApprovals = supportsModeApprovals || state.modeApprovalsLoading || modeApprovals.length > 0;
  return `
    <section class="sheet-section">
      <h3>Waiting for approval</h3>
      <div class="label">Requests from any live session on your devices. Answering a request from another session selects it first.</div>
      <div class="approval-list">
        ${items.length
          ? items.map(renderApprovalCard).join("")
          : '<div class="label">No approvals waiting.</div>'}
      </div>
    </section>
    ${showModeApprovals ? `
      <section class="sheet-section">
        <h3>Mode approvals</h3>
        <div class="label">Plan and worker approvals from the mode plugin. Approving a plan leaves plan mode and starts its verification contract.</div>
        <div class="approval-list">
          ${state.modeApprovalsLoading
            ? '<div class="label">Loading…</div>'
            : modeApprovals.length
              ? modeApprovals.map(renderModeApprovalCard).join("")
              : `<div class="label">${escapeHtml(state.modeApprovalsError || "No mode approvals waiting.")}</div>`}
        </div>
        ${state.modeApprovalsLoading ? "" : '<div class="button-row compact"><button class="secondary" data-sheet-action="refresh-approvals">Refresh</button></div>'}
      </section>
    ` : ""}
  `;
}

function renderCommandsSheet() {
  const groups = groupedCommands();
  const categories = sortCommandCategories([...new Set([...groups.keys()])]);
  const activeCategory = selectedCommandCategory(categories);
  const commands = groups.get(activeCategory) || [];
  const emptyLabel = activeCategory ? `${commandCategoryLabel(activeCategory).toLowerCase()} commands` : "commands";

  return `
    <section class="sheet-section">
      <h3>Commands, skills, prompts</h3>
      <label class="sheet-filter">
        <span class="label">Category</span>
        <select class="sheet-select" data-command-category-select aria-label="Command category">
          ${categories.map((category) => `
            <option value="${escapeHtml(category)}" ${category === activeCategory ? "selected" : ""}>${escapeHtml(commandCategoryLabel(category))}</option>
          `).join("")}
        </select>
      </label>
      <div class="sheet-list">
        ${commands.length ? commands.map((command) => `
          <button
            class="secondary"
            ${command.source === "local"
              ? `data-run-local-command="${escapeHtml(command.name)}"`
              : `data-run-command="/${escapeHtml(command.name)}"`}
          >
            <div><strong>${escapeHtml(`/${command.name}`)}</strong></div>
            <div class="label">${escapeHtml(command.description || "No description")}</div>
          </button>
        `).join("") : `<div class="label">No ${escapeHtml(emptyLabel)} available.</div>`}
      </div>
    </section>
  `;
}

function relativeTime(value) {
  if (!value) return "";
  const then = new Date(value).getTime();
  if (Number.isNaN(then)) return "";
  const diff = Date.now() - then;
  if (diff < 60_000) return "just now";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)}m ago`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)}h ago`;
  if (diff < 7 * 86_400_000) return `${Math.floor(diff / 86_400_000)}d ago`;
  return formatDateTime(value);
}

function formatSize(bytes) {
  if (!Number.isFinite(bytes) || bytes <= 0) return "";
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)}K`;
  return `${(bytes / 1024 / 1024).toFixed(1)}M`;
}

function sessionMatchesQuery(session, query) {
  if (!query) return true;
  const haystack = [session.name, session.firstMessage, session.id]
    .filter(Boolean)
    .join(" ")
    .toLowerCase();
  return haystack.includes(query);
}

/** Generated titles ("Session 01a0…") are noise; prefer real text. */
function sessionTitle(session) {
  const name = String(session.name || "").trim();
  if (name && !/^subagent-/.test(name)) return sessionSavedLabel(session);
  const first = String(session.firstMessage || "").trim();
  if (first) return sessionSavedLabel({ firstMessage: first });
  if (name) return name;
  return session.id ? `Session ${String(session.id).slice(0, 8)}` : "Session";
}

/**
 * One unified Sessions panel.
 *
 * Previously this was two separate modes ("active" and "saved") behind a
 * toggle button, which was confusing: the same word meant two different lists.
 * Now live sessions, saved sessions and the tree all live in one place, with
 * filtering, so there is a single mental model.
 */
function sessionPathIsLive(path) {
  if (!path) return true;
  const current = state.snapshotState?.sessionFile;
  if (current && current === path) return true;
  return (state.activeSessions || []).some((session) =>
    session.sessionFile && session.sessionFile === path);
}

function renderSessionsSheet() {
  state.sessionListLimit ||= 12;
  const query = String(state.sessionQuery || "").trim().toLowerCase();
  const active = sortedActiveSessions();
  // Saved-session delete runs on the parent session's agent; a pool child
  // shares the directory but must not be used to delete the parent's files.
  const parentActive = String(state.activeSessionId || "").endsWith(":parent-session");

  const filteredSaved = state.sessions
    .filter((session) => sessionMatchesQuery(session, query));
  const saved = filteredSaved.slice(0, state.sessionListLimit);
  const totalSaved = state.sessions.length;
  const hiddenDerived = Number(state.subagentCount || 0);

  const renderActiveRow = (session) => {
    const isCurrent = session.id === state.activeSessionId;
    const offline = session.online === false;
    const deviceId = String(session.deviceId || String(session.id || "").split(":")[0]);
    const device = (state.devices || []).find((entry) => entry.id === deviceId);
    const shortLabel = sessionShortLabel(session);
    const deviceLabel = device?.name && device.name !== shortLabel ? device.name : "";
    const bits = offline
      ? [deviceLabel, "offline", session.model?.name || ""]
      : [
          deviceLabel,
          relativeTime(session.lastActivityAt),
          session.isStreaming ? "working" : "",
          session.hasPendingUiRequest ? "needs input" : "",
          session.model?.name || "",
        ];
    const meta = bits.filter(Boolean).join(" · ");
    const fullLabel = sessionDisplayLabel(session);

    return `
      <button class="session-row${isCurrent ? " current" : ""}" data-active-session-id="${escapeHtml(session.id)}" title="${escapeHtml(fullLabel)}">
        <span class="session-row-main">
          <span class="session-row-title">${escapeHtml(shortLabel)}</span>
          ${meta ? `<span class="session-row-meta">${escapeHtml(meta)}</span>` : ""}
        </span>
        <span class="session-row-tag">${isCurrent ? "active" : (session.kind === "parent" ? "cli" : "parallel")}</span>
      </button>
    `;
  };

  const renderSavedRow = (session) => {
    const meta = [relativeTime(session.modified), session.isSubagent ? "derived" : "", session.sizeBytes ? formatSize(session.sizeBytes) : ""]
      .filter(Boolean).join(" · ");
    const canDelete = parentActive && !sessionPathIsLive(session.path);
    const armed = state.pendingSessionDeletePath === session.path;
    return `
      <div class="session-row-wrap">
        <button class="session-row" data-session-path="${escapeHtml(session.path)}">
          <span class="session-row-main">
            <span class="session-row-title">${escapeHtml(sessionTitle(session))}</span>
            ${meta ? `<span class="session-row-meta">${escapeHtml(meta)}</span>` : ""}
          </span>
          <span class="session-row-tag">open</span>
        </button>
        ${canDelete ? `
          <button
            class="session-delete${armed ? " danger" : ""}"
            data-delete-session-path="${escapeHtml(session.path)}"
            ${state.sessionDeleteBusy ? "disabled" : ""}
          >${armed ? "Confirm delete" : "Delete"}</button>
        ` : ""}
      </div>
    `;
  };

  return `
    <section class="sheet-section">
      <h3>Switch</h3>
      <div class="session-actions">
        <button class="secondary" data-sheet-action="new-parallel-session">New session…</button>
        <button class="secondary" data-sheet-action="new-parent-session">New parent</button>
        <button class="secondary" data-sheet-action="tree">Tree</button>
        <button class="secondary" data-sheet-action="review">Review</button>
      </div>
      <div class="session-rows">
        ${active.length ? active.map(renderActiveRow).join("") : '<div class="label">No live sessions.</div>'}
      </div>
      ${state.catalogHasMore ? '<button class="session-more" data-sheet-action="catalog-more">Load more sessions</button>' : ""}
    </section>

    <section class="sheet-section">
      <h3>${query
        ? `Saved (${filteredSaved.length} match${filteredSaved.length === 1 ? "" : "es"})`
        : `Saved${totalSaved ? ` (${totalSaved})` : ""}`}</h3>
      <input
        id="session-search"
        class="session-search"
        type="search"
        placeholder="Filter by title or text…"
        value="${escapeHtml(state.sessionQuery || "")}"
        autocomplete="off"
        autocapitalize="none"
        spellcheck="false"
      />
      ${!parentActive && saved.length ? '<div class="label">Switch to the parent session to delete saved sessions.</div>' : ""}
      <div class="session-rows">
        ${state.sessionsLoading
          ? '<div class="label">Loading…</div>'
          : saved.length
            ? saved.map(renderSavedRow).join("")
            : `<div class="label">${totalSaved ? "No matches." : "No saved sessions for this project yet."}</div>`}
      </div>
      ${filteredSaved.length > saved.length ? `
        <button class="session-more" data-sheet-action="more-sessions">
          Show more (${filteredSaved.length - saved.length} remaining)
        </button>
      ` : ""}
      ${hiddenDerived > 0 && !state.showSubagents ? `
        <button class="session-more" data-sheet-action="show-subagents">
          Show ${hiddenDerived} derived session${hiddenDerived === 1 ? "" : "s"}
        </button>
      ` : ""}
    </section>
  `;
}

function sortedActiveSessions() {
  return [...state.activeSessions]
    .filter((session) => session.kind !== "parallel" || session.online !== false)
    .sort((left, right) => {
      const leftCurrent = left.id === state.activeSessionId ? 1 : 0;
      const rightCurrent = right.id === state.activeSessionId ? 1 : 0;
      if (leftCurrent !== rightCurrent) return rightCurrent - leftCurrent;

      const leftLive = left.isStreaming ? 1 : 0;
      const rightLive = right.isStreaming ? 1 : 0;
      if (leftLive !== rightLive) return rightLive - leftLive;

      const leftLabel = left.label || left.sessionId || left.id;
      const rightLabel = right.label || right.sessionId || right.id;
      return leftLabel.localeCompare(rightLabel);
    });
}

function renderTreeSheet() {
  // The agent decides the payload shape; a malformed/empty reply must not
  // throw here, because a throw would abort the whole page switch (every
  // section is rendered eagerly) and leave the previous page on screen.
  const tree = state.tree && typeof state.tree === "object" && !Array.isArray(state.tree)
    ? state.tree
    : null;
  if (state.treeError) {
    return `
      <section class="sheet-section">
        <h3>Session tree</h3>
        <div class="label">${escapeHtml(state.treeError)}</div>
        <div class="button-row compact">
          <button class="secondary" data-sheet-action="tree-refresh">Retry</button>
        </div>
      </section>
    `;
  }
  if (!tree) {
    return `
      <section class="sheet-section">
        <h3>Session tree</h3>
        <div class="label">${state.treeLoading ? "Loading tree…" : "This session has no tree entries yet."}</div>
      </section>
    `;
  }
  const nodes = Array.isArray(tree.nodes) ? tree.nodes : [];
  const pathIds = Array.isArray(tree.currentPathIds) ? tree.currentPathIds : [];
  if (!nodes.length) {
    return `
      <section class="sheet-section">
        <h3>Session tree</h3>
        <div class="label">This session has no tree entries yet.</div>
      </section>
    `;
  }

  return `
    <section class="sheet-section">
      <h3>Session tree</h3>
      <div class="label mono">${escapeHtml(tree.sessionFile || "")}</div>
      <div class="sheet-list">
        ${nodes.map((node) => {
          const summary = node.summary && typeof node.summary === "object" ? node.summary : {};
          const isCurrent = tree.currentLeafId === node.id;
          const onPath = pathIds.includes(node.id);
          const depth = Number.isFinite(Number(node.depth)) ? Number(node.depth) : 0;
          const rawPreview = String(summary.preview || "(empty)");
          // The tree is a navigation index, not a transcript. Tool results can
          // be huge; a one-line-ish preview keeps the page usable while the
          // full entry stays available through Open path.
          const preview = rawPreview.length > 180 ? `${rawPreview.slice(0, 177)}…` : rawPreview;
          return `
            <div class="sheet-section" style="margin-left:${Math.min(depth * 12, 72)}px">
              <div><strong>${escapeHtml(summary.kind || "entry")}</strong>${summary.role ? ` <span class="label">${escapeHtml(summary.role)}</span>` : ""}${node.label ? ` <span class="label">#${escapeHtml(node.label)}</span>` : ""}${isCurrent ? ' <span class="label">current</span>' : onPath ? ' <span class="label">path</span>' : ''}</div>
              <div class="label">${escapeHtml(formatDateTime(node.timestamp))}</div>
              <div class="tree-preview">${escapeHtml(preview)}</div>
              <div class="button-row compact">
                <button class="secondary" data-open-branch-entry="${escapeHtml(node.id)}">Open path</button>
                ${summary.role === "user" ? `<button class="secondary" data-fork-entry="${escapeHtml(node.id)}">Fork here</button>` : ""}
              </div>
            </div>
          `;
        }).join("")}
      </div>
    </section>
  `;
}

/** Tasks from the newest `todo` tool result, including an explicit empty list.
 *
 * Returning on the first array (even `[]`) is what makes a "clear the list"
 * call visible: skipping empty arrays would resurrect the previous checklist
 * and report work that no longer exists. The tool name is matched
 * case-insensitively and accepts `todos`, because the alias would otherwise
 * fail silently as "No todos yet".
 */
function latestTodoTasks() {
  const messages = state.messages || [];
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const item = messages[index];
    if (item?.kind !== "tool") continue;
    const name = String(item.toolName || "").toLowerCase().split(" \u00b7 ")[0].trim();
    if (name !== "todo" && name !== "todos") continue;
    const tasks = item.details?.tasks ?? item.details?.todos;
    if (Array.isArray(tasks)) return tasks;
  }
  return [];
}

function renderTodosSheet() {
  const tasks = latestTodoTasks();
  const known = new Set(["in_progress", "pending", "completed"]);
  const counts = { pending: 0, in_progress: 0, completed: 0 };
  const other = [];
  for (const task of tasks) {
    const status = task.status || "pending";
    if (known.has(status)) counts[status] += 1;
    else other.push(task);
  }
  const groups = [
    ["in_progress", "In progress", "◐"],
    ["pending", "Pending", "○"],
    ["completed", "Completed", "✓"],
  ];
  const rows = groups.map(([status, label, mark]) => {
    const list = tasks.filter((task) => (task.status || "pending") === status);
    if (!list.length) return "";
    return `
      <div class="todo-group">
        <h4>${label}</h4>
        ${list.map((task) => `
          <div class="todo-row ${status}">
            <span class="todo-mark" aria-hidden="true">${mark}</span>
            <span class="todo-subject">${escapeHtml(task.subject || "")}</span>
            ${status === "in_progress" && task.activeForm ? `<span class="todo-active">${escapeHtml(task.activeForm)}</span>` : ""}
          </div>
        `).join("")}
      </div>
    `;
  }).join("");
  // A status this build does not know about (cancelled, blocked, a future
  // rename) still gets a row, so the header's total always matches the list.
  const otherRows = other.length
    ? `
      <div class="todo-group">
        <h4>Other</h4>
        ${other.map((task) => `
          <div class="todo-row other">
            <span class="todo-mark" aria-hidden="true">•</span>
            <span class="todo-subject">${escapeHtml(task.subject || "")}</span>
            <span class="todo-active">${escapeHtml(String(task.status || "unknown"))}</span>
          </div>
        `).join("")}
      </div>
    `
    : "";
  return `
    <section class="sheet-section">
      <h3>Todos</h3>
      ${tasks.length
        ? `<div class="label">${counts.completed}/${tasks.length} completed${counts.in_progress ? ` · ${counts.in_progress} in progress` : ""}</div>${rows}${otherRows}`
        : '<div class="label">No todos yet. Ask the agent to use the todo tool.</div>'}
    </section>
  `;
}

function renderReviewSheet() {
  if (state.reviewError) {
    return `
      <section class="sheet-section">
        <h3>Review changes</h3>
        <div class="label">${escapeHtml(state.reviewError)}</div>
        <div class="button-row compact">
          <button class="secondary" data-sheet-action="review-refresh">Retry</button>
        </div>
      </section>
    `;
  }
  if (state.reviewLoading || state.review == null) {
    return `
      <section class="sheet-section">
        <h3>Review changes</h3>
        <div class="label">Loading transcript…</div>
      </section>
    `;
  }
  const files = Array.isArray(state.review) ? state.review : [];
  if (!files.length) {
    return `
      <section class="sheet-section">
        <h3>Review changes</h3>
        <div class="label">No edit or write tool calls in this transcript.</div>
      </section>
    `;
  }
  return `
    <section class="sheet-section">
      <h3>Review changes</h3>
      <div class="label">${files.length} file${files.length === 1 ? "" : "s"} changed · tap a file to inspect its diffs.</div>
    </section>
    ${files.map((file) => `
      <section class="sheet-section review-file">
        <h3 class="mono">${escapeHtml(file.path)}</h3>
        <div class="label">+${file.added} −${file.removed} · ${file.entries.length} change${file.entries.length === 1 ? "" : "s"}</div>
        ${file.entries.map((entry, index) => `
          <details class="review-entry" ${index === 0 ? "open" : ""}>
            <summary>
              <strong>${escapeHtml(entry.toolName)}</strong>
              <span class="label">+${entry.added} −${entry.removed}</span>
            </summary>
            <div class="button-row compact">
              <button class="secondary" data-review-jump="${escapeHtml(entry.messageId)}">Jump to message</button>
            </div>
            ${renderDiffPreview(entry.lines, { limit: 240 })}
          </details>
        `).join("")}
      </section>
    `).join("")}
  `;
}

function renderSearchSheet() {
  const query = String(state.searchQuery || "").trim();
  const needle = query.toLowerCase();
  const raw = Array.isArray(state.fullTranscript) ? state.fullTranscript : [];
  const results = [];
  if (needle && raw.length) {
    for (let messageIndex = 0; messageIndex < raw.length; messageIndex += 1) {
      const items = transformMessage(raw[messageIndex], messageIndex);
      for (const item of items) {
        const haystack = [item.text, item.thinking, item.rawText, item.title, item.command]
          .filter(Boolean)
          .join("\n");
        const index = haystack.toLowerCase().indexOf(needle);
        if (index < 0) continue;
        const start = Math.max(0, index - 70);
        const end = Math.min(haystack.length, index + needle.length + 120);
        results.push({
          id: item.id,
          kind: item.kind || "message",
          meta: item.meta || "",
          snippet: `${start > 0 ? "…" : ""}${haystack.slice(start, end).replace(/\s+/g, " ")}${end < haystack.length ? "…" : ""}`,
        });
        if (results.length >= 100) break;
      }
      if (results.length >= 100) break;
    }
  }

  let status;
  if (state.fullTranscriptLoading) {
    status = "Loading the full transcript…";
  } else if (state.fullTranscriptError) {
    status = state.fullTranscriptError;
  } else if (!raw.length) {
    status = "The full transcript is not loaded yet.";
  } else if (needle) {
    status = `${results.length} match${results.length === 1 ? "" : "es"} in ${raw.length} messages${results.length >= 100 ? " (first 100)" : ""}`;
  } else {
    status = `Searches all ${raw.length} messages in this session.`;
  }

  return `
    <section class="sheet-section">
      <h3>Search transcript</h3>
      <input
        id="transcript-search"
        class="session-search"
        type="search"
        placeholder="${raw.length ? `Search ${raw.length} messages…` : "Search the full transcript…"}"
        value="${escapeHtml(state.searchQuery || "")}"
        autocomplete="off"
        autocapitalize="none"
        spellcheck="false"
      />
      <div class="label${state.fullTranscriptError ? " error-text" : ""}">${escapeHtml(status)}</div>
      ${state.fullTranscriptError
        ? '<div class="button-row compact"><button class="secondary" data-sheet-action="load-full-transcript">Retry</button></div>'
        : ""}
      ${!state.fullTranscriptLoading && !raw.length && !state.fullTranscriptError
        ? '<div class="button-row compact"><button class="secondary" data-sheet-action="load-full-transcript">Load full transcript</button></div>'
        : ""}
      <div class="session-rows">
        ${results.map((result) => `
          <button class="session-row" data-search-jump="${escapeHtml(result.id)}">
            <span class="session-row-main">
              <span class="session-row-title">${escapeHtml(result.kind)}${result.meta ? ` · ${escapeHtml(result.meta)}` : ""}</span>
              <span class="session-row-meta">${escapeHtml(result.snippet)}</span>
            </span>
            <span class="session-row-tag">jump</span>
          </button>
        `).join("") || (needle && !state.fullTranscriptLoading ? '<div class="label">No matches.</div>' : "")}
      </div>
    </section>
  `;
}

function renderCommandResultSheet() {
  const result = state.commandResult;
  if (!result?.text) {
    return '<section class="sheet-section"><h3>Command result</h3><div class="label">No output.</div></section>';
  }
  return `
    <section class="sheet-section">
      <h3>${escapeHtml(result.command || "Command result")}</h3>
      <div class="button-row compact">
        <button class="secondary" data-copy-command-result="1">Copy output</button>
      </div>
      <pre class="command-result-output mono">${escapeHtml(result.text)}</pre>
    </section>
  `;
}

function renderDevicesSheet() {
  const devices = state.devices || [];
  const rows = devices.length
    ? devices.map((device) => {
        const id = String(device.id || "");
        const shortId = id.length > 14 ? `${id.slice(0, 8)}…${id.slice(-4)}` : id;
        return `
        <div class="device-row">
          <div class="device-row-main">
            <div><strong>${escapeHtml(device.name || device.id)}</strong>
              <span class="device-status ${device.online ? "online" : "offline"}">${device.online ? "Online" : "Offline"}</span>
              ${device.revokedAt ? '<span class="device-status">Revoked</span>' : ""}
            </div>
            <div class="label" title="${escapeHtml(id)}">${escapeHtml(device.platform || "unknown platform")} · <span class="mono">${escapeHtml(shortId)}</span></div>
            <div class="label">Last seen ${device.lastSeenAt ? escapeHtml(formatDateTime(device.lastSeenAt)) : "never"}</div>
          </div>
          ${device.revokedAt ? "" : `<button class="text-button${state.pendingDeviceRevoke === device.id ? " danger" : ""}" data-sheet-action="revoke-device" data-device-id="${escapeHtml(device.id)}">${state.pendingDeviceRevoke === device.id ? "Confirm revoke" : "Revoke"}</button>`}
        </div>
      `;
      }).join("")
    : '<div class="label">No devices yet.</div>';

  const startCommand = phoneStartCommand();
  return `
    <section class="sheet-section">
      <h3>Devices</h3>
      <div class="label">Create a device token, then run the printed <code>/phone-start</code> command on that machine. The token is bound to its device id, so always include <code>--device-id</code>.</div>
      <div class="device-create">
        <input id="device-name-input" type="text" placeholder="Device name" autocomplete="off" />
        <button class="secondary" data-sheet-action="create-device">Create token</button>
      </div>
      <div class="device-list">${rows}</div>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="devices">Refresh</button>
      </div>
      ${state.lastDeviceToken ? `
        <div class="detail-list">
          <div class="detail-row">
            <span class="detail-key">Start command</span>
            <span class="detail-val mono command-text">${escapeHtml(startCommand)}</span>
          </div>
          <div class="detail-row">
            <span class="detail-key">Token</span>
            <span class="detail-val mono command-text">${escapeHtml(state.lastDeviceToken)}</span>
          </div>
        </div>
        <div class="button-row compact">
          <button class="secondary" data-sheet-action="copy-device-token">Copy start command</button>
          <button class="secondary" data-sheet-action="copy-device-token-raw">Copy token</button>
        </div>
        <div class="label">Add <code>--workspace &lt;dir&gt;</code> to expose extra project folders. Copy now; the server will not show the token again.</div>
      ` : ""}
    </section>
  `;
}

function renderFilesSheet() {
  const listing = state.filesListing;
  const read = state.filesRead;
  const error = state.filesError;
  const path = state.filesPath || listing?.path || "";
  const parent = listing?.parent || "";
  const rows = listing?.entries?.length
    ? listing.entries.map((entry) => {
        const name = String(entry.name || "");
        const isDir = Boolean(entry.isDirectory);
        return `
          <button class="secondary" ${isDir
            ? `data-file-dir="${escapeHtml(path ? `${path}/${name}` : name)}"`
            : `data-file-open="${escapeHtml(path ? `${path}/${name}` : name)}"`}>
            <div><strong>${escapeHtml(name)}${isDir ? "/" : ""}</strong></div>
            <div class="label">${isDir ? "directory" : `${escapeHtml(String(entry.size ?? ""))} bytes`}</div>
          </button>
        `;
      }).join("")
    : '<div class="label">This directory is empty.</div>';
  const readBlock = read?.content != null
    ? `
      <section class="sheet-section">
        <h3>${escapeHtml(read.path || "File")}</h3>
        <div class="label">${escapeHtml(`${read.startLine || 1}–${read.endLine || read.totalLines || 0} of ${read.totalLines || 0}${read.truncated ? " · truncated" : ""}`)}</div>
        <pre class="file-content">${escapeHtml(read.content)}</pre>
        <div class="button-row compact">
          <button class="secondary" data-sheet-action="files-close-file">Close file</button>
        </div>
      </section>
    `
    : "";
  return `
    <section class="sheet-section">
      <h3>Files</h3>
      <div class="label mono">${escapeHtml(path || "workspace root")}</div>
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="files-refresh"${state.filesLoading ? " disabled" : ""}>Refresh</button>
        <button class="secondary" data-sheet-action="files-up"${parent ? "" : " disabled"}>Up</button>
      </div>
      ${error ? `<div class="label">${escapeHtml(error)}</div>` : ""}
      <div class="sheet-list">${rows}</div>
    </section>
    ${readBlock}
  `;
}

function renderShellSheet() {
  const result = state.shellResult;
  const live = String(state.shellLiveOutput || "");
  let output;
  if (state.shellRunning) {
    output = live
      ? `<pre class="file-content" id="shell-live-output">${renderTerminalHtml(live)}</pre>
         <div class="label">running…</div>`
      : '<div class="label">Running…</div>';
  } else if (result) {
    output = `<pre class="file-content">${renderTerminalHtml(String(result.output || ""))}</pre>
       <div class="label">${result.exitCode != null ? `exit ${escapeHtml(String(result.exitCode))}` : "no exit code"}${result.cancelled ? " · cancelled" : ""}${result.truncated ? " · truncated" : ""}</div>`;
  } else {
    output = '<div class="label">Run a shell command in the session workspace.</div>';
  }
  return `
    <section class="sheet-section">
      <h3>Shell command</h3>
      <div class="device-create">
        <input id="shell-command-input" type="text" value="${escapeHtml(state.shellCommand || "")}" placeholder="echo hello" autocomplete="off" autocapitalize="off" spellcheck="false" />
        <button class="secondary" data-sheet-action="shell-run"${state.shellRunning ? " disabled" : ""}>Run</button>
        <button class="secondary" data-sheet-action="shell-abort"${state.shellRunning ? "" : " disabled"}>Stop</button>
      </div>
      ${output}
    </section>
  `;
}

function renderBackgroundSheet() {
  const calls = state.backgroundCalls || [];
  const rows = calls.map((call) => `
    <div class="detail-row">
      <span class="detail-key">${escapeHtml(call.toolName || "tool")}</span>
      <span class="detail-val mono">${escapeHtml(call.parentToolCallId ? `${call.callId} · from ${call.parentToolCallId}` : call.callId)}</span>
      <button class="text-button danger" data-sheet-action="abort-background" data-call-id="${escapeHtml(call.callId)}">Abort</button>
    </div>
  `).join("");
  const body = calls.length
    ? `<div class="detail-list">${rows}</div>`
    : `<div class="label">${state.backgroundLoading ? "Loading…" : escapeHtml(state.backgroundError || "No background tool calls in flight.")}</div>`;
  const recent = state.backgroundRecent || [];
  const recentRows = recent.map((call) => `
    <div class="detail-row">
      <span class="detail-key">${escapeHtml(call.toolName || "tool")}</span>
      <span class="detail-val mono">${escapeHtml(`${call.isError ? "error" : "done"} · ${formatDateTime(call.endedAt)}`)}</span>
    </div>
  `).join("");
  return `
    <section class="sheet-section">
      <h3>Background calls</h3>
      <div class="label">Tool calls this session detached (\`background: true\`). Aborting one fires its own abort signal; the result still lands in the transcript.</div>
      ${body}
      <div class="button-row compact">
        <button class="secondary" data-sheet-action="refresh-background"${state.backgroundLoading ? " disabled" : ""}>Refresh</button>
        <button class="secondary" data-sheet-action="abort-all-background"${calls.length ? "" : " disabled"}>Abort all</button>
      </div>
    </section>
    ${recent.length ? `
      <section class="sheet-section">
        <h3>Recently finished</h3>
        <div class="detail-list">${recentRows}</div>
      </section>
    ` : ""}
  `;
}

const PAGE_TITLES = {
  actions: "Session",
  settings: "Settings",
  tasks: "Tasks",
  todos: "Todos",
  approvals: "Approvals",
  commands: "Commands",
  mode: "Mode",
  "new-session": "New session",
  sessions: "Sessions",
  "active-sessions": "Sessions",
  devices: "Devices",
  tree: "Session tree",
  review: "Review changes",
  search: "Search",
  files: "Files",
  shell: "Shell",
  background: "Background calls",
  "command-result": "Command result",
};

const PAGE_SUBTITLES = {
  actions: "Session details and controls",
  settings: "Account and connected devices",
  tasks: "Live sessions across your devices, most urgent first",
  todos: "Task checklist from the todo tool",
  approvals: "Pending requests waiting for your answer",
  commands: "Commands, skills, and prompts",
  mode: "Choose a mode for this session",
  "new-session": "Pick a workspace folder, model, and mode for a new session",
  sessions: "Live sessions and saved sessions for this project",
  "active-sessions": "Live sessions and saved sessions for this project",
  devices: "Devices paired with this account",
  tree: "Conversation branches and forks",
  review: "Edit and write changes in this transcript",
  search: "Search the full transcript",
  files: "Browse and read files in the session workspace",
  shell: "Run a shell command in the session workspace",
  background: "Detached tool calls still running in this session",
  "command-result": "Output from a slash command",
};

export function pageTitleFor(mode) {
  return PAGE_TITLES[mode] || "Session";
}

export function pageSubtitleFor(mode) {
  return PAGE_SUBTITLES[mode] || "";
}

export function renderSheet() {
  if (el.sheetModal.classList.contains("hidden")) return;

  const nextTitle = pageTitleFor(state.sheetMode);
  if (el.sheetTitle.textContent !== nextTitle) {
    el.sheetTitle.textContent = nextTitle;
  }

  if (el.sheetSavedSessionsButton) {
    el.sheetSavedSessionsButton.classList.toggle("hidden", state.sheetMode !== "active-sessions");
  }

  // Render lazily: a throw while building one page must not abort switching to
  // another (or leave the previous page silently on screen).
  const sections = {
    actions: renderActionsSheet,
    settings: renderSettingsSheet,
    tasks: renderTasksSheet,
    todos: renderTodosSheet,
    approvals: renderApprovalsSheet,
    commands: renderCommandsSheet,
    mode: renderModeSheet,
    "new-session": renderNewSessionSheet,
    sessions: renderSessionsSheet,
    // "active-sessions" is kept as an alias so any older caller still works,
    // but both entry points now render the same unified panel.
    "active-sessions": renderSessionsSheet,
    devices: renderDevicesSheet,
    tree: renderTreeSheet,
    review: renderReviewSheet,
    search: renderSearchSheet,
    files: renderFilesSheet,
    shell: renderShellSheet,
    background: renderBackgroundSheet,
    "command-result": renderCommandResultSheet,
  };

  let nextHtml = "";
  try {
    nextHtml = (sections[state.sheetMode] || sections.actions)();
  } catch (error) {
    nextHtml = `<section class="sheet-section"><h3>Could not render this page</h3><div class="label">${escapeHtml(error instanceof Error ? error.message : String(error))}</div></section>`;
  }
  if (el.sheetContent.innerHTML !== nextHtml) {
    // Snapshot/catalog pushes rebuild the page frequently; losing the focused
    // input (shell command, rename, session filter) mid-typing is unusable.
    const active = document.activeElement;
    const focusId = active instanceof HTMLInputElement || active instanceof HTMLTextAreaElement
      ? active.id
      : "";
    const selectionStart = focusId ? active.selectionStart : null;
    const selectionEnd = focusId ? active.selectionEnd : null;
    el.sheetContent.innerHTML = nextHtml;
    hydrateIcons(el.sheetContent);
    if (focusId) {
      const next = el.sheetContent.querySelector(`#${CSS.escape(focusId)}`);
      if (next instanceof HTMLInputElement || next instanceof HTMLTextAreaElement) {
        next.focus();
        try {
          if (selectionStart != null && selectionEnd != null) next.setSelectionRange(selectionStart, selectionEnd);
        } catch {
          // search inputs may reject selection APIs
        }
      }
    }
  }
}
