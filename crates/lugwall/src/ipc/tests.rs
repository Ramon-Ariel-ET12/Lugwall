use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct Echo;
impl Handler for Echo {
    fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            methods::PING => Ok(serde_json::json!({"pong": true})),
            methods::STATUS => Ok(serde_json::json!({"echo": params})),
            _ => Err(RpcError {
                code: Response::METHOD_NOT_FOUND,
                message: format!("unknown method {method}"),
                data: None,
            }),
        }
    }
}

fn test_sock(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("wf-ipc-test-{}-{}.sock", name, std::process::id()))
}

#[cfg(unix)]
#[test]
fn bind_refuses_symlink_and_non_socket_paths() {
    let dir = std::env::temp_dir().join(format!("wf-ipc-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("victim");
    std::fs::write(&target, b"keep").unwrap();
    let link = dir.join("sock");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let err = match Server::bind(&link) {
        Ok(_) => panic!("symlink socket path was accepted"),
        Err(e) => e,
    };
    assert!(matches!(err, IpcError::Protocol(_)), "{err}");
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");

    let regular = dir.join("regular");
    std::fs::write(&regular, b"data").unwrap();
    assert!(matches!(Server::bind(&regular), Err(IpcError::Protocol(_))));
    assert!(regular.is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn framing_roundtrip() {
    let path = test_sock("rt");
    let _ = std::fs::remove_file(&path);
    let server = Server::bind(&path).unwrap();
    let hub = EventHub::new();
    let handler = Arc::new(Echo);
    let h2 = Arc::clone(&handler);
    let hub2 = Arc::clone(&hub);
    std::thread::spawn(move || server.run(h2, hub2).unwrap());
    std::thread::sleep(Duration::from_millis(100));

    let mut client = Client::connect(&path).unwrap();
    let pong = client.call(methods::PING, Value::Null).unwrap();
    assert_eq!(pong, serde_json::json!({"pong": true}));

    let err = client.call("nope.nope", Value::Null).unwrap_err();
    assert!(matches!(err, IpcError::Remote { code: -32601, .. }));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn malformed_line_gets_parse_error() {
    let path = test_sock("mal");
    let _ = std::fs::remove_file(&path);
    let server = Server::bind(&path).unwrap();
    let hub = EventHub::new();
    std::thread::spawn(move || server.run(Arc::new(Echo), hub).unwrap());
    std::thread::sleep(Duration::from_millis(100));

    let mut raw = UnixStream::connect(&path).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(b"{not json\n").unwrap();
    let mut reader = BufReader::new(raw.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let resp: Response = serde_json::from_str(&line).unwrap();
    assert_eq!(resp.error.unwrap().code, -32700);
    let _ = std::fs::remove_file(&path);
}

/// An unterminated line must not grow memory without bound: it is rejected
/// and the connection closed once it passes `MAX_LINE`.
#[test]
fn oversized_line_is_rejected() {
    let path = test_sock("big");
    let _ = std::fs::remove_file(&path);
    let server = Server::bind(&path).unwrap();
    std::thread::spawn(move || server.run(Arc::new(Echo), EventHub::new()).unwrap());
    std::thread::sleep(Duration::from_millis(100));

    let mut raw = UnixStream::connect(&path).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let chunk = vec![b'x'; 64 * 1024];
    let mut written = 0u64;
    while written <= MAX_LINE {
        if raw.write_all(&chunk).is_err() {
            break; // the server already closed the connection
        }
        written += chunk.len() as u64;
    }
    let mut reader = BufReader::new(raw);
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
    let resp: Response = serde_json::from_str(&line).unwrap();
    assert_eq!(resp.error.unwrap().code, -32700);
    let _ = std::fs::remove_file(&path);
}

/// A subscriber that stops reading is dropped instead of accumulating every
/// event in an unbounded queue.
#[test]
fn slow_subscriber_is_dropped() {
    let hub = EventHub::new();
    let (_sub, rx) = hub.subscribe(Vec::new()).expect("subscription");
    for i in 0..(EVENT_QUEUE + 3) {
        hub.publish(events::WALLPAPER_CHANGED, serde_json::json!({"i": i}));
    }
    // The queue is bounded, so nothing beyond its capacity was buffered.
    assert!(rx.try_iter().count() <= EVENT_QUEUE);
    // A later publish has nobody left to talk to and must not panic.
    hub.publish(events::WALLPAPER_CHANGED, serde_json::json!({"i": 99}));
}

#[test]
fn sequenced_operations_publish_in_logical_order_even_when_completing_out_of_order() {
    let hub = EventHub::new();
    let (_sub, rx) = hub.subscribe(Vec::new()).expect("subscription");
    let mut first = hub.begin_operation();
    let mut second = hub.begin_operation();
    assert_eq!(first.seq(), 1);
    assert_eq!(second.seq(), 2);
    second.emit(
        events::WALLPAPER_CHANGED,
        serde_json::json!({"which": "second"}),
    );
    second.finish();
    assert!(
        rx.try_recv().is_err(),
        "a later operation must not overtake an unfinished earlier one"
    );
    first.emit(
        events::WALLPAPER_CHANGED,
        serde_json::json!({"which": "first"}),
    );
    first.finish();
    assert_eq!(hub.next_sequence(), 3);
    let one: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    let two: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(one["params"]["which"], "first");
    assert_eq!(one["params"]["seq"], 1);
    assert_eq!(two["params"]["which"], "second");
    assert_eq!(two["params"]["seq"], 2);
}

#[test]
fn concurrent_operations_deliver_monotonic_sequences() {
    let hub = EventHub::new();
    let (_sub, rx) = hub.subscribe(Vec::new()).expect("subscription");
    let total = 16usize;
    let mut handles = Vec::new();
    for index in 0..total {
        let mut op = hub.begin_operation();
        let seq = op.seq();
        assert_eq!(seq as usize, index + 1);
        handles.push(std::thread::spawn(move || {
            // Reverse finish delays make later operations complete first.
            std::thread::sleep(Duration::from_millis((total - index) as u64));
            op.emit(events::PALETTE_CHANGED, serde_json::json!({"i": index}));
            op.finish();
        }));
    }
    let mut seen = Vec::new();
    for _ in 0..total {
        let line = rx.recv_timeout(Duration::from_secs(5)).expect("event");
        let value: Value = serde_json::from_str(&line).unwrap();
        seen.push(value["params"]["seq"].as_u64().unwrap());
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(seen, (1..=total as u64).collect::<Vec<_>>());
}

#[test]
fn sealed_hub_drops_events_after_the_final_shutdown_notice() {
    let hub = EventHub::new();
    let (_sub, rx) = hub.subscribe(Vec::new()).expect("subscription");
    hub.seal_with_event(
        events::ENGINE_STATUS_CHANGED,
        serde_json::json!({"status": "stopping"}),
    );
    hub.publish(events::PALETTE_CHANGED, serde_json::json!({"late": true}));
    let mut op = hub.begin_operation();
    op.emit(events::THEME_CHANGED, serde_json::json!({"late": true}));
    op.finish();
    let first: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(first["params"]["status"], "stopping");
    assert!(
        rx.try_recv().is_err(),
        "no event may be delivered after the final shutdown notice"
    );
}

#[test]
fn startup_lock_probe_tracks_ownership() {
    let path = test_sock("lockprobe");
    let _ = std::fs::remove_file(&path);
    assert!(!startup_lock_busy(&path));
    let lock = acquire_startup_lock(&path).unwrap();
    assert!(startup_lock_busy(&path));
    drop(lock);
    assert!(!startup_lock_busy(&path));
    let _ = std::fs::remove_file(path.with_extension("sock.lock"));
}

#[test]
fn subscriber_limit_and_drop_cleanup() {
    let hub = EventHub::new();
    let mut guards = Vec::new();
    for _ in 0..MAX_SUBSCRIBERS {
        let (sub, _rx) = hub.subscribe(Vec::new()).expect("within limit");
        guards.push(sub);
    }
    assert!(hub.subscribe(Vec::new()).is_none());
    guards.pop();
    assert_eq!(hub.subscriber_count(), MAX_SUBSCRIBERS - 1);
    let (_sub, _rx) = hub.subscribe(Vec::new()).expect("slot freed");
    assert_eq!(hub.subscriber_count(), MAX_SUBSCRIBERS);
    drop(guards);
    // The last subscriber is still held by `_sub`; dropping it frees its slot.
    drop(_sub);
    assert_eq!(hub.subscriber_count(), 0);
}

/// A subscriber that disconnects while no event is published must be
/// reaped instead of retaining a connection thread and two file descriptors.
#[test]
fn disconnected_subscriber_is_reaped_without_events() {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("wf-ipc-reap-{n}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let server = Server::bind(&path).unwrap();
    let hub = EventHub::new();
    let hub_check = Arc::clone(&hub);
    std::thread::spawn(move || server.run(Arc::new(Echo), hub).unwrap());
    std::thread::sleep(Duration::from_millis(100));
    let mut raw = UnixStream::connect(&path).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\",\"params\":{}}\n",
    )
    .unwrap();
    let mut reader = BufReader::new(raw.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("subscribed"));
    assert_eq!(hub_check.subscriber_count(), 1);
    drop(reader);
    drop(raw);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && hub_check.subscriber_count() != 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        hub_check.subscriber_count(),
        0,
        "disconnected subscriber leaked"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn subscribe_receives_broadcast() {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("wf-ipc-sub-{n}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let server = Server::bind(&path).unwrap();
    let hub = EventHub::new();
    let hub_pub = Arc::clone(&hub);
    std::thread::spawn(move || server.run(Arc::new(Echo), hub).unwrap());
    std::thread::sleep(Duration::from_millis(100));

    let mut raw = UnixStream::connect(&path).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\",\"params\":{}}\n",
    )
    .unwrap();
    let mut reader = BufReader::new(raw.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("subscribed"));

    // Retry the publish: the server registers the subscriber in a different
    // thread, so a single publish can land just before the event loop starts
    // and be lost. Short timeouts keep the retry window bounded.
    raw.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut line2 = String::new();
    for _ in 0..20 {
        hub_pub.publish(events::WALLPAPER_CHANGED, serde_json::json!({"pong": true}));
        line2.clear();
        match reader.read_line(&mut line2) {
            Ok(0) => panic!("subscriber connection closed"),
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(e) => panic!("unexpected read error: {e}"),
        }
    }
    assert!(line2.contains("pong"), "got: {line2:?}");
    let _ = std::fs::remove_file(&path);
}
