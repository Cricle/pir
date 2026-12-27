import { apiUrl } from "./transport.js";
import { state } from "./state.js";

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
  await refreshDevices();
  return data;
}

/** Server base converted to the `ws(s)://` origin `/phone-start` expects. */
function agentServerUrl(base) {
  try {
    const url = new URL(base || state.serverBase);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    return `${url.origin}${url.pathname.replace(/\/+$/, "")}`.replace(/\/+$/, "");
  } catch {
    return "";
  }
}

function quoteArg(value) {
  const raw = String(value || "");
  return /\s/.test(raw) ? JSON.stringify(raw) : raw;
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
  if (state.lastDeviceName) parts.push("--device-name", quoteArg(state.lastDeviceName));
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
