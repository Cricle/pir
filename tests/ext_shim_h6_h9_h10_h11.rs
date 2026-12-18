//! H6 / H9 / H10 / H11 — extension-runtime shim hardening.
//!
//! H6: `reloadReload.prepare()` ran its FIRST `prepareAll()` pass without a
//! deadline. That pass awaits `record.ready` of records already activating
//! (started by an earlier reload or by user code), so a record that never
//! settles wedged the reload outside any deadline. Both passes are now
//! bounded by `options.gateDeadline`.
//!
//! H9: the prelude's `__pir_providerOauthStart` error branches (missing
//! hooks, unknown op, a synchronous throw) omitted `events: []` from the
//! recorded op, so the first poll crashed on `op.events.splice(0)`.
//!
//! H10: `__pir_host.getExecutablePath` was never registered, so
//! `pirAgentSessionExecutable()` silently fell back to the bare `"pir"` on
//! PATH.
//!
//! H11: the durable execution env's `runCommand` relied on the child's
//! `close` event to resolve after a timeout kill. A failed kill or a
//! descendant holding the pipe open left the caller waiting forever; a
//! settlement latch now resolves on the timeout path itself.
//!
//! Fixtures are seeded from source strings at runtime (the repo hygiene gate
//! forbids tracked `.js`/`.ts` sources).

use std::path::{Path, PathBuf};

use pir::extensions::{ExtensionConfig, ExtensionRuntime};
use serde_json::{json, Value};

fn write_temp_fixture(test_name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-shim-regress-{}-{test_name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    for (name, content) in files {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture subdir");
        }
        std::fs::write(&path, content).expect("write fixture");
    }
    dir
}

fn test_config_at(cwd: &Path) -> ExtensionConfig {
    ExtensionConfig {
        cwd: cwd.to_path_buf(),
        mode: "headless".to_string(),
        has_ui: false,
        model: Some("test-model".to_string()),
        session_id: Some("test-session".to_string()),
        system_prompt: "You are a test.".to_string(),
        is_idle: true,
        limits: Some(Default::default()),
        allow_process_exit: false,
        agent_dir: None,
    }
}

async fn runtime_at(dir: &Path) -> ExtensionRuntime {
    let rt = ExtensionRuntime::new(test_config_at(dir))
        .await
        .expect("runtime construction");
    rt.allow_root(dir.to_path_buf());
    rt
}

async fn run_fixture(name: &str, ts: &str, global: &str) -> Value {
    let dir = write_temp_fixture(name, &[("index.ts", ts)]);
    let rt = runtime_at(&dir).await;
    let module = format!("pir-ext:{name}.ts");
    rt.seed_module(&module, ts).expect("seed fixture");
    let loaded = rt.seeded_load(&module).await;
    assert_eq!(loaded.expect("seeded load"), 1, "fixture {name} must load");
    let mut payload = json!({ "reason": "startup" });
    let outcome = rt
        .emit("session_start", &mut payload)
        .await
        .expect("emit session_start");
    assert!(
        outcome.errors.is_empty(),
        "handler errors in {name}: {:?}",
        outcome.errors
    );
    rt.eval_json(&format!("JSON.stringify(globalThis.{global})"))
        .await
        .expect("read fixture results")
}

// ---------------------------------------------------------------------------
// H10 — `__pir_host.getExecutablePath`
// ---------------------------------------------------------------------------

/// The host fn answers the real current executable (the test binary), so the
/// coding-agent shim's `pirAgentSessionExecutable()` never has to fall back to
/// PATH resolution.
const EXECUTABLE_PATH_TS: &str = r#"
export default (pi: any) => {
  pi.on("session_start", async () => {
    globalThis.__executableProbe = {
      kind: typeof __pir_host.getExecutablePath,
      value: __pir_host.getExecutablePath(),
    };
  });
};
"#;

#[tokio::test(flavor = "current_thread")]
async fn host_get_executable_path_answers_the_running_binary() {
    let v = run_fixture("exe-path", EXECUTABLE_PATH_TS, "__executableProbe").await;
    assert_eq!(
        v["kind"],
        json!("function"),
        "the host fn must be registered: {v}"
    );
    let path = v["value"].as_str().unwrap_or_default();
    assert!(!path.is_empty(), "the host fn answers a path: {v}");
    let expected = std::env::current_exe().expect("current exe");
    assert_eq!(
        Path::new(path),
        expected.as_path(),
        "the answer is the RUNNING executable: {v}"
    );
}

// ---------------------------------------------------------------------------
// H9 — providerOauthStart error branches carry `events: []`
// ---------------------------------------------------------------------------

