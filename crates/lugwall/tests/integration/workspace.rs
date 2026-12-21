use super::*;

// ---------------------------------------------------------------------------
// Workspace switches
// ---------------------------------------------------------------------------

/// A compositor event that carries no monitor (a bare `workspace>>5`) must be
/// attributed by discovery: attributing it to the focused monitor repainted the
/// wrong output on a multi-monitor setup.
#[test]
fn a_bare_workspace_event_is_attributed_by_discovery() {
    let script = r#"#!/bin/sh
if [ "$1" = monitors ]; then
  root=$(dirname "$0")/..
  a=$(cat "$root/ws_a" 2>/dev/null || echo 1)
  b=$(cat "$root/ws_b" 2>/dev/null || echo 1)
  echo "[{\"name\":\"TEST-0\",\"width\":800,\"height\":600,\"activeWorkspace\":{\"id\":$a}},{\"name\":\"TEST-1\",\"width\":800,\"height\":600,\"activeWorkspace\":{\"id\":$b}}]"
fi
exit 0
"#;
    let sb = Sandbox::start_full(script, |root| {
        std::fs::write(root.join("ws_a"), "1").unwrap();
        std::fs::write(root.join("ws_b"), "1").unwrap();
    });
    let mut c = sb.client();
    for (monitor, workspace) in [("TEST-0", "1"), ("TEST-1", "1")] {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": monitor, "workspace": workspace,
                       "wallpaper_only": true}),
            )
            .unwrap();
    }
    // The visible workspace already has its colors, so a switch repaints and
    // republishes without waiting for a client.
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-1", "workspace": "1"}),
        )
        .unwrap();

    std::fs::write(sb.root.join("ws_b"), "5").unwrap();
    let dir = sb.root.join("run/hypr/testsig");
    std::fs::create_dir_all(&dir).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.join(".socket2.sock")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Write;
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = writeln!(stream, "focusedmon>>TEST-0,1");
            let _ = writeln!(stream, "workspacev2>>5,5");
            let _ = stream.flush();
            let _ = tx.send(());
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("the watcher must connect to the fake compositor socket");

    let expected = r#"switch -> [("TEST-0", 1), ("TEST-1", 5)]"#;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut text = String::new();
    while Instant::now() < deadline {
        text = sb.log();
        if text.contains(expected) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        text.contains(expected),
        "the bare workspace event was not attributed by discovery:\n{text}"
    );
    assert!(
        !text.contains(r#"("TEST-0", 5)"#),
        "the event was attributed to the focused monitor:\n{text}"
    );
}

