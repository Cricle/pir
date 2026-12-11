#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Hermetic OpenAI-compatible mock LLM server for the TUI battery (stdlib only).

Why: the model round-trip scenarios (s08_session_info / s08b_session_cost)
need a provider, but must not touch a real gateway. This server implements the
minimal surface pir's `openai-completions` adapter uses (see
src/ai/api/openai/mod.rs + sse.rs):

  * GET  /v1/models            -> any list: {"object":"list","data":[...]}
  * POST /v1/chat/completions
      - stream=true (SSE, text/event-stream), exactly the shape the adapter
        parses:
          data: {"id":...,"object":"chat.completion.chunk","created":...,
                 "model":<requested>,"choices":[{"index":0,
                 "delta":{"role":"assistant","content":""},"finish_reason":null}]}
          data: {... "delta":{"content":"mock reply"},"finish_reason":null}
          data: {... "delta":{},"finish_reason":"stop",
                 "usage":{"prompt_tokens":1234,"completion_tokens":2,
                          "total_tokens":1236}}
          data: [DONE]
        (the adapter reads `usage` from the chunk carrying it and maps
        finish_reason "stop" -> StopReason::Stop; "mock reply" is the fixed
        assistant text the scenarios are calibrated against)
      - stream missing/false: one non-streaming chat.completion JSON.

SCRIPTED RESPONSES (optional, additive): `MockServer(..., script=[...])`
serves a programmatic conversation instead of the fixed reply. One step per
`POST /v1/chat/completions` request, consumed in order; the LAST step repeats.
A step is one assistant message:

    {"text": "..."}                                  -> text reply
    {"tool_call":  {"name": "bash",
                    "arguments": {"command": "sleep 5",
                                  "background": true}}}        -> one call
    {"tool_calls": [ {...}, {...} ]}                 -> parallel calls

`arguments` is a dict (serialized to the JSON string the wire carries) or a
pre-serialized string; `id` is optional. Any step may also carry `hold_ms`:
the request is read, then the reply is withheld for that long. The mock
otherwise answers in microseconds, so a whole run passes between two screens
and a scenario cannot snapshot a mid-run state (a blocked tool result, a
settle-gate nudge). `script=None` (the default) keeps the
old fixed-`mock reply` behaviour EXACTLY. The tool-call SSE shape is the one
`src/ai/api/openai/sse.rs` parses: chunks carry
`choices[0].delta.tool_calls = [{index, id, type: "function",
function: {name, arguments}}]`, the arguments string is split mid-JSON across
two chunks (the adapter accumulates fragments per wire index, sse.rs:434), and
the final chunk carries `finish_reason: "tool_calls"` + `usage` (sse.rs:226
reads the reason; `map_stop` maps "tool_calls" -> StopReason::ToolUse).

ROUTED SCRIPTS (needed as soon as a `subagent` child runs): a scenario that
delegates sends requests from two independent conversations — the parent's and
each child's — interleaved in arbitrary order. A single global counter cannot
serve them: whichever request arrives first consumes the next step, so the
parent's third turn can be answered with a child's closing text (which is
exactly how s58 lost its reviewer call). A step may therefore carry a `route`
label, and every route keeps its own counter:

    {"route": "worker", "tool_call": {...}}
    {"route": "worker", "text": "worker done"}
    {"tool_call": {...}}                 # no route: the parent conversation

