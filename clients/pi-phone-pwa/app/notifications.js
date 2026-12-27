import { showToast } from "./ui.js";
import { state } from "./state.js";
import { loadStoredToken } from "./config.js";

const PUSH_PREF_KEY = "pi-phone-push";

const PREF_KEY = "pi-phone-notify";

/** Browser capability: Web Notifications or the service worker's. */
export function notificationSupported() {
  return typeof Notification !== "undefined";
}

export function notificationPermission() {
  if (!notificationSupported()) return "unsupported";
  return Notification.permission;
}

export function notificationsEnabled() {
  try {
    return localStorage.getItem(PREF_KEY) === "true";
  } catch {
    return false;
  }
}

/**
 * Toggle the stored preference, asking the browser for permission when the
 * user turns it on. Returns the effective preference after the request.
 */
export async function setNotificationsEnabled(enabled) {
  if (!enabled) {
    try {
      localStorage.setItem(PREF_KEY, "false");
    } catch {
      // Private mode may reject storage; the in-memory state still flips.
    }
    return false;
  }
  if (!notificationSupported()) {
    showToast("This browser does not support notifications.", "error");
    return false;
  }
  let permission = Notification.permission;
  if (permission === "default") {
    try {
      permission = await Notification.requestPermission();
    } catch {
      permission = "denied";
    }
  }
  if (permission !== "granted") {
    showToast("Notifications are blocked. Allow them in the browser site settings.", "error");
    try {
      localStorage.setItem(PREF_KEY, "false");
    } catch {
      // ignore
    }
    return false;
  }
  try {
    localStorage.setItem(PREF_KEY, "true");
  } catch {
    // ignore
  }
  return true;
}

/**
 * Show one system notification. Best effort: silently does nothing when the
 * user has not opted in, permission was revoked, or the API throws (some
 * mobile browsers reject the constructor outside a service worker).
 */
export async function notify(title, body, { tag, sessionId } = {}) {
  if (!notificationsEnabled() || !notificationSupported()) return;
  if (Notification.permission !== "granted") return;
  const options = {
    body: String(body || ""),
    tag: tag || undefined,
    data: { sessionId: sessionId || null },
  };
  try {
    const registration = await navigator.serviceWorker?.getRegistration?.();
    if (registration?.showNotification) {
      await registration.showNotification(title, options);
      return;
    }
    const shown = new Notification(title, options);
    shown.onclick = () => {
      window.focus();
      if (sessionId) {
        window.dispatchEvent(new CustomEvent("pi-phone-open-session", { detail: { sessionId } }));
      }
      shown.close();
    };
  } catch {
    // Notifications are best-effort and must never break message handling.
  }
}


/** Web Push capability (independent of the local Notification permission). */
export function pushSupported() {
  return typeof navigator !== "undefined"
    && "serviceWorker" in navigator
    && "PushManager" in window
    && typeof Notification !== "undefined";
}

export function pushEnabled() {
  try {
    return localStorage.getItem(PUSH_PREF_KEY) === "true";
  } catch {
    return false;
  }
}

function setPushPref(enabled) {
  try {
    localStorage.setItem(PUSH_PREF_KEY, String(enabled));
  } catch {
    // Private mode may reject storage; the in-memory state still flips.
  }
}

function authToken() {
  return loadStoredToken(state.serverBase || undefined);
}

