// Model + thinking-level popover anchored above the composer footer.
//
// This replaces the old full-page Models/Thinking sheets: search, provider
// grouping, a check on the active model, and the thinking-level chips all live
// in one floating panel that closes on selection, Escape, or an outside tap.

import { THINKING_LEVELS } from "./constants.js";
import { escapeHtml } from "./formatters.js";
import { icon } from "./icons.js";
import { el, state } from "./state.js";
import { requestModels, sendRpc } from "./transport.js";
import { renderHeader, showToast } from "./ui.js";

const MODEL_TTL_MS = 5 * 60 * 1000;

function pickerNode() {
  return el.modelPicker || document.getElementById("model-picker");
}

function isOpen() {
  return Boolean(state.modelPickerOpen && pickerNode() && !pickerNode().classList.contains("hidden"));
}

function filteredModels() {
  const query = String(state.modelPickerQuery || "").trim().toLowerCase();
  const models = state.models || [];
  if (!query) return models;
  return models.filter((model) =>
    [model.name, model.id, model.provider]
      .filter(Boolean)
      .some((value) => String(value).toLowerCase().includes(query)));
}

function groupedModels(models) {
  const groups = new Map();
  for (const model of models) {
    const provider = model.provider || "other";
    if (!groups.has(provider)) groups.set(provider, []);
    groups.get(provider).push(model);
  }
  return [...groups.entries()]
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([provider, rows]) => ({
      provider,
      rows: rows.sort((left, right) => String(left.name || left.id).localeCompare(String(right.name || right.id))),
    }));
}

function modelRow(model, index) {
  const current = state.snapshotState?.model;
  const selected = current?.provider === model.provider && current?.id === model.id;
  return `
    <button type="button" class="picker-row${selected ? " is-selected" : ""}" role="option"
      aria-selected="${selected}" data-picker-model data-provider="${escapeHtml(model.provider || "")}"
      data-model-id="${escapeHtml(model.id || "")}" data-model-name="${escapeHtml(model.name || model.id || "")}"
      data-picker-index="${index}">
      <span class="picker-row-main">
        <span class="picker-row-title">${escapeHtml(model.name || model.id || "Model")}</span>
        <span class="picker-row-sub mono">${escapeHtml(`${model.provider || ""}/${model.id || ""}`)}</span>
      </span>
      <span class="picker-row-check">${selected ? icon("check") : ""}</span>
    </button>
  `;
}

function modelsHtml() {
  if (state.modelsLoading && !(state.models || []).length) {
    return '<div class="picker-note">Loading available models…</div>';
  }
  if (state.modelsError) {
    return `<div class="picker-note picker-note-error">${escapeHtml(state.modelsError)}</div>`;
  }
  const models = filteredModels();
  if (!models.length) {
    return `<div class="picker-note">${state.models?.length
      ? "No model matches this search."
      : "No models available yet. Connect a device and select a session."}</div>`;
  }
  let index = 0;
  return groupedModels(models).map((group) => `
    <div class="picker-group" role="group" aria-label="${escapeHtml(group.provider)}">
      <div class="picker-group-head">${escapeHtml(group.provider)}</div>
      ${group.rows.map((model) => modelRow(model, index++)).join("")}
    </div>
  `).join("");
}

function thinkingSupportedByCurrentModel() {
  const model = state.snapshotState?.model || state.status?.model || null;
  const id = model?.id;
  // Unknown (models not fetched yet) stays enabled: the agent clamps the
  // level and the response handler reports what it actually applied.
  if (!id) return true;
  const match = (state.models || []).find((candidate) =>
    candidate.id === id && (!model.provider || candidate.provider === model.provider));
  return match ? match.reasoning !== false : true;
}

function thinkingHtml() {
  if (!thinkingSupportedByCurrentModel()) {
    return '<div class="picker-thinking-note">This model does not support thinking levels.</div>';
  }
  const current = state.snapshotState?.thinkingLevel || "";
  return THINKING_LEVELS.map((level) => {
    const selected = current === level;
    return `<button type="button" class="thinking-chip${selected ? " is-selected" : ""}"
      data-picker-thinking="${escapeHtml(level)}" aria-pressed="${selected}">${escapeHtml(level)}</button>`;
  }).join("");
}

export function renderModelPicker() {
  const node = pickerNode();
  if (!node) return;
  const list = el.modelPickerList || node.querySelector("#model-picker-list");
  const thinking = el.modelPickerThinking || node.querySelector("#model-picker-thinking");
  const status = el.modelPickerStatus || node.querySelector("#model-picker-status");
  if (list) list.innerHTML = modelsHtml();
  if (thinking) thinking.innerHTML = thinkingHtml();
  if (status) {
    status.textContent = (state.models || []).length
      ? `${state.models.length} model${state.models.length === 1 ? "" : "s"}`
      : "";
  }
  const active = list?.querySelector(`[data-picker-index="${state.modelPickerIndex}"]`);
  active?.classList.add("is-active");
  if (active) active.scrollIntoView({ block: "nearest" });
}

/** Anchor the fixed panel to the composer chip (or centre it when the chip
 *  is hidden behind an open page). */
