import { THEME_CSS_VARIABLES } from "./constants.js";
import { storeStoredToken } from "./config.js";
import { formatCwdDisplay, formatTokenCount, sessionDisplayLabel, sessionShortLabel, stripTerminalControlSequences } from "./formatters.js";
import { icon } from "./icons.js";
import { el, state } from "./state.js";

let composerLayoutFrame = 0;
let messageScrollFrame = 0;
let pendingMessageScroll = { force: false, streaming: false, behavior: "smooth" };

const NEAR_BOTTOM_THRESHOLD = 120;
const STREAM_FOLLOW_INTERVAL_MS = 320;
const STREAM_FOLLOW_MIN_HEIGHT_DELTA = 16;
const PROGRAMMATIC_SCROLL_GUARD_MS = 700;

/**
 * Copy text to the clipboard. `navigator.clipboard` only exists in a secure
 * context, so a relay opened over plain HTTP on the LAN needs the legacy
 * textarea path.
 */
export async function copyText(text) {
  const value = String(text ?? "");
  if (!value) return false;
  try {
    await navigator.clipboard.writeText(value);
    return true;
  } catch {
    // Clipboard API needs a secure context; fall back to the legacy path.
  }
  try {
    const area = document.createElement("textarea");
    area.value = value;
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.appendChild(area);
    area.select();
    const ok = document.execCommand("copy");
    area.remove();
    return ok;
  } catch {
    return false;
  }
}

export function storeToken(token, base = state.serverBase) {
  storeStoredToken(token, base);
}

export function resetToken({ clearInput = false } = {}) {
  state.token = "";
  storeToken("");
  if (clearInput) el.tokenInput.value = "";
}

export function applyThemePalette(themePayload) {
  const root = document.documentElement;
  if (root.dataset.theme === "light") {
    for (const cssVariable of Object.values(THEME_CSS_VARIABLES)) {
      root.style.removeProperty(cssVariable);
    }
    delete root.dataset.piTheme;
    return;
  }
  const colors = themePayload?.colors || {};

  for (const [colorKey, cssVariable] of Object.entries(THEME_CSS_VARIABLES)) {
    const value = typeof colors[colorKey] === "string" ? colors[colorKey].trim() : "";
    if (value) root.style.setProperty(cssVariable, value);
    else root.style.removeProperty(cssVariable);
  }

  if (themePayload?.name) root.dataset.piTheme = themePayload.name;
  else delete root.dataset.piTheme;
}

function currentQuotaModel() {
  const model = state.snapshotState?.model;
  if (!model || typeof model !== "object") return null;
  return {
    provider: typeof model.provider === "string" ? model.provider : "",
    modelId: typeof model.id === "string" ? model.id : "",
  };
}

function shouldShowQuotaForModel(model = currentQuotaModel()) {
  if (!model) return false;
  return model.provider === "openai-codex" && /^gpt-/i.test(model.modelId || "");
}

function quotaPillClassName(leftPercent) {
  if (!Number.isFinite(leftPercent)) return "";
  if (leftPercent <= 10) return "danger";
  if (leftPercent <= 25) return "warn";
  return "good";
}

function contextPillClassName(percent) {
  if (!Number.isFinite(percent)) return "";
  if (percent > 90) return "danger";
  if (percent > 70) return "warn";
  return "";
}

function currentContextUsage() {
  const snapshot = state.snapshotState && typeof state.snapshotState === "object" ? state.snapshotState : {};
  const usage = snapshot.contextUsage || state.status?.contextUsage || null;
  const model = snapshot.model || state.status?.model || null;
  const contextWindow = Number(usage?.contextWindow ?? model?.contextWindow);
  if (!Number.isFinite(contextWindow) || contextWindow <= 0) return null;

  const percent = typeof usage?.percent === "number" ? usage.percent : null;
  const percentDisplay = percent === null ? "?" : `${percent.toFixed(1)}%`;

  return {
    percent,
    text: `ctx ${percentDisplay}/${formatTokenCount(contextWindow)}`,
  };
}

