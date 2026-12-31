import { addAttachments, clearAttachments, removeAttachment, renderAttachmentStrip, syncAttachmentsWithPrompt } from "./attachments.js";
import { clearAutocompleteSuggestions, renderAutocompleteItems } from "./autocomplete.js";
import { normalizeServerBase, setServerBase } from "./config.js";
import { toggleSidebar } from "./shell.js";
import { renderCommandSuggestions } from "./autocomplete-controller.js";
import { applyAutocompleteItem, removeOfflinePrompt, scheduleDraftSave, sendOfflinePrompt, submitPrompt } from "./commands.js";
import { hydrateIcons } from "./icons.js";
import {
  closeModelPicker,
  handleModelPickerClick,
  handleModelPickerKeydown,
  modelPickerIsOpen,
  positionModelPicker,
  renderModelPicker,
  toggleModelPicker,
} from "./picker.js";
import {
  closeSessionSwitcher,
  handleSessionSwitcherClick,
  renderSessionSwitcher,
  sessionSwitcherIsOpen,
  toggleSessionSwitcher,
} from "./session-switcher.js";
import { el, state } from "./state.js";
import { handleSheetButtonAction, sheetButtonActionKey } from "./sheet-actions.js";
import { backPage, closeSheet, openSheet } from "./sheet-navigation.js";
import { renderSheet } from "./sheets-view.js";
import { connectSocket, refreshAll, requestEarlierMessages, sendRpc } from "./transport.js";
import { detailStateKey } from "./messages.js";
import {
  autoResizeTextarea,
  closeTokenModal,
  copyText,
  isNearBottom,
  scheduleComposerLayoutSync,
  scrollMessagesToBottom,
  setFollowLatest,
  setLoginBusy,
  setLoginError,
  showBanner,
  showToast,
  updateComposerState,
  storeToken,
} from "./ui.js";

function moveAutocompleteSelection(delta) {
  const count = state.autocompleteItems.length;
  if (!count) return;
  state.autocompleteIndex = ((state.autocompleteIndex || 0) + delta + count) % count;
  renderAutocompleteItems(state.autocompleteItems);
}

