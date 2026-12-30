//! Client-to-server message types (v8 envelope).

use serde::Serialize;

use super::error::SchemaError;
use super::rpc::{RpcTarget, ServiceCall};
use super::validate::check_protocol_version;
use super::PROTOCOL_VERSION;

// ---------------------------------------------------------------------------
// Client / Server messages
// ---------------------------------------------------------------------------

/// `hello` is shared by the legacy v1 catalog and the v8 envelope.
///
/// The wire shape is unchanged (`{type:"hello", version}`), but the version has
/// one supported value ([`PROTOCOL_VERSION`]). Build the frame with
/// [`current`](Self::current) or the validating [`new`](Self::new) so the
/// encoder cannot emit a hello the receiver refuses: the parser
/// (`parse_client_message`) applies the same rule on receipt.
#[derive(Debug, Clone, Serialize)]
pub struct ClientHello {
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(rename = "version")]
    pub version: i64,
}

impl ClientHello {
    /// The hello for this build: `{type:"hello", version: PROTOCOL_VERSION}`.
    pub fn current() -> Self {
        Self {
            type_: "hello".to_owned(),
            version: PROTOCOL_VERSION,
        }
    }

    /// Build a hello for an explicit `version`, applying the SAME rule the
    /// receiving side applies (`schemas::validate::check_protocol_version`):
    /// only [`PROTOCOL_VERSION`] is supported, so any other value is rejected
    /// here instead of on the wire.
    pub fn new(version: i64) -> Result<Self, SchemaError> {
        Ok(Self {
            type_: "hello".to_owned(),
            version: check_protocol_version(version, ".version")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Protocol v8: typed envelopes for encoding
// ---------------------------------------------------------------------------

/// v8 client request envelope: `{type:"request", id, target, call}`.
#[derive(Debug, Clone, Serialize)]
pub struct RpcRequest {
    #[serde(rename = "type")]
    pub type_: String,
    pub id: String,
    pub target: RpcTarget,
    pub call: ServiceCall,
}

/// v8 client cancel envelope: `{type:"cancel", id, target}`.
#[derive(Debug, Clone, Serialize)]
pub struct RpcCancel {
    #[serde(rename = "type")]
    pub type_: String,
    pub id: String,
    pub target: RpcTarget,
}

/// v8 client message envelope (hello is shared with the legacy catalog).
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ClientEnvelope {
    Hello(ClientHello),
    Request(RpcRequest),
    Cancel(RpcCancel),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire shape did not change: same keys, same casing, same value.
    #[test]
    fn hello_builder_keeps_the_wire_format() {
        let value = serde_json::to_value(ClientHello::current()).expect("serialize");
        assert_eq!(
            value,
            serde_json::json!({ "type": "hello", "version": PROTOCOL_VERSION })
        );
        let explicit = ClientHello::new(PROTOCOL_VERSION).expect("supported version");
        assert_eq!(
            serde_json::to_value(explicit).expect("serialize"),
            value
        );
    }

    /// Supported version passes through the builder.
    #[test]
    fn hello_builder_accepts_the_supported_version() {
        let hello = ClientHello::current();
        assert_eq!(hello.type_, "hello");
        assert_eq!(hello.version, PROTOCOL_VERSION);

        let hello = ClientHello::new(PROTOCOL_VERSION).expect("supported version accepted");
        assert_eq!(hello.type_, "hello");
        assert_eq!(hello.version, PROTOCOL_VERSION);
    }

    /// P2 regression: a foreign version used to be encodable client-side
    /// (only the server rejected it). The builder now applies the same rule.
    #[test]
    fn hello_builder_rejects_unsupported_versions_client_side() {
        for version in [
            -1,
            0,
            1,
            PROTOCOL_VERSION - 1,
            PROTOCOL_VERSION + 1,
            9,
            99,
            i64::MAX,
        ] {
            if version == PROTOCOL_VERSION {
                continue;
            }
            let error = ClientHello::new(version)
                .expect_err("a version outside the supported range must be rejected");
            assert!(
                error
                    .to_string()
                    .contains(&format!("expected {PROTOCOL_VERSION}, got {version}")),
                "unexpected error for version {version}: {error}"
            );
        }
    }
}
