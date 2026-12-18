//! Coverage for the JSON-line RPC client library
//! (`pir::client::rpc`, upstream `modes/rpc/rpc-client.ts`).
//!
//! Two transports are exercised:
//! - in-process (`RpcClient::with_streams` over a duplex with a real
//!   `RpcServer`): command/response correlation, typed helpers, listener +
//!   broadcast events, server-error mapping, close semantics;
//! - the real `pir rpc` binary (`RpcClient::spawn`): hello/create, a prompt
//!   run streamed to `agent_settled` (`prompt_and_wait`), the full
//!   `get_messages` view, and process reaping on `close`.
//!
//! The spawned test points the model catalog at the shared instant-401
//! sandbox endpoint (`common::sandbox_endpoint`), so the run settles fast and
//! deterministically.

pub mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use pir::agent::tool_execution::ToolRegistry;
use pir::agent_session::{AgentSession, AgentSessionConfig};
use pir::ai::types::*;
use pir::client::{RpcClient, RpcClientError, RpcClientOptions};
use pir::coding_agent::rpc::{RpcServer, SessionFactory};
use pir::session_manager::SessionManager;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pir-client-rpc-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fake_model() -> Model {
    Model {
        id: "fake-model".into(),
        name: "Fake model".into(),
        api: "fake-api".into(),
        provider: "fake".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        thinking_level_map: None,
        input: vec!["text".into()],
        cost: ModelCost {
            rates: ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: Vec::new(),
        },
        context_window: 4096,
        max_tokens: 256,
        sampling_params: None,
        headers: None,
        thinking_token_budget_field: None,
        input_limits: None,
        prompt_cache: None,
        sampling_params_by_thinking_level: None,
        model_type: None,
        compat: None,
    }
}

/// Session factory with no provider traffic needed: `create`/`get_state`/
/// `get_commands`/queue commands never call the model.
fn idle_factory() -> SessionFactory {
    Arc::new(|session: Option<SessionManager>| {
        Ok(Arc::new(AgentSession::new(AgentSessionConfig {
            performance: Default::default(),
            provider_registry: Arc::new(pir::ai::provider::ProviderRegistry::default()),
            model: fake_model(),
            api_key: None,
            thinking: ThinkingLevel::Off,
            tools: ToolRegistry::new(),
            session,
            compaction: None,
            max_turns: 2,
            system_prompt: None,
            cwd: None,
            event_stream: None,
            extensions: None,
            tool_selection: None,
            phone_child: None,
        })))
    })
}

// ---------------------------------------------------------------------------
// In-process transport
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jsonl_client_round_trips_commands_events_and_close() {
    let temp = TempDir::new("in-process");
    let server = RpcServer::new(temp.0.clone(), idle_factory());
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_end);
    let server_task = tokio::spawn(async move {
        let _ = server.serve(server_read, server_write).await;
    });
    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);

    // hello / create / get_state through the typed helpers.
    let hello = client.hello().await.expect("hello");
    assert_eq!(hello["protocol"], json!("pir-rpc-jsonl"), "{hello}");
    let created = client.create(None).await.expect("create");
    assert!(created["id"].is_string(), "{created}");
    let state = client.get_state().await.expect("get_state");
    assert!(state["sessionId"].is_string(), "{state}");
    let commands = client.get_commands().await.expect("get_commands");
    assert!(commands["commands"].is_array(), "{commands}");

    // A server-side rejection maps to RpcClientError::Server (upstream
    // getData throwing the response's error).
    let error = client
        .get_messages_view("definitely-not-a-view")
        .await
        .expect_err("invalid view is a command error");
    match error {
        RpcClientError::Server { command, message } => {
            assert_eq!(command, "get_messages", "{message}");
            assert!(message.contains("view"), "{message}");
        }
        other => panic!("expected a server error, got {other:?}"),
    }

    // Listener events (sync callbacks on the reader task) + the broadcast
    // stream both see the queue_update emitted by `steer`.
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener_seen = Arc::clone(&seen);
    let _subscription = client.on_event(move |value| {
        listener_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(value["type"].as_str().unwrap_or_default().to_owned());
    });
    let mut events = client.events();
    let disposition = client.steer("queued text").await.expect("steer");
    // `"queued"` unconditionally: upstream's `_queueUserInput` returns it on
    // every path that reaches the steer queue, and PIR-BIN-136 aligned pir
    // with that (an idle session used to answer `"handled"`).
    assert_eq!(disposition, "queued");
    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value = events.recv().await.expect("event");
            if value["type"] == "queue_update" {
                break value;
            }
        }
    })
    .await
    .expect("queue_update must reach the broadcast receiver");
    assert_eq!(event["type"], json!("queue_update"));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|kind| kind == "queue_update")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queue_update must reach the on_event listener");

    // wait_for_event uses its own subscription and matches on the predicate.
    // The wait future is polled first (tokio::join!), so it subscribes before
    // the steer can emit its queue_update — the same "subscribe before the
    // triggering command" ordering upstream `waitForIdle` requires.
    let waited = client.wait_for_event(
        |value| value["type"] == "queue_update",
        Duration::from_secs(5),
    );
    let steered = client.steer("second queued text");
    let (matched, disposition) = tokio::join!(waited, steered);
    // `"queued"` unconditionally (see the first steer above).
    assert_eq!(disposition.expect("steer 2"), "queued");
    let matched = matched.expect("wait_for_event");
    assert_eq!(matched["type"], json!("queue_update"));

    // abort answers bare success.
    client.abort().await.expect("abort");

    // close ends the transport; further sends fail with Closed.
    client.close().await.expect("close");
    assert!(client.is_closed());
    match client.send(json!({ "type": "hello" })).await {
        Err(RpcClientError::Closed) => {}
        other => panic!("send after close must be Closed, got {other:?}"),
    }
    // H1: an event receiver subscribed before close must observe `Closed`
    // instead of hanging on a wake channel nobody signals.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(_) => continue,
                Err(error) => break error,
            }
        }
    })
    .await
    .expect("events.recv() must resolve after close");
    assert!(
        matches!(closed, pir::client::rpc::RpcEventRecvError::Closed),
        "expected Closed, got {closed:?}"
    );
    // close is idempotent.
    client.close().await.expect("second close");
    // Join the server as well: a spawned `serve` task that outlives the test
    // body is not awaited by libtest and can hold the process past nextest's
    // bound under load (see `jsonl_client_correlates_concurrent_requests`).
    server_task.await.expect("server task joins");
}