function bytesToBase64Url(bytes) {
  let binary = "";
  for (let index = 0; index < bytes.length; index += 1) {
    binary += String.fromCharCode(bytes[index]);
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function base64UrlToBytes(value) {
  const padded = String(value || "").replace(/-/g, "+").replace(/_/g, "/")
    + "=".repeat((4 - (String(value || "").length % 4)) % 4);
  const binary = atob(padded);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) {
    bytes[index] = binary.charCodeAt(index);
  }
  return bytes;
}

async function pushApi(path, options = {}) {
  const token = authToken();
  if (!token) throw new Error("not signed in");
  const response = await fetch(`${state.serverBase}${path}`, {
    ...options,
    headers: {
      Authorization: `Bearer ${token}`,
      ...(options.body ? { "Content-Type": "application/json" } : {}),
      ...(options.headers || {}),
    },
  });
  const payload = await response.json().catch(() => ({}));
  if (!response.ok) {
    throw new Error(payload?.error?.message || `push request failed: ${response.status}`);
  }
  return payload;
}

async function registration() {
  if (!navigator.serviceWorker) throw new Error("service worker unavailable");
  return navigator.serviceWorker.ready;
}

/** Persist an existing PushManager subscription with the relay (used on boot). */
export async function refreshPushSubscription() {
  if (!pushEnabled() || !pushSupported() || Notification.permission !== "granted") return false;
  try {
    const config = await pushApi("/api/push/vapid");
    if (!config.enabled || !config.publicKey) return false;
    const ready = await registration();
    let subscription = await ready.pushManager.getSubscription();
    if (!subscription) return false;
    // A rotated VAPID key invalidates the old subscription: resubscribe with
    // the relay's current applicationServerKey instead of re-posting a
    // subscription the push service will reject.
    if (!subscriptionMatchesKey(subscription, config.publicKey)) {
      await subscription.unsubscribe().catch(() => {});
      subscription = await ready.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: base64UrlToBytes(config.publicKey),
      });
    }
    await pushApi("/api/push/subscribe", {
      method: "POST",
      body: JSON.stringify({
        endpoint: subscription.endpoint,
        p256dh: bytesToBase64Url(new Uint8Array(subscription.getKey("p256dh") || [])),
        auth: bytesToBase64Url(new Uint8Array(subscription.getKey("auth") || [])),
      }),
    });
    return true;
  } catch {
    // Best effort: a missing renewal must not break the app.
    return false;
  }
}

/** Whether an existing browser subscription was created for `publicKey`. */
function subscriptionMatchesKey(subscription, publicKey) {
  const current = subscription?.options?.applicationServerKey;
  if (!current) return true; // Unknown: keep the browser's choice.
  const actual = new Uint8Array(current);
  const expected = base64UrlToBytes(publicKey);
  return (
    actual.length === expected.length &&
    actual.every((byte, index) => byte === expected[index])
  );
}

/** Enable lock-screen notifications: permission, VAPID key, subscribe, relay. */
export async function setPushEnabled(enabled) {
  if (!enabled) {
    setPushPref(false);
    try {
      const ready = await registration();
      const subscription = await ready.pushManager.getSubscription();
      if (subscription) {
        await pushApi("/api/push/subscribe", {
          method: "DELETE",
          body: JSON.stringify({ endpoint: subscription.endpoint }),
        }).catch(() => {});
        await subscription.unsubscribe().catch(() => {});
      }
    } catch {
      // Disabling locally is enough when the browser/SW is unavailable.
    }
    return false;
  }
  if (!pushSupported()) {
    showToast("This browser does not support Web Push.", "error");
    return false;
  }
  const permission = await setNotificationsEnabled(true);
  if (!permission) {
    if (Notification.permission === "denied") {
      showToast("Notifications are blocked for this site. Allow them in the browser settings first.", "error");
    }
    return false;
  }
  try {
    const config = await pushApi("/api/push/vapid");
    if (!config.enabled || !config.publicKey) {
      showToast("Push is not configured on this relay.", "error");
      return false;
    }
    const ready = await registration();
    let subscription = await ready.pushManager.getSubscription();
    if (!subscription || !subscriptionMatchesKey(subscription, config.publicKey)) {
      // The relay rotated its VAPID key: the old subscription is bound to the
      // old applicationServerKey and its pushes would be rejected.
      if (subscription) await subscription.unsubscribe().catch(() => {});
      subscription = await ready.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: base64UrlToBytes(config.publicKey),
      });
    }
    const p256dh = bytesToBase64Url(new Uint8Array(subscription.getKey("p256dh") || []));
    const auth = bytesToBase64Url(new Uint8Array(subscription.getKey("auth") || []));
    if (!p256dh || !auth) {
      throw new Error("the browser returned an incomplete subscription");
    }
    await pushApi("/api/push/subscribe", {
      method: "POST",
      body: JSON.stringify({ endpoint: subscription.endpoint, p256dh, auth }),
    });
    setPushPref(true);
    return true;
  } catch (error) {
    showToast(`Could not enable push: ${error?.message || error}`, "error");
    setPushPref(false);
    return false;
  }
}
