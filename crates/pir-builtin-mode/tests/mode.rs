// Integration tests (kept out of src/).
//
// The mode identity is an open label now, so there is no `ALL` list and no
// discriminant to round-trip. What matters instead is that a label survives a
// round trip, that an unknown label degrades to the baseline rather than
// wedging a session, and that the phase vocabulary stays closed.

use pir_builtin_mode::*;

#[test]
fn labels_round_trip() {
    for label in [NORMAL_LABEL, "foreman", "plan", "audit"] {
        assert_eq!(ModeId::from_label(label).label(), label);
    }
    for phase in [
        Phase::Idle,
        Phase::Planning,
        Phase::Delegating,
        Phase::Review,
        Phase::Rework,
        Phase::Verified,
        Phase::Unverified,
    ] {
        assert_eq!(Phase::from_label(phase.label()), Some(phase));
    }
}

#[test]
fn a_plugin_defined_label_is_an_identity_not_a_variant() {
    // The whole point of the open label: nothing in this crate enumerates the
    // modes, so a plugin can name one that did not exist when it was compiled.
    let audit = ModeId::new("audit");
    assert_eq!(audit.label(), "audit");
    assert_eq!(audit, ModeId::from_label("audit"));
    assert_ne!(audit, ModeId::normal());
    assert!(!audit.is_normal());
}

#[test]
fn parsing_preserves_a_label_and_only_empty_degrades() {
    // The domain crate cannot know which labels are registered, so it never
    // guesses: a non-empty label is an identity, an empty one is the baseline.
    assert_eq!(ModeId::from_label("nope").label(), "nope");
    assert_eq!(ModeId::from_label(""), ModeId::normal());
    assert_eq!(ModeId::from_label("   "), ModeId::normal());
    assert!(ModeId::normal().is_normal());
    assert_eq!(ModeId::default(), ModeId::normal());
}

#[test]
fn mode_labels_serialize_as_plain_strings() {
    // The journal and sidecars persist the label, so the wire form has to be a
    // string and not a struct.
    let json = serde_json::to_string(&ModeId::new("plan")).expect("serialize");
    assert_eq!(json, "\"plan\"");
    let parsed: ModeId = serde_json::from_str("\"plan\"").expect("deserialize");
    assert_eq!(parsed.label(), "plan");
}

#[test]
fn u8_round_trip() {
    assert_eq!(Phase::from_u8(0), Phase::Idle);
    assert_eq!(Phase::from_u8(5), Phase::Verified);
    assert_eq!(Phase::from_u8(6), Phase::Unverified);
    assert_eq!(Phase::from_u8(9), Phase::Idle);
}

#[test]
fn rejects_unknown_phase_labels() {
    assert_eq!(Phase::from_label("idle"), None);
    assert_eq!(Phase::from_label("FOREMAN"), None);
}