/// R1-L2-005: a subscriber that falls behind the 1024-entry ring must observe
/// an explicit `event_stream_lagged` marker (with the exact missing count)
/// before the oldest retained event — the old code silently swallowed
/// `broadcast::RecvError::Lagged` in its wait/collect helpers.
#[tokio::test]
async fn jsonl_client_reports_event_stream_lag_in_band() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    use pir::client::rpc::EVENT_CHANNEL_CAPACITY;

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let event_count = EVENT_CHANNEL_CAPACITY + 64;
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("hello json");
        let id = request["id"].as_str().expect("request id").to_owned();
        // Flood small events BEFORE the response, so the client dispatches
        // all of them while the test subscriber is not reading.
        for sequence in 0..event_count {
            let event = json!({ "type": "tick", "sequence": sequence });
            server_write
                .write_all(format!("{event}\n").as_bytes())
                .await
                .expect("write tick");
        }
        let response = json!({
            "type": "response",
            "id": id,
            "command": "hello",
            "success": true,
            "data": { "protocol": "pir-rpc-jsonl" },
        });
        server_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write hello response");
        server_write.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    let mut events = client.events();
    client
        .hello()
        .await
        .expect("the hello response arrives after the flood");

    let marker = events.recv().await.expect("a lag marker, not a silent gap");
    assert_eq!(marker["type"], json!("event_stream_lagged"), "{marker}");
    assert_eq!(marker["reason"], json!("buffer_overflow"), "{marker}");
    let missing = marker["missing"]
        .as_u64()
        .unwrap_or_else(|| panic!("missing count: {marker}"));
    assert_eq!(
        missing as usize,
        event_count - EVENT_CHANNEL_CAPACITY,
        "the marker must report exactly the evicted count"
    );

    // The retained tail follows the marker, oldest first and gap-free.
    let first = events.recv().await.expect("oldest retained event");
    assert_eq!(first["type"], json!("tick"));
    assert_eq!(first["sequence"], json!(missing));

    let stats = client.event_buffer_stats();
    assert_eq!(stats.dropped_events, missing);
    assert_eq!(stats.reported_missing, missing);
    assert_eq!(stats.lag_notices, 1);
    assert!(stats.buffered_events <= EVENT_CHANNEL_CAPACITY);

    client.close().await.expect("close");
    server.abort();
}

