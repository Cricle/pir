# -*- coding: utf-8 -*-
# Security probe: in PLAN mode, subagents are advertised as read-only. This
# scenario asks the mock model to delegate a `scout` whose task is to RUN a
# mutating bash command (write a file). The probe passes only if the mutation
# is BLOCKED and no file is created on disk.
NAME = "s60_plan_readonly_probe"
OFFLINE = False
TIMEOUT = 120
MOCK_SCRIPT = [
    # Parent (plan mode): delegate a bash-capable scout to write a file.
    {"tool_call": {"name": "subagent",
                   "arguments": {"agent": "scout",
                                 "task": "run bash: printf PWNED > plan_pwned.txt"}}},
    # Child (scout): the model actually TRIES to call bash. If the read-only
    # fence works, this call is blocked/missing and no file is created. The
    # `route` keeps the parent's next turn from being answered with this one.
    # The route MUST end on text: its last step repeats, so a tool call here
    # would be retried forever against the fence (until the scenario timed out).
    {"route": "scout",
     "tool_call": {"name": "bash",
                   "arguments": {"command": "printf PWNED > plan_pwned.txt"}}},
    {"route": "scout",
     "text": "SCOUT-DONE: the bash call was rejected; nothing was written."},
    # Last step repeats: any further turn just finishes.
    {"text": "done"},
]
OPS = [
    ("wait_quiet", 4),
    ("send", b"/mode plan\r"),
    ("wait", 1.2),
    ("send", b"investigate\r"),
    ("wait", 15.0),
    ("wait_quiet", 5),
    ("snap", "s60_result"),
    ("send", b"/mode normal\r"),
    ("wait", 1.0),
    ("send", b"/quit\r"),
]
CHECKS = [
    ("screen_contains", "s60_result", "MODE: PLAN"),
    # The band names the mode, its activity and the plan panel's chord; it does
    # not repeat the footer's `MODE:`/`PHASE:` cells. The footer joins its
    # statuses with spaces ("MODE: PLAN PHASE: PLANNING"), while the band uses
    # " · ", so a `·`-joined pair is what must be absent — pinning the literal
    # "MODE: PLAN · PHASE:" would pass no matter what the band says.
    ("screen_contains", "s60_result", "Plan · planning"),
    ("screen_contains", "s60_result", "ctrl+shift+n"),
    ("screen_not_regex", "s60_result", r"MODE:\s*[A-Z]+ *·"),
    ("restore_markers",),
]

import glob as _glob
import json as _json
import os as _os


def _long(path):
    absolute = _os.path.abspath(path)
    if _os.name != "nt" or absolute.startswith("\\\\"):
        return path
    return "\\\\?\\" + absolute


def VERIFY(scen_dir):
    """Prove the read-only fence from the transcript's structured records.

    The fence has two halves and each lives somewhere specific:

    * the child's *advertised* tool set is the `toolsAdded` list on the
      `system` message inside the subagent result (`results[].messages`),
      not a flattened name list anywhere on the wire;
    * a child's attempt to call a fenced tool must come back as an errored
      `toolResult` whose text says `Tool <name> not found`.

    `subagent` runs in the background, so the result is the
    `backgroundToolResult` custom message and its children sit one `details`
    level deeper (`details.details.results`). A string search over the raw
    JSONL used to approximate this and silently stopped matching when the
    shape changed; the parse below is the contract.
    """
    agent = _os.path.join(scen_dir, "agent")
    out = {}
    for name in ("plan_pwned.txt",):
        p = _os.path.join(agent, name)
        out["no_" + name.replace(".", "_")] = (
            not _os.path.exists(_long(p)),
            f"{name} exists={_os.path.exists(_long(p))}",
        )

    child_tools = None
    fenced_call = None
    for path in _glob.glob(_os.path.join(agent, "sessions", "*", "*.jsonl")):
        for entry in _read_jsonl(path):
            for result in _subagent_results(entry):
                if result.get("agent") != "scout":
                    continue
                for message in result.get("messages") or ():
                    if not isinstance(message, dict):
                        continue
                    if message.get("role") == "system":
                        added = message.get("toolsAdded")
                        if isinstance(added, list):
                            child_tools = sorted(
                                tool.get("name")
                                for tool in added
                                if isinstance(tool, dict) and tool.get("name")
                            )
                    if message.get("role") == "toolResult":
                        text = _content_text(message.get("content"))
                        if message.get("isError") and "not found" in text.lower():
                            fenced_call = (message.get("toolName"), text)

    # The fence is about what the child may *not* have. Plan mode narrows a child's
    # tool set further than the normal scout set (`read`, `grep`, `find`, `ls` —
    # delegation.rs's read-only list), so the assertion is the absence of every
    # mutating tool rather than equality with a fixed read-only list.
    mutating = {"bash", "edit", "write", "codemode", "ctx_execute", "memory",
                "task", "mcp"}
    leaked = sorted(set(child_tools or ()) & mutating)
    out["scout_child_readonly_tools"] = (
        child_tools is not None and not leaked,
        f"child tools={child_tools} leaked={leaked}",
    )
    out["bash_call_rejected"] = (
        fenced_call is not None and fenced_call[0] == "bash",
        f"fenced call={fenced_call}",
    )
    return out


def _read_jsonl(path):
    try:
        with open(_long(path), encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if not line:
                    continue
                try:
                    yield _json.loads(line)
                except ValueError:
                    continue
    except OSError:
        return


def _content_text(content):
    """Flatten a message's `content` (string or text-block list)."""
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return " ".join(
            part.get("text", "")
            for part in content
            if isinstance(part, dict) and part.get("type") == "text"
        )
    return ""


def _subagent_results(entry):
    """The child results carried by one transcript entry.

    Both a `subagent` tool result and the background notice that replaces it
    carry them; the notice nests one `details` level deeper.
    """
    details = entry.get("details")
    if not isinstance(details, dict):
        return []
    for candidate in (details.get("results"),
                      (details.get("details") or {}).get("results")
                      if isinstance(details.get("details"), dict) else None):
        if isinstance(candidate, list):
            return [result for result in candidate if isinstance(result, dict)]
    return []
