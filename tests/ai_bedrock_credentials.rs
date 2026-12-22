//! P2A process-level credential-cache tests (R1-L2-006).
//!
//! The cache itself is exercised by unit tests inside
//! `src/ai/api/bedrock/credentials.rs` (fake clock, injectable resolver,
//! single-flight and expiry refresh). These integration tests pin the public
//! entry point: `resolve_credentials` must be stable across repeated calls
//! for one effective environment, must not leak an entry into a request with
//! different AWS inputs, and must not cache failures.

use std::collections::BTreeMap;

use pir::ai::api::bedrock::credentials::{
    resolve_credentials, AwsCredentials, AwsProfileFiles, ResolvedBedrockAuth,
};
use pir::ai::types::ProviderEnv;

#[test]
fn bedrock_credential_debug_redacts_secrets() {
    let auth = ResolvedBedrockAuth {
        credentials: AwsCredentials {
            access_key_id: "AKIAEXAMPLE".into(),
            secret_access_key: "super-secret".into(),
            session_token: Some("session-secret".into()),
            source: "environment".into(),
        },
        region: Some("us-east-1".into()),
    };
    let debug = format!("{auth:?}");
    assert!(!debug.contains("super-secret") && !debug.contains("session-secret"));
    assert!(debug.contains("AKIAEXAMPLE") && debug.contains("us-east-1"));

    let files = AwsProfileFiles {
        credentials: BTreeMap::from([(
            "default".into(),
            BTreeMap::from([("aws_secret_access_key".into(), "sekrit-value".into())]),
        )]),
        config: BTreeMap::new(),
    };
    let debug = format!("{files:?}");
    assert!(!debug.contains("sekrit-value"));
}

/// A request-level environment overlay that shadows every source-selecting
/// process variable, so the test is independent of the developer machine's
/// AWS configuration.
fn static_env(access_key_id: &str, secret_access_key: &str) -> ProviderEnv {
    let mut env = ProviderEnv::new();
    for name in [
        "AWS_PROFILE",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_ROLE_ARN",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    ] {
        env.insert(name.to_string(), String::new());
    }
    env.insert("AWS_ACCESS_KEY_ID".to_string(), access_key_id.to_string());
    env.insert(
        "AWS_SECRET_ACCESS_KEY".to_string(),
        secret_access_key.to_string(),
    );
    env
}

#[tokio::test]
async fn repeated_resolution_of_the_same_environment_is_stable() {
    let env = static_env("AKID-P2A-A", "secret-p2a-a");
    let first = resolve_credentials(Some(&env))
        .await
        .expect("static env resolves");
    let second = resolve_credentials(Some(&env))
        .await
        .expect("cached static env resolves");
    assert_eq!(first, second, "the cache must return the same credentials");
    assert_eq!(first.credentials.access_key_id, "AKID-P2A-A");
    assert_eq!(first.credentials.source, "environment");
}

#[tokio::test]
async fn a_different_effective_environment_does_not_reuse_the_entry() {
    let env_a = static_env("AKID-P2A-A", "secret-p2a-a");
    let env_b = static_env("AKID-P2A-B", "secret-p2a-b");
    let a = resolve_credentials(Some(&env_a))
        .await
        .expect("environment A resolves");
    let b = resolve_credentials(Some(&env_b))
        .await
        .expect("environment B resolves");
    assert_eq!(a.credentials.access_key_id, "AKID-P2A-A");
    assert_eq!(
        b.credentials.access_key_id, "AKID-P2A-B",
        "the cache key must include the effective AWS env"
    );
}

#[tokio::test]
async fn incomplete_static_env_failures_are_not_cached() {
    let mut env = static_env("AKID-P2A-INCOMPLETE", "");
    env.remove("AWS_SECRET_ACCESS_KEY");
    for _ in 0..2 {
        let error = resolve_credentials(Some(&env))
            .await
            .expect_err("an incomplete static env must fail closed");
        assert!(
            error.to_string().contains("must both be set"),
            "unexpected error: {error}"
        );
    }
}

/// `AWS_ACCESS_KEY_ID` is a SigV4 credential ID, not a Bedrock API key.
///
/// It used to sit in the generic `env_api_keys::BEDROCK` list, so
/// `ApiKeyAuth::resolve` handed it to the adapter as `options.api_key`; the
/// adapter then sent `Authorization: Bearer <access-key-id>` and the real
/// credential chain (which also needs `AWS_SECRET_ACCESS_KEY`) never ran.
/// Listing it here pins the boundary: only the bearer token is a generic
/// api-key env var, while the static AWS pair stays visible to the docs and to
/// `resolve_credentials`.
#[test]
fn aws_static_credentials_are_not_generic_bedrock_api_keys() {
    use pir::ai::auth::env_api_keys;

    let keys = env_api_keys::for_provider("amazon-bedrock");
    assert!(
        keys.contains(&"AWS_BEARER_TOKEN_BEDROCK"),
        "the bearer token is the generic Bedrock credential: {keys:?}"
    );
    assert!(
        !keys.contains(&"AWS_ACCESS_KEY_ID"),
        "AWS_ACCESS_KEY_ID must not resolve as a bearer api key: {keys:?}"
    );
    // A generic ApiKeyAuth built from the table therefore never reports the
    // static credential as an api key.
    let auth = pir::ai::auth::ApiKeyAuth::new(
        "Amazon Bedrock",
        keys.iter().map(|k| (*k).to_string()).collect(),
    );
    let env = |name: &str| -> Option<String> {
        match name {
            "AWS_ACCESS_KEY_ID" => Some("AKID-ONLY".to_string()),
            _ => None,
        }
    };
    struct MapEnv<F>(F);
    impl<F: Fn(&str) -> Option<String> + Send + Sync> pir::ai::auth::AuthContext for MapEnv<F> {
        fn env(&self, name: &str) -> pir::ai::types::AiResult<Option<String>> {
            Ok((self.0)(name))
        }
        fn file_exists(&self, _path: &str) -> pir::ai::types::AiResult<bool> {
            Ok(false)
        }
    }
    let resolved = auth
        .resolve(&MapEnv(env), None)
        .expect("resolve must not fail");
    assert!(
        resolved.is_none(),
        "an access key id alone must not resolve as Bedrock api-key auth: {resolved:?}"
    );
}
