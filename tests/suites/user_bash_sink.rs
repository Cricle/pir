//! Sink lifecycle coverage moved out of `src/extensions/user_bash.rs`; the
//! source-hygiene gate forbids inline tests in `src/`.

use std::sync::{Arc, Mutex};

use pir::extensions::user_bash::{
    claim_sink, deliver_chunk, mint_token, register_sink_for_test, ClaimError,
};

fn sink(seen: &Arc<Mutex<Vec<String>>>) -> Arc<dyn Fn(&str) + Send + Sync> {
    let seen = Arc::clone(seen);
    Arc::new(move |data: &str| {
        seen.lock().unwrap().push(data.to_owned());
    })
}

#[test]
fn chunk_delivery_reaches_the_claimed_sink() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let (token, registration) = register_sink_for_test(sink(&seen));
    deliver_chunk(&token, "hello");
    deliver_chunk("missing", "ignored");
    assert_eq!(*seen.lock().unwrap(), vec!["hello".to_owned()]);
    drop(registration);
    deliver_chunk(&token, "ignored");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn only_a_minted_token_can_be_claimed() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    assert!(
        matches!(
            claim_sink("bash-op-forged", sink(&seen)),
            Err(ClaimError::Unminted)
        ),
        "a script-minted token must never reach a host sink"
    );
    // The real mint/claim pair works exactly once.
    let token = mint_token();
    let registration = claim_sink(&token, sink(&seen)).expect("minted token claims");
    deliver_chunk(&token, "hello");
    drop(registration);
    assert_eq!(*seen.lock().unwrap(), vec!["hello".to_owned()]);
}

#[test]
fn a_second_claim_of_a_live_token_fails_without_overwriting() {
    let first = Arc::new(Mutex::new(Vec::<String>::new()));
    let second = Arc::new(Mutex::new(Vec::<String>::new()));
    let token = mint_token();
    let _registration = claim_sink(&token, sink(&first)).expect("first claim");
    assert!(
        matches!(claim_sink(&token, sink(&second)), Err(ClaimError::InUse)),
        "a second exec must not replace the running sink"
    );
    deliver_chunk(&token, "only-first");
    assert_eq!(*first.lock().unwrap(), vec!["only-first".to_owned()]);
    assert!(
        second.lock().unwrap().is_empty(),
        "the rejected claim must not receive chunks"
    );
}

#[test]
fn dropping_an_old_guard_leaves_the_live_sink_registered() {
    // A guard removes its sink only while the registration id still matches.
    // The strict claim rule makes a same-token re-claim unreachable today
    // (mint → claim is one-shot), so this pins the guard's conditional
    // removal by dropping a different token's guard while the live sink runs.
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let token = mint_token();
    let registration = claim_sink(&token, sink(&seen)).expect("claim");
    let other = mint_token();
    let other_registration = claim_sink(&other, Arc::new(|_| {})).expect("second claim");
    drop(other_registration);
    deliver_chunk(&token, "still-live");
    assert_eq!(*seen.lock().unwrap(), vec!["still-live".to_owned()]);
    drop(registration);
    deliver_chunk(&token, "dropped");
    assert_eq!(seen.lock().unwrap().len(), 1);
}