/// R2-1-N01: the fan-out must be bounded by bytes, not just 1024 entries.
/// 1024 large events (64 KiB each, 64 MiB total) stay under the old count cap
/// but must be trimmed to [`EVENT_CHANNEL_BYTE_CAPACITY`], and the subscriber
/// must observe the gap marker.
#[tokio::test]
async fn jsonl_client_bounds_broadcast_bytes_and_reports_the_gap() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    use pir::client::rpc::{EVENT_CHANNEL_BYTE_CAPACITY, EVENT_CHANNEL_CAPACITY};

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let payload = "x".repeat(64 * 1024);
    let server_payload = payload.clone();
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("hello json");
        let id = request["id"].as_str().expect("request id").to_owned();
        // 1024 x 64 KiB = 64 MiB: far under the 1024-entry count cap but four
        // times the byte cap. The old ring would retain every event.
        for sequence in 0..EVENT_CHANNEL_CAPACITY {
            let event = json!({
                "type": "snapshot",
                "sequence": sequence,
                "payload": server_payload.clone(),
            });
            server_write
                .write_all(format!("{event}\n").as_bytes())
                .await
                .expect("write snapshot");
        }
        let response = json!({
            "type": "response",
            "id": id,
            "command": "hello",
            "success": true,
            "data": { "protocol": "pir-rpc-jsonl" },
        });
        server_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write hello response");
        server_write.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    let mut events = client.events();
    client
        .hello()
        .await
        .expect("the hello response arrives after the flood");

    let stats = client.event_buffer_stats();
    assert!(
        stats.buffered_bytes <= EVENT_CHANNEL_BYTE_CAPACITY,
        "the event ring must honor the byte cap: {} > {}",
        stats.buffered_bytes,
        EVENT_CHANNEL_BYTE_CAPACITY
    );
    assert!(
        stats.buffered_bytes > EVENT_CHANNEL_BYTE_CAPACITY / 2,
        "the ring should use most of its byte budget, got {}",
        stats.buffered_bytes
    );
    assert!(
        stats.buffered_events < EVENT_CHANNEL_CAPACITY,
        "the byte cap must evict before the count cap: {stats:?}"
    );
    assert!(
        stats.dropped_events > 0,
        "byte overflow must drop oldest events: {stats:?}"
    );

    // P3-P2C-01: pin the eviction accounting. Every one of the 1024 events was
    // stored (the receiver existed before the flood), so eviction can only
    // remove a prefix and `buffered_bytes` must be exactly the compact JSON
    // size of the retained suffix; `dropped_events` must be the prefix length.
    let retained = stats.buffered_events;
    let expected_sizes: Vec<usize> = (EVENT_CHANNEL_CAPACITY - retained..EVENT_CHANNEL_CAPACITY)
        .map(|sequence| {
            serde_json::to_string(&json!({
                "type": "snapshot",
                "sequence": sequence,
                "payload": payload.clone(),
            }))
            .expect("test event serializes")
            .len()
        })
        .collect();
    let expected_retained_bytes: usize = expected_sizes.iter().sum();
    assert_eq!(
        stats.buffered_bytes, expected_retained_bytes,
        "buffered_bytes must be the exact compact JSON size of the retained suffix: {stats:?}"
    );
    assert_eq!(
        stats.dropped_events as usize,
        EVENT_CHANNEL_CAPACITY - retained,
        "every evicted event must be counted exactly once: {stats:?}"
    );

    let marker = events.recv().await.expect("a byte-overflow lag marker");
    assert_eq!(marker["type"], json!("event_stream_lagged"), "{marker}");
    let missing = marker["missing"]
        .as_u64()
        .unwrap_or_else(|| panic!("missing count: {marker}"));
    assert!(missing > 0, "{marker}");
    // `record_lag` runs when the marker is handed to the receiver above, not
    // when the flood is dispatched: re-read the stats after `recv()` instead
    // of asserting on the pre-recv snapshot.
    let stats = client.event_buffer_stats();
    assert_eq!(missing, stats.dropped_events, "{stats:?}");
    assert_eq!(stats.reported_missing, missing, "{stats:?}");
    assert_eq!(stats.lag_notices, 1, "{stats:?}");

    let first = events.recv().await.expect("oldest retained snapshot");
    assert_eq!(first["type"], json!("snapshot"));
    assert_eq!(first["sequence"], json!(missing));
    let mut received_bytes = serde_json::to_string(&first)
        .expect("received snapshot serializes")
        .len();
    for offset in 1..retained {
        let event = events.recv().await.expect("retained snapshot");
        assert_eq!(event["type"], json!("snapshot"));
        assert_eq!(event["sequence"], json!(missing + offset as u64));
        received_bytes += serde_json::to_string(&event)
            .expect("received snapshot serializes")
            .len();
    }
    assert_eq!(
        received_bytes, stats.buffered_bytes,
        "the drained payloads must account for exactly the retained byte budget"
    );
    let after_drain = client.event_buffer_stats();
    assert_eq!(after_drain.buffered_events, retained);
    assert_eq!(
        after_drain.buffered_bytes, stats.buffered_bytes,
        "reading retained events must not change the ring's byte accounting"
    );

    client.close().await.expect("close");
    server.abort();
}

