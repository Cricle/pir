#[allow(unused_imports)] // the prelude is a standalone JS string
use super::*;

/// Sandbox JS prelude: output helpers, console shim, `exit()`, and the
/// `tools` proxy backed by the single host function. No loader, no modules,
/// no other host capability.
///
/// The whole prelude is one IIFE (upstream keeps the host bridge inside the
/// prelude's closure, prelude-source.ts header): the raw host capabilities —
/// the tool bridge `__pir_callTool`, the output sink `__pir_hostOutput`, the
/// `models`-namespace helper `__pir_modelCall`, and the allowlist
/// `__pir_allowedTools` — are captured into closure locals and their
/// `globalThis` handles are cleared before the script runs, so the script can
/// only call tools through `tools.<name>()` / the `models` namespace and the
/// allowlist is a real boundary, not a mutable global the script could widen.
pub(in crate::plugins::codemode) const SANDBOX_PRELUDE: &str = r#"
(function () {
var bridge = globalThis.__pir_callTool;
var bridgeGlobal = globalThis.__pir_callGlobal;
var hostOut = globalThis.__pir_hostOutput;
var allowedTools = globalThis.__pir_allowedTools;
// Extension-sandbox route faces (upstream prelude): unset for the builtin
// `codemode` tool, whose reduced prelude is a documented deviation. When the
// host sets them the declared tool table, the globals, the script-visible
// store, the deterministic clock/randomness and the per-result acknowledge
// below are installed; captured (and cleared) exactly like the raw bridge so
// the script cannot reach them.
var declaredToolsJson = globalThis.__pir_declaredTools;
var declaredGlobalsJson = globalThis.__pir_globals;
var storeSnapshotJson = globalThis.__pir_store;
var toolsClosed = globalThis.__pir_toolsClosed === true;
var ackHost = globalThis.__pir_ack;
var startClock = globalThis.__pir_clock;
var startSeed = globalThis.__pir_seed;
globalThis.__pir_callTool = undefined;
globalThis.__pir_callGlobal = undefined;
globalThis.__pir_hostOutput = undefined;
globalThis.__pir_allowedTools = undefined;
globalThis.__pir_declaredTools = undefined;
globalThis.__pir_globals = undefined;
globalThis.__pir_store = undefined;
globalThis.__pir_toolsClosed = undefined;
globalThis.__pir_ack = undefined;
globalThis.__pir_clock = undefined;
globalThis.__pir_seed = undefined;
var __pir_exitSentinel = Symbol("codemode-exit");
// QuickJS stacks list frames only; pir carries no frames across the bridge,
// so an Error renders as "Name: message" (upstream prelude errorText).
var __pir_errorText = function (error) {
    return error.message ? error.name + ": " + error.message : String(error.name);
};
// Console formatting (upstream prelude format()): strings as is, Error
// instances as "Name: message", everything else JSON with a String fallback.
var __pir_format = function (value) {
    if (typeof value === "string") return value;
    if (value instanceof Error) return __pir_errorText(value);
    try {
        var json = JSON.stringify(value);
        return json === undefined ? String(value) : json;
    } catch (e) { return String(value); }
};
// text() formatting (upstream prelude outputText()): primitives become their
// string form (undefined -> "undefined", NaN -> "NaN"), objects and
// functions JSON, with a String fallback when JSON cannot represent them.
var __pir_text = function (value) {
    if (value === undefined || value === null || (typeof value !== "object" && typeof value !== "function")) {
        return String(value);
    }
    try {
        var json = JSON.stringify(value);
        return json === undefined ? String(value) : json;
    } catch (e) { return String(value); }
};
// JSON serialization for tool arguments and the return value (upstream
// serializes both with JSON.stringify across the bridge).
var __pir_fmt = function (value) {
    if (typeof value === "string") return value;
    try { return JSON.stringify(value); } catch (e) { return String(value); }
};
// Output accounting (upstream prelude-source.ts output()): every text() and
// console.* item is counted — in the ONE measure the worker frames use, the
// JSON-escaped UTF-8 byte length the item contributes to its frame — against
// the host-configured caps; past a cap the script FAILS with a RangeError —
// the host ends the script with partial output and the cap error, so catching
// it does not resume output. Counting the escaped frame size (not the plain
// string length) is what makes the budget and the frame cap one definition:
// an admitted item always fits a single frame, including the escaping.
var __pir_utf8len = function (s) {
    var bytes = 0;
    for (var i = 0; i < s.length; i++) {
        var c = s.charCodeAt(i);
        if (c < 0x80) { bytes += 1; }
        else if (c < 0x800) { bytes += 2; }
        else if (c >= 0xD800 && c <= 0xDBFF && i + 1 < s.length) { bytes += 4; i++; }
        else { bytes += 3; }
    }
    return bytes;
};
// The escaped size of one item as it rides a frame's `text`/`value` field:
// JSON.stringify mirrors serde_json's escaping (short control escapes,
// quotes/backslashes doubled, other text verbatim); the two quote bytes are
// subtracted so plain text counts exactly its byte length. Printable ASCII
// takes the O(1)-per-char fast path (upstream counts `data.length` directly):
// such strings need no JSON escaping and are 1 UTF-8 byte per unit, so the
// exact size equals the string length and the C-speed regex avoids scanning
// megabyte items inside the JS interpreter.
var __pir_printableAscii = /^[\x20-\x7e]+$/;
var __pir_escapedLen = function (s) {
    if (__pir_printableAscii.test(s)) { return s.length; }
    var json = JSON.stringify(s);
    return __pir_utf8len(json === undefined ? "\"\"" : json) - 2;
};
var __pir_outputChars = 0;
var __pir_outputItems = 0;
var __pir_output = function (kind, data) {
    if (typeof data !== "string") return;
    __pir_outputChars += __pir_escapedLen(data);
    __pir_outputItems += 1;
    var maxChars = typeof globalThis.__pir_maxOutputChars === "number"
        ? globalThis.__pir_maxOutputChars : 16777216;
    var maxItems = typeof globalThis.__pir_maxOutputItems === "number"
        ? globalThis.__pir_maxOutputItems : 100000;
    if (__pir_outputChars > maxChars || __pir_outputItems > maxItems) {
        throw new RangeError("script output exceeded the limit of " + maxChars +
            " characters or " + maxItems + " text(), image(), and console calls. " +
            "Print a summary instead, or write large data to a file with a tool.");
    }
    hostOut(kind, data);
};
globalThis.text = function () {
    for (var i = 0; i < arguments.length; i++) {
        __pir_output("text", __pir_text(arguments[i]));
    }
};
globalThis.exit = function () { throw __pir_exitSentinel; };
globalThis.console = Object.freeze({
    log: function () { __pir_output("console", Array.prototype.map.call(arguments, __pir_format).join(" ")); },
    info: function () { __pir_output("console", Array.prototype.map.call(arguments, __pir_format).join(" ")); },
    warn: function () { __pir_output("console", Array.prototype.map.call(arguments, __pir_format).join(" ")); },
    error: function () { __pir_output("console", Array.prototype.map.call(arguments, __pir_format).join(" ")); },
    debug: function () { __pir_output("console", Array.prototype.map.call(arguments, __pir_format).join(" ")); },
});
// One script call, host-reply handling included (upstream prelude `caller()`
// + `settle()`): arguments are serialized, the reply is parsed, the
// (deterministic) clock of the result is applied, the host is acknowledged,
// and the promise resolves with the value or rejects with the failure
// message carrying the caller's extra `properties`.
var __pir_callThrough = async function (rawBridge, target, name, args, spread) {
    var payload;
    if (spread) { payload = __pir_fmt(Array.prototype.slice.call(args)); }
    else { payload = __pir_fmt(args === undefined ? {} : args); }
    var replyJson = await rawBridge(target, name, payload);
    var reply;
    try { reply = JSON.parse(replyJson); }
    catch (e) { throw new Error("tool call bridge returned an unreadable reply"); }
    if (typeof __pir_setClock === "function" && typeof reply.clock === "number") {
        __pir_setClock(reply.clock);
    }
    if (typeof ackHost === "function") { ackHost(); }
    if (reply && reply.ok) {
        if (reply.json) {
            try { return JSON.parse(reply.value); }
            catch (e) { throw new Error("tool result is not valid structured output"); }
        }
        return reply.value === undefined ? undefined : reply.value;
    }
    var failure = new Error((reply && reply.error) || ("tool '" + name + "' failed"));
    // Upstream `settle()`: a rejected call's declared properties become own
    // properties of the Error (`name`/`message`/`stack` are never replaced).
    if (reply && typeof reply.properties === "object" && reply.properties !== null) {
        for (var key of Object.keys(reply.properties)) {
            if (key === "name" || key === "message" || key === "stack") continue;
            try { failure[key] = reply.properties[key]; } catch (e) { /* read-only: skip */ }
        }
    }
    throw failure;
};
// The builtin route's live-registry face: every name resolves (the host
// rejects what it does not have), and a requested allowlist hides the rest.
var __pir_liveTool = function (prop) {
    if (typeof prop !== "string") return undefined;
    if (allowedTools
        && allowedTools.indexOf(prop) === -1) {
        return undefined;
    }
    return function (args) {
        return __pir_callThrough(bridge, "tool", prop, args, false);
    };
};
globalThis.tools = new Proxy({}, {
    get: function (target, prop) {
        return __pir_liveTool(prop);
    },
});
// Upstream prelude's declared table (the `CodemodeSandboxBase` route): the
// script sees exactly the tools its caller declared, with `ALL_TOOLS` listing
// them. A deterministic run keeps that table closed (upstream); an `execute()`
// run falls back to the live-registry face for names it did not declare, so
// the host can resolve them against the running session's tool set (pir's
// documented extension of the builtin sandbox model).
if (typeof declaredToolsJson === "string") {
    var declaredTools = JSON.parse(declaredToolsJson);
    var declaredTable = Object.create(null);
    var allTools = [];
    var declaredCaller = function (canonical) {
        return function (args) {
            return __pir_callThrough(bridge, "tool", canonical, args, false);
        };
    };
    for (var declaredIndex = 0; declaredIndex < declaredTools.length; declaredIndex++) {
        var declared = declaredTools[declaredIndex];
        var declaredJsName = declared.jsName || declared.name;
        var declaredFn = declaredCaller(declared.name);
        // The first tool wins when two names normalize to the same
        // identifier (upstream prelude), and a name kept raw stays callable.
        if (!(declaredJsName in declaredTable)) {
            declaredTable[declaredJsName] = declaredFn;
            allTools.push(Object.freeze({ name: declaredJsName, description: declared.description || "" }));
        }
        if (!(declared.name in declaredTable)) { declaredTable[declared.name] = declaredFn; }
    }
    if (toolsClosed) {
        globalThis.tools = Object.freeze(declaredTable);
    } else {
        globalThis.tools = new Proxy(declaredTable, {
            get: function (target, prop) {
                if (typeof prop === "string" && prop in target) return target[prop];
                return __pir_liveTool(prop);
            },
        });
    }
    globalThis.ALL_TOOLS = Object.freeze(allTools);
}
if (typeof declaredGlobalsJson === "string") {
    var declaredGlobals = JSON.parse(declaredGlobalsJson);
    var globalNamespaces = {};
    var globalCaller = function (canonical, spread) {
        return function () {
            // A global takes one argument; a spread global receives all call
            // arguments as an array (upstream `caller("global", name, spread)`).
            if (spread) {
                return __pir_callThrough(bridgeGlobal, "global", canonical, Array.prototype.slice.call(arguments), true);
            }
            return __pir_callThrough(
                bridgeGlobal, "global", canonical,
                arguments.length === 0 ? undefined : arguments[0], false,
            );
        };
    };
    for (var globalIndex = 0; globalIndex < declaredGlobals.length; globalIndex++) {
        var declaredGlobal = declaredGlobals[globalIndex];
        var globalFn = globalCaller(declaredGlobal.name, declaredGlobal.spread === true);
        var dotIndex = declaredGlobal.name.indexOf(".");
        if (dotIndex === -1) {
            Object.defineProperty(globalThis, declaredGlobal.name, {
                value: globalFn, enumerable: true, configurable: true, writable: true,
            });
            continue;
        }
        var namespaceName = declaredGlobal.name.slice(0, dotIndex);
        if (!globalNamespaces[namespaceName]) { globalNamespaces[namespaceName] = Object.create(null); }
        globalNamespaces[namespaceName][declaredGlobal.name.slice(dotIndex + 1)] = globalFn;
    }
    for (var namespaceName of Object.keys(globalNamespaces)) {
        var members = globalNamespaces[namespaceName];
        Object.freeze(members);
        Object.defineProperty(globalThis, namespaceName, {
            value: members, enumerable: true, configurable: true, writable: true,
        });
    }
}
// Script-visible store (upstream prelude `store()`/`load()`): a synchronous
// JSON-text Map snapshot; the keys the script wrote are reported with the
// result's `storeWrites` (the host reads `__pir_storeWritesJson()` after the
// script). Size caps are upstream's prelude values.
if (typeof storeSnapshotJson === "string") {
    var __pir_stored = new Map(Object.entries(JSON.parse(storeSnapshotJson)));
    var __pir_storeWrites = new Map();
    var __pir_storedChars = 0;
    __pir_stored.forEach(function (json, key) { __pir_storedChars += key.length + json.length; });
    var __pir_storeHint = "store() is for small state such as IDs or summaries. " +
        "Keep large data in variables, or write it to a file with a tool.";
    globalThis.store = function (key, value) {
        if (typeof key !== "string") throw new TypeError("store() key must be a string");
        var previous = __pir_stored.has(key) ? key.length + __pir_stored.get(key).length : 0;
        if (value === undefined) {
            __pir_stored.delete(key);
            __pir_storedChars -= previous;
            __pir_storeWrites.set(key, undefined);
            return;
        }
        var json;
        try { json = JSON.stringify(value); }
        catch (error) {
            throw new TypeError("store(" + JSON.stringify(key) + ") value is not JSON-serializable: " +
                __pir_format(error));
        }
        if (json === undefined) {
            throw new TypeError("store(" + JSON.stringify(key) + ") value is not JSON-serializable");
        }
        if (json.length > 262144) {
            throw new RangeError("store(" + JSON.stringify(key) + ") value has " + json.length +
                " characters of JSON, more than the limit of 262144. " + __pir_storeHint);
        }
        var next = __pir_storedChars - previous + key.length + json.length;
        if (next > 1048576) {
            throw new RangeError("store is full: stored values would exceed 1048576 characters of JSON. " +
                "Delete keys with store(key, undefined). " + __pir_storeHint);
        }
        __pir_stored.set(key, json);
        __pir_storedChars = next;
        __pir_storeWrites.set(key, json);
    };
    globalThis.load = function (key) {
        if (typeof key !== "string") throw new TypeError("load() key must be a string");
        var json = __pir_stored.get(key);
        return json === undefined ? undefined : JSON.parse(json);
    };
    globalThis.__pir_storeWritesJson = function () {
        var entries = [];
        __pir_storeWrites.forEach(function (json, key) {
            entries.push(json === undefined ? [key] : [key, json]);
        });
        return JSON.stringify(entries);
    };
}
// Deterministic run (`CodemodeSandboxBase.start()`): the VM clock reads
// `startedAt` and then the `now` of each delivered result (monotonic), and
// `Math.random()` comes from the run's seed. Residuals (documented): `new
// Date()` and every other clock face still read the host clock, and the
// fingerprint is the engine + protocol version rather than a wasm hash.
if (typeof startClock === "number") {
    var __pir_clockValue = startClock;
    globalThis.__pir_setClock = function (value) {
        if (typeof value !== "number" || !isFinite(value)) return;
        if (value > __pir_clockValue) { __pir_clockValue = value; }
    };
    Date.now = function () { return __pir_clockValue; };
}
if (typeof startSeed === "number") {
    var __pir_seedState = (startSeed >>> 0) || 1;
    Math.random = function () {
        __pir_seedState = (__pir_seedState + 0x6d2b79f5) >>> 0;
        var t = __pir_seedState;
        t = Math.imul(t ^ (t >>> 15), t | 1);
        t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
}
// The models namespace (upstream createModelGlobals): calls route through
// the hidden bridge tools via the same host bridge as tools.<name>, so they
// work identically in the worker-process and thread sandboxes and surface as
// nested call rows. Independent of the `tools` allowlist (upstream: the
// models namespace is not part of the callable-tools set) — enforced at the
// bridge, which always passes the two `models.` bridge names through. The
// helper stays inside the prelude's closure: exposing it would let a script
// route an arbitrary name through the bridge.
var __pir_modelCall = async function (bridgeName, payload, options) {
    var opts = (options === undefined || options === null) ? {} : options;
    var request = { payload: payload, options: opts };
    var replyJson = await bridge("tool", bridgeName, __pir_fmt(request));
    var reply;
    try { reply = JSON.parse(replyJson); }
    catch (e) { throw new Error("model call bridge returned an unreadable reply"); }
    if (reply && reply.ok) {
        var value = reply.value;
        try { return JSON.parse(value); }
        catch (e) { throw new Error("model call result is not valid JSON"); }
    }
    throw new Error((reply && reply.error) || ("model call '" + bridgeName + "' failed"));
};
globalThis.models = Object.freeze({
    // models.generateImages(promptOrBlocks, { provider, model, apiKey? }):
    // returns the full result object — { api, provider, model,
    // output: [{ type: "text" } | { type: "image", data (base64), mimeType }],
    // stopReason, errorMessage?, usage? } (upstream AssistantImages).
    generateImages: function (prompt, options) {
        return __pir_modelCall("models.generateImages", prompt === undefined ? null : prompt, options);
    },
    // models.classify({ state, questions, images? }, { provider, model, apiKey? }):
    // returns { api, provider, model, answers: { <id>: { type: "choice" |
    // "score" | "bool", ... } }, stopReason, errorMessage?, usage? }
    // (upstream ClassifierResult).
    classify: function (context, options) {
        return __pir_modelCall("models.classify", context === undefined ? null : context, options);
    },
});
globalThis.__pir_run = async function (code) {
    try {
        var body = "(async () => {\n" + code + "\n})()";
        var factory = new Function("return " + body + ";");
        var value = await factory();
        // `json` is the strict JSON form of the return value (the extension
        // sandbox route resolves `CodemodeResult.value` from it); `value` is
        // the builtin path's legacy text form, and `undefined` marks `exit()`
        // / a bare `return`, which JSON cannot tell apart from `null`.
        var json;
        try { json = JSON.stringify(value); } catch (e) { json = undefined; }
        // `value` is OMITTED for `undefined` (exit() / a bare return): the
        // host appends a top-level return value only when one exists, so an
        // explicit `return null` must render "null" like upstream
        // `outputText(null)` instead of being mistaken for `undefined`.
        var reply = { ok: true };
        if (value !== undefined) { reply.value = __pir_fmt(value); }
        reply.json = json === undefined ? null : json;
        reply.undefined = json === undefined;
        return JSON.stringify(reply);
    } catch (error) {
        if (error === __pir_exitSentinel) {
            return JSON.stringify({ ok: true });
        }
        // Upstream describeError(): Error instances carry their name and
        // message; a thrown non-Error becomes { message: format(value) } —
        // strings as is, everything else formatted like console output — so
        // `throw 42` reports "42" and `throw { a: 1 }` reports '{"a":1}'
        // instead of "[object Object]".
        var name;
        var message;
        if (error instanceof Error) {
            name = String(error.name);
            message = String(error.message);
        } else {
            name = null;
            message = __pir_format(error);
        }
        return JSON.stringify({ ok: false, name: name, error: message });
    }
};
})();
"#;
