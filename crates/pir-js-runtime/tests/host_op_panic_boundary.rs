//! [P2] A panicking host op must come back as an error envelope, not as an
//! unwind through the rquickjs `extern "C"` trampoline (which aborts the host).
//!
//! The op tables are reached from JS through `NodeRuntime::invoke`; that funnel
//! wraps every op in [`pir_js_runtime::pir_node::catch_host_op`]. The C-ABI
//! entries (`__pirNode.invoke`, the legacy string wire) wrap the same call a
//! second time so a panic anywhere in the value bridge also stays inside Rust.

use pir_js_runtime::pir_node::{catch_host_op, panic_text};

#[test]
fn panicking_host_op_becomes_an_eio_envelope() {
    let error = catch_host_op("fs", "writeFile", || panic!("boom in an op"))
        .expect_err("a panicking op must not unwind past the boundary");
    assert_eq!(error.code, "EIO");
    assert!(
        error
            .message
            .contains("fs.writeFile panicked: boom in an op"),
        "{}",
        error.message
    );
    let envelope = error.to_json_value();
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["code"], "EIO");
}

#[test]
fn successful_host_op_passes_through() {
    let value = catch_host_op("fs", "writeFile", || Ok(serde_json::json!(true)))
        .expect("a healthy op keeps its value");
    assert_eq!(value, serde_json::json!(true));
}

#[test]
fn string_panic_payloads_keep_their_text() {
    let error = catch_host_op("child", "spawnStart", || {
        panic!("{}", "owned message".to_owned())
    })
    .expect_err("panic payload");
    assert!(error.message.contains("owned message"), "{}", error.message);
    // The helper also classifies a payload that is neither `&str` nor `String`.
    assert_eq!(panic_text(&42u8), "non-string panic payload");
}