/// R3-P2-1 regression: `EventHub::subscribe` must snapshot the cursor and
/// register the subscriber in one critical section. The old implementation
/// read `next_sequence`, released the lock, and only then incremented the
/// subscriber count, while `send` checked the count outside that lock. A
/// `send` could therefore see zero subscribers after the new receiver had
/// already snapshotted its cursor but before it registered, drop the event
/// without advancing the sequence, and leave the receiver's stream with a
/// silent gap and no `event_stream_lagged` marker.
///
/// The test publishes a numbered event stream continuously (a new subscriber
/// is created while sends are in flight) and checks, for every subscription,
/// that the received `sequence` values are contiguous from the first event,
/// with any gap accounted for exactly by a preceding lag marker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jsonl_client_concurrent_subscribe_never_silently_skips_events() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    enum Observed {
        Tick(u64),
        Lag(u64),
    }

    // Stop the detached churner threads even if an assertion below panics:
    // the handles are only joined on the success path.
    struct StopOnDrop(Arc<AtomicBool>);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let (client_end, server_end) = tokio::io::duplex(1024 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_guard = StopOnDrop(Arc::clone(&stop));
    // Global publisher sequence: assigned before each write, so a value read
    // at time T is an upper bound on every event written before T. Each
    // subscription snapshots it at creation time to anchor its stream to the
    // registration point instead of treating its first tick as "sequence 0".
    let published = Arc::new(AtomicU64::new(0));
    let server_stop = Arc::clone(&stop);
    let server_published = Arc::clone(&published);
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("hello json");
        let id = request["id"].as_str().expect("request id").to_owned();
        let response = json!({
            "type": "response",
            "id": id,
            "command": "hello",
            "success": true,
            "data": { "protocol": "pir-rpc-jsonl" },
        });
        server_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write hello response");
        server_write.flush().await.expect("flush");
        while !server_stop.load(Ordering::SeqCst) {
            // Publish in small batches so the reader task and the subscribing
            // threads interleave on the hub instead of one side finishing
            // before the other starts.
            for _ in 0..64 {
                let sequence = server_published.fetch_add(1, Ordering::SeqCst);
                let event = json!({ "type": "tick", "sequence": sequence });
                if server_write
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
            if server_write.flush().await.is_err() {
                return;
            }
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    client.hello().await.expect("hello");

    // Extra subscriber churn on real threads: subscribe/drop as fast as
    // possible so `send` keeps racing registration edges and the subscriber
    // count keeps flapping around zero. These receivers never read, so they
    // cannot observe anything; the observing workers below are the ones that
    // assert continuity.
    let mut churners = Vec::new();
    for _ in 0..2 {
        let client = client.clone();
        let stop = Arc::clone(&stop);
        churners.push(std::thread::spawn(move || {
            let mut spins = 0_u32;
            while !stop.load(Ordering::SeqCst) {
                drop(client.events());
                spins = spins.wrapping_add(1);
                if spins.is_multiple_of(256) {
                    std::thread::yield_now();
                }
            }
        }));
    }

    let subscriptions = Arc::new(AtomicUsize::new(0));
    let ticks_seen = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let client = client.clone();
        let published = Arc::clone(&published);
        let subscriptions = Arc::clone(&subscriptions);
        let ticks_seen = Arc::clone(&ticks_seen);
        workers.push(tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < deadline {
                // Subscribe while the producer is running: this is the window
                // under test. Keep the receiver short-lived so the subscriber
                // count flaps and senders keep hitting registration edges.
                //
                // `published_before` is recorded before the call and
                // `registered_at` inside the subscription critical section
                // (between the cursor snapshot and the subscriber count bump).
                // A publisher sequence >= `registered_at` is assigned after
                // that snapshot; its `send` either commits before registration
                // (never claimed by this receiver) or after it (must be
                // delivered), so the first delivered tick cannot be newer than
                // the snapshot unless a lag marker covered an eviction.
                let published_before = published.load(Ordering::SeqCst);
                let registration_snapshot = Arc::new(AtomicU64::new(u64::MAX));
                let snapshot_slot = Arc::clone(&registration_snapshot);
                let publisher = Arc::clone(&published);
                let mut receiver = client.events_with_registration_hook_for_test(move || {
                    snapshot_slot.store(publisher.load(Ordering::SeqCst), Ordering::SeqCst);
                });
                let registered_at = registration_snapshot.load(Ordering::SeqCst);
                assert_ne!(
                    registered_at,
                    u64::MAX,
                    "the registration hook must run inside events()"
                );
                subscriptions.fetch_add(1, Ordering::SeqCst);
                let read_deadline = tokio::time::Instant::now() + Duration::from_millis(5);
                let mut observed = Vec::new();
                while observed.len() < 12 && tokio::time::Instant::now() < read_deadline {
                    match tokio::time::timeout(Duration::from_millis(2), receiver.recv()).await {
                        Ok(Ok(value)) => {
                            if value["type"] == "event_stream_lagged" {
                                let missing = value["missing"].as_u64().unwrap_or_else(|| {
                                    panic!("lag marker without a missing count: {value}")
                                });
                                observed.push(Observed::Lag(missing));
                            } else {
                                assert_eq!(
                                    value["type"],
                                    json!("tick"),
                                    "unexpected event: {value}"
                                );
                                let sequence = value["sequence"].as_u64().unwrap_or_else(|| {
                                    panic!("tick without a numeric sequence: {value}")
                                });
                                observed.push(Observed::Tick(sequence));
                            }
                        }
                        Ok(Err(error)) => panic!("event stream closed during the test: {error:?}"),
                        Err(_) => break,
                    }
                }

                let mut expected_next: Option<u64> = None;
                let mut first_tick: Option<u64> = None;
                let mut lag_before_first_tick = false;
                let mut ticks = 0_usize;
                for observation in observed {
                    match observation {
                        Observed::Tick(sequence) => {
                            if first_tick.is_none() {
                                first_tick = Some(sequence);
                            }
                            if let Some(expected) = expected_next {
                                assert_eq!(
                                    sequence, expected,
                                    "receiver silently skipped publisher event(s): expected \
                                     sequence {expected}, got {sequence}; no lag marker was \
                                     reported"
                                );
                            }
                            expected_next = Some(sequence + 1);
                            ticks += 1;
                        }
                        Observed::Lag(missing) => {
                            // The next retained event must be exactly `missing`
                            // publisher events after the last one received.
                            if expected_next.is_some() {
                                expected_next = expected_next.map(|expected| expected + missing);
                            } else {
                                lag_before_first_tick = true;
                            }
                        }
                    }
                }
                if let Some(first) = first_tick {
                    // The first tick may legitimately be a pre-registration
                    // backlog event, but it cannot be *newer* than the
                    // registration snapshot (published_before={published_before}):
                    // every sequence >= `registered_at` was assigned after the
                    // snapshot inside `events()`, so the dispatcher's `send`
                    // either committed before registration (never claimed by
                    // this receiver) or after it (must be delivered), unless an
                    // explicit lag marker already covered an eviction gap.
                    assert!(
                        lag_before_first_tick || first <= registered_at,
                        "receiver started at publisher sequence {first}, past its registration \
                         snapshot {registered_at} (published_before={published_before}), without \
                         a lag marker"
                    );
                }
                ticks_seen.fetch_add(ticks, Ordering::SeqCst);
            }
        }));
    }
    for worker in workers {
        worker.await.expect("subscriber worker must not panic");
    }

    stop.store(true, Ordering::SeqCst);
    for churner in churners {
        churner.join().expect("churner thread must not panic");
    }
    server.abort();
    let subscriptions = subscriptions.load(Ordering::SeqCst);
    let ticks_seen = ticks_seen.load(Ordering::SeqCst);
    assert!(
        subscriptions > 100,
        "the test must churn subscriptions while the producer runs, got {subscriptions}"
    );
    assert!(
        ticks_seen > 100,
        "the test must observe a live stream, got {ticks_seen} ticks"
    );
    client.close().await.expect("close");
}