export function syncComposerReserve() {
  if (!el.composerWrap) return;
  const reserve = Math.max(144, Math.ceil(el.composerWrap.getBoundingClientRect().height + 16));
  document.documentElement.style.setProperty("--composer-reserve", `${reserve}px`);
}

export function scheduleComposerLayoutSync() {
  if (composerLayoutFrame) return;
  composerLayoutFrame = requestAnimationFrame(() => {
    composerLayoutFrame = 0;
    syncComposerReserve();
  });
}

function isAnyModalOpen() {
  return !el.sheetModal.classList.contains("hidden") || !el.uiModal.classList.contains("hidden") || !el.loginModal.classList.contains("hidden");
}

function scrollingElement() {
  return document.scrollingElement || document.documentElement;
}

export function isNearBottom(threshold = NEAR_BOTTOM_THRESHOLD) {
  const root = scrollingElement();
  if (!root) return true;
  const scrollTop = typeof window.scrollY === "number" ? window.scrollY : root.scrollTop;
  const viewportHeight = window.innerHeight || root.clientHeight || 0;
  return root.scrollHeight - (scrollTop + viewportHeight) <= threshold;
}

export function updateJumpToLatestButton() {
  if (!el.jumpToLatestButton) return;
  const hasMessages = Boolean(state.messages.length || state.liveAssistant || state.liveTools.size);
  // Position, not the follow flag: the page can boot at the top of a long
  // transcript with followLatest still true, and then the only way back down
  // used to be a button that was hidden.
  const shouldShow = hasMessages && !isAnyModalOpen() && !isNearBottom();
  el.jumpToLatestButton.classList.toggle("hidden", !shouldShow);
}

export function setFollowLatest(value) {
  state.followLatest = Boolean(value);
  if (state.followLatest) {
    state.lastAutoFollowAt = 0;
    state.lastAutoFollowHeight = 0;
  }
  updateJumpToLatestButton();
}

function applyMessageScroll(nextScroll) {
  if (isAnyModalOpen()) {
    updateJumpToLatestButton();
    return;
  }

  syncComposerReserve();
  const root = scrollingElement();
  if (!root) {
    updateJumpToLatestButton();
    return;
  }

  if (!nextScroll.force && !state.followLatest && !isNearBottom()) {
    updateJumpToLatestButton();
    return;
  }

  const scrollTop = typeof window.scrollY === "number" ? window.scrollY : root.scrollTop;
  const viewportHeight = window.innerHeight || root.clientHeight || 0;
  const targetTop = Math.max(0, root.scrollHeight - viewportHeight);
  const now = Date.now();
  const heightDelta = Math.abs(root.scrollHeight - state.lastAutoFollowHeight);

  if (!nextScroll.force && nextScroll.streaming) {
    if (state.lastAutoFollowAt && now - state.lastAutoFollowAt < STREAM_FOLLOW_INTERVAL_MS) {
      updateJumpToLatestButton();
      return;
    }
    if (state.lastAutoFollowHeight && heightDelta < STREAM_FOLLOW_MIN_HEIGHT_DELTA) {
      updateJumpToLatestButton();
      return;
    }
  }

  if (Math.abs(targetTop - scrollTop) < 2) {
    state.lastAutoFollowAt = now;
    state.lastAutoFollowHeight = root.scrollHeight;
    state.followLatest = true;
    updateJumpToLatestButton();
    return;
  }

  state.ignoreScrollTrackingUntil = now + PROGRAMMATIC_SCROLL_GUARD_MS;
  window.scrollTo({ top: targetTop, behavior: nextScroll.behavior });
  state.lastAutoFollowAt = now;
  state.lastAutoFollowHeight = root.scrollHeight;
  state.followLatest = true;
  updateJumpToLatestButton();
}