/// Start an op against a provider with no registered hooks, then poll it: the
/// poll must answer `{done: true, events: [], result: {ok: false, error}}`
/// instead of throwing on a missing `events` array.
const OAUTH_ERROR_BRANCH_TS: &str = r#"
export default (pi: any) => {
  pi.on("session_start", async () => {
    const out: any = {};
    // No oauth hooks are registered for this provider id.
    const start = await globalThis.__pir_providerOauthStart(
      "provider-without-hooks",
      "login",
      "{}",
      "call-missing-hooks",
    );
    out.start = start;

    let polled;
    try {
      polled = JSON.parse(globalThis.__pir_providerOauthPoll("call-missing-hooks"));
    } catch (error: any) {
      polled = { threw: String(error?.message ?? error) };
    }
    out.poll = polled;

    // The unknown-op branch takes the same error path after the hooks exist:
    // a registered, hookless provider object with an unknown op.
    pi.registerProvider({
      id: "provider-with-hooks",
      name: "Hooked",
      api: "hooked-api",
      baseUrl: "http://localhost",
      models: [],
      oauth: {
        name: "Hooked",
        login: async () => ({ refresh: "token", access: "token", expires: Date.now() + 60_000 }),
        refreshToken: async (credential: any) => credential,
        getApiKey: async () => "key",
      },
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    globalThis.__pir_providerOauthStart("provider-with-hooks", "unknown-op", "{}", "call-unknown-op");
    let unknownPoll;
    try {
      unknownPoll = JSON.parse(globalThis.__pir_providerOauthPoll("call-unknown-op"));
    } catch (error: any) {
      unknownPoll = { threw: String(error?.message ?? error) };
    }
    out.unknown = unknownPoll;

    globalThis.__oauthErrorBranches = out;
  });
};
"#;

#[tokio::test(flavor = "current_thread")]
async fn provider_oauth_error_branches_expose_an_events_array() {
    let v = run_fixture(
        "oauth-errors",
        OAUTH_ERROR_BRANCH_TS,
        "__oauthErrorBranches",
    )
    .await;
    assert!(
        v["poll"].get("threw").is_none(),
        "polling a hook-less provider must not throw: {v}"
    );
    assert_eq!(
        v["poll"]["done"],
        json!(true),
        "the op is terminal immediately: {v}"
    );
    assert_eq!(
        v["poll"]["events"],
        json!([]),
        "the error branch records an events array: {v}"
    );
    assert_eq!(
        v["poll"]["result"]["ok"],
        json!(false),
        "the failure rides the result: {v}"
    );
    assert!(
        v["poll"]["result"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no oauth hooks"),
        "the failure names the cause: {v}"
    );

    assert!(
        v["unknown"].get("threw").is_none(),
        "polling an unknown op must not throw: {v}"
    );
    assert_eq!(v["unknown"]["done"], json!(true), "{v}");
    assert_eq!(
        v["unknown"]["events"],
        json!([]),
        "the unknown-op branch records an events array: {v}"
    );
    assert_eq!(v["unknown"]["result"]["ok"], json!(false), "{v}");
}

// ---------------------------------------------------------------------------
// H11 — durable runCommand settles on the timeout path
// ---------------------------------------------------------------------------

/// `NodeExecutionEnv.exec` with a command that outlives its timeout must
/// SETTLE with `ExecutionError("timeout")` — never park forever waiting for a
/// `close` that the kill may not produce.
const DURABLE_TIMEOUT_TS: &str = r#"
import { NodeExecutionEnv } from "@earendil-works/pi-durable/env";
import { BACKGROUND_CONTEXT } from "@earendil-works/chord/context";

export default (pi: any) => {
  pi.on("session_start", async () => {
    const out: any = {};
    const env = new NodeExecutionEnv({ cwd: process.cwd() });
    const started = Date.now();
    // The argv form keeps the shell probe out of the picture; a 60s sleeper
    // against a 0.25s timeout (seconds, upstream shape) must time out fast.
    const settled = await Promise.race([
      env.exec(
        process.platform === "win32"
          ? ["cmd.exe", "/C", "ping -n 30 127.0.0.1 > NUL"]
          : ["/bin/sh", "-c", "sleep 30"],
        { timeout: 0.25 },
        BACKGROUND_CONTEXT,
      ).then(
        (result: any) => ({ kind: "settled", result }),
      ),
      new Promise((resolve) => setTimeout(() => resolve({ kind: "hung" }), 5000)),
    ]);
    out.settled = settled;
    out.elapsedMs = Date.now() - started;
    globalThis.__durableTimeout = out;
  });
};
"#;

#[tokio::test(flavor = "current_thread")]
async fn durable_exec_timeout_settles_instead_of_hanging() {
    let v = run_fixture("durable-timeout", DURABLE_TIMEOUT_TS, "__durableTimeout").await;
    assert_eq!(
        v["settled"]["kind"],
        json!("settled"),
        "the timeout path must settle the exec promise: {v}"
    );
    let result = &v["settled"]["result"];
    assert_eq!(
        result["ok"],
        json!(false),
        "a timed-out command is a failure: {v}"
    );
    assert_eq!(
        result["error"]["code"],
        json!("timeout"),
        "the failure names the timeout: {v}"
    );
    let elapsed = v["elapsedMs"].as_u64().unwrap_or(u64::MAX);
    assert!(
        elapsed < 5000,
        "the timeout path settles promptly, not after the 5s probe (took {elapsed}ms): {v}"
    );
}

// ---------------------------------------------------------------------------
// H6 — chord reload's first prepare pass is deadline-bounded
// ---------------------------------------------------------------------------

/// A record that never finishes activating wedges `prepareAll()`. The reload
/// must FAIL within `gateDeadline` (both passes bounded), not hang.
const CHORD_RELOAD_DEADLINE_TS: &str = r#"
import { createHost, defineFacet, local, resource } from "@earendil-works/chord";
import { Type } from "typebox";

export default (pi: any) => {
  pi.on("session_start", async () => {
    const out: any = {};
    const Held = local("probe.held", {
      version: 1,
      input: Type.Object({ id: Type.String() }),
    });
    // The record's activation takes 400ms (a slow resource open). A reload
    // started while it is still "activating" must respect its gateDeadline
    // (100ms below): pre-fix the FIRST prepareAll pass waited for `ready`
    // with no bound at all and the reload only finished after activation.
    const held = defineFacet(({ serve }: any) => {
      serve(Held, (_input: any, _principal: any, self: any) => {
        self.resources({
          r: resource({
            rev: 1,
            open: () => new Promise((resolve: any) => setTimeout(() => resolve("ready"), 400)),
            close: () => {},
          }),
        });
        return {};
      });
    });

    const errors: any[] = [];
    const host = createHost({ name: "reload-deadline", dev: true, onError: (error: any) => errors.push(String(error?.stack ?? error)) });
    await host.install(held);
    const pending = host.get(Held, { id: "slow" });
    let readyOutcome = "pending";
    pending.ready.then(
      () => { readyOutcome = "resolved"; },
      (error: any) => { readyOutcome = "rejected: " + String(error?.message ?? error); },
    );
    // Give activation a moment to enter "activating" (its open runs async),
    // then reload while it is still pending.
    await new Promise((resolve) => setTimeout(resolve, 20));
    out.beforeStatus = pending.status;
    out.readyOutcome = readyOutcome;
    out.errors = errors;

    const started = Date.now();
    let outcome;
    try {
      await host.reload([held], { gateDeadline: 100, retireDeadline: 100 });
      outcome = { kind: "committed" };
    } catch (error: any) {
      outcome = { kind: "failed", message: String(error?.message ?? error) };
    }
    out.outcome = outcome;
    out.elapsedMs = Date.now() - started;
    globalThis.__reloadDeadline = out;
  });
};
"#;

#[tokio::test(flavor = "current_thread")]
async fn chord_reload_first_prepare_pass_is_deadline_bounded() {
    let v = run_fixture(
        "reload-deadline",
        CHORD_RELOAD_DEADLINE_TS,
        "__reloadDeadline",
    )
    .await;
    let elapsed = v["elapsedMs"].as_u64().unwrap_or(0);
    assert_eq!(
        v["beforeStatus"],
        json!("loading"),
        "the fixture must start the reload while activation is in flight: {v}"
    );
    // Activation takes 400ms; the reload's gateDeadline is 100ms. Pre-fix the
    // unbounded first prepare pass waited the full activation and the reload
    // committed at ~400ms.
    assert!(
        elapsed < 350,
        "the reload must be bounded by gateDeadline (100ms), took {elapsed}ms: {v}"
    );
    let kind = v["outcome"]["kind"].as_str().unwrap_or_default();
    assert_eq!(
        kind, "failed",
        "an activation past the reload deadline must FAIL the reload, not silently wait: {v}"
    );
    assert!(
        v["outcome"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("activations in flight did not finish"),
        "the failure names the deadline cause: {v}"
    );
}