/// Rapid compositor workspace switches through the real daemon/watcher:
/// 4 -> 3 -> 4 -> 5 -> 6 -> 7 -> 4 must finish on workspace 4 with latest-wins
/// single-transition semantics and synchronize the palette/theme for the final
/// destination.
#[test]
fn rapid_workspace_events_finish_on_the_last_workspace() {
    let script = r#"#!/bin/sh
if [ "$1" = monitors ]; then
  echo '[{"name":"TEST-0","width":800,"height":600,"focused":true,"activeWorkspace":{"id":1}}]'
fi
exit 0
"#;
    let sb = Sandbox::start_full(script, |root| {
        let config_path = root.join("home/.config/lugwall/config.toml");
        let config = std::fs::read_to_string(&config_path).unwrap();
        let config = config.replacen(
            "transition = \"none\"",
            "transition = \"slide\"\nduration_ms = 500",
            1,
        );
        std::fs::write(&config_path, config).unwrap();
        for ws in 1..=7u8 {
            let path = root.join(format!("walls/w{ws}.png"));
            let img = image::RgbImage::from_pixel(32, 24, image::Rgb([ws * 25, 220 - ws * 20, 90]));
            img.save(path).unwrap();
        }
    });
    let mut c = sb.client();
    let w = |ws: u8| {
        sb.root
            .join(format!("walls/w{ws}.png"))
            .display()
            .to_string()
    };
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": w(1), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    for ws in 2..=7u8 {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": w(ws), "monitor": "TEST-0", "workspace": ws.to_string(),
                       "wallpaper_only": true}),
            )
            .unwrap();
    }

    // Let the assignment paints settle and capture the baseline transition
    // counter (in degraded/headless sandboxes transitions are instant, so each
    // assignment above started one).
    let baseline_started = loop {
        let status: Value = c.call(methods::STATUS, json!({})).unwrap();
        let diag = &status["runtime"]["outputs"]["TEST-0"];
        let active_empty = diag["active_transitions"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(false);
        if active_empty && diag["pending_transitions"] == json!(0) {
            break status["runtime"]["counters"]["started_transitions"]
                .as_u64()
                .unwrap_or(0);
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let dir = sb.root.join("run/hypr/testsig");
    std::fs::create_dir_all(&dir).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.join(".socket2.sock")).unwrap();
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted_thread = std::sync::Arc::clone(&accepted);
    let sender = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            use std::io::Write;
            accepted_thread.store(true, std::sync::atomic::Ordering::SeqCst);
            for line in [
                "workspacev2>>4,4",
                "workspacev2>>3,3",
                "workspacev2>>4,4",
                "workspacev2>>5,5",
                "workspacev2>>6,6",
                "workspacev2>>7,7",
                "workspacev2>>4,4",
            ] {
                let _ = writeln!(stream, "{line}");
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });

    let mut notes = Vec::new();
    {
        use std::io::{BufRead, BufReader, Write};
        let mut stream = std::os::unix::net::UnixStream::connect(&sb.sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let req = json!({"jsonrpc": "2.0", "id": 1,
                         "method": methods::EVENTS_SUBSCRIBE,
                         "params": {"events": ["wallpaper.changed", "palette.changed"]}});
        writeln!(stream, "{req}").unwrap();
        let mut reader = BufReader::new(stream);
        let mut ack = String::new();
        reader.read_line(&mut ack).unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                        notes.push(value);
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    let status: Value = c.call(methods::STATUS, json!({})).unwrap();
                    let diag = &status["runtime"]["outputs"]["TEST-0"];
                    let last_changed_is_final = notes
                        .iter()
                        .rev()
                        .find(|n| n["method"] == json!("wallpaper.changed"))
                        .map(|n| {
                            n["params"]["workspace"] == json!("4")
                                && n["params"]["path"] == json!(w(4))
                        })
                        .unwrap_or(false);
                    if last_changed_is_final
                        && diag["presented_workspace"] == json!("4")
                        && diag["active_transitions"]
                            .as_array()
                            .map(|a| a.is_empty())
                            .unwrap_or(false)
                        && diag["pending_transitions"] == json!(0)
                        && status["runtime"]["counters"]["started_transitions"]
                            .as_u64()
                            .unwrap_or(0)
                            > baseline_started
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
    let _ = sender.join();
    assert!(accepted.load(std::sync::atomic::Ordering::SeqCst));
    let mut status = Value::Null;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        status = c.call(methods::STATUS, json!({})).unwrap();
        let diag = &status["runtime"]["outputs"]["TEST-0"];
        let counters = &status["runtime"]["counters"];
        if diag["active_transitions"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(false)
            && diag["pending_transitions"] == json!(0)
            && counters["failed_transitions"] == json!(0)
            && counters["started_transitions"].as_u64().unwrap_or(0) > baseline_started
            && counters["started_transitions"].as_u64().unwrap_or(0)
                == counters["completed_transitions"].as_u64().unwrap_or(0)
                    + counters["discarded_transitions"].as_u64().unwrap_or(0)
            && counters["released_transitions"].as_u64().unwrap_or(0)
                == counters["started_transitions"].as_u64().unwrap_or(0)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let diag = &status["runtime"]["outputs"]["TEST-0"];
    let counters = &status["runtime"]["counters"];
    assert_eq!(diag["presented_workspace"], json!("4"), "{status}");
    assert_eq!(diag["presented_wallpaper"], json!(w(4)), "{status}");
    assert_eq!(counters["failed_transitions"], json!(0), "{status}");
    assert_eq!(
        counters["started_transitions"].as_u64().unwrap_or(0),
        counters["completed_transitions"].as_u64().unwrap_or(0)
            + counters["discarded_transitions"].as_u64().unwrap_or(0),
        "{status}"
    );
    assert_eq!(
        counters["released_transitions"], counters["started_transitions"],
        "{status}"
    );
    assert!(
        counters["started_transitions"].as_u64().unwrap() > baseline_started,
        "{status}"
    );
    let changed: Vec<&Value> = notes
        .iter()
        .filter(|n| n["method"] == json!("wallpaper.changed"))
        .collect();
    assert!(
        changed
            .iter()
            .any(|n| n["params"]["workspace"] == json!("4") && n["params"]["path"] == json!(w(4))),
        "final workspace commit was not published: {notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n["method"] == json!("palette.changed")),
        "final palette update was not published: {notes:?}"
    );
    let last_changed = changed.last().expect("a wallpaper.changed event");
    assert_eq!(
        last_changed["params"]["workspace"],
        json!("4"),
        "a stale workspace commit was last: {notes:?}"
    );
    assert_eq!(
        last_changed["params"]["path"],
        json!(w(4)),
        "final committed path mismatch: {notes:?}"
    );
}
