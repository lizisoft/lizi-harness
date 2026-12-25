use super::*;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Router,
};
use serde_json::{json, Value};
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

const SECRET: &str = "synthetic-channel-secret-for-tests-only";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(new_id("channel_fixture"));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn store(&self) -> ChannelStore {
        ChannelStore::new(self.0.join("channels.json"))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn input(url: &str, binding: Option<&str>, enabled: bool) -> ChannelInput {
    ChannelInput {
        name: "synthetic".into(),
        kind: ChannelKind::Webhook,
        enabled,
        webhook_url: Some(url.into()),
        secret: Some(SECRET.into()),
        trigger_job_id: binding.map(str::to_string),
    }
}

fn signed_body(id: &str, event_id: &str, timestamp_ms: u64, action: &str) -> (String, Vec<u8>) {
    let bytes = serde_json::to_vec(
        &json!({"event_id":event_id,"timestamp_ms":timestamp_ms,"action":action}),
    )
    .unwrap();
    (delivery::signature(SECRET, id, &bytes), bytes)
}

#[derive(Clone, Default)]
struct Receiver {
    count: Arc<AtomicUsize>,
    status: Option<StatusCode>,
}

async fn receive(State(receiver): State<Receiver>, headers: HeaderMap, body: Bytes) -> StatusCode {
    receiver.count.fetch_add(1, Ordering::SeqCst);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let id = payload["channel_id"].as_str().unwrap();
    assert!(delivery::verify_signature(
        SECRET,
        id,
        &body,
        headers[SIGNATURE_HEADER].to_str().unwrap()
    ));
    assert!(!String::from_utf8_lossy(&body).contains(SECRET));
    assert!(payload.get("prompt").is_none());
    assert!(payload.get("path").is_none());
    receiver.status.unwrap_or(StatusCode::OK)
}

async fn server(receiver: Receiver) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!(
        "http://127.0.0.1:{}/notify",
        listener.local_addr().unwrap().port()
    );
    let router = Router::new()
        .route("/notify", post(receive))
        .with_state(receiver);
    (
        url,
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        }),
    )
}

