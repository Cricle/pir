use pir_phone_server::protocol::SessionDescriptor;
use pir_phone_server::store::Store;

#[test]
fn tenant_isolation_and_session_pagination() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-store-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let alice = store.create_user("alice", None)?;
    let bob = store.create_user("bob", None)?;
    let alice_device = store.create_device(&alice.id, "alice-device", None)?;
    let bob_device = store.create_device(&bob.id, "bob-device", None)?;

    for index in 0..3 {
        store.upsert_session(
            &alice.id,
            &alice_device.id,
            &SessionDescriptor {
                id: format!("session-{index}"),
                session_id: None,
                has_pending_ui_request: None,
                pending_ui_request: None,
                last_activity_at: None,
                label: Some(format!("Alice session {index}")),
                kind: Some("parent".into()),
                cwd: Some("/alice".into()),
                model: None,
                thinking_level: None,
                is_streaming: None,
                is_compacting: None,
                message_count: Some(index),
                last_error: None,
            },
            true,
        )?;
    }
    store.upsert_session(
        &bob.id,
        &bob_device.id,
        &SessionDescriptor {
            id: "session-0".into(),
            session_id: None,
            has_pending_ui_request: None,
            pending_ui_request: None,
            last_activity_at: None,
            label: Some("Bob session".into()),
            kind: Some("parent".into()),
            cwd: Some("/bob".into()),
            model: None,
            thinking_level: None,
            is_streaming: None,
            is_compacting: None,
            message_count: None,
            last_error: None,
        },
        false,
    )?;

    let alice_sessions = store.list_sessions(&alice.id, 0, 50, None, None)?;
    assert_eq!(alice_sessions.len(), 3);
    let bob_sessions = store.list_sessions(&bob.id, 0, 50, None, None)?;
    assert_eq!(bob_sessions.len(), 1);
    assert_eq!(bob_sessions[0].label.as_deref(), Some("Bob session"));

    let alice_session_id = &alice_sessions[0].id;
    assert!(store.get_session(&bob.id, alice_session_id)?.is_none());
    assert!(store.get_session(&alice.id, alice_session_id)?.is_some());

    // Pagination is deterministic and honors the requested limit.
    let first_page = store.list_sessions(&alice.id, 0, 2, None, None)?;
    assert_eq!(first_page.len(), 2);
    let second_page = store.list_sessions(&alice.id, 2, 2, None, None)?;
    assert_eq!(second_page.len(), 1);

    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// `user list` reads every account back in deterministic `(created_at, id)`
/// order with its display name, so the CLI can print them without reaching
/// for a per-user API. Two users created in the same millisecond fall back to
/// the id tie-break instead of insertion order.
#[test]
fn list_users_returns_all_users_sorted() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("pir-phone-users-{}", uuid::Uuid::new_v4()));
    let store = Store::open(&dir)?;
    let first = store.create_user("alice", Some("Alice A"))?;
    let second = store.create_user("bob", None)?;
    let users = store.list_users()?;
    assert_eq!(users.len(), 2, "both users must be listed");
    let mut expected = [first.clone(), second.clone()];
    expected.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    assert_eq!(
        users
            .iter()
            .map(|user| user.id.as_str())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|user| user.id.as_str())
            .collect::<Vec<_>>()
    );
    let alice = users
        .iter()
        .find(|user| user.id == first.id)
        .expect("alice is listed");
    assert_eq!(alice.username, "alice");
    assert_eq!(alice.display_name.as_deref(), Some("Alice A"));
    let bob = users
        .iter()
        .find(|user| user.id == second.id)
        .expect("bob is listed");
    assert_eq!(bob.username, "bob");
    assert_eq!(bob.display_name, None);
    assert!(users.iter().all(|user| user.disabled_at.is_none()));
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