export function scrollMessagesToBottom({ force = false, streaming = false, behavior = "smooth" } = {}) {
  if (isAnyModalOpen()) {
    updateJumpToLatestButton();
    return;
  }

  // A forced jump (the down-arrow button) must not wait for a frame: a
  // background/throttled renderer never fires rAF, which used to hide the
  // button without moving the transcript.
  if (force) {
    if (messageScrollFrame) {
      cancelAnimationFrame(messageScrollFrame);
      messageScrollFrame = 0;
    }
    pendingMessageScroll = { force: false, streaming: false, behavior: "smooth" };
    applyMessageScroll({ force, streaming, behavior });
    return;
  }

  pendingMessageScroll = {
    force: pendingMessageScroll.force || force,
    streaming: pendingMessageScroll.streaming || streaming,
    behavior,
  };

  if (messageScrollFrame) return;
  messageScrollFrame = requestAnimationFrame(() => {
    messageScrollFrame = 0;
    const nextScroll = pendingMessageScroll;
    pendingMessageScroll = { force: false, streaming: false, behavior: "smooth" };
    applyMessageScroll(nextScroll);
  });
}

export function showBanner(text, kind = "info") {
  const cleanText = stripTerminalControlSequences(text || "").trim();
  if (!cleanText) {
    el.banner.classList.add("hidden");
    el.banner.textContent = "";
    el.banner.classList.remove("error");
    return;
  }
  el.banner.textContent = cleanText;
  el.banner.classList.toggle("error", kind === "error");
  el.banner.classList.remove("hidden");
}

export function showToast(text, kind = "info") {
  const cleanText = stripTerminalControlSequences(text || "").trim();
  if (!cleanText) return;
  if ([...el.toastHost.children].some((node) => node.textContent === cleanText)) return;
  const toast = document.createElement("div");
  toast.className = `toast ${kind === "error" ? "error" : ""}`;
  toast.setAttribute("role", kind === "error" ? "alert" : "status");
  toast.textContent = cleanText;
  el.toastHost.appendChild(toast);
  setTimeout(() => toast.remove(), 3500);
}

/**
 * Pi-style compact token summary: ↑in ↓out Rreasoning CHcacheRead.
 *
 * Matches the desktop CLI footer, e.g. `↑4.8M ↓464k R134M CH99.1%`.
 * Falls back to full numbers for small counts (↑254) exactly like pi does.
 */
function usageSummaryText() {
  const t = state.snapshotState?.usageTotals || state.stats?.tokens || null;
  if (!t) return "";
  const compact = (n) => {
    const v = Number(n) || 0;
    if (v < 1000) return String(v);
    if (v < 100000) return `${(v / 1000).toFixed(1)}k`;
    if (v < 1000000) return `${Math.round(v / 1000)}k`;
    return `${(v / 1000000).toFixed(1)}M`;
  };
  const cacheTotal = (Number(t.cacheRead) || 0) + (Number(t.cacheWrite) || 0);
  const total = (Number(t.input) || 0) + (Number(t.output) || 0)
    + (Number(t.reasoning) || 0) + cacheTotal;
  if (total <= 0) return "";
  const hit = cacheTotal > 0 ? `${((Number(t.cacheRead) || 0) / cacheTotal * 100).toFixed(1)}%` : null;
  const parts = [`↑${compact(t.input)}`, `↓${compact(t.output)}`];
  if (Number(t.reasoning) > 0) parts.push(`think ${compact(t.reasoning)}`);
  if (hit) parts.push(`cache ${hit}`);
  return parts.join(" ");
}

