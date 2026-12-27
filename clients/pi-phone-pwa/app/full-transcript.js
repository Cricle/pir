// Full transcript access for Search and Export.
//
// The live chat snapshot is a 60-message window. `get_messages` is the host's
// authoritative full transcript (the Review page already uses it), so keep the
// result in its own state and never replace the chat window with it.

import { state } from "./state.js";
import { sendRpc } from "./transport.js";

const TIMEOUT_MS = 15000;

export function clearFullTranscript({ keepData = false } = {}) {
  if (state.fullTranscriptTimer) {
    clearTimeout(state.fullTranscriptTimer);
    state.fullTranscriptTimer = null;
  }
  state.fullTranscriptLoading = false;
  state.fullTranscriptError = null;
  state.fullTranscriptPurpose = null;
  state.fullTranscriptOnDone = null;
  state.fullTranscriptOnFail = null;
  if (!keepData) {
    state.fullTranscript = null;
    state.fullTranscriptSessionId = null;
  }
}

/** Request the full transcript from the active session. */
export function requestFullTranscript(purpose, onDone = null, onFail = null) {
  if (state.fullTranscriptLoading) return false;
  if (!state.activeSessionId) {
    state.fullTranscriptError = "Select a session first.";
    return false;
  }
  state.fullTranscriptPurpose = purpose;
  state.fullTranscriptOnDone = onDone;
  state.fullTranscriptOnFail = onFail;
  state.fullTranscriptError = null;
  state.fullTranscriptLoading = true;
  if (!sendRpc({ type: "get_messages" })) {
    state.fullTranscriptLoading = false;
    state.fullTranscriptPurpose = null;
    state.fullTranscriptOnDone = null;
    state.fullTranscriptOnFail = null;
    state.fullTranscriptError = "Not connected to Pi.";
    return false;
  }
  state.fullTranscriptTimer = setTimeout(() => {
    state.fullTranscriptTimer = null;
    if (!state.fullTranscriptLoading) return;
    failFullTranscript("The agent did not answer in 15s. It may be busy; retry when it is responsive.");
  }, TIMEOUT_MS);
  return true;
}

/** Handler entry point for a successful get_messages response. */
export function completeFullTranscript(rawMessages) {
  if (state.fullTranscriptTimer) {
    clearTimeout(state.fullTranscriptTimer);
    state.fullTranscriptTimer = null;
  }
  state.fullTranscriptLoading = false;
  state.fullTranscriptError = null;
  state.fullTranscript = Array.isArray(rawMessages) ? rawMessages : [];
  state.fullTranscriptSessionId = state.activeSessionId;
  const callback = state.fullTranscriptOnDone;
  state.fullTranscriptOnDone = null;
  if (typeof callback === "function") callback(state.fullTranscript);
}

export function failFullTranscript(message) {
  if (state.fullTranscriptTimer) {
    clearTimeout(state.fullTranscriptTimer);
    state.fullTranscriptTimer = null;
  }
  state.fullTranscriptLoading = false;
  state.fullTranscriptError = message || "Could not load the transcript.";
  state.fullTranscriptOnDone = null;
  const callback = state.fullTranscriptOnFail;
  state.fullTranscriptOnFail = null;
  if (typeof callback === "function") callback(state.fullTranscriptError);
}
