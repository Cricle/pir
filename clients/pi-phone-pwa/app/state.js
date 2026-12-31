import { getServerBase, loadStoredToken } from "./config.js";

export const state = {
  serverBase: getServerBase(),
  sidebarOpen: false,
  health: null,
  serverStatus: null,
  status: null,
  snapshotState: null,
  snapshotWorkerId: null,
  messages: [],
  /**
   * Messages queued with pi but not yet delivered (steer / follow-up).
   * Mirrors SessionStatus.pendingMessages so the UI can show and cancel them.
   */
  pendingMessages: [],
  /** Inline login state; auth failures must be visible inside the login card. */
  loginError: "",
  loginBusy: false,
  /** Force one scroll-to-latest after the next snapshot of a newly selected session. */
  pendingLatestScroll: false,
  pendingLatestSessionId: null,
  /** True while attachments are being read/compressed, so Send cannot double-fire. */
  composerBusy: false,
  /**
   * Prompts typed while the relay socket was down. Kept per session in
   * localStorage until the user explicitly sends or cancels them; reconnecting
   * never replays them automatically (a reconnect must not run a prompt twice).
   */
  offlineQueue: [],
  // Windowing: the server sends only the most recent messages. These track
  // whether older history exists on the server and how much is already loaded.
  historyTruncated: false,
  totalMessageCount: 0,
  loadedMessageCount: 0,
  loadingEarlier: false,
  commands: [],
  models: [],
  modelsLoading: false,
  modelsError: null,
  /** When the last model catalogue arrived (the picker refreshes after 5m). */
  modelsFetchedAt: 0,
  /** Model/thinking popover anchored above the composer footer. */
  modelPickerOpen: false,
  modelPickerQuery: "",
  modelPickerIndex: -1,
  /** Requested level awaiting the agent's applied level (`set_thinking_level`). */
  pendingThinkingLevel: null,
  /** Topbar session switcher popover. */
  sessionSwitcherOpen: false,
  sessionSwitcherQuery: "",
  /**
   * Local CLI slash commands (/new, /compact, /reload, …) duplicate the phone
   * UI and clutter the "/" suggestions, so they are hidden by default; a
   * Settings toggle brings them back. Typing one still executes it.
   */
  showLocalCommands: (() => {
    try {
      return localStorage.getItem("pi-phone-local-commands") === "true";
    } catch {
      return false;
    }
  })(),
  /** Sidebar session filter (persisted under `pi-phone-sidebar-filter`). */
  sidebarSessionQuery: (() => {
    try {
      return localStorage.getItem("pi-phone-sidebar-filter") || "";
    } catch {
      return "";
    }
  })(),
  /** Mode catalogue returned by the mode plugin's `/mode --json`. */
  modes: [],
  currentMode: "",
  modesLoading: false,
  modesError: null,
  /** Native mode/foreman approvals from `/approvals --json`. */
  modeApprovals: [],
  /** Mode/plan approvals cached per session, so switching does not erase them. */
  modeApprovalsBySession: new Map(),
  modeStatus: {},
  lastForemanApprovals: "",
  modeApprovalsLoading: false,
  modeApprovalsError: null,
  /** Mode chosen on the new-session page, applied after the session spawns. */
  newSessionMode: "",
  pendingPreferredMode: null,
  /**
   * Correlated queue of in-flight internal `/mode --json` / `/approvals
   * --json` / switch / decision requests. Independent entries keep the two
   * refreshes from overwriting each other (which used to loop forever).
   */
  pendingModeRequests: [],
  /** Newest queue entry; kept for the session-switch reset path in commands.js. */
  pendingModeRequest: null,
  /** Timer that injects the plan-execution follow-up after a CONFIRMED approval. */
  planExecuteTimer: 0,
  /** Workspaces advertised by online agents via the catalog frame. */
  workspaces: [],
  /** Model chosen in the new-session page for the next session. */
  preferredModel: null,
  /** Set while a `session-spawn` is waiting for its catalog row. */
  pendingNewSession: false,
  /**
   * Local id (`active-session-N`) reported by the agent's `session-spawned`
   * event. Needed because a restarted agent can reuse an id whose OLD offline
   * row is still in the catalog: an "is this row new?" diff then never fires
   * and the phone would stay on the parent after creating a parallel session.
   */
  pendingSpawnedLocalId: null,
  pendingPreferredModel: null,
  newSessionWorkspace: "",
  newSessionBrowsing: false,
  browseResult: null,
  browseLoading: false,
  sessions: [],
  /** Unified Sessions panel state. */
  sessionsLoading: false,
  sessionQuery: "",
  sessionListLimit: 12,
  showSubagents: false,
  subagentCount: 0,
  activeSessions: [],
  activeSessionId: null,
  catalogHasMore: false,
  catalogNextCursor: null,
  catalogAppending: false,
  selectionSocket: null,
  /** Device whose "offline, reconnect" banner is showing; cleared on return. */
  offlineBannerDeviceId: null,
  devices: [],
  devicesExpanded: false,
  lastDeviceToken: null,
  /** Device id bound to `lastDeviceToken`; `/phone-start` needs `--device-id` for it. */
  lastDeviceId: null,
  lastDeviceName: null,
  pendingDeviceRevoke: null,
  /** Saved-session delete: first tap arms, second confirms. */
  pendingSessionDeletePath: null,
  sessionDeleteBusy: false,
  sessionDeleteTarget: null,
  /** Files page: the directory being listed and the file opened from it. */
  filesPath: "",
  filesListing: null,
  filesLoading: false,
  filesRead: null,
  filesError: null,
  /** Shell page: last command output + whether one is running. */
  shellCommand: "",
  shellResult: null,
  shellRunning: false,
  shellRunId: "",
  /** First `bash_execution_update.id` seen; the relay forwards its own id. */
  shellEventId: "",
  /** Streamed stdout/stderr of the running shell command (bash_execution_update). */
  shellLiveOutput: "",
  /**
   * Background tool calls in flight (`background_calls`): refreshed whenever
   * the Background page opens or a call is aborted.
   */
  backgroundCalls: [],
  /** Recent finished background calls, newest first (client-side ring). */
  backgroundRecent: [],
  backgroundLoading: false,
  backgroundError: null,
  /**
   * Auto-retry mirror. The parent session reports `autoRetryEnabled` in its
   * status/snapshot state; a pool child's `get_state` keeps the upstream
   * `RpcSessionState` shape, so this local value backs the toggle until the
   * child answers one.
   */
  autoRetryEnabled: true,
  /** True between `auto_retry_start` and `auto_retry_end` (the retry wait). */
  retrying: false,
  /** Session rename composer: whether the input is open, and its draft. */
  renamingSession: false,
  sessionNameDraft: "",
  tree: null,
  treeLoading: false,
  treeError: null,
  /** Timer that stops the tree spinner when the agent never answers. */
  treeRequestTimer: null,
  /** Review/Diff page: aggregated edit/write entries from get_messages. */
  review: null,
  reviewLoading: false,
  reviewError: null,
  reviewRequestTimer: null,
  /** Transcript search page. `fullTranscript` is the get_messages snapshot. */
  searchQuery: "",
  fullTranscript: null,
  fullTranscriptSessionId: null,
  fullTranscriptLoading: false,
  fullTranscriptError: null,
  fullTranscriptPurpose: null,
  fullTranscriptTimer: null,
  fullTranscriptOnDone: null,
  fullTranscriptOnFail: null,
  pendingExportFormat: null,
  commandResult: null,
  lastSlashCommand: "",
  stats: null,
  widgets: new Map(),
  customEvents: [],
  footerStatus: "",
  workingMessage: "",
  workingVisible: true,
  workingFrames: null,
  hiddenThinkingLabel: "",
  quota: null,
  quotaRequestId: 0,
  liveAssistant: null,
  liveTools: new Map(),
  followLatest: true,
  lastAutoFollowAt: 0,
  lastAutoFollowHeight: 0,
  ignoreScrollTrackingUntil: 0,
  lastUserScrollIntentAt: 0,
  pendingUiRequest: null,
  /**
   * Dialog-class `extension_ui_request`s seen live on this connection, kept
   * even after the modal closes so the Approvals inbox can list and answer
   * requests that belong to another session.
   */
  uiRequests: [],
  /** Answer waiting for its session selection to land (`session-select`). */
  pendingUiAnswer: null,
  /** Session to open as soon as the catalog lists it (notification click). */
  pendingOpenSessionId: null,
  /** Browser notifications opt-in (persisted under `pi-phone-notify`). */
  notificationsEnabled: (() => {
    try {
      return localStorage.getItem("pi-phone-notify") === "true";
    } catch {
      return false;
    }
  })(),
  socket: null,
  reconnectTimer: null,
  manuallyClosed: false,
  token: loadStoredToken(),
  themePreference: "system",
  showThinking: (() => {
    try {
      return localStorage.getItem("pi-phone-show-thinking") !== "false";
    } catch {
      return true;
    }
  })(),
  sheetMode: null,
  pageStack: [],
  pageTitle: "",
  commandSheetCategory: "local",
  autocompleteContext: null,
  autocompleteItems: [],
  /** Highlighted suggestion (Up/Down move it; Enter/Tab accept it). */
  autocompleteIndex: 0,
  autocompleteRemoteRequestId: 0,
  autocompleteRemoteTimer: null,
  attachments: [],
  nextAttachmentTokenId: 1,
  lastSheetPointerAction: "",
  lastSheetPointerActionAt: 0,
  toolPanelOpen: new Map(),
  // Message-level <details> (Thinking / Tool calls / Details), keyed by
  // message id + section title so open state survives re-renders.
  detailOpen: new Map(),
  /**
   * Detail keys the user opened/closed by hand. The auto thinking behaviour
   * (open while reasoning, collapse when the answer starts) must not override
   * a deliberate choice.
   */
  thinkingUserToggled: new Set(),
  /**
   * Id of the message whose Thinking section the user manually expanded and
   * is reading. The streaming auto-collapse stands down for that message
   * until the user collapses it themselves (or the transcript resets).
   */
  userExpandedThinkingId: null,
  statusCardOpen: false,
  isComposing: false,
  /**
   * Working-indicator latch: set on agent_start, cleared on agent_end.
   * Keeps the bottom spinner visible through snapshot gaps between tool
   * calls instead of blinking off while the next call is still coming.
   */
  workingUntilSettled: false,
};

