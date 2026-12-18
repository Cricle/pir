//! `node:readline/promises` cursor helpers: the Promise-API writes must
//! settle both ways. M47: a throwing writer (a closed stdout, a bad column)
//! rejected from inside the microtask used to escape the executor entirely —
//! the returned promise stayed pending forever. The helper now rejects.
//!
//! Fixtures are seeded from source strings at runtime (the repo hygiene gate
//! forbids tracked `.ts` files), mirroring tests/node_shims.rs.

use std::path::PathBuf;

use pir::extensions::{ExtensionConfig, ExtensionRuntime};
use serde_json::{json, Value};

fn write_temp_fixture(test_name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-readline-shim-{}-{test_name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

fn test_config_at(cwd: &std::path::Path) -> ExtensionConfig {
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

async fn run_fixture(name: &str, ts: &str, global_name: &str) -> Value {
    let dir = write_temp_fixture(name);
    let rt = ExtensionRuntime::new(test_config_at(&dir))
        .await
        .expect("runtime construction");
    rt.allow_root(dir);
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
    rt.eval_json(&format!("JSON.stringify(globalThis.{global_name})"))
        .await
        .expect("read fixture results")
}

const READLINE_PROMISES_TS: &str = r#"
import readlinePromises from "node:readline/promises";

export default (pi: any) => {
  pi.on("session_start", async () => {
    const out: any = {};

    // A throwing writer rejects the cursor-helper promise; the old shim left
    // it pending forever (the exception escaped the microtask).
    const throwing = {
      write() {
        throw new Error("write refused");
      },
    };
    const rl = new readlinePromises.Readline({ output: throwing } as any);
    try {
      await rl.cursorTo(3);
      out.rejected = false;
    } catch (error: any) {
      out.rejected = error.message === "write refused";
    }

    // The happy path still resolves, and the ANSI bytes reached the stream.
    const written: string[] = [];
    const okStream = {
      write(chunk: string) {
        written.push(String(chunk));
      },
    };
    const good = new readlinePromises.Readline({ output: okStream } as any);
    await good.cursorTo(2, 1);
    await good.clearLine(0);
    out.written = written.join("");
    out.resolved = true;

    // queryCursor answers immediately.
    out.cursorRows = typeof (await good.queryCursor()).rows === "number";

    globalThis.__readlineOut = out;
  });
};
"#;

#[tokio::test(flavor = "current_thread")]
async fn readline_promises_cursor_helpers() {
    let v = run_fixture("readline", READLINE_PROMISES_TS, "__readlineOut").await;
    assert_eq!(
        v["rejected"], true,
        "a throwing writer must reject cursorTo: {v}"
    );
    assert_eq!(v["resolved"], true, "the happy path resolves: {v}");
    assert_eq!(
        v["written"], "\u{1b}[2;3H\u{1b}[2K\r",
        "cursor helpers write plain ANSI: {v}"
    );
    assert_eq!(
        v["cursorRows"], true,
        "queryCursor answers a rows value: {v}"
    );
}
