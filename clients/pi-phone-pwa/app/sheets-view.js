import { THINKING_LEVELS } from "./constants.js";
import { commandCategoryLabel, groupedCommands, selectedCommandCategory, sortCommandCategories } from "./command-catalog.js";
import { escapeHtml, formatDateTime, formatTokenCount } from "./formatters.js";
import { el, state } from "./state.js";
import { THEME_OPTIONS } from "./theme.js";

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
    ["Thinking", session.thinkingLevel || "—"],
    ["Context", contextText],
    ["Cache hit", cacheText],
    ["State", `${streaming ? "Streaming" : "Idle"} · ${status.controlOwner || "cli"}`],
    ["Server", server],
  ];

  return `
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
      <h3>Actions</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="commands">Commands &amp; skills</button>
        <button class="secondary" data-sheet-action="refresh">Refresh snapshot</button>
        <button class="secondary" data-sheet-action="new-parallel-session">New parallel session</button>
        <button class="secondary" data-sheet-action="compact"${streaming ? " disabled" : ""}>Compact session</button>
        <button class="secondary" data-sheet-action="tree">Session tree</button>
      </div>
    </section>

    <section class="sheet-section">
      <h3>Configure</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="models">Model</button>
        <button class="secondary" data-sheet-action="thinking">Thinking level</button>
        <button class="secondary" data-sheet-action="sessions">Saved sessions</button>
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
      <h3>Manage</h3>
      <div class="action-list">
        <button class="secondary" data-sheet-action="devices">Devices &amp; tokens</button>
        <button class="secondary" data-sheet-action="logout">Log out</button>
      </div>
    </section>
  `;
}

function renderThinkingSheet() {
  return `
    <section class="sheet-section">
      <h3>Thinking levels</h3>
      <div class="sheet-list">
        ${THINKING_LEVELS.map((level) => `
          <button class="secondary" data-thinking-level="${escapeHtml(level)}">
            ${escapeHtml(level)}${state.snapshotState?.thinkingLevel === level ? " · current" : ""}
          </button>
        `).join("")}
      </div>
    </section>
  `;
}