export function renderQuota() {
  const cwd = state.status?.cwd || state.health?.cwd || "";
  // A fresh session has no token usage yet; its "0.0%/128k" context pill is
  // pure noise (and makes the mobile footer wrap for nothing).
  const usageText = usageSummaryText();
  const contextUsage = usageText ? currentContextUsage() : null;

  if (cwd) {
    el.quotaCwd.textContent = formatCwdDisplay(cwd);
    el.quotaCwd.title = cwd;
    el.quotaCwd.setAttribute("aria-label", `Working directory ${cwd}`);
    el.quotaCwd.className = "quota-pill cwd-pill mono";
  } else {
    el.quotaCwd.textContent = "";
    el.quotaCwd.title = "";
    el.quotaCwd.removeAttribute("aria-label");
    el.quotaCwd.className = "quota-pill cwd-pill mono hidden";
  }

  // Compact token summary rides in front of the context pill, in the SAME
  // pill so the status bar stays one line: ↑4.8M ↓464k think 134M cache 99.1% ctx 37.0%/1.0M
  if (contextUsage || usageText) {
    el.quotaContext.textContent = usageText ? `${usageText} ${contextUsage ? contextUsage.text : ""}`.trim() : contextUsage.text;
    el.quotaContext.title = "Tokens this session (in/out/reasoning/cache-hit) · context window";
    el.quotaContext.setAttribute("aria-label", el.quotaContext.title);
    el.quotaContext.className = `quota-pill quota-context-pill mono ${contextPillClassName(contextUsage?.percent)}`.trim();
  } else {
    el.quotaContext.textContent = "";
    el.quotaContext.title = "";
    el.quotaContext.removeAttribute("aria-label");
    el.quotaContext.className = "quota-pill quota-context-pill mono hidden";
  }

  const quotaSupported = shouldShowQuotaForModel();
  if (!quotaSupported) {
    state.quota = null;
  }

  const primary = quotaSupported ? state.quota?.primaryWindow : null;
  const secondary = quotaSupported ? state.quota?.secondaryWindow : null;
  const hasQuotaPills = Boolean(contextUsage || (state.quota?.visible && (primary || secondary)));

  if (primary) {
    el.quotaPrimary.textContent = primary.text;
    el.quotaPrimary.title = `${primary.label} quota remaining`;
    el.quotaPrimary.setAttribute("aria-label", `${primary.label} quota remaining ${primary.text}`);
    el.quotaPrimary.className = `quota-pill ${quotaPillClassName(primary.leftPercent)}`.trim();
  } else {
    el.quotaPrimary.textContent = "";
    el.quotaPrimary.title = "";
    el.quotaPrimary.removeAttribute("aria-label");
    el.quotaPrimary.className = "quota-pill hidden";
  }

  if (secondary) {
    el.quotaSecondary.textContent = secondary.text;
    el.quotaSecondary.title = `${secondary.label} quota remaining`;
    el.quotaSecondary.setAttribute("aria-label", `${secondary.label} quota remaining ${secondary.text}`);
    el.quotaSecondary.className = `quota-pill ${quotaPillClassName(secondary.leftPercent)}`.trim();
  } else {
    el.quotaSecondary.textContent = "";
    el.quotaSecondary.title = "";
    el.quotaSecondary.removeAttribute("aria-label");
    el.quotaSecondary.className = "quota-pill hidden";
  }

  const hasMetaRow = Boolean(cwd);
  el.quotaMetaRow.classList.toggle("hidden", !hasMetaRow);
  el.quotaPillsRow.classList.toggle("hidden", !hasQuotaPills);
  el.quotaRow.classList.toggle("hidden", !(hasMetaRow || hasQuotaPills));
  scheduleComposerLayoutSync();
}

export function updateComposerState() {
  const streaming = Boolean(state.status?.isStreaming || state.snapshotState?.isStreaming);
  const sendLabel = streaming ? "Queue message" : "Send message";
  const hasPayload = Boolean(String(el.promptInput?.value || "").trim() || state.attachments.length);

  el.abortButton.disabled = !streaming;
  if (el.stopButton) {
    el.stopButton.disabled = !streaming;
    el.stopButton.classList.toggle("hidden", !streaming);
  }
  if (el.sendButton) {
    el.sendButton.innerHTML = icon(streaming ? "queue" : "send");
    el.sendButton.setAttribute("aria-label", sendLabel);
    el.sendButton.setAttribute("title", sendLabel);
    // Offline is allowed: submitPrompt turns it into an explicit Pending
    // offline chip. No text/attachment or no selected session is not.
    el.sendButton.disabled = !hasPayload || !state.activeSessionId || state.composerBusy;
  }
  el.steerButton.classList.toggle("hidden", !streaming);
  el.steerButton.disabled = !hasPayload || state.composerBusy;
  scheduleComposerLayoutSync();
}

