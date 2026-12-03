use std::sync::Arc;

use pir_phone_server::outbound::{outbound_channel, OutboundError};

#[tokio::test]
async fn outbound_bytes_are_reserved_and_released() {
    let (sender, mut receiver) = outbound_channel(8, 100);
    sender
        .try_send(Arc::from("a".repeat(60)))
        .expect("first frame fits");
    assert_eq!(sender.queued_bytes(), 60);
    assert!(matches!(
        sender.try_send(Arc::from("b".repeat(60))),
        Err(OutboundError::OverBudget)
    ));
    assert_eq!(sender.queued_bytes(), 60);
    let line = receiver.recv().await.expect("queued frame");
    assert_eq!(line.len(), 60);
    assert_eq!(sender.queued_bytes(), 0);
    sender
        .try_send(Arc::from("c".repeat(60)))
        .expect("released budget is reusable");
}

#[test]
fn oversized_outbound_frame_is_rejected_without_leak() {
    let (sender, _receiver) = outbound_channel(4, 32);
    assert!(matches!(
        sender.try_send(Arc::from("x".repeat(64))),
        Err(OutboundError::OverBudget)
    ));
    assert_eq!(sender.queued_bytes(), 0);
}

#[tokio::test]
async fn cancelled_send_releases_reserved_bytes() {
    let (sender, mut receiver) = outbound_channel(1, 100);
    sender.try_send(Arc::from("first")).expect("first frame");
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(10),
        sender.send(Arc::from("second")),
    )
    .await;
    assert!(
        result.is_err(),
        "second send must wait for the full channel"
    );
    assert_eq!(sender.queued_bytes(), 5);
    receiver.recv().await.expect("first frame");
    assert_eq!(sender.queued_bytes(), 0);
    sender
        .try_send(Arc::from("third"))
        .expect("cancelled send must not poison the budget");
}
#[tokio::test]
async fn dropping_receiver_releases_queued_bytes() {
    let (sender, receiver) = outbound_channel(4, 100);
    sender.try_send(Arc::from("queued")).expect("queued frame");
    assert_eq!(sender.queued_bytes(), 6);
    drop(receiver);
    assert_eq!(sender.queued_bytes(), 0);
    assert!(matches!(
        sender.try_send(Arc::from("after-drop")),
        Err(OutboundError::Closed)
    ));
}
#[tokio::test]
async fn outbound_line_capacity_still_applies() {
    let (sender, mut receiver) = outbound_channel(2, 1024);
    sender.try_send(Arc::from("a")).expect("first");
    sender.try_send(Arc::from("b")).expect("second");
    assert!(matches!(
        sender.try_send(Arc::from("c")),
        Err(OutboundError::Full)
    ));
    assert_eq!(sender.queued_bytes(), 2);
    receiver.recv().await.expect("first frame");
    receiver.recv().await.expect("second frame");
    assert_eq!(sender.queued_bytes(), 0);
}