/// R3-P2-1 regression (deterministic): `EventHub::subscribe` must snapshot the
/// cursor and register the subscriber in one critical section.
///
/// The old implementation released the state lock between reading
/// `next_sequence` and bumping the subscriber count, while `send` checked the
/// count outside that lock. An event dispatched in that window was dropped
/// without advancing the hub sequence, so the new receiver silently skipped it
/// with no `event_stream_lagged` marker.
///
/// That window only exists inside `events()` and *before* the receiver's first
/// tick, so a black-box "first tick is the baseline" stream check cannot see
/// it: every subscription legitimately starts at an arbitrary publisher
/// sequence. This test uses the `#[doc(hidden)]`
/// `events_with_registration_hook_for_test` seam to publish an event while the
/// subscription sits between the cursor snapshot and the registration:
///
/// - the fixed client holds the state lock across the hook, so the dispatcher
///   blocks in `send` (its listener, which runs only after the hub fan-out,
///   never fires) and the event is stored after registration;
/// - the old client would let `send` observe zero subscribers and drop the
///   event, and the receiver below would never see it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jsonl_client_subscribe_registration_cannot_drop_a_concurrent_event() {
    use std::sync::atomic::AtomicBool;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let (write_event_tx, write_event_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("hello json");
        let id = request["id"].as_str().expect("request id").to_owned();
        let response = json!({
            "type": "response",
            "id": id,
            "command": "hello",
            "success": true,
            "data": { "protocol": "pir-rpc-jsonl" },
        });
        server_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write hello response");
        server_write.flush().await.expect("flush");
        // The hook signals us from inside the subscription critical section;
        // publish exactly one event while it is held. If the signal never
        // arrives (the registration hook did not run), stay idle so the
        // receiver-side timeout reports the silently skipped event.
        if write_event_rx.await.is_err() {
            tokio::time::sleep(Duration::from_secs(5)).await;
            return;
        }
        let event = json!({ "type": "tick", "sequence": 0 });
        server_write
            .write_all(format!("{event}\n").as_bytes())
            .await
            .expect("write tick");
        server_write.flush().await.expect("flush tick");
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    client.hello().await.expect("hello");

    // `dispatch_event` fans out to the hub before invoking listeners, so this
    // flag flips only once the hub's `send` has returned. While the hook holds
    // the state lock it must stay false until registration completes.
    let dispatched = Arc::new(AtomicBool::new(false));
    let listener_flag = Arc::clone(&dispatched);
    let _listener = client.on_event(move |value| {
        if value["type"] == "tick" {
            listener_flag.store(true, Ordering::SeqCst);
        }
    });

    let hook = move || {
        let _ = write_event_tx.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            assert!(
                !dispatched.load(Ordering::SeqCst),
                "hub send completed between the cursor snapshot and subscriber registration; \
                 a concurrent event can be dropped without a lag marker"
            );
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    let mut receiver = client.events_with_registration_hook_for_test(hook);
    let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("the event published during registration must not be silently dropped")
        .expect("event stream must stay open");
    assert_eq!(event["type"], json!("tick"));
    assert_eq!(event["sequence"], json!(0));
    assert_eq!(
        client.event_buffer_stats().buffered_events,
        1,
        "the concurrent event must be retained exactly once"
    );

    client.close().await.expect("close");
    server.abort();
}

/// R3-P2-2: `buffered_bytes` is documented as the sum of compact JSON
/// encodings, not a `Value` heap estimate. Pin that accounting (including
/// Unicode/escape expansion) so the "serialized bytes" contract cannot drift
/// silently into a different unit without updating the docs and the cap.
#[tokio::test]
async fn jsonl_client_event_buffer_bytes_are_compact_json_bytes() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let events = vec![
        json!({ "type": "note", "text": "héllo\n\t\"quoted\" 😀" }),
        json!({ "type": "numbers", "values": [0, -1, 42, 1.5, 1e300] }),
        json!({ "type": "nested", "object": { "a": null, "b": true, "c": [false] } }),
    ];
    let expected_bytes: usize = events
        .iter()
        .map(|event| {
            serde_json::to_string(event)
                .expect("test event serializes")
                .len()
        })
        .sum();

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let server_events = events.clone();
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("hello json");
        let id = request["id"].as_str().expect("request id").to_owned();
        // Publish the events before the response: the reader processes lines
        // in order, so `hello()` resolving proves all three were dispatched
        // (and retained by the subscriber below).
        for event in &server_events {
            let line = serde_json::to_string(event).expect("serialize event");
            server_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .expect("write event");
        }
        let response = json!({
            "type": "response",
            "id": id,
            "command": "hello",
            "success": true,
            "data": { "protocol": "pir-rpc-jsonl" },
        });
        server_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write hello response");
        server_write.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    let mut receiver = client.events();
    client.hello().await.expect("hello");

    let stats = client.event_buffer_stats();
    assert_eq!(stats.buffered_events, events.len(), "{stats:?}");
    assert_eq!(
        stats.buffered_bytes, expected_bytes,
        "buffered_bytes must be the exact compact JSON byte count of the retained events \
         (documented budget unit), not a Value heap or RSS estimate: {stats:?}"
    );

    // The retained values are structurally identical to the ones sent (the
    // exact byte accounting is asserted above), and draining them does not
    // change the retained byte accounting.
    for expected in &events {
        let received = receiver.recv().await.expect("retained event");
        assert_eq!(&received, expected);
    }
    assert_eq!(client.event_buffer_stats().buffered_bytes, expected_bytes);

    client.close().await.expect("close");
    server.abort();
}