export const el = {
  abortButton: document.querySelector("#abort-button"),
  attachImageButton: document.querySelector("#attach-image-button"),
  attachmentStrip: document.querySelector("#attachment-strip"),
  banner: document.querySelector("#banner"),
  chatView: document.querySelector("#chat-view"),
  commandStrip: document.querySelector("#command-strip"),
  composerWrap: document.querySelector(".composer-wrap"),
  connectionPill: document.querySelector("#connection-pill"),
  topbarDevice: document.querySelector("#topbar-device"),
  modelButton: document.querySelector("#model-button"),
  modelQuickLabel: document.querySelector("#model-quick-label"),
  modelPicker: document.querySelector("#model-picker"),
  modelPickerSearch: document.querySelector("#model-picker-search"),
  modelPickerClear: document.querySelector("#model-picker-clear"),
  modelPickerList: document.querySelector("#model-picker-list"),
  modelPickerThinking: document.querySelector("#model-picker-thinking"),
  modelPickerStatus: document.querySelector("#model-picker-status"),
  sessionSwitcher: document.querySelector("#session-switcher"),
  sessionSwitcherSearch: document.querySelector("#session-switcher-search"),
  sessionSwitcherList: document.querySelector("#session-switcher-list"),
  sessionMenuButton: document.querySelector("#session-menu-button"),
  topbarActionsButton: document.querySelector("#topbar-actions-button"),
  topbarActionsBadge: document.querySelector("#topbar-actions-badge"),
  topbarMenu: document.querySelector("#topbar-menu"),
  topbarMenuApprovals: document.querySelector("#topbar-menu-approvals"),
  sidebarSessionFilter: document.querySelector("#sidebar-session-filter"),
  cwdValue: document.querySelector("#cwd-value"),
  imageInput: document.querySelector("#image-input"),
  cameraInput: document.querySelector("#camera-input"),
  cameraButton: document.querySelector("#camera-button"),
  insertCommandButton: document.querySelector("#insert-command-button"),
  jumpToLatestButton: document.querySelector("#jump-to-latest-button"),
  loadEarlierButton: document.querySelector("#load-earlier-button"),
  loginModal: document.querySelector("#login-modal"),
  messages: document.querySelector("#messages"),
  pageBackButton: document.querySelector("#page-close-button"),
  pageContent: document.querySelector("#page-content"),
  pageSubtitle: document.querySelector("#page-subtitle"),
  pageTitle: document.querySelector("#page-title"),
  pageView: document.querySelector("#page-view"),
  workingIndicator: document.querySelector("#working-indicator"),
  modelValue: document.querySelector("#model-value"),
  pendingStrip: document.querySelector("#pending-strip"),
  promptInput: document.querySelector("#prompt-input"),
  quotaContext: document.querySelector("#quota-context"),
  quotaCwd: document.querySelector("#quota-cwd"),
  quotaMetaRow: document.querySelector("#quota-meta-row"),
  quotaPillsRow: document.querySelector("#quota-pills-row"),
  quotaPrimary: document.querySelector("#quota-primary"),
  quotaRow: document.querySelector("#quota-row"),
  quotaSecondary: document.querySelector("#quota-secondary"),
  refreshButton: document.querySelector("#refresh-button"),
  sendButton: document.querySelector("#send-button"),
  statusCard: document.querySelector("#status-card"),
  statusDot: document.querySelector("#status-dot"),
  stopButton: document.querySelector("#stop-button"),
  serverValue: document.querySelector("#server-value"),
  sessionSidebarButton: document.querySelector("#session-sidebar-button"),
  sessionValue: document.querySelector("#session-value"),
  sheetCloseButton: document.querySelector("#page-close-button"),
  sheetContent: document.querySelector("#page-content"),
  sheetModal: document.querySelector("#page-view"),
  sheetSavedSessionsButton: null,
  sheetTitle: document.querySelector("#page-title"),
  steerButton: document.querySelector("#steer-button"),
  streamingValue: document.querySelector("#streaming-value"),
  thinkingValue: document.querySelector("#thinking-value"),
  toastHost: document.querySelector("#toast-host"),
  tokenInput: document.querySelector("#token-input"),
  tokenSaveButton: document.querySelector("#token-save-button"),
  serverInput: document.querySelector("#server-input"),
  topbarTitle: document.querySelector("#topbar-title"),
  uiModal: document.querySelector("#ui-modal"),
  uiModalButtons: document.querySelector("#ui-modal-buttons"),
  uiModalInput: document.querySelector("#ui-modal-input"),
  uiModalMessage: document.querySelector("#ui-modal-message"),
  uiModalOptions: document.querySelector("#ui-modal-options"),
  uiModalTitle: document.querySelector("#ui-modal-title"),
  widgetStack: document.querySelector("#widget-stack"),
};
