//! H7/H8 — concurrent stream predicates and `pipeThrough` failure propagation.
//!
//! H7: `Readable.toArray`'s operator family (`some`/`every`/`find`, and the
//! helpers that share `pirConcurrentPredicate` when `concurrency > 1`) used a
//! single truthy flag: `every` returned its inverse and KEPT pulling the
//! source after an element already failed the predicate. The fix tracks a
//! mode-specific `settled` flag: some/find stop on the first truthy result,
//! every stops on the first falsy one.
//!
//! H8: `ReadableStream.prototype.pipeThrough` discarded the promise
//! `pipeTo` returned. A failing read or write left the transform's readable
//! side neither errored nor closed — a hung pipeline. The fix forwards the
//! rejection to the readable's controller.
//!
//! Fixtures run as extension modules in a per-test temp dir (the repository
//! hygiene gate forbids tracked `.ts` files).

use std::path::{Path, PathBuf};

use pir::extensions::{ExtensionConfig, ExtensionRuntime};
use serde_json::{json, Value};

fn write_temp_fixture(test_name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pir-stream-regress-{}-{test_name}",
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

fn test_config() -> ExtensionConfig {
    ExtensionConfig {
        cwd: std::env::temp_dir(),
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

async fn run_fixture(name: &str, ts: &str, global: &str) -> Value {
    let dir = write_temp_fixture(name, &[("index.ts", ts)]);
    let rt = ExtensionRuntime::new(test_config())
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
    rt.eval_json(&format!("JSON.stringify(globalThis.{global})"))
        .await
        .expect("read fixture results")
}

// ---------------------------------------------------------------------------
// H7 — concurrent every/some/find
// ---------------------------------------------------------------------------

/// Every stops on the first falsy element and answers `false`; some/find stop
/// on the first truthy one. The source records how many chunks were pulled,
/// so the short-circuit is observable (the pre-fix `every` kept consuming).
const CONCURRENT_PREDICATE_TS: &str = r#"
import { Readable } from "node:stream";

export default (pi: any) => {
  pi.on("session_start", async () => {
    const out: any = {};

    // A slow-to-produce source so concurrency actually overlaps: every pull
    // is recorded, and the predicate decides from the chunk's value.
    const makeSource = (values: number[]) => {
      const state: any = { pulled: 0 };
      state.stream = Readable.from(
        (async function* () {
          for (const value of values) {
            state.pulled += 1;
            yield value;
          }
        })(),
      );
      return state;
    };

    // every: the second element (2 < 3) fails the predicate, so the answer is
    // false and the third element must not be pulled.
    {
      const source = makeSource([4, 2, 9, 9, 9, 9]);
      out.everyAnswer = await source.stream.every(async (value: number) => value >= 3, {
        concurrency: 2,
      });
      out.everyPulled = source.pulled;
    }

    // every with all-true values answers true.
    {
      const source = makeSource([3, 4, 5]);
      out.everyTrueAnswer = await source.stream.every(async (value: number) => value >= 3, {
        concurrency: 2,
      });
    }

    // some/find stop on the FIRST truthy element.
    {
      const source = makeSource([1, 1, 7, 7, 7, 7]);
      out.someAnswer = await source.stream.some(async (value: number) => value === 7, {
        concurrency: 2,
      });
      out.somePulled = source.pulled;
    }
    {
      const source = makeSource([1, 1, 7, 7, 7, 7]);
      out.findAnswer = await source.stream.find(async (value: number) => value === 7, {
        concurrency: 2,
      });
    }

    globalThis.__concurrentPredicates = out;
  });
};
"#;

#[tokio::test(flavor = "current_thread")]
async fn concurrent_every_some_find_short_circuit_on_the_right_answer() {
    let v = run_fixture(
        "concurrent",
        CONCURRENT_PREDICATE_TS,
        "__concurrentPredicates",
    )
    .await;

    assert_eq!(
        v["everyAnswer"],
        json!(false),
        "every answers false when an element fails: {v}"
    );
    // Concurrency 2 pre-pulls one chunk beyond the failing one by design
    // (both slots start together); the point is that it does NOT drain the
    // six-element source.
    let pulled = v["everyPulled"].as_u64().unwrap_or(0);
    assert!(
        pulled <= 4,
        "every must stop pulling after the first falsy result (pulled {pulled} of 6): {v}"
    );
    assert_eq!(
        v["everyTrueAnswer"],
        json!(true),
        "every answers true when every element passes: {v}"
    );
    assert_eq!(
        v["someAnswer"],
        json!(true),
        "some answers true on the first match: {v}"
    );
    // Two concurrent slots pre-pull one pair beyond the match by design
    // (in-flight callbacks are not cancelled, exactly like Node); the point is
    // that the source is NOT drained.
    let some_pulled = v["somePulled"].as_u64().unwrap_or(0);
    assert!(
        some_pulled < 6,
        "some must stop pulling once a match settles (pulled {some_pulled} of 6): {v}"
    );
    assert_eq!(
        v["findAnswer"],
        json!(7),
        "find answers the matched CHUNK (not a boolean): {v}"
    );
}

// ---------------------------------------------------------------------------
// H8 — pipeThrough observes pipeTo's rejection
// ---------------------------------------------------------------------------

/// A transform that passes the first chunk and THROWS on the second, so
/// `pipeTo` rejects; the readable returned by `pipeThrough` must ERROR (a
/// parked read rejects) instead of hanging.
const PIPE_THROUGH_FAILURE_TS: &str = r#"
export default (pi: any) => {
  pi.on("session_start", async () => {
    const out: any = {};
    let seen = 0;

    const source = new ReadableStream({
      start(controller) {
        controller.enqueue("one");
        controller.enqueue("two");
        controller.enqueue("three");
        controller.close();
      },
    });

    const transform = new TransformStream({
      transform(chunk, controller) {
        seen += 1;
        if (seen === 2) throw new Error("transform exploded");
        controller.enqueue(chunk);
      },
    });

    const piped = source.pipeThrough(transform);
    const reader = piped.getReader();
    // The first chunk was enqueued before the failing transform ran.
    const first = await reader.read();
    out.firstChunk = first.value;

    // The NEXT read must reject with the transform's failure (pre-fix it
    // waited forever because nobody errored the readable side).
    const settled = await Promise.race([
      reader.read().then(
        (result: any) => ({ kind: "read", done: result.done }),
        (error: any) => ({ kind: "reject", message: String(error?.message ?? error) }),
      ),
      new Promise((resolve) => setTimeout(() => resolve({ kind: "hung" }), 2000)),
    ]);
    out.next = settled;

    globalThis.__pipeThroughFailure = out;
  });
};
"#;

#[tokio::test(flavor = "current_thread")]
async fn pipe_through_errors_the_readable_when_the_pipe_fails() {
    let v = run_fixture(
        "pipe-through",
        PIPE_THROUGH_FAILURE_TS,
        "__pipeThroughFailure",
    )
    .await;

    assert_eq!(
        v["firstChunk"],
        json!("one"),
        "the first chunk flows through before the failure: {v}"
    );
    let kind = v["next"]["kind"].as_str().unwrap_or_default();
    assert_ne!(
        kind, "hung",
        "a failed pipeThrough must not leave the readable hanging: {v}"
    );
    assert_eq!(
        kind, "reject",
        "the readable side rejects with the pipe's failure: {v}"
    );
    assert!(
        v["next"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("transform exploded"),
        "the original failure text propagates: {v}"
    );
}