export function initializeBindings({ handleEnvelope, handleAuthFailure }) {
  hydrateIcons(document);

  el.promptInput.addEventListener("input", () => {
    syncAttachmentsWithPrompt();
    autoResizeTextarea();
    updateComposerState();
    renderCommandSuggestions();
    scheduleDraftSave();
  });

  el.promptInput.addEventListener("click", () => {
    renderCommandSuggestions();
  });

  el.promptInput.addEventListener("keyup", (event) => {
    if (["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End"].includes(event.key)) {
      renderCommandSuggestions();
    }
  });

  // Enter submits; Shift+Enter (or the mobile keyboard's newline key) inserts a newline.
  // `isComposing` guards against IME candidate selection (Chinese/Japanese input).
  el.promptInput.addEventListener("compositionstart", () => {
    state.isComposing = true;
  });
  el.promptInput.addEventListener("compositionend", () => {
    state.isComposing = false;
  });
  el.promptInput.addEventListener("keydown", (event) => {
    if (state.isComposing || event.isComposing || event.keyCode === 229) return;

    // Autocomplete navigation takes the arrow/Tab/Escape keys while the
    // suggestion strip is open; Enter accepts the highlighted item.
    const suggestions = state.autocompleteItems;
    if (suggestions.length && state.autocompleteContext && !event.shiftKey && !event.ctrlKey && !event.metaKey && !event.altKey) {
      if (event.key === "ArrowDown" || event.key === "ArrowUp") {
        event.preventDefault();
        moveAutocompleteSelection(event.key === "ArrowDown" ? 1 : -1);
        return;
      }
      if (event.key === "Tab" || event.key === "Enter") {
        event.preventDefault();
        applyAutocompleteItem(suggestions[state.autocompleteIndex] || suggestions[0]);
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        clearAutocompleteSuggestions();
        return;
      }
    }

    if (event.key !== "Enter") return;
    if (event.shiftKey || event.ctrlKey || event.metaKey || event.altKey) return;

    event.preventDefault();
    submitPrompt();
  });

  // Model/thinking popover and topbar session switcher.
  el.modelButton?.addEventListener("click", (event) => {
    event.stopPropagation();
    toggleModelPicker();
  });
  el.sessionMenuButton?.addEventListener("click", (event) => {
    event.stopPropagation();
    toggleSessionSwitcher();
  });

  const closeTopbarMenu = () => {
    el.topbarMenu?.classList.add("hidden");
    el.topbarActionsButton?.setAttribute("aria-expanded", "false");
  };
  const toggleTopbarMenu = () => {
    if (!el.topbarMenu) return;
    const open = el.topbarMenu.classList.contains("hidden");
    el.topbarMenu.classList.toggle("hidden", !open);
    el.topbarActionsButton?.setAttribute("aria-expanded", String(open));
  };
  el.topbarActionsButton?.addEventListener("click", (event) => {
    event.stopPropagation();
    toggleTopbarMenu();
  });
  el.topbarMenu?.addEventListener("click", (event) => {
    const action = event.target.closest("[data-topbar-action]")?.getAttribute("data-topbar-action");
    if (!action) return;
    closeTopbarMenu();
    if (action === "refresh") {
      sendRpc({ type: "refresh" });
      refreshAll({ forceQuota: true });
      showToast("Refreshing…");
    } else {
      openSheet(action);
    }
  });
  const syncModelPickerClear = () => {
    el.modelPickerClear?.classList.toggle("hidden", !el.modelPickerSearch?.value);
  };
  el.modelPickerSearch?.addEventListener("input", () => {
    state.modelPickerQuery = el.modelPickerSearch.value;
    state.modelPickerIndex = -1;
    syncModelPickerClear();
    renderModelPicker();
  });
  el.modelPickerSearch?.addEventListener("keydown", handleModelPickerKeydown);
  el.modelPickerClear?.addEventListener("click", () => {
    if (!el.modelPickerSearch) return;
    el.modelPickerSearch.value = "";
    el.modelPickerSearch.dispatchEvent(new Event("input", { bubbles: true }));
    el.modelPickerSearch.focus();
  });
  el.modelPicker?.addEventListener("click", (event) => {
    if (handleModelPickerClick(event)) event.stopPropagation();
  });
  el.sessionSwitcherSearch?.addEventListener("input", () => {
    state.sessionSwitcherQuery = el.sessionSwitcherSearch.value;
    renderSessionSwitcher();
  });
  el.sessionSwitcher?.addEventListener("click", (event) => {
    if (handleSessionSwitcherClick(event)) event.stopPropagation();
  });
  const repositionPicker = () => {
    if (modelPickerIsOpen()) positionModelPicker();
  };
  window.addEventListener("resize", repositionPicker, { passive: true });
  window.visualViewport?.addEventListener("resize", repositionPicker, { passive: true });

  document.addEventListener("pointerdown", (event) => {
    if (modelPickerIsOpen() && !el.modelPicker?.contains(event.target) && !el.modelButton?.contains(event.target)) {
      closeModelPicker();
    }
    if (sessionSwitcherIsOpen() && !el.sessionSwitcher?.contains(event.target) && !el.sessionMenuButton?.contains(event.target)) {
      closeSessionSwitcher();
    }
    if (el.topbarMenu && !el.topbarMenu.classList.contains("hidden")
      && !el.topbarMenu.contains(event.target)
      && !el.topbarActionsButton?.contains(event.target)) {
      closeTopbarMenu();
    }
  });

  document.addEventListener("click", (event) => {
    const action = event.target.closest("[data-empty-action]")?.getAttribute("data-empty-action");
    if (!action) return;
    openSheet(action);
  });

  document.addEventListener("click", (event) => {
    if (!event.target.closest("[data-copy-command-result]")) return;
    void copyText(state.commandResult?.text || "").then((ok) => {
      showToast(ok ? "Copied." : "Could not copy to the clipboard.", ok ? undefined : "error");
    });
  });

  // Code-block and message copy buttons.
  document.addEventListener("click", (event) => {
    const target = event.target.closest("[data-copy-code], [data-copy-message]");
    if (!target) return;
    let text = "";
    if (target.hasAttribute("data-copy-code")) {
      // Tool panels put the command in a <pre> before the terminal output, so
      // resolving "the first pre" copies the wrong text. The output button sits
      // in `.tool-terminal-head`, whose next sibling is the output block.
      const terminalHead = target.closest(".tool-terminal-head");
      const pre = (terminalHead && terminalHead.nextElementSibling) ||
        target.closest(".message-code-wrap")?.querySelector("pre") ||
        target.closest(".tool-panel-body, .tool-group-body")?.querySelector("pre");
      text = pre?.textContent || "";
    } else {
      const message = target.closest(".message");
      const body = message?.querySelector(".message-body");
      if (body) {
        // Copy the prose only: the copy/retry action row must not leak into
        // the clipboard.
        const clone = body.cloneNode(true);
        clone.querySelectorAll(".message-actions, button").forEach((node) => node.remove());
        text = clone.innerText || "";
      } else {
        text = message?.innerText || "";
      }
    }
    void copyText(text).then((ok) => {
      showToast(ok ? "Copied." : "Could not copy to the clipboard.", ok ? undefined : "error");
      if (ok) {
        target.classList.add("copied");
        window.setTimeout(() => target.classList.remove("copied"), 1200);
      }
    });
  });

  // Retry on a failed turn: put the prompt that produced it back in the
  // composer and send it again. This is a new turn (the failed one stays in
  // the transcript), matching what a manual resend would do.
  document.addEventListener("click", (event) => {
    const target = event.target.closest("[data-retry-prompt]");
    if (!target) return;
    event.preventDefault();
    event.stopPropagation();
    const text = target.getAttribute("data-retry-prompt") || "";
    if (!text.trim()) return;
    el.promptInput.value = text;
    el.promptInput.dispatchEvent(new Event("input", { bubbles: true }));
    autoResizeTextarea();
    // A double tap while the first retry is still streaming used to queue the
    // same prompt as a follow-up, running the whole task twice. Keep the text
    // in the composer and let the user choose to queue it after this turn.
    // `state.retrying` counts as busy: an automatic backoff retry is already
    // re-driving this turn, so a manual retry would race it.
    if (state.retrying || state.status?.isStreaming || state.snapshotState?.isStreaming || state.workingUntilSettled) {
      // Persistent banner (not a transient toast): the first tap must explain
      // itself even if the user is not looking at the transcript anymore.
      showBanner("Retry is in the composer — press Send to queue it", "info");
      showToast("Pi is still working. The retry is ready in the composer — press Send to queue it.", "info");
      // Stop repeat taps: the text is already staged, so the button has nothing
      // left to do until this turn settles and the transcript re-renders.
      target.disabled = true;
      target.setAttribute("aria-disabled", "true");
      target.title = "Pi is still working";
      return;
    }
    submitPrompt();
  });

  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    // A blocking extension dialog handles Escape itself (cancel). Closing a
    // popover on the same keypress must not also cancel the approval.
    if (!document.getElementById("ui-modal")?.classList.contains("hidden")) return;
    if (modelPickerIsOpen()) {
      closeModelPicker({ restoreFocus: true });
      return;
    }
    if (sessionSwitcherIsOpen()) closeSessionSwitcher({ restoreFocus: true });
    if (el.topbarMenu && !el.topbarMenu.classList.contains("hidden")) closeTopbarMenu();
  });

  autoResizeTextarea();
  renderCommandSuggestions();
  renderAttachmentStrip();
  scheduleComposerLayoutSync();

  if ("ResizeObserver" in window && el.composerWrap) {
    const composerResizeObserver = new ResizeObserver(() => scheduleComposerLayoutSync());
    composerResizeObserver.observe(el.composerWrap);
  }

  window.addEventListener("resize", scheduleComposerLayoutSync, { passive: true });
  window.visualViewport?.addEventListener("resize", scheduleComposerLayoutSync, { passive: true });

  const noteUserScrollIntent = () => {
    state.lastUserScrollIntentAt = Date.now();
  };

  const syncFollowLatestOnScroll = () => {
    const now = Date.now();
    const fromUser = now - state.lastUserScrollIntentAt < 400;
    if (!fromUser && now < state.ignoreScrollTrackingUntil) return;
    setFollowLatest(isNearBottom());
  };

  window.addEventListener("wheel", noteUserScrollIntent, { passive: true });
  window.addEventListener("touchmove", noteUserScrollIntent, { passive: true });
  window.addEventListener("scroll", syncFollowLatestOnScroll, { passive: true });

  el.refreshButton.addEventListener("click", refreshAll);
  el.abortButton.addEventListener("click", () => sendRpc({ type: "abort" }));
  el.stopButton?.addEventListener("click", () => sendRpc({ type: "abort" }));
  el.jumpToLatestButton?.addEventListener("click", () => {
    // Force + instant: a smooth animation can be cut short by the next
    // snapshot render (and then the button is already hidden but the view is
    // still up the transcript). The scroll itself sets followLatest at the
    // bottom.
    scrollMessagesToBottom({ force: true, behavior: "auto" });
  });
  el.loadEarlierButton?.addEventListener("click", requestEarlierMessages);
  // Commands moved into the ⋯ sheet; the composer button no longer exists.
  el.insertCommandButton?.addEventListener("click", () => openSheet("commands"));
  el.sessionSidebarButton.addEventListener("click", () => toggleSidebar());
  el.steerButton.addEventListener("click", () => submitPrompt({ steer: true }));
  el.sendButton.addEventListener("click", () => submitPrompt());
  el.sheetCloseButton.addEventListener("click", () => {
    if (state.pageStack.length > 0) backPage();
    else closeSheet();
  });
  el.sheetSavedSessionsButton?.addEventListener("click", () => openSheet("sessions"));
  el.attachImageButton.addEventListener("click", () => el.imageInput.click());
  el.imageInput.addEventListener("change", (event) => {
    void addAttachments(event.target.files);
    renderCommandSuggestions();
    el.imageInput.value = "";
  });
  el.cameraButton?.addEventListener("click", () => el.cameraInput?.click());
  el.cameraInput?.addEventListener("change", (event) => {
    void addAttachments(event.target.files);
    renderCommandSuggestions();
    el.cameraInput.value = "";
  });

  // Paste and drop images straight into the composer. `preventDefault` only
  // when the clipboard actually carries images, so normal text paste works.
  el.promptInput.addEventListener("paste", (event) => {
    const files = [...(event.clipboardData?.items || [])]
      .filter((item) => item.kind === "file" && item.type.startsWith("image/"))
      .map((item) => item.getAsFile())
      .filter(Boolean);
    if (!files.length) return;
    event.preventDefault();
    void addAttachments(files);
    renderCommandSuggestions();
  });
  const composerDrop = el.composerWrap;
  for (const type of ["dragenter", "dragover"]) {
    composerDrop?.addEventListener(type, (event) => {
      if (![...(event.dataTransfer?.items || [])].some((item) => item.type.startsWith("image/"))) return;
      event.preventDefault();
      composerDrop.classList.add("drag-over");
      if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    });
  }
  for (const type of ["dragleave", "dragend"]) {
    composerDrop?.addEventListener(type, () => composerDrop.classList.remove("drag-over"));
  }
  composerDrop?.addEventListener("drop", (event) => {
    const files = [...(event.dataTransfer?.files || [])].filter((file) => file.type.startsWith("image/"));
    if (!files.length) return;
    event.preventDefault();
    composerDrop.classList.remove("drag-over");
    void addAttachments(files);
    renderCommandSuggestions();
  });

  el.attachmentStrip.addEventListener("click", (event) => {
    const button = event.target.closest("[data-remove-attachment]");
    if (!button) return;
    removeAttachment(button.getAttribute("data-remove-attachment"));
    renderCommandSuggestions();
  });

  // Cancelling a queued steer / follow-up message. The text rides along so
  // parallel sessions can find and drop the exact entry in pi's real queue.
  el.pendingStrip.addEventListener("click", (event) => {
    const sendButton = event.target.closest("[data-send-offline]");
    if (sendButton) {
      const id = sendButton.getAttribute("data-send-offline");
      if (id) {
        sendButton.disabled = true;
        sendOfflinePrompt(id);
      }
      return;
    }
    const discardButton = event.target.closest("[data-cancel-offline]");
    if (discardButton) {
      const id = discardButton.getAttribute("data-cancel-offline");
      if (id) removeOfflinePrompt(id);
      return;
    }
    const button = event.target.closest("[data-cancel-pending]");
    if (!button) return;
    const id = button.getAttribute("data-cancel-pending");
    if (!id) return;
    const text = button.getAttribute("data-cancel-text") || "";
    button.disabled = true;
    sendRpc({ type: "phone_cancel_pending_message", id, text });
  });

  el.commandStrip.addEventListener("click", (event) => {
    const button = event.target.closest("[data-autocomplete-index]");
    if (!button) return;

    const index = Number(button.getAttribute("data-autocomplete-index"));
    if (!Number.isFinite(index) || index < 0) return;
    applyAutocompleteItem(state.autocompleteItems[index]);
  });

  el.sheetContent.addEventListener("change", (event) => {
    if (!(event.target instanceof HTMLSelectElement)) return;
    if (!event.target.hasAttribute("data-command-category-select")) return;
    state.commandSheetCategory = event.target.value;
    renderSheet();
  });

  // Session search. Delegated because the sheet content is re-rendered on every
  // update, which would drop a directly-bound listener.
  el.sheetContent.addEventListener("input", (event) => {
    const target = event.target;
    if (!(target instanceof HTMLInputElement)) return;
    if (target.id === "shell-command-input") {
      state.shellCommand = target.value;
      return;
    }
    if (target.id === "transcript-search") {
      state.searchQuery = target.value;
      renderSheet();
      const next = document.querySelector("#transcript-search");
      if (next instanceof HTMLInputElement) {
        next.focus();
        const end = next.value.length;
        try { next.setSelectionRange(end, end); } catch { /* type=search may not support it */ }
      }
      return;
    }
    if (target.id !== "session-search") return;
    state.sessionQuery = target.value;
    state.sessionListLimit = 12;
    renderSheet();
    // renderSheet replaces the input, so restore focus and caret position.
    const next = document.querySelector("#session-search");
    if (next instanceof HTMLInputElement) {
      next.focus();
      const end = next.value.length;
      try { next.setSelectionRange(end, end); } catch { /* type=search may not support it */ }
    }
  });

  el.sheetContent.addEventListener("pointerdown", (event) => {
    const button = event.target.closest("button");
    if (!button) return;

    const sheetAction = button.getAttribute("data-sheet-action") || "";
    const shouldHandleEarly = button.hasAttribute("data-active-session-id") || ["new-parent-session", "new-parallel-session"].includes(sheetAction);
    if (!shouldHandleEarly) return;

    event.preventDefault();
    const actionKey = sheetButtonActionKey(button);
    state.lastSheetPointerAction = actionKey;
    state.lastSheetPointerActionAt = Date.now();
    handleSheetButtonAction(button);
  });

  el.sheetContent.addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (!button) return;

    const actionKey = sheetButtonActionKey(button);
    if (state.lastSheetPointerAction === actionKey && Date.now() - state.lastSheetPointerActionAt < 800) {
      state.lastSheetPointerAction = "";
      state.lastSheetPointerActionAt = 0;
      return;
    }

    handleSheetButtonAction(button);
  });

  el.tokenSaveButton.addEventListener("click", () => {
    const rawServer = el.serverInput?.value.trim() || state.serverBase;
    const nextServer = normalizeServerBase(rawServer);
    if (!nextServer) {
      setLoginError("Enter the phone server URL, for example https://phone.example.com.");
      el.serverInput?.focus();
      return;
    }
    const nextToken = el.tokenInput.value.trim();
    if (!nextToken) {
      setLoginError("Enter your personal access token.");
      el.tokenInput.focus();
      return;
    }
    if (nextServer !== state.serverBase && nextToken === state.token) {
      setLoginError("Enter a token issued by the selected server.");
      el.tokenInput.focus();
      return;
    }

    setLoginError("");
    setLoginBusy(true);
    setServerBase(nextServer);
    state.serverBase = nextServer;
    state.token = nextToken;
    storeToken(state.token, state.serverBase);
    state.manuallyClosed = false;
    closeTokenModal();
    connectSocket({ handleEnvelope, handleAuthFailure });
  });

  for (const input of [el.serverInput, el.tokenInput]) {
    input?.addEventListener("keydown", (event) => {
      if (event.key === "Enter") {
        event.preventDefault();
        el.tokenSaveButton.click();
      }
    });
    input?.addEventListener("input", () => {
      if (state.loginError) setLoginError("");
    });
  }
  window.addEventListener("pi-phone-connected", () => {
    setLoginError("");
    setLoginBusy(false);
  });

  document.addEventListener("toggle", (event) => {
    const details = event.target;
    if (!(details instanceof HTMLDetailsElement)) return;

    const itemId = details.getAttribute("data-tool-panel");
    if (itemId) {
      state.toolPanelOpen.set(itemId, details.open);
      return;
    }

    // Message-level sections (Thinking / Tool calls / Details). Do not write
    // `detailOpen` from this listener: re-rendering the transcript also fires
    // toggle events, and a write here would make the next
    // syncDetailStateFromDom() mistake a DOM-churn toggle for the stored value.
    // That function sees the real user toggle by comparing the DOM against the
    // state it last wrote, then records `detailOpen` and the user-intent mark.
  }, true);

  window.addEventListener("beforeunload", () => {
    state.manuallyClosed = true;
    if (state.socket) state.socket.close();
    clearAttachments();
  });
}