A request's route is the task it was sent to do: a child conversation's FIRST
user message is the delegation's `task` verbatim, and a child's own message
list carries no `subagent` result at all (a background child's result is
delivered to the parent, as a `backgroundToolResult` message). So the mock
derives the mapping from the script itself: a `route` label names the `agent`
of a `subagent` call in the same script, and that call's `task` is the key.
The parent's first user message is the user's prompt, which is none of those
tasks. Steps without a `route` are the parent's. Two script mistakes are
rejected at startup instead of failing a scenario obscurely later: a route
label no delegation names (the child would be served the parent's steps), and
a route whose steps end on a tool call (its last step repeats, so the child
would retry that call forever until the scenario timed out).

The server binds 127.0.0.1 with port 0 (OS-assigned free port) and is meant
to be embedded by run_battery.py as a daemon thread:

    from mock_llm import MockServer
    srv = MockServer(log_path=...)      # starts serving immediately
    srv = MockServer(log_path=..., script=[...])   # scripted conversation
    port = srv.port                     # http://127.0.0.1:<port>/v1
    ...
    srv.stop()

Every request is summarized as one JSONL line in `log_path` (method, path,
stream flag, requested model, message count, first user text, auth header
presence) so the battery report can prove the app really hit the mock; with a
script the line additionally carries `script_step` (the step index served).

Standalone use for manual probing:

    python mock_llm.py [--port 0] [--log-file FILE]
    # prints the bound port, then serves until Ctrl+C
"""
import argparse
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MOCK_REPLY_TEXT = "mock reply"
MOCK_USAGE = {"prompt_tokens": 1234, "completion_tokens": 2, "total_tokens": 1236}
# finish_reason of a scripted tool-call message; src/ai/api/openai/sse.rs
# `map_stop` maps it to StopReason::ToolUse (the agent loop then executes the
# batch and issues the follow-up request with the tool results).
MOCK_TOOL_CALL_FINISH = "tool_calls"
MAX_BODY_BYTES = 64 * 1024 * 1024  # cap request bodies so a stray upload cannot OOM


def _sse_event(payload):
    return b"data: " + json.dumps(payload, separators=(",", ":")).encode("utf-8") + b"\n\n"


def _chunk(completion_id, created, model, delta, finish_reason):
    """One `chat.completion.chunk` with the adapter's expected envelope
    (sse.rs reads `choices[0].delta` / `choices[0].finish_reason`)."""
    return {
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    }


def _split_arguments(text):
    """Split an arguments JSON string into two wire fragments (mid-string is
    fine: a provider streams arbitrary token boundaries and the adapter only
    concatenates, then parses/repairs at block end)."""
    if len(text) < 2:
        return text, ""
    half = len(text) // 2
    return text[:half], text[half:]


def _content_text(content):
    """Flatten a message `content` (string or text-block list) to plain text."""
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = [p.get("text", "") for p in content
                 if isinstance(p, dict) and p.get("type") == "text"]
        return " ".join(parts)
    return ""


def _first_user_text(messages):
    for message in messages:
        if isinstance(message, dict) and message.get("role") == "user":
            return _content_text(message.get("content"))
    return ""


def _route_tasks(steps):
    """`{task: route}` for the routes a script uses, derived from the script.

    A routed step names a child by route; that route must be the `agent` of a
    `subagent` call in the same script, because the delegation's `task` is what
    the child sends as its first user message. Deriving the key from the script
    keeps a scenario free of duplicated text and turns three kinds of typo into
    a loud startup error instead of a silent mis-route:

    * a route no delegation names (its child would serve the parent's steps);
    * two different routes claiming one task text (a request could not be
      attributed);
    * (nothing here) — a route declared but never requested is not an error,
      because a scenario may legitimately show an approval-blocked worker whose
      child never starts.
    """
    claims = []  # (route, task) in script order
    for step in steps or ():
        if step[1] != "tool_calls":
            continue
        for call in step[2]:
            if call["name"] != "subagent":
                continue
            try:
                arguments = json.loads(call["arguments"])
            except ValueError:
                continue
            if not isinstance(arguments, dict):
                continue
            agent, task = arguments.get("agent"), arguments.get("task")
            if isinstance(agent, str) and agent and isinstance(task, str) and task.strip():
                claims.append((agent, task))
    routes = {step[0] for step in steps or () if step[0] is not None}
    delegated = {agent for agent, _ in claims}
    unnamed = sorted(routes - delegated)
    if unnamed:
        raise ValueError(
            f"routes {unnamed} name no `subagent` delegation in the script; a "
            "route must label the agent of a subagent step")
    # A route's steps are consumed like the parent's, last one repeating. A
    # routed list that ends on a tool call therefore asks the child to call the
    # same tool forever: with a fenced tool that is an infinite retry that
    # burns the scenario timeout (s60 did exactly that until its scout got a
    # closing text). A routed list must end on text.
    for route in routes:
        tail = [step for step in steps or () if step[0] == route][-1]
        if tail[1] != "text":
            raise ValueError(
                f"route {route!r} ends on a tool call; a route's last step "
                "repeats, so it must be text (the child would otherwise retry "
                "the same call until the scenario times out)")
    by_task = {}
    for route, task in claims:
        if route not in routes:
            continue
        key = task.strip()
        owner = by_task.get(key)
        if owner is not None and owner != route:
            raise ValueError(
                f"routes {owner!r} and {route!r} share the task {key!r}; a "
                "request carrying that task could not be attributed")
        by_task[key] = route
    return by_task


def _normalize_script(script):
    """Validate a MockServer script into `[("text", str) | ("tool_calls",
    [call, ...]), ...]`; `None`/empty -> `None` (the fixed-reply default).

    Raises ValueError on a malformed step, so a bad scenario script fails that
    scenario loudly (run_battery records it as a battery error) instead of
    silently serving the wrong conversation. Deterministic default ids keep
    re-runs comparable.
    """
    if not script:
        return None
    steps = []
    for i, step in enumerate(script):
        if not isinstance(step, dict):
            raise ValueError(f"script[{i}] must be a dict, got {type(step).__name__}")
        if "text" in step and ("tool_call" in step or "tool_calls" in step):
            raise ValueError(f"script[{i}]: 'text' and 'tool_call(s)' are exclusive")
        route = step.get("route")
        if route is not None and (not isinstance(route, str) or not route):
            raise ValueError(f"script[{i}].route must be a non-empty string")
        hold = step.get("hold_ms", 0)
        if not isinstance(hold, (int, float)) or hold < 0:
            raise ValueError(f"script[{i}].hold_ms must be >= 0")
        if "text" in step:
            text = step["text"]
            if not isinstance(text, str):
                raise ValueError(f"script[{i}].text must be a string")
            chunks = step.get("chunks")
            if chunks is not None and (not isinstance(chunks, int) or chunks < 1):
                raise ValueError(f"script[{i}].chunks must be a positive int")
            delay = step.get("chunk_delay_ms", 0)
            if not isinstance(delay, (int, float)) or delay < 0:
                raise ValueError(f"script[{i}].chunk_delay_ms must be >= 0")
            # `chunks > 1` splits the text into that many content deltas (with
            # optional inter-chunk pacing), so a scenario can emulate a real
            # token stream for latency probes.
            steps.append((route, "text", text, chunks or 1, float(delay), float(hold)))
            continue
        if "tool_call" in step and "tool_calls" in step:
            raise ValueError(f"script[{i}]: use 'tool_call' or 'tool_calls', not both")
        raw_calls = step.get("tool_calls", step.get("tool_call"))
        if raw_calls is None:
            raise ValueError(f"script[{i}] needs 'text', 'tool_call' or 'tool_calls'")
        if isinstance(raw_calls, dict):
            raw_calls = [raw_calls]
        if not isinstance(raw_calls, list) or not raw_calls:
            raise ValueError(f"script[{i}].tool_calls must be a non-empty list/dict")
        calls = []
        for j, call in enumerate(raw_calls):
            if not isinstance(call, dict):
                raise ValueError(f"script[{i}].tool_calls[{j}] must be a dict")
            name = call.get("name")
            if not isinstance(name, str) or not name:
                raise ValueError(f"script[{i}].tool_calls[{j}] needs a non-empty name")
            arguments = call.get("arguments", {})
            if isinstance(arguments, str):
                arguments_text = arguments
            else:
                arguments_text = json.dumps(arguments, separators=(",", ":"))
            call_id = call.get("id")
            if not isinstance(call_id, str) or not call_id:
                call_id = f"call_mock_{i}_{j}"
            calls.append({"id": call_id, "name": name, "arguments": arguments_text})
        steps.append((route, "tool_calls", calls, 1, 0.0, float(hold)))
    return steps


class _Handler(BaseHTTPRequestHandler):
    # HTTP/1.1 + explicit Connection: close on streams => the client sees the
    # body end on EOF (the streaming adapter reads until the socket closes).
    protocol_version = "HTTP/1.1"
    server_version = "pir-mock-llm/1.0"

    # -- helpers -----------------------------------------------------------
    @property
    def state(self):
        return self.server.mock_state  # type: ignore[attr-defined]

    def log_message(self, fmt, *args):  # silence the default stderr chatter
        pass

    def _request_route(self, body):
        """Which scripted conversation this request belongs to.

        The key is the delegation's `task`, not anything in the message list:
        a child's first user message IS the task it was handed, while a
        child's own list carries no `subagent` result at all (a background
        child's result is delivered to the parent). The map comes from the
        script (`_route_tasks`), so the parent's prompt — which is not one of
        the delegated tasks — stays unrouted.

        `None` means the parent, which serves the unlabeled steps.
        """
        messages = body.get("messages") if isinstance(body, dict) else None
        if not isinstance(messages, list):
            return None
        first_user = _first_user_text(messages).strip()
        if not first_user:
            return None
        return self.state.route_tasks.get(first_user)

    def _read_json_body(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length <= 0:
            return {}
        if length > MAX_BODY_BYTES:
            return {}
        raw = self.rfile.read(length)
        try:
            return json.loads(raw.decode("utf-8", errors="replace"))
        except ValueError:
            return {}

    def _record(self, path, body, stream, script_step=None, route=None):
        messages = body.get("messages") if isinstance(body, dict) else None
        entry = {
            "ts": round(time.time(), 3),
            "method": self.command,
            "path": path,
            "stream": stream,
            "model": (body.get("model") if isinstance(body, dict) else None),
            "messages": len(messages) if isinstance(messages, list) else None,
            "authorization": bool(self.headers.get("Authorization")),
            "first_user": _first_user_text(messages or [])[:200],
        }
        if script_step is not None:  # only when a script is active (default log unchanged)
            entry["script_step"] = script_step
        if route is not None:
            entry["route"] = route
        with self.state.lock:
            self.state.request_count += 1
            self.state.record(entry)

    def _next_step(self, route=None):
        """Pick the script step for one request: a route's own steps are
        consumed in order (the last repeats), and unlabeled steps are the
        parent conversation's. `(step, index)`, or `(None, None)` when no
        script is configured (fixed `mock reply`).

        A routed script splits one script into per-conversation sub-sequences.
        Without that, a parent turn and a child turn race for one counter and a
        child's closing text answers the parent (`s58` lost its reviewer call
        exactly that way). Steps that omit `route` are the parent's, so a
        single-conversation script keeps the pre-routing behaviour byte for
        byte.

        A conversation the script says nothing about gets the fixed reply, not
        another conversation's step. Borrowing is what the routing exists to
        prevent: an all-routed script whose parent turn is answered with a
        child's tool call is the same defect as the shared counter, one branch
        later.
        """
        with self.state.lock:
            everything = self.state.script
            if not everything:
                return None, None
            steps = [step for step in everything if step[0] == route]
            if not steps:
                return None, None
            index = self.state.route_index(route)
            return steps[min(index, len(steps) - 1)], index

    def _send_json(self, status, payload):
        data = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass

    # -- endpoints ---------------------------------------------------------
    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path.rstrip("/").endswith("/models"):
            self._record(path, {}, False)
            self._send_json(200, {
                "object": "list",
                "data": [
                    {"id": "mock-model", "object": "model", "owned_by": "pir-battery"},
                    {"id": "gpt-5", "object": "model", "owned_by": "pir-battery"},
                ],
            })
            return
        self._send_json(404, {"error": {"message": f"mock: no route {path}"}})

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        if not path.rstrip("/").endswith("/chat/completions"):
            self._send_json(404, {"error": {"message": f"mock: no route {path}"}})
            return
        body = self._read_json_body()
        stream = bool(body.get("stream")) if isinstance(body, dict) else False
        route = self._request_route(body)
        step, step_index = self._next_step(route)
        self._record(path, body, stream, step_index, route)
        model = (body.get("model") if isinstance(body, dict) else None) or "mock-model"
        completion_id = f"chatcmpl-mock-{self.state.request_count}"
        created = int(time.time())
        # No script -> the fixed text reply (byte-identical to the pre-script
        # mock); a scripted step -> its text or tool call(s). A step is
        # `(route, kind, payload, ...)`: the route label is only the script's
        # grouping key and is not part of the wire shape.
        kind, payload = (step[1], step[2]) if step else ("text", MOCK_REPLY_TEXT)
        step_chunks = step[3] if step and step[1] == "text" else 1
        step_delay = step[4] if (step and step[1] == "text") else 0.0
        # A step may hold before answering. The streamed reply is withheld and
        # the interval closes before `idle`, so a mid-run snapshot can catch the
        # product in that state (the mock otherwise answers in microseconds and
        # the whole run passes between two screens).
        step_hold = step[5] if step else 0.0
        if step_hold > 0:
            time.sleep(step_hold / 1000.0)
        if kind == "text":
            text = payload
            if not stream:
                self._send_json(200, {
                    "id": completion_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": text},
                        "finish_reason": "stop",
                    }],
                    "usage": dict(MOCK_USAGE),
                })
                return
            events = [
                _sse_event(_chunk(completion_id, created, model,
                                  {"role": "assistant", "content": ""}, None)),
            ]
            if step_chunks <= 1:
                events.append(_sse_event(_chunk(completion_id, created, model,
                                                {"content": text}, None)))
            else:
                n = len(text)
                per = max(1, -(-n // step_chunks))
                for start in range(0, n, per):
                    events.append(_sse_event(_chunk(completion_id, created, model,
                                                    {"content": text[start:start + per]}, None)))
            final = _chunk(completion_id, created, model, {}, "stop")
            final["usage"] = dict(MOCK_USAGE)
            events += [_sse_event(final), b"data: [DONE]\n\n"]
        else:
            calls = payload
            if not stream:
                self._send_json(200, {
                    "id": completion_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": None,
                            "tool_calls": [
                                {"id": call["id"], "type": "function",
                                 "function": {"name": call["name"],
                                              "arguments": call["arguments"]}}
                                for call in calls
                            ],
                        },
                        "finish_reason": MOCK_TOOL_CALL_FINISH,
                    }],
                    "usage": dict(MOCK_USAGE),
                })
                return
            # --- SSE: scripted tool call(s) -------------------------------
            events = [_sse_event(_chunk(completion_id, created, model,
                                        {"role": "assistant", "content": ""}, None))]
            for index, call in enumerate(calls):
                # Arguments arrive as fragments split across chunks; the
                # adapter keys blocks by `index`, appends each `arguments`
                # fragment (sse.rs:434) and takes id/name off the chunks that
                # carry them.
                first, second = _split_arguments(call["arguments"])
                events.append(_sse_event(_chunk(completion_id, created, model, {
                    "tool_calls": [{
                        "index": index,
                        "id": call["id"],
                        "type": "function",
                        "function": {"name": call["name"], "arguments": first},
                    }],
                }, None)))
                if second:
                    events.append(_sse_event(_chunk(completion_id, created, model, {
                        "tool_calls": [{"index": index,
                                        "function": {"arguments": second}}],
                    }, None)))
            final = _chunk(completion_id, created, model, {}, MOCK_TOOL_CALL_FINISH)
            final["usage"] = dict(MOCK_USAGE)
            events += [_sse_event(final), b"data: [DONE]\n\n"]

        # --- SSE streaming ------------------------------------------------
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        # Optional inter-chunk pacing (script step `chunk_delay_ms`): a real
        # token stream, so an app that cannot keep up shows a growing backlog
        # instead of measuring the socket's own burst rate.
        pace = step_delay if (step and step[1] == "text" and step_chunks > 1) else 0.0
        content_first, content_last = 2, len(events) - 3
        try:
            for index, event in enumerate(events):
                if pace > 0 and content_first <= index <= content_last:
                    time.sleep(pace / 1000.0)
                self.wfile.write(event)
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass  # client aborted (esc/ctrl+c) - nothing to clean up


class _MockState:
    def __init__(self, log_path, script=None):
        self.lock = threading.Lock()
        self.request_count = 0
        self.script = script or []  # normalized steps; [] = fixed mock reply
        # `{route: task}` from the script: a request's route is the delegated
        # task its first user message carries (see `_route_tasks`).
        self.route_tasks = _route_tasks(self.script)
        # One cursor per conversation. `_route_indices` is what actually
        # selects a step, so a child's turn cannot consume the parent's.
        self._route_indices = {}
        self.log_path = log_path
        self._log_fh = None
        if log_path:
            self._log_fh = open(log_path, "w", encoding="utf-8", buffering=1)

    def route_index(self, route):
        """Advance `route`'s own cursor and return the index it selected."""
        index = self._route_indices.get(route, 0)
        self._route_indices[route] = index + 1
        return index

    def record(self, entry):
        if self._log_fh is None:
            return
        try:
            self._log_fh.write(json.dumps(entry, ensure_ascii=False) + "\n")
        except OSError:
            pass

    def close(self):
        if self._log_fh is not None:
            try:
                self._log_fh.close()
            except OSError:
                pass
            self._log_fh = None


class MockServer:
    """Daemon-thread OpenAI-compatible mock. `port` is live after __init__.

    `script` (optional): the scripted conversation documented at the top of
    the module — one step per `/v1/chat/completions` request, the last step
    repeats. `None` keeps the fixed-`mock reply` behaviour exactly."""

    def __init__(self, host="127.0.0.1", port=0, log_path=None, script=None):
        self._state = _MockState(log_path, _normalize_script(script))
        self._httpd = ThreadingHTTPServer((host, port), _Handler)
        self._httpd.daemon_threads = True
        self._httpd.mock_state = self._state  # type: ignore[attr-defined]
        self.host = host
        self.port = self._httpd.server_address[1]
        self._thread = threading.Thread(
            target=self._httpd.serve_forever, name="mock-llm", daemon=True)
        self._thread.start()

    @property
    def base_url(self):
        """Exactly what goes into the injected models.json `baseUrl`."""
        return f"http://{self.host}:{self.port}/v1"

    @property
    def request_count(self):
        with self._state.lock:
            return self._state.request_count

    def stop(self):
        try:
            self._httpd.shutdown()
        finally:
            self._httpd.server_close()
            self._thread.join(timeout=5)
            self._state.close()


def _selftest():
    """Pure checks for the routing rules (no server, no sockets).

    The routing exists so a parent turn and a child turn cannot steal each
    other's scripted step; getting it wrong is invisible until a scenario
    times out, so the rules are pinned here — including that a route is keyed
    by the delegation's `task`, because a child's message list carries no
    `subagent` result to match on.
    """
    steps = _normalize_script([
        {"tool_call": {"name": "subagent",
                       "arguments": {"agent": "worker", "task": "do the thing"}}},
        {"text": "parent-1"},
        {"route": "worker", "text": "child-1"},
        {"text": "parent-2"},
        {"route": "worker", "text": "child-2"},
    ])
    assert [step[0] for step in steps] == [None, None, "worker", None, "worker"], steps

    state = _MockState(None, steps)
    assert state.route_tasks == {"do the thing": "worker"}, state.route_tasks
    assert state.route_index(None) == 0
    assert state.route_index("worker") == 0
    assert state.route_index(None) == 1
    assert state.route_index("worker") == 1
    # The last step of a route repeats instead of running off the end.
    assert state.route_index("worker") == 2

    # Routing a request: a child's first user text IS the delegation's `task`,
    # and the child's list has no `subagent` result at all (the result goes to
    # the parent), so nothing else could identify it. `_request_route` reads
    # only `self.state`, so a state stub stands in for a live handler.
    class _HandlerStub:
        def __init__(self, mock_state):
            self.state = mock_state

        _request_route = _Handler._request_route

    handler = _HandlerStub(state)
    child = {"messages": [
        {"role": "system", "content": "You are the worker agent."},
        {"role": "user", "content": [{"type": "text", "text": "do the thing"}]},
    ]}
    assert handler._request_route(child) == "worker"
    parent = {"messages": [
        {"role": "user", "content": "do the task"},
        {"role": "toolResult", "toolName": "subagent", "details": {
            "results": [{"agent": "worker", "task": "do the thing"}]}},
    ]}
    assert handler._request_route(parent) is None
    # Trailing whitespace must not decide the route.
    padded = {"messages": [{"role": "user", "content": "  do the thing\n"}]}
    assert handler._request_route(padded) == "worker"

    # A conversation the script never mentions gets the fixed reply, not
    # another conversation's step. Before the split, the fallback handed an
    # unlabeled miss the FIRST parent step — and an all-routed script's miss
    # got a child's. Here the script has a parent step and a `worker` route:
    # a `reviewer` request (a route the script does not mention and that
    # `_route_tasks` therefore tolerates, since nothing delegated to it) must
    # not be answered from either.
    routed = _normalize_script([
        {"tool_call": {"name": "subagent",
                       "arguments": {"agent": "worker", "task": "child task"}}},
        {"text": "parent-1"},
        {"route": "worker", "text": "child-1"},
    ])

    class _StepStub:
        def __init__(self, mock_state):
            self.state = mock_state

        _next_step = _Handler._next_step

    step_stub = _StepStub(_MockState(None, routed))
    picked, index = step_stub._next_step("worker")
    assert picked[1] == "text" and picked[2] == "child-1", (picked, index)
    # The parent's own sequence is the unlabeled steps, starting at the
    # delegation; a `reviewer` request is not the parent and is not routed.
    picked, index = step_stub._next_step(None)
    assert picked[1] == "tool_calls" and index == 0, (picked, index)
    assert step_stub._next_step("reviewer") == (None, None)
    # The miss must not advance the worker's cursor either.
    picked, index = step_stub._next_step("worker")
    assert picked[2] == "child-1" and index == 1, (picked, index)

    # A route no delegation names would serve the parent's steps to a child:
    # rejected at startup instead of mis-routing silently.
    try:
        _MockState(None, _normalize_script([{"route": "ghost", "text": "x"}]))
    except ValueError as exc:
        assert "ghost" in str(exc), exc
    else:
        raise AssertionError("a route with no matching delegation must be rejected")

    # Two routes on one task text could not be attributed to either child.
    try:
        _MockState(None, _normalize_script([
            {"tool_call": {"name": "subagent",
                           "arguments": {"agent": "a", "task": "same task"}}},
            {"tool_call": {"name": "subagent",
                           "arguments": {"agent": "b", "task": "same task"}}},
            {"route": "a", "text": "ok"},
            {"route": "b", "text": "ok"},
        ]))
    except ValueError as exc:
        assert "share the task" in str(exc), exc
    else:
        raise AssertionError("two routes on one task must be rejected")

    try:
        _normalize_script([{"route": "", "text": "x"}])
    except ValueError:
        pass
    else:
        raise AssertionError("an empty route must be rejected")
    print("mock_llm selftest: OK")


def main(argv=None):
    ap = argparse.ArgumentParser(description="OpenAI-compatible mock LLM (stdlib)")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=0, help="0 = random free port")
    ap.add_argument("--log-file", default=None, help="JSONL request log")
    ap.add_argument("--selftest", action="store_true",
                    help="run the pure routing checks and exit")
    args = ap.parse_args(argv)
    if args.selftest:
        _selftest()
        return 0
    srv = MockServer(host=args.host, port=args.port, log_path=args.log_file)
    print(f"mock-llm listening on {srv.base_url} (Ctrl+C to stop)", flush=True)
    try:
        while True:
            time.sleep(3600)
    except KeyboardInterrupt:
        pass
    finally:
        srv.stop()
    return 0


if __name__ == "__main__":
    sys.exit(main())
