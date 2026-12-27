// Inline SVG icon set. The app ships no icon font or sprite bundle: each icon
// is a small stroked SVG string that inherits `currentColor`, so it themes with
// the surrounding button/text and needs no extra network request.

const SVG_ATTRS =
  'viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" ' +
  'stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"';

const PATHS = {
  menu: '<path d="M2.5 4h11M2.5 8h11M2.5 12h7" />',
  more: '<circle cx="3.5" cy="8" r="1" fill="currentColor" stroke="none" /><circle cx="8" cy="8" r="1" fill="currentColor" stroke="none" /><circle cx="12.5" cy="8" r="1" fill="currentColor" stroke="none" />',
  back: '<path d="M9.5 3.5L5 8l4.5 4.5" />',
  plus: '<path d="M8 3v10M3 8h10" />',
  close: '<path d="M4 4l8 8M12 4l-8 8" />',
  send: '<path d="M8 13V3M3.5 7.5L8 3l4.5 4.5" />',
  queue: '<path d="M3 5h10M3 8h10M3 11h6" />',
  stop: '<rect x="4" y="4" width="8" height="8" rx="1.5" fill="currentColor" stroke="none" />',
  paperclip:
    '<path d="M13.4 7.3l-5.2 5.2a3.5 3.5 0 0 1-4.9-4.9l6-6a2.3 2.3 0 0 1 3.3 3.3l-6 6a1.2 1.2 0 0 1-1.7-1.7l5.2-5.2" />',
  chevronDown: '<path d="M4 6.5L8 10l4-3.5" />',
  chevronRight: '<path d="M6.5 4L10 8l-3.5 4" />',
  check: '<path d="M3 8.5l3 3 7-7" />',
  copy: '<rect x="5.5" y="5.5" width="7" height="7" rx="1.5" /><path d="M10.5 5.5V4A1.5 1.5 0 0 0 9 2.5H4A1.5 1.5 0 0 0 2.5 4v5A1.5 1.5 0 0 0 4 10.5h1.5" />',
  refresh: '<path d="M13 8a5 5 0 1 1-1.5-3.5M13 2.5V6h-3.5" />',
  search: '<circle cx="7" cy="7" r="3.5" /><path d="M9.8 9.8L13 13" />',
  file: '<path d="M4 2.5h5l3 3V13a.5.5 0 0 1-.5.5h-7A.5.5 0 0 1 4 13V3a.5.5 0 0 1 .5-.5z" /><path d="M9 2.5V6h3" />',
  terminal: '<rect x="2.5" y="3.5" width="11" height="9" rx="1.5" /><path d="M5 6.5L7 8l-2 1.5M8.5 10h2.5" />',
  searchCode:
    '<circle cx="6.5" cy="6.5" r="3" /><path d="M8.8 8.8L12 12M4.8 6.5h3.4M6.5 4.8v3.4" />',
  folder: '<path d="M2.5 4.5A1 1 0 0 1 3.5 3.5h3l1.5 1.5h4.5a1 1 0 0 1 1 1v6a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1z" />',
  bot: '<rect x="3" y="5" width="10" height="8" rx="2" /><path d="M8 2.5V5M5.5 8.5h.01M10.5 8.5h.01M6 11h4" />',
  edit: '<path d="M10.5 2.5l3 3L6 13H3v-3z" />',
  image: '<rect x="2.5" y="3.5" width="11" height="9" rx="1.5" /><path d="M2.5 10l3-3 3 3 2-2 3 3" /><circle cx="6" cy="6" r=".8" fill="currentColor" stroke="none" />',
  camera: '<path d="M2.5 5.5h2l1-1.5h5l1 1.5h2v7h-11z" /><circle cx="8" cy="9" r="2.2" />',
  spinner: '<path d="M8 2.5a5.5 5.5 0 1 1-5.5 5.5" />',
  alert: '<path d="M8 2.5l6 11H2z" /><path d="M8 6.5v3M8 11.5h.01" />',
  clock: '<circle cx="8" cy="8" r="5.5" /><path d="M8 5v3.5l2 1.5" />',
  sparkle:
    '<path d="M8 2.5l1.4 3.6L13 7.5l-3.6 1.4L8 12.5 6.6 8.9 3 7.5l3.6-1.4z" />',
};

/** SVG markup for `name`; unknown names render nothing. */
export function icon(name, extraClass = "") {
  const path = PATHS[name];
  if (!path) return "";
  const klass = extraClass ? ` class="${extraClass}"` : "";
  return `<svg ${SVG_ATTRS}${klass}>${path}</svg>`;
}

/** Tool-name → icon key, used by transcript rows. */
export function toolIcon(name = "") {
  const value = String(name).toLowerCase();
  if (value === "bash" || value === "shell") return "terminal";
  if (value === "read") return "file";
  if (value === "write" || value === "edit") return "edit";
  if (value === "grep" || value === "find" || value === "ls") return "searchCode";
  if (value === "subagent") return "bot";
  if (value === "read_image" || value === "image") return "image";
  return "sparkle";
}

/** Replace placeholder icons declared as `data-icon="name"` in index.html. */
export function hydrateIcons(root = document) {
  for (const node of root.querySelectorAll("[data-icon]")) {
    const markup = icon(node.getAttribute("data-icon") || "");
    if (markup) node.innerHTML = markup;
  }
}