export function renderHeader() {
  const connected = state.socket?.readyState === WebSocket.OPEN;
  const status = state.status || state.health || {};
  const streaming = Boolean(status.isStreaming || state.snapshotState?.isStreaming);
  const showingPage = Boolean(!el.pageView?.classList.contains("hidden") && state.pageTitle);

  el.connectionPill.textContent = connected ? (streaming ? "Working…" : "Ready") : "Offline";
  el.connectionPill.classList.toggle("offline", !connected);
  // Keep the connection/working state visible on every page: an agent going
  // offline while Settings is open must not look like a healthy connection.
  el.connectionPill.classList.remove("hidden");
  if (el.statusDot) {
    el.statusDot.classList.toggle("online", connected && !streaming);
    el.statusDot.classList.toggle("busy", connected && streaming);
    el.statusDot.classList.toggle("offline", !connected);
    el.statusDot.classList.remove("hidden");
  }

  applyThemePalette(status.theme || state.health?.theme || null);
  const activeLocalId = String(state.activeSessionId || "").split(":").pop();
  const snapshotMatchesActive = !state.snapshotWorkerId || !state.activeSessionId
    || state.snapshotWorkerId === state.activeSessionId
    || state.snapshotWorkerId === activeLocalId;
  const snapshot = snapshotMatchesActive ? (state.snapshotState || {}) : {};
  const activeSession = state.activeSessions.find((session) => session.id === state.activeSessionId) || null;
  const sessionLabel = (activeSession && sessionDisplayLabel(activeSession))
    || snapshot.sessionName
    || snapshot.sessionId
    || "Current session";
  const sessionHeading = activeSession ? sessionShortLabel(activeSession) : sessionLabel;
  const modelLabel = snapshot.model?.name || snapshot.model?.id || activeSession?.model?.name || "Default";

  if (el.topbarTitle) {
    el.topbarTitle.textContent = showingPage ? state.pageTitle : sessionHeading;
    el.topbarTitle.title = showingPage ? state.pageTitle : `${sessionLabel} · ${modelLabel}`;
  }

  // The device that owns the active session, plus a non-normal mode/phase, so
  // a phone user sees plan/foreman state without opening the Actions page.
  if (el.topbarDevice) {
    const activeDeviceId = String(state.activeSessionId || "").split(":")[0];
    const device = (state.devices || []).find((entry) => entry.id === activeDeviceId);
    const mode = String(state.currentMode || state.modeStatus?.mode || "normal").toLowerCase();
    const phase = String(state.modeStatus?.mode_phase || "").trim();
    // A finished foreman run leaves its durable phase (REVIEW/UNVERIFIED) in
    // the status cells; showing it next to "Ready" advertised work that was no
    // longer in flight. Keep the phase only while a turn is running or an
    // approval is actually waiting.
    const phaseLive = Boolean(state.workingUntilSettled || streaming) || (state.modeApprovals || []).length > 0;
    const extras = [
      device?.name && device.name !== sessionHeading ? device.name : "",
      mode && mode !== "normal" ? mode.toUpperCase() : "",
      phaseLive && phase && !/^(idle|—|-)$/i.test(phase) ? phase.toUpperCase() : "",
    ].filter(Boolean);
    el.topbarDevice.textContent = !showingPage && extras.length ? `· ${extras.join(" · ")}` : "";
    el.topbarDevice.title = device?.name || "";
  }

  el.cwdValue.textContent = status.cwd || "—";
  el.sessionValue.textContent = sessionLabel;
  el.modelValue.textContent = modelLabel;
  if (el.modelQuickLabel) el.modelQuickLabel.textContent = modelLabel;
  if (el.modelButton) {
    const showModelButton = Boolean(state.activeSessionId);
    el.modelButton.classList.toggle("hidden", !showModelButton);
    el.modelButton.title = `Model: ${modelLabel}. Tap to switch.`;
  }
  el.thinkingValue.textContent = snapshot.thinkingLevel || "—";
  const owner = status.controlOwner || "cli";
  el.streamingValue.textContent = `${streaming ? "Streaming" : "Idle"} · ${owner}`;
  el.serverValue.textContent = status.serverUrl || status.publicUrl || state.serverBase || "—";

  const approvalIds = new Set();
  for (const session of state.activeSessions || []) {
    if (session.online === false || !session.hasPendingUiRequest) continue;
    approvalIds.add(session.pendingUiRequest?.id || session.id);
  }
  for (const request of state.uiRequests || []) {
    if (request?.id) approvalIds.add(request.id);
  }
  const approvalCount = approvalIds.size + (Array.isArray(state.modeApprovals) ? state.modeApprovals.length : 0);
  if (el.topbarActionsBadge) {
    el.topbarActionsBadge.classList.toggle("hidden", approvalCount === 0);
    el.topbarActionsBadge.title = approvalCount ? `${approvalCount} approval${approvalCount === 1 ? "" : "s"} waiting` : "";
  }
  if (el.topbarMenuApprovals) {
    el.topbarMenuApprovals.textContent = approvalCount ? `${approvalCount} waiting` : "";
  }
  updateComposerState();
  renderQuota();
}