#[tokio::test]
async fn verified_delivery_is_persisted_private_and_idempotent_across_restart() {
    let fixture = Fixture::new();
    let receiver = Receiver::default();
    let (url, task) = server(receiver.clone()).await;
    let store = fixture.store();
    assert!(store
        .save_channel(None, input(&url, None, true), |_| Ok(()))
        .is_err());
    let channel = store
        .save_channel(None, input(&url, None, false), |_| Ok(()))
        .unwrap();
    assert!(!channel.verified);
    let visible = serde_json::to_string(&channel).unwrap();
    assert!(!visible.contains(SECRET));
    assert!(!visible.contains(&url));
    let (first, second) = tokio::join!(
        store.test(&channel.id, "test_1"),
        store.test(&channel.id, "test_1")
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(receiver.count.load(Ordering::SeqCst), 1);
    let current = store.list().unwrap().pop().unwrap();
    assert!(current.verified);
    store
        .save_channel(Some(&channel.id), input(&url, None, true), |_| Ok(()))
        .unwrap();
    let delivery = store
        .notify(&channel.id, "job_1", "run_1", "succeeded")
        .await
        .unwrap();
    assert!(delivery.status == ReceiptStatus::Delivered);
    let path = fixture.0.join("channels.json");
    #[cfg(windows)]
    assert!(!String::from_utf8_lossy(&fs::read(&path).unwrap()).contains(SECRET));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(store);
    let restarted = fixture.store();
    let duplicate = restarted
        .notify(&channel.id, "job_1", "run_1", "succeeded")
        .await
        .unwrap();
    assert_eq!(duplicate.id, delivery.id);
    assert_eq!(receiver.count.load(Ordering::SeqCst), 2);
    assert_eq!(restarted.receipts(&channel.id).unwrap().len(), 2);
    assert!(restarted
        .save_channel(
            Some(&channel.id),
            input(&format!("{url}?changed=1"), None, true),
            |_| Ok(())
        )
        .is_err());
    let updated = restarted
        .save_channel(
            Some(&channel.id),
            input(&format!("{url}?changed=1"), None, false),
            |_| Ok(()),
        )
        .unwrap();
    assert!(!updated.verified);
    task.abort();
}

#[tokio::test]
async fn server_error_and_restart_inflight_remain_unknown_without_resending() {
    let fixture = Fixture::new();
    let receiver = Receiver {
        status: Some(StatusCode::INTERNAL_SERVER_ERROR),
        ..Default::default()
    };
    let (url, task) = server(receiver.clone()).await;
    let store = fixture.store();
    let channel = store
        .save_channel(None, input(&url, None, false), |_| Ok(()))
        .unwrap();
    let first = store.test(&channel.id, "unknown_1").await.unwrap();
    assert!(first.status == ReceiptStatus::Unknown);
    assert!(store.test(&channel.id, "unknown_1").await.unwrap().status == ReceiptStatus::Unknown);
    assert_eq!(receiver.count.load(Ordering::SeqCst), 1);
    store
        .change(|data| {
            let receipt = data.new_receipt(&channel.id, ReceiptKind::Test, "interrupted_1")?;
            data.receipts.push(receipt);
            Ok(())
        })
        .unwrap();
    drop(store);
    let restarted = fixture.store();
    let pending = restarted.test(&channel.id, "interrupted_1").await.unwrap();
    assert!(pending.status == ReceiptStatus::Unknown);
    assert_eq!(pending.code.as_deref(), Some("interrupted"));
    assert_eq!(receiver.count.load(Ordering::SeqCst), 1);
    task.abort();
}

#[test]
fn incoming_only_accepts_signed_fresh_bound_task_and_deduplicates() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let channel = store
        .save_channel(None, input("", Some("job_allowed"), false), |id| {
            assert_eq!(id, "job_allowed");
            Ok(())
        })
        .unwrap();
    let (trigger_sig, trigger_body) = signed_body(&channel.id, "trigger_1", now_ms(), "trigger");
    assert!(store
        .reserve_incoming(&channel.id, &trigger_sig, &trigger_body, |_| Ok(()))
        .is_err());
    let (sig, body) = signed_body(&channel.id, "verify_1", now_ms(), "verify");
    assert!(store
        .reserve_incoming(&channel.id, "sha256=deadbeef", &body, |_| Ok(()))
        .is_err());
    assert!(matches!(
        store
            .reserve_incoming(&channel.id, &sig, &body, |id| {
                assert_eq!(id, "job_allowed");
                Ok(())
            })
            .unwrap(),
        IncomingReservation::Complete(_)
    ));
    let verified = store.list().unwrap().pop().unwrap();
    assert!(verified.inbound_verified);
    store
        .save_channel(
            Some(&channel.id),
            input("", Some("job_allowed"), true),
            |_| Ok(()),
        )
        .unwrap();
    let (stale_sig, stale_body) = signed_body(
        &channel.id,
        "stale_1",
        now_ms() - INBOUND_WINDOW_MS - 100,
        "trigger",
    );
    assert!(store
        .reserve_incoming(&channel.id, &stale_sig, &stale_body, |_| Ok(()))
        .is_err());
    let tampered = serde_json::to_vec(
        &json!({"event_id":"payload_1", "timestamp_ms":now_ms(), "prompt":"arbitrary command"}),
    )
    .unwrap();
    let signed = delivery::signature(SECRET, &channel.id, &tampered);
    assert!(store
        .reserve_incoming(&channel.id, &signed, &tampered, |_| Ok(()))
        .is_err());
    let IncomingReservation::Trigger { receipt, job_id } = store
        .reserve_incoming(&channel.id, &trigger_sig, &trigger_body, |_| Ok(()))
        .unwrap()
    else {
        panic!("expected a new trigger");
    };
    assert_eq!(job_id, "job_allowed");
    let final_receipt = store
        .finish_trigger(&receipt, Ok("run_abc".into()))
        .unwrap();
    assert!(final_receipt.status == ReceiptStatus::Accepted);
    drop(store);
    let restarted = fixture.store();
    let IncomingReservation::Complete(duplicate) = restarted
        .reserve_incoming(&channel.id, &trigger_sig, &trigger_body, |_| Ok(()))
        .unwrap()
    else {
        panic!("duplicate webhook must not trigger another job");
    };
    assert_eq!(duplicate.run_id.as_deref(), Some("run_abc"));
    assert!(restarted
        .save_channel(
            Some(&channel.id),
            input("", Some("job_other"), true),
            |_| Ok(())
        )
        .is_err());
}
