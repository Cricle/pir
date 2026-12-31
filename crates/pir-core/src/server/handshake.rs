//! Client preface authentication and the v8 hello handshake.

use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::protocol::{
    decode_value, CborOptions, FrameDecoder, FrameOptions, ServerEnvelope, ServerHelloError,
    ServerHelloV8, PROTOCOL_VERSION,
};

use super::connection::{send_envelope, ConnectionCtx};
use super::ServerError;

const HELLO_TYPE: &str = "hello";
const HELLO_ERROR_TYPE: &str = "hello_error";
const AUTH_PREFIX: &[u8] = b"PIR-AUTH ";
const AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Pre-decode greeting peek: the `version` of a `hello` frame in `chunk` when
/// it is OUTSIDE the supported range, `None` for anything else.
///
/// [`ClientMessageDecoder`](crate::protocol::ClientMessageDecoder) applies the
/// full client schema to every frame, and that schema requires
/// `hello.version == PROTOCOL_VERSION` (the same rule [`handle_hello`] uses).
/// A foreign version would therefore fail at decode, before the handshake
/// could answer with the `hello_error{code:"version"}` frame the protocol
/// defines for version skew. This peek only frames the bytes and decodes the
/// envelope fields `type`/`version`, so the connection loop can hand a foreign
/// hello to [`handle_hello`] — which sends the exact pre-existing reply and
/// closes — while every other frame (valid hello, request, incomplete,
/// malformed) falls through to the normal decoder unchanged.
///
/// Best-effort by design: framing/CBOR errors and incomplete frames return
/// `None`; the decoder reports them exactly as before.
pub(super) fn peek_foreign_hello_version(
    frames: &mut FrameDecoder,
    chunk: &[u8],
    options: FrameOptions,
) -> Option<i64> {
    let complete = frames.push(chunk).ok()?;
    let cbor_options = CborOptions {
        max_byte_length: options.max_frame_length,
        ..CborOptions::default()
    };
    // Pre-greeting the greeting is the first frame; anything else is the
    // handshake's "hello is required" case, not a version-skew reply.
    let frame = complete.first()?;
    let value = decode_value(frame, cbor_options).ok()?;
    if value.get("type").and_then(Value::as_str) != Some(HELLO_TYPE) {
        return None;
    }
    let version = value.get("version").and_then(Value::as_i64)?;
    (version != PROTOCOL_VERSION).then_some(version)
}

/// Process one message received before the protocol greeting completes.
///
/// Returns `Ok(true)` once the connection is greeted and the message loop can
/// continue, and `Ok(false)` when the handshake failed and the connection must
/// be closed without further protocol responses.
pub(super) async fn handle_hello(
    ctx: &ConnectionCtx<'_>,
    value: &Value,
) -> Result<bool, ServerError> {
    let message_type = value.get("type").and_then(Value::as_str);
    match message_type {
        Some(HELLO_TYPE) => {
            let version = value.get("version").and_then(Value::as_i64);
            if version != Some(PROTOCOL_VERSION) {
                send_envelope(
                    ctx.frame_tx,
                    &ServerEnvelope::HelloError(ServerHelloError {
                        type_: HELLO_ERROR_TYPE.to_owned(),
                        error: protocol_error("version", "unsupported protocol version", None),
                    }),
                    ctx.options,
                )?;
                return Ok(false);
            }
            send_envelope(
                ctx.frame_tx,
                &ServerEnvelope::Hello(ServerHelloV8 {
                    type_: HELLO_TYPE.to_owned(),
                    version: PROTOCOL_VERSION,
                    server_id: ctx.state.server_id().to_owned(),
                }),
                ctx.options,
            )?;
            Ok(true)
        }
        _ => {
            send_envelope(
                ctx.frame_tx,
                &ServerEnvelope::HelloError(ServerHelloError {
                    type_: HELLO_ERROR_TYPE.to_owned(),
                    error: protocol_error(
                        "invalid_request",
                        "hello is required before requests",
                        None,
                    ),
                }),
                ctx.options,
            )?;
            Ok(false)
        }
    }
}

pub(super) async fn authenticate<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    token: &str,
) -> Result<(), ServerError> {
    let mut expected = Vec::with_capacity(AUTH_PREFIX.len() + token.len() + 1);
    expected.extend_from_slice(AUTH_PREFIX);
    expected.extend_from_slice(token.as_bytes());
    expected.push(b'\n');
    let result = tokio::time::timeout(AUTH_TIMEOUT, async {
        let mut received = Vec::with_capacity(expected.len());
        while received.len() < expected.len() {
            let mut byte = [0_u8; 1];
            if reader.read_exact(&mut byte).await.is_err() {
                return None;
            }
            received.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        Some(received)
    })
    .await;
    match result {
        Ok(Some(received)) if constant_time_eq(&expected, &received) => Ok(()),
        _ => Err(ServerError::Authentication),
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    // No early return on a length mismatch: fold over the longer input and
    // seed the accumulator with a non-zero length difference, so the loop
    // count does not depend on where the first differing byte is.
    let mut difference = u8::from(left.len() != right.len());
    for index in 0..left.len().max(right.len()) {
        difference |=
            left.get(index).copied().unwrap_or(0) ^ right.get(index).copied().unwrap_or(0);
    }
    difference == 0
}

fn protocol_error(
    code: &str,
    message: &str,
    details: Option<Value>,
) -> crate::protocol::schemas::ProtocolError {
    crate::protocol::schemas::ProtocolError {
        code: code.to_owned(),
        message: message.to_owned(),
        details,
    }
}