export function positionModelPicker() {
  const node = pickerNode();
  if (!node) return;
  const viewport = window.visualViewport;
  const viewportHeight = viewport?.height || window.innerHeight;
  const viewportTop = viewport?.offsetTop || 0;
  const width = Math.min(440, window.innerWidth - 24);
  const chip = el.modelButton?.getBoundingClientRect();
  let left = Math.round((window.innerWidth - width) / 2);
  let bottom = 96;
  if (chip && chip.width > 0) {
    left = Math.round(Math.max(12, Math.min(chip.left, window.innerWidth - width - 12)));
    bottom = Math.round(Math.max(12, viewportTop + viewportHeight - chip.top + 8));
    // Never taller than the space above the chip: a fixed panel cannot scroll
    // into view, so an oversized one would hide its own search box offscreen.
    const available = Math.max(200, Math.round(chip.top - viewportTop - 16));
    node.style.maxHeight = `${Math.min(520, available)}px`;
  } else {
    node.style.removeProperty("max-height");
  }
  // Second pass: after the first layout, pull the panel down if it would still
  // start above the viewport.
  const height = node.getBoundingClientRect().height;
  if (height > 0) {
    bottom = Math.min(bottom, Math.round(viewportTop + viewportHeight - height - 8));
  }
  node.style.setProperty("--picker-left", `${left}px`);
  node.style.setProperty("--picker-bottom", `${bottom}px`);
  node.style.setProperty("--picker-width", `${width}px`);
}

export function openModelPicker({ focus = true } = {}) {
  const node = pickerNode();
  if (!node) return;
  state.modelPickerOpen = true;
  el.modelButton?.setAttribute("aria-expanded", "true");
  state.modelPickerQuery = "";
  state.modelPickerIndex = -1;
  node.classList.remove("hidden");
  document.body.classList.add("picker-open");
  positionModelPicker();
  renderModelPicker();
  const search = el.modelPickerSearch || node.querySelector("#model-picker-search");
  if (search) {
    search.value = "";
    el.modelPickerClear?.classList.add("hidden");
    if (focus) {
      search.focus({ preventScroll: true });
      search.select?.();
    }
  }
  const stale = !state.models?.length || !state.modelsFetchedAt ||
    Date.now() - state.modelsFetchedAt > MODEL_TTL_MS;
  if (stale && state.socket?.readyState === WebSocket.OPEN && state.activeSessionId) {
    requestModels();
  }
}

export function closeModelPicker({ restoreFocus = false } = {}) {
  const node = pickerNode();
  state.modelPickerOpen = false;
  el.modelButton?.setAttribute("aria-expanded", "false");
  state.modelPickerQuery = "";
  state.modelPickerIndex = -1;
  node?.classList.add("hidden");
  document.body.classList.remove("picker-open");
  if (restoreFocus) el.modelButton?.focus({ preventScroll: true });
}

export function toggleModelPicker() {
  if (isOpen()) closeModelPicker({ restoreFocus: true });
  else openModelPicker();
}

function chooseModel(provider, id, name) {
  const sent = sendRpc({ type: "set_model", provider, modelId: id });
  if (!sent) return;
  state.snapshotState = {
    ...(state.snapshotState || {}),
    model: { provider, id, name: name || id },
  };
  renderHeader();
  closeModelPicker({ restoreFocus: true });
}

function chooseThinking(level) {
  if (!THINKING_LEVELS.includes(level)) return;
  state.pendingThinkingLevel = level;
  const sent = sendRpc({ type: "set_thinking_level", level });
  if (!sent) {
    state.pendingThinkingLevel = null;
    return;
  }
  state.snapshotState = { ...(state.snapshotState || {}), thinkingLevel: level };
  renderHeader();
  renderModelPicker();
}

/** Delegated interaction for the picker; bindings.js calls it on clicks. */
export function handleModelPickerClick(event) {
  const node = pickerNode();
  if (!node || !node.contains(event.target)) return false;
  const target = event.target.closest("button");
  if (!target) return false;

  if (target.hasAttribute("data-picker-model")) {
    chooseModel(
      target.getAttribute("data-provider") || "",
      target.getAttribute("data-model-id") || "",
      target.getAttribute("data-model-name") || "",
    );
    return true;
  }
  if (target.hasAttribute("data-picker-thinking")) {
    chooseThinking(target.getAttribute("data-picker-thinking") || "");
    return true;
  }
  if (target.getAttribute("data-picker-action") === "refresh") {
    if (!requestModels()) showToast("Not connected to Pi.", "error");
    return true;
  }
  return false;
}

/** Keyboard support for the search input (Up/Down/Enter/Escape). */
export function handleModelPickerKeydown(event) {
  const node = pickerNode();
  if (!node || !isOpen()) return false;
  if (event.key === "Escape") {
    event.preventDefault();
    closeModelPicker({ restoreFocus: true });
    return true;
  }
  if (!["ArrowDown", "ArrowUp", "Enter"].includes(event.key)) return false;
  const rows = [...node.querySelectorAll("[data-picker-model]")];
  if (!rows.length) return false;
  event.preventDefault();
  if (event.key === "Enter") {
    const index = Math.max(0, Math.min(state.modelPickerIndex, rows.length - 1));
    rows[index]?.click();
    return true;
  }
  const delta = event.key === "ArrowDown" ? 1 : -1;
  state.modelPickerIndex = Math.max(0, Math.min(rows.length - 1, state.modelPickerIndex + delta));
  for (const [index, row] of rows.entries()) row.classList.toggle("is-active", index === state.modelPickerIndex);
  rows[state.modelPickerIndex]?.scrollIntoView({ block: "nearest" });
  return true;
}

export function modelPickerIsOpen() {
  return isOpen();
}
