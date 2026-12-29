import { apiUrl } from "./transport.js";
import { state } from "./state.js";

const LAST_DEVICE_KEY = "pi-phone-last-device";

/**
 * The server shows a device token exactly once, so a reload between creating
 * it and running `/phone-start` must not lose it. `sessionStorage` keeps it
 * for this tab only, and only for the relay that issued it.
 */
function restoreLastDevice() {
  try {
    const saved = JSON.parse(sessionStorage.getItem(LAST_DEVICE_KEY) || "null");
    if (!saved || saved.serverBase !== state.serverBase) return;
    state.lastDeviceToken = saved.token || null;
    state.lastDeviceId = saved.deviceId || null;
    state.lastDeviceName = saved.name || null;
  } catch {
    // Storage may be unavailable; the token is still shown for this page.
  }
}

function saveLastDevice() {
  try {
    sessionStorage.setItem(LAST_DEVICE_KEY, JSON.stringify({
      serverBase: state.serverBase,
      token: state.lastDeviceToken,
      deviceId: state.lastDeviceId,
      name: state.lastDeviceName,
    }));
  } catch {
    // Storage may be unavailable; the in-memory token still works this page.
  }
}

restoreLastDevice();

function authHeaders() {
  return state.token ? { Authorization: `Bearer ${state.token}` } : {};
}

async function readError(response) {
  try {
    const body = await response.json();
    return body?.error?.message || `Request failed (${response.status})`;
  } catch {
    return `Request failed (${response.status})`;
  }
}

export async function refreshDevices() {
  const response = await fetch(apiUrl("/api/devices"), {
    cache: "no-store",
    headers: authHeaders(),
  });
  if (!response.ok) throw new Error(await readError(response));
  const data = await response.json();
  state.devices = Array.isArray(data.devices) ? data.devices : [];
  return state.devices;
}

export async function createDeviceToken(name) {
  const response = await fetch(apiUrl("/api/devices"), {
    method: "POST",
    headers: { ...authHeaders(), "Content-Type": "application/json" },
    body: JSON.stringify({
      name,
      platform: typeof navigator !== "undefined" ? navigator.platform || "web" : "web",
    }),
  });
  if (!response.ok) throw new Error(await readError(response));
  const data = await response.json();
  state.lastDeviceToken = data.token || null;
  state.lastDeviceId = data.device?.id || null;
  state.lastDeviceName = data.device?.name || name || null;
  saveLastDevice();
  await refreshDevices();
  return data;
}

/** Server base converted to the `ws(s)://` origin `/phone-start` expects. */
function agentServerUrl(base) {
  try {
    const url = new URL(base || state.serverBase);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    // `0.0.0.0` / `[::]` is a bind address; the agent must dial the host the
    // phone actually reached.
    if (url.hostname === "0.0.0.0" || url.hostname === "[::]") {
      url.hostname = window.location.hostname;
    }
    return `${url.origin}${url.pathname.replace(/\/+$/, "")}`.replace(/\/+$/, "");
  } catch {
    return "";
  }
}

/**
 * `/phone-start` splits its argument line on whitespace and has no quoting, so
 * a name with a space ("Pixel 8") would leave a stray word that overwrites the
 * device token. Pass a whitespace-free name instead.
 */
function commandDeviceName(value) {
  return String(value || "").trim().replace(/\s+/g, "-");
}

/**
 * Ready-to-run `/phone-start` line for the most recently created device token.
 * Device tokens created through the PWA/API are bound to a server-generated
 * device id, so the command must pass `--device-id`; without it the relay
 * rejects the agent hello as `device-mismatch` and the device stays offline.
 */
export function phoneStartCommand() {
  const token = state.lastDeviceToken || "";
  if (!token) return "";
  const parts = ["/phone-start", agentServerUrl(state.serverBase) || state.serverBase, token];
  if (state.lastDeviceId) parts.push("--device-id", state.lastDeviceId);
  const name = commandDeviceName(state.lastDeviceName);
  if (name) parts.push("--device-name", name);
  return parts.join(" ");
}

export async function revokeDevice(deviceId) {
  const response = await fetch(apiUrl(`/api/devices/${encodeURIComponent(deviceId)}`), {
    method: "DELETE",
    headers: authHeaders(),
  });
  if (!response.ok) throw new Error(await readError(response));
  await refreshDevices();
}