function renderModelsSheet() {
  return `
    <section class="sheet-section">
      <h3>Models</h3>
      <div class="model-list">
        ${state.models.length
          ? state.models.map((model) => `
            <button class="secondary" data-model-provider="${escapeHtml(model.provider)}" data-model-id="${escapeHtml(model.id)}">
              <div><strong>${escapeHtml(model.name || model.id)}</strong></div>
              <div class="label">${escapeHtml(`${model.provider}/${model.id}`)}${state.snapshotState?.model?.id === model.id && state.snapshotState?.model?.provider === model.provider ? " · current" : ""}</div>
            </button>
          `).join("")
          : '<div class="label">Loading available models…</div>'}
      </div>
    </section>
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
  if (name && !/^subagent-/.test(name)) return name;
  const first = String(session.firstMessage || "").trim();
  if (first) return first.slice(0, 90);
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
function renderSessionsSheet() {
  state.sessionListLimit ||= 12;
  const query = String(state.sessionQuery || "").trim().toLowerCase();
  const active = sortedActiveSessions();

  const saved = state.sessions
    .filter((session) => sessionMatchesQuery(session, query))
    .slice(0, state.sessionListLimit);
  const totalSaved = state.sessions.length;
  const hiddenDerived = Number(state.subagentCount || 0);

  const renderActiveRow = (session) => {
    const isCurrent = session.id === state.activeSessionId;
    const bits = [
      relativeTime(session.lastActivityAt),
      session.isStreaming ? "working" : "",
      session.hasPendingUiRequest ? "needs input" : "",
      session.model?.name || "",
    ].filter(Boolean).join(" · ");

    return `
      <button class="session-row${isCurrent ? " current" : ""}" data-active-session-id="${escapeHtml(session.id)}">
        <span class="session-row-main">
          <span class="session-row-title">${escapeHtml(session.label || "Session")}</span>
          ${bits ? `<span class="session-row-meta">${escapeHtml(bits)}</span>` : ""}
        </span>
        <span class="session-row-tag">${isCurrent ? "active" : (session.kind === "parent" ? "cli" : "parallel")}</span>
      </button>
    `;
  };

  const renderSavedRow = (session) => {
    const meta = [relativeTime(session.modified), session.isSubagent ? "derived" : "", session.sizeBytes ? formatSize(session.sizeBytes) : ""]
      .filter(Boolean).join(" · ");
    return `
      <button class="session-row" data-session-path="${escapeHtml(session.path)}">
        <span class="session-row-main">
          <span class="session-row-title">${escapeHtml(sessionTitle(session))}</span>
          ${meta ? `<span class="session-row-meta">${escapeHtml(meta)}</span>` : ""}
        </span>
        <span class="session-row-tag">open</span>
      </button>
    `;
  };

  return `
    <section class="sheet-section">
      <h3>Switch</h3>
      <div class="session-actions">
        <button class="secondary" data-sheet-action="new-parallel-session">New parallel</button>
        <button class="secondary" data-sheet-action="new-parent-session">New parent</button>
        <button class="secondary" data-sheet-action="tree">Tree</button>
      </div>
      <div class="session-rows">
        ${active.length ? active.map(renderActiveRow).join("") : '<div class="label">No live sessions.</div>'}
      </div>
      ${state.catalogHasMore ? '<button class="session-more" data-sheet-action="catalog-more">Load more sessions</button>' : ""}
    </section>

    <section class="sheet-section">
      <h3>Saved${totalSaved ? ` (${totalSaved})` : ""}</h3>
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
      <div class="session-rows">
        ${state.sessionsLoading
          ? '<div class="label">Loading…</div>'
          : saved.length
            ? saved.map(renderSavedRow).join("")
            : `<div class="label">${totalSaved ? "No matches." : "No saved sessions for this project yet."}</div>`}
      </div>
      ${totalSaved > saved.length ? `
        <button class="session-more" data-sheet-action="more-sessions">
          Show more (${totalSaved - saved.length} remaining)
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
  return [...state.activeSessions].sort((left, right) => {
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
  if (!state.tree) {
    return `
      <section class="sheet-section">
        <h3>Session tree</h3>
        <div class="label">Loading tree…</div>
      </section>
    `;
  }

  return `
    <section class="sheet-section">
      <h3>Session tree</h3>
      <div class="label mono">${escapeHtml(state.tree.sessionFile || "")}</div>
      <div class="sheet-list">
        ${state.tree.nodes.map((node) => {
          const isCurrent = state.tree.currentLeafId === node.id;
          const onPath = state.tree.currentPathIds.includes(node.id);
          return `
            <div class="sheet-section" style="margin-left:${Math.min(node.depth * 12, 72)}px">
              <div><strong>${escapeHtml(node.summary.kind)}</strong>${node.summary.role ? ` <span class="label">${escapeHtml(node.summary.role)}</span>` : ""}${node.label ? ` <span class="label">#${escapeHtml(node.label)}</span>` : ""}${isCurrent ? ' <span class="label">current</span>' : onPath ? ' <span class="label">path</span>' : ''}</div>
              <div class="label">${escapeHtml(formatDateTime(node.timestamp))}</div>
              <div>${escapeHtml(node.summary.preview || "(empty)")}</div>
              <div class="button-row compact">
                <button class="secondary" data-open-branch-entry="${escapeHtml(node.id)}">Open path</button>
                ${node.summary.role === "user" ? `<button class="secondary" data-fork-entry="${escapeHtml(node.id)}">Fork here</button>` : ""}
              </div>
            </div>
          `;
        }).join("")}
      </div>
    </section>
  `;
}

function renderDevicesSheet() {
  const devices = state.devices || [];
  const rows = devices.length
    ? devices.map((device) => `
        <div class="device-row">
          <div class="device-row-main">
            <div><strong>${escapeHtml(device.name || device.id)}</strong>
              <span class="device-status ${device.online ? "online" : "offline"}">${device.online ? "Online" : "Offline"}</span>
              ${device.revokedAt ? '<span class="device-status">Revoked</span>' : ""}
            </div>
            <div class="label">${escapeHtml(device.platform || "unknown platform")} · ${escapeHtml(device.id)}</div>
            <div class="label">Last seen ${device.lastSeenAt ? escapeHtml(formatDateTime(device.lastSeenAt)) : "never"}</div>
          </div>
          ${device.revokedAt ? "" : `<button class="text-button${state.pendingDeviceRevoke === device.id ? " danger" : ""}" data-sheet-action="revoke-device" data-device-id="${escapeHtml(device.id)}">${state.pendingDeviceRevoke === device.id ? "Confirm revoke" : "Revoke"}</button>`}
        </div>
      `).join("")
    : '<div class="label">No devices yet.</div>';

  return `
    <section class="sheet-section">
      <h3>Devices</h3>
      <div class="label">Create a device token, then run <code>/phone-start &lt;server&gt; &lt;token&gt;</code> on that machine.</div>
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
            <span class="detail-key">New token</span>
            <span class="detail-val mono">${escapeHtml(state.lastDeviceToken)}</span>
          </div>
        </div>
        <div class="button-row compact">
          <button class="secondary" data-sheet-action="copy-device-token">Copy token</button>
        </div>
        <div class="label">Copy it now; the server will not show it again.</div>
      ` : ""}
    </section>
  `;
}

const PAGE_TITLES = {
  actions: "Session",
  settings: "Settings",
  commands: "Commands",
  models: "Models",
  thinking: "Thinking",
  sessions: "Sessions",
  "active-sessions": "Sessions",
  devices: "Devices",
  tree: "Session tree",
};

const PAGE_SUBTITLES = {
  actions: "Session details and controls",
  settings: "Account and connected devices",
  commands: "Commands, skills, and prompts",
  models: "Choose a model for this session",
  thinking: "Reasoning depth for this session",
  sessions: "Saved sessions for this project",
  "active-sessions": "Saved sessions for this project",
  devices: "Devices paired with this account",
  tree: "Conversation branches and forks",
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

  const sections = {
    actions: renderActionsSheet(),
    settings: renderSettingsSheet(),
    commands: renderCommandsSheet(),
    models: renderModelsSheet() + renderThinkingSheet(),
    thinking: renderThinkingSheet() + renderModelsSheet(),
    sessions: renderSessionsSheet(),
    // "active-sessions" is kept as an alias so any older caller still works,
    // but both entry points now render the same unified panel.
    "active-sessions": renderSessionsSheet(),
    devices: renderDevicesSheet(),
    tree: renderTreeSheet(),
  };

  const nextHtml = sections[state.sheetMode] || sections.actions;
  if (el.sheetContent.innerHTML !== nextHtml) {
    el.sheetContent.innerHTML = nextHtml;
  }
}