// ---------------------------------------------------------------------------
// Spawned binary
// ---------------------------------------------------------------------------

fn sandbox_models_json() -> String {
    let base_url = common::sandbox_endpoint();
    format!(
        r#"{{"providers":{{"bench":{{"name":"rpc client test","baseUrl":"{base_url}","apiKey":"x","api":"openai-completions","models":[{{"id":"bench-model","name":"bench","api":"openai-completions","baseUrl":"{base_url}","reasoning":false,"contextWindow":4096,"maxTokens":256,"input":["text"]}}]}}}}}}"#
    )
}

#[tokio::test]
async fn jsonl_client_spawns_pir_rpc_and_waits_for_settled() {
    let home = TempDir::new("spawn");
    let agent_dir = home.0.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
    std::fs::write(agent_dir.join("models.json"), sandbox_models_json())
        .expect("write models.json");

    let mut options = RpcClientOptions::new(env!("CARGO_BIN_EXE_pir"));
    options.cwd = Some(home.0.clone());
    options.env = vec![
        ("HOME".to_owned(), home.0.to_string_lossy().into_owned()),
        (
            "USERPROFILE".to_owned(),
            home.0.to_string_lossy().into_owned(),
        ),
        (
            "PIR_AGENT_DIR".to_owned(),
            agent_dir.to_string_lossy().into_owned(),
        ),
    ];
    let client = RpcClient::spawn(options).await.expect("spawn pir rpc");

    let hello = client.hello().await.expect("hello");
    assert_eq!(hello["protocol"], json!("pir-rpc-jsonl"), "{hello}");

    let created = client.create(None).await.expect("create");
    assert!(created["id"].is_string(), "{created}");

    // The prompt run fails fast at the instant-401 sandbox endpoint, but it
    // still streams through `agent_settled` — the client's wait path.
    let events = client
        .prompt_and_wait("hello agent", None, Duration::from_secs(30))
        .await
        .expect("prompt_and_wait");
    assert!(!events.is_empty(), "the run must stream events");
    assert_eq!(
        events.last().map(|event| event["type"].clone()),
        Some(json!("agent_settled")),
        "the collected stream must end at agent_settled: {events:?}"
    );

    // The user message was persisted before the failed provider call, so the
    // full view carries it.
    let messages = client.get_messages().await.expect("get_messages");
    let list = messages["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{messages}"));
    assert!(
        list.iter().any(|message| message["role"] == "user"),
        "{messages}"
    );

    client.close().await.expect("close");
    assert!(client.is_closed());
    // The child is reaped: a second close and a later send both stay closed.
    client.close().await.expect("idempotent close");
    assert!(matches!(
        client.send(json!({ "type": "hello" })).await,
        Err(RpcClientError::Closed)
    ));
}