export function autoResizeTextarea() {
  el.promptInput.style.height = "auto";
  el.promptInput.style.height = `${Math.min(el.promptInput.scrollHeight, 168)}px`;
  scheduleComposerLayoutSync();
}

export function renderLoginState() {
  const error = document.querySelector("#login-error");
  if (error) {
    error.textContent = state.loginError || "";
    error.classList.toggle("hidden", !state.loginError);
  }
  if (el.tokenSaveButton) {
    el.tokenSaveButton.disabled = state.loginBusy;
    el.tokenSaveButton.textContent = state.loginBusy ? "Connecting…" : "Connect";
  }
}

export function setLoginError(message) {
  state.loginError = String(message || "");
  renderLoginState();
}

export function setLoginBusy(busy) {
  state.loginBusy = Boolean(busy);
  renderLoginState();
}

export function openTokenModal() {
  if (el.loginModal.classList.contains("hidden")) {
    el.tokenInput.value = state.token;
    if (el.serverInput) el.serverInput.value = state.serverBase;
  }
  // The login view is opaque, but hiding the shell as well keeps a half
  // rendered transcript/sidebar from peeking through during a logout on
  // browsers that composite the fixed layer late.
  document.body.classList.add("logged-out");
  el.loginModal.classList.remove("hidden");
  setTimeout(() => {
    if (el.serverInput && !el.serverInput.value) el.serverInput.focus();
    else el.tokenInput.focus();
  }, 10);
}

export function closeTokenModal() {
  document.body.classList.remove("logged-out");
  el.loginModal.classList.add("hidden");
}

let activeUiModalDismiss = null;
let uiModalReturnFocus = null;
let uiModalQueue = [];

export function clearUiModal() {
  state.pendingUiRequest = null;
  el.uiModal.classList.add("hidden");
  el.uiModalOptions.innerHTML = "";
  el.uiModalButtons.innerHTML = "";
  el.uiModalInput.value = "";
  el.uiModalInput.classList.add("hidden");
  activeUiModalDismiss = null;
  const target = uiModalReturnFocus;
  uiModalReturnFocus = null;
  target?.focus?.({ preventScroll: true });
  if (uiModalQueue.length) {
    const next = uiModalQueue.shift();
    window.setTimeout(() => openUiModalForRequest(next.request, next.onResponse), 0);
  }
}

