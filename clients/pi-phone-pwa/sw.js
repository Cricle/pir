const CACHE = "pi-phone-v136";
// Asset paths are rooted at the registration scope, so a reverse-proxy mount
// (`/phone-8787/`) precaches and falls back inside its own prefix instead of
// the proxy root. At the relay root this is the empty string and the paths
// below stay `/…`.
const SCOPE = new URL(self.registration.scope).pathname.replace(/\/$/, "");
const ASSETS = [
  "/",
  "/styles.css",
  "/shell.css",
  "/app.js",
  "/vendor/marked.esm.js",
  "/app/attachments.js",
  "/app/autocomplete-controller.js",
  "/app/autocomplete.js",
  "/app/bindings.js",
  "/app/command-catalog.js",
  "/app/commands.js",
  "/app/config.js",
  "/app/constants.js",
  "/app/devices.js",
  "/app/formatters.js",
  "/app/full-transcript.js",
  "/app/handlers.js",
  "/app/highlight.js",
  "/app/icons.js",
  "/app/main.js",
  "/app/markdown.js",
  "/app/messages.js",
  "/app/notifications.js",
  "/app/picker.js",
  "/app/review.js",
  "/app/session-switcher.js",
  "/app/sheet-actions.js",
  "/app/sheet-navigation.js",
  "/app/shell.js",
  "/app/sheets-view.js",
  "/app/state.js",
  "/app/theme.js",
  "/app/tool-rendering.js",
  "/app/transport.js",
  "/app/ui.js",
  "/manifest.webmanifest",
  "/icon.svg",
].map((path) => `${SCOPE}${path}`);
const APP_SHELL = new Set(ASSETS);

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open(CACHE).then(async (cache) => {
      // `reload` bypasses an HTTP cache that may still hold the previous
      // deploy (a CDN/Browser-Cache-TTL can mark the modules fresh for hours).
      await Promise.all(ASSETS.map(async (asset) => {
        const response = await fetch(asset, { cache: "reload" });
        if (!response.ok) throw new Error(`precache ${asset}: ${response.status}`);
        await cache.put(asset, response);
      }));
    }),
  );
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys().then((keys) => Promise.all(keys.filter((key) => key !== CACHE).map((key) => caches.delete(key)))),
  );
  self.clients.claim();
});

async function updateCache(request) {
  // Revalidate instead of trusting a fresh-looking HTTP cache entry: the
  // relay serves content hashes (ETag), so an unchanged file is a 304.
  const response = await fetch(request, { cache: "no-cache" });
  if (response.ok) {
    const copy = response.clone();
    caches.open(CACHE).then((cache) => cache.put(request, copy));
  }
  return response;
}

self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.method !== "GET") return;

  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  // Mounted under a per-instance prefix (e.g. /phone-8787) when reverse-proxied.
  const relative = url.pathname.startsWith(`${SCOPE}/`) ? url.pathname.slice(SCOPE.length) : url.pathname;
  if (relative.startsWith("/api/") || relative === "/ws") return;

  const useNetworkFirst = request.mode === "navigate" || APP_SHELL.has(relative);

  if (useNetworkFirst) {
    event.respondWith(
      updateCache(request).catch(async () => {
        const cached = await caches.match(request, { ignoreSearch: true });
        if (cached) return cached;
        return caches.match(`${SCOPE}/`);
      }),
    );
    return;
  }

  event.respondWith(
    caches.match(request, { ignoreSearch: true }).then((cached) => {
      if (cached) return cached;
      return updateCache(request);
    }),
  );
});

// Server Web Push: approval requests, finished turns, and background calls.
// The click handler below already focuses the PWA and opens `?session=`.
self.addEventListener("push", (event) => {
  let data = {};
  try {
    data = event.data?.json() || {};
  } catch {
    data = { body: event.data?.text() || "" };
  }
  const title = data.title || "Pi Phone";
  const options = {
    body: data.body || "New activity",
    tag: data.tag || undefined,
    data: { sessionId: data.sessionId || null },
  };
  event.waitUntil(self.registration.showNotification(title, options));
});

// Notification clicks: focus an existing window (and tell it which session
// to open), or open a fresh one with `?session=` so the app picks it up on
// boot.
self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const sessionId = event.notification.data?.sessionId || null;
  event.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((list) => {
      const client = list.find((item) => "focus" in item) || list[0];
      if (!client) {
        const target = sessionId
          ? `${self.registration.scope}?session=${encodeURIComponent(sessionId)}`
          : self.registration.scope;
        return self.clients.openWindow ? self.clients.openWindow(target) : undefined;
      }
      return Promise.resolve(client.focus?.() || client).then((focused) => {
        const target = focused || client;
        if (sessionId && target?.postMessage) {
          target.postMessage({ type: "pi-phone-notify-click", sessionId });
        }
        return target;
      });
    }),
  );
});