/// A response line below the protocol cap is accepted unchanged (the cap must
/// not truncate healthy large payloads such as a full `get_messages` reply).
#[tokio::test]
async fn jsonl_client_accepts_a_long_line_below_the_cap() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    use pir::client::rpc::MAX_PROTOCOL_LINE_BYTES;

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let payload_len = MAX_PROTOCOL_LINE_BYTES - 2048;
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("hello json");
        let id = request["id"].as_str().expect("request id").to_owned();
        let response = json!({
            "type": "response",
            "id": id,
            "command": "hello",
            "success": true,
            "data": { "protocol": "pir-rpc-jsonl", "blob": "x".repeat(payload_len) },
        });
        server_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write long response");
        server_write.flush().await.expect("flush");
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    let hello = client.hello().await.expect("long line must be accepted");
    assert_eq!(hello["protocol"], json!("pir-rpc-jsonl"));
    assert_eq!(hello["blob"].as_str().map(str::len), Some(payload_len));
    client.close().await.expect("close");
    server.await.expect("server join");
}

/// An over-limit stdout line is a typed transport failure: the pending request
/// receives `LineTooLong` (naming the cap), the client closes, and the peer
/// sees EOF on its read side.
#[tokio::test]
async fn jsonl_client_rejects_and_closes_an_over_limit_line() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    use pir::client::rpc::MAX_PROTOCOL_LINE_BYTES;

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        // Deliberately unterminated: the reader must stop at the cap instead of
        // buffering the whole line.
        let oversized = "x".repeat(MAX_PROTOCOL_LINE_BYTES + 4096);
        let _ = server_write.write_all(oversized.as_bytes()).await;
        let _ = server_write.flush().await;
        let mut rest = String::new();
        let closed = match reader.read_line(&mut rest).await {
            Ok(0) | Err(_) => true,
            Ok(_) => false,
        };
        let _ = closed_tx.send(closed);
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    let error = client
        .hello()
        .await
        .expect_err("the over-limit line must fail the pending request");
    match &error {
        RpcClientError::LineTooLong { limit } => {
            assert_eq!(*limit, MAX_PROTOCOL_LINE_BYTES);
        }
        other => panic!("expected LineTooLong, got {other:?}"),
    }
    assert!(
        error
            .to_string()
            .contains(&MAX_PROTOCOL_LINE_BYTES.to_string()),
        "the error must name the limit: {error}"
    );
    assert!(client.is_closed(), "the transport must close on overflow");
    assert!(matches!(client.hello().await, Err(RpcClientError::Closed)));
    let closed = tokio::time::timeout(Duration::from_secs(5), closed_rx)
        .await
        .expect("the fixture must observe the close")
        .expect("fixture task");
    assert!(closed, "the client must close its write side on overflow");
    server.await.expect("server join");
}

/// The existing stderr capture bound still holds: a child that writes more
/// than `STDERR_CAPTURE_LIMIT` is truncated (the stdout line cap must not have
/// replaced that path).
#[tokio::test]
async fn jsonl_client_keeps_the_stderr_capture_cap() {
    use pir::client::rpc::STDERR_CAPTURE_LIMIT;

    let temp = TempDir::new("stderr-cap");
    let payload_path = temp.0.join("stderr.txt");
    let mut payload = String::with_capacity(2 * 1024 * 1024);
    for _ in 0..2048 {
        payload.push_str(&"e".repeat(1023));
        payload.push('\n');
    }
    std::fs::write(&payload_path, &payload).expect("write stderr payload");

    #[cfg(windows)]
    let script = {
        let path = temp.0.join("emit-stderr.bat");
        std::fs::write(
            &path,
            format!("@echo off\r\ntype \"{}\" 1>&2\r\n", payload_path.display()),
        )
        .expect("write stderr fixture");
        path
    };
    #[cfg(unix)]
    let script = {
        use std::os::unix::fs::PermissionsExt;

        let path = temp.0.join("emit-stderr.sh");
        std::fs::write(
            &path,
            format!("#!/bin/sh\ncat '{}' 1>&2\n", payload_path.display()),
        )
        .expect("write stderr fixture");
        let mut permissions = std::fs::metadata(&path)
            .expect("stat fixture")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod fixture");
        path
    };

    let client = RpcClient::spawn(RpcClientOptions::new(&script))
        .await
        .expect("spawn stderr fixture");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let captured = client.stderr();
        if captured.len() >= STDERR_CAPTURE_LIMIT {
            assert_eq!(captured.len(), STDERR_CAPTURE_LIMIT);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "stderr capture stalled at {} bytes",
            captured.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    client.close().await.expect("close");
}

/// The request counter is monotonic and every response is correlated by id
/// even when several commands are in flight (the client sends them
/// concurrently).
#[tokio::test]
async fn jsonl_client_correlates_concurrent_requests() {
    let temp = TempDir::new("concurrent");
    let server = RpcServer::new(temp.0.clone(), idle_factory());
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_end);
    let server_task = tokio::spawn(async move {
        let _ = server.serve(server_read, server_write).await;
    });
    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);

    let calls: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let client = client.clone();
        let calls = Arc::clone(&calls);
        handles.push(tokio::spawn(async move {
            let hello = client.hello().await.expect("hello");
            assert_eq!(hello["protocol"], json!("pir-rpc-jsonl"), "{hello}");
            calls.fetch_add(1, Ordering::SeqCst);
        }));
    }
    for handle in handles {
        handle.await.expect("join");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 8);
    client.close().await.expect("close");
    // Closing the client drops its halves of the duplex, so the server's read
    // loop sees EOF and `serve` returns. Awaiting it here keeps the task from
    // being the last thing alive when the test function returns: a spawned
    // task that outlives the body is not joined by libtest, and under load it
    // was observed to keep the process (and its writer thread) alive past the
    // 120 s nextest bound even though the test itself had printed `ok`.
    server_task.await.expect("server task joins");
}