// Escape cancels the open extension dialog; Tab stays inside it.
document.addEventListener("keydown", (event) => {
  if (el.uiModal.classList.contains("hidden")) return;
  if (event.key === "Escape") {
    event.preventDefault();
    // Keep the same Escape from also closing a popover behind the dialog (the
    // other document-level listener would see the modal already hidden).
    event.stopImmediatePropagation();
    activeUiModalDismiss?.();
    return;
  }
  if (event.key !== "Tab") return;
  const focusable = [...el.uiModal.querySelectorAll("button, textarea, input, select, a[href]")]
    .filter((node) => !node.disabled && node.offsetParent !== null);
  if (!focusable.length) return;
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
});

export function openUiModalForRequest(request, onResponse) {
  if (state.pendingUiRequest && !el.uiModal.classList.contains("hidden")
    && state.pendingUiRequest.id !== request.id) {
    if (!uiModalQueue.some((entry) => entry.request?.id === request.id)) {
      uiModalQueue.push({ request, onResponse });
    }
    return;
  }
  if (el.uiModal.classList.contains("hidden")) {
    uiModalReturnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  }
  state.pendingUiRequest = request;
  activeUiModalDismiss = () => onResponse({ id: request.id, cancelled: true });
  const more = uiModalQueue.length ? ` · ${uiModalQueue.length} more` : "";
  el.uiModalTitle.textContent = `${request.title || "Action required"}${more}`;
  el.uiModalMessage.textContent = request.message || "";
  el.uiModalOptions.innerHTML = "";
  el.uiModalButtons.innerHTML = "";
  el.uiModalInput.value = request.prefill || "";
  el.uiModalInput.classList.add("hidden");

  const addCancel = () => {
    const cancelButton = document.createElement("button");
    cancelButton.className = "secondary";
    cancelButton.textContent = "Cancel";
    cancelButton.addEventListener("click", () => onResponse({ id: request.id, cancelled: true }));
    el.uiModalButtons.appendChild(cancelButton);
  };

  if (request.method === "select") {
    for (const option of request.options || []) {
      // Wire options may be plain strings or {value,label} (a native
      // UiService select: the answer is the opaque value, not the label).
      const value = option && typeof option === "object" ? String(option.value ?? option.label ?? "") : String(option);
      const label = option && typeof option === "object" ? String(option.label ?? option.value ?? "") : String(option);
      const button = document.createElement("button");
      button.textContent = label;
      button.className = "secondary";
      button.addEventListener("click", () => onResponse({ id: request.id, value }));
      el.uiModalOptions.appendChild(button);
    }
    addCancel();
  } else if (request.method === "confirm") {
    const denyButton = document.createElement("button");
    denyButton.className = "secondary";
    denyButton.textContent = "No";
    denyButton.addEventListener("click", () => onResponse({ id: request.id, confirmed: false }));

    const confirmButton = document.createElement("button");
    confirmButton.textContent = "Yes";
    confirmButton.addEventListener("click", () => onResponse({ id: request.id, confirmed: true }));

    el.uiModalButtons.appendChild(denyButton);
    el.uiModalButtons.appendChild(confirmButton);
  } else if (request.method === "input" || request.method === "editor") {
    el.uiModalInput.classList.remove("hidden");
    el.uiModalInput.placeholder = request.placeholder || "";

    const submitButton = document.createElement("button");
    submitButton.textContent = "Submit";
    submitButton.addEventListener("click", () => onResponse({ id: request.id, value: el.uiModalInput.value }));

    addCancel();
    el.uiModalButtons.appendChild(submitButton);
  }

  el.uiModal.classList.remove("hidden");
  setTimeout(() => {
    if (request.method === "input" || request.method === "editor") {
      el.uiModalInput.focus();
      return;
    }
    const firstChoice =
      el.uiModalOptions.querySelector("button") ||
      el.uiModalButtons.querySelector("button");
    firstChoice?.focus();
  }, 10);
}