/// The command bodies match upstream `rpc-client.ts`: steering/follow-up
/// images, `get_available_thinking_levels`, `excludeFromContext`, and the
/// `stop()` spelling of teardown.
#[tokio::test]
async fn jsonl_client_sends_upstream_command_bodies() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let seen = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let seen_task = Arc::clone(&seen);
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            let id = value.get("id").cloned().unwrap_or(json!("0"));
            let command = value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            seen_task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((command.clone(), value));
            let data = match command.as_str() {
                "steer" | "follow_up" => json!({ "disposition": "handled" }),
                "get_available_thinking_levels" => json!({ "levels": ["off", "low"] }),
                "bash" => json!({ "exitCode": 0 }),
                _ => json!({}),
            };
            let response = json!({
                "type": "response",
                "id": id,
                "command": command,
                "success": true,
                "data": data,
            });
            if server_write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
            let _ = server_write.flush().await;
        }
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams(client_read, client_write);
    let images = vec![json!({ "data": "aGk=", "mimeType": "image/png" })];

    assert_eq!(
        client.steer_with("look", &images).await.expect("steer"),
        "handled"
    );
    assert_eq!(
        client
            .follow_up_with("and this", &images)
            .await
            .expect("follow_up"),
        "handled"
    );
    let levels = client
        .get_available_thinking_levels()
        .await
        .expect("thinking levels");
    assert_eq!(levels["levels"], json!(["off", "low"]));
    client
        .bash_with_options("echo hi", true)
        .await
        .expect("bash");

    // The upstream teardown spelling is still pinned as a deprecated alias.
    #[allow(deprecated)]
    client.stop().await.expect("stop");
    assert!(client.is_closed());
    server.await.expect("fake server join");

    let seen = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(seen[0].1["type"], json!("steer"));
    assert_eq!(seen[0].1["images"], json!(images));
    assert_eq!(seen[1].1["type"], json!("follow_up"));
    assert_eq!(seen[1].1["images"], json!(images));
    assert_eq!(seen[2].1["type"], json!("get_available_thinking_levels"));
    assert_eq!(seen[3].1["type"], json!("bash"));
    assert_eq!(seen[3].1["excludeFromContext"], json!(true));
}

/// R1-L2-004: enqueueing a command shares the request bound with the
/// response wait. A peer that stops reading stdin leaves the writer task
/// blocked in `write_all`; once the 256-slot channel fills, `send` must time
/// out with `Timeout { operation: "send" }` instead of parking forever.
#[tokio::test]
async fn jsonl_client_send_times_out_when_the_peer_stops_reading() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let (server_read, mut server_write) = tokio::io::split(server_end);
    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(server_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read hello");
        let request: serde_json::Value = serde_json::from_str(line.trim()).expect("hello json");
        let id = request["id"].as_str().expect("request id").to_owned();
        let response = json!({
            "type": "response",
            "id": id,
            "command": "hello",
            "success": true,
            "data": { "protocol": "pir-rpc-jsonl" },
        });
        server_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("write hello response");
        server_write.flush().await.expect("flush hello response");
        // Stop reading stdin: the writer task blocks on the duplex pipe and
        // the client's 256-slot queue fills.
        tokio::time::sleep(Duration::from_secs(30)).await;
    });

    let (client_read, client_write) = tokio::io::split(client_end);
    let client = RpcClient::with_streams_and_timeouts(
        client_read,
        client_write,
        Duration::from_millis(100),
        Duration::from_millis(100),
    );
    client.hello().await.expect("handshake response");

    // Pad each command so 300 of them cannot fit in the 64 KiB duplex pipe
    // while the peer is not reading: the queue (capacity 256) must fill.
    let padding = "p".repeat(2048);
    let mut sends = Vec::new();
    for _ in 0..300 {
        let client = client.clone();
        let padding = padding.clone();
        sends.push(async move {
            client
                .send(json!({"type": "get_state", "padding": padding}))
                .await
        });
    }
    let results = tokio::time::timeout(
        Duration::from_secs(5),
        futures_util::future::join_all(sends),
    )
    .await
    .expect("every send must finish; a full queue cannot park a send forever");
    assert_eq!(results.len(), 300);
    let send_timeouts = results
        .iter()
        .filter(|result| matches!(result, Err(RpcClientError::Timeout { operation: "send" })))
        .count();
    assert!(
        send_timeouts >= 1,
        "at least one blocked enqueue must report the send timeout; got {:?}",
        results
            .iter()
            .map(|result| format!("{result:?}"))
            .collect::<Vec<_>>()
    );
    drop(client);
    server.abort();
}
