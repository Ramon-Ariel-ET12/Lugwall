use super::*;

/// The wallpaper → palette JSON → templates chain, and the degraded-mode status.
#[test]
fn wallpaper_set_publishes_the_palette_and_renders_templates() {
    let sb = Sandbox::start();
    let mut c = sb.client();

    let status: Value = c.call(methods::STATUS, json!({})).unwrap();
    assert_eq!(status["engines"]["color"], json!("ready"));
    assert_eq!(
        status["degraded"],
        json!(true),
        "no compositor in the sandbox"
    );
    assert_eq!(
        status["animated_supported"].as_bool(),
        Some(status["player"].is_string()),
        "{status}"
    );
    assert!(
        matches!(
            status["graphics"]["selected"].as_str(),
            Some("cpu") | Some("gpu")
        ),
        "{status}"
    );
    assert_eq!(status["graphics"]["requested"], json!("auto"));
    assert!(
        status["graphics"]["capabilities"]["transitions"].is_boolean(),
        "{status}"
    );
    assert_eq!(
        status["graphics"]["selected"] == json!("gpu"),
        status["graphics"]["capabilities"]["transitions"] == json!(true),
        "{status}"
    );

    let set: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(set["palette"], json!(true), "{set}");
    assert_eq!(set["theme"], json!(true), "{set}");

    // The JSON palette is the standard output and always written.
    let json_path = sb.palette_json();
    let text = std::fs::read_to_string(&json_path).expect("palette.json written");
    let palette: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(palette["mode"], json!("dark"));
    assert_eq!(palette["image"], json!(sb.wall()));
    assert_eq!(palette["colors"].as_object().unwrap().len(), 36);
    assert_eq!(palette["base16"].as_object().unwrap().len(), 16);

    // A system-default template was seeded and rendered into its destination.
    let gtk = std::fs::read_to_string(sb.root.join("out/gtk-3.0/gtk.css")).unwrap();
    let primary = palette["colors"]["primary"]["hex"].as_str().unwrap();
    assert!(gtk.contains(primary), "gtk.css did not use the palette");
    assert!(!gtk.contains("{{"), "unsubstituted keyword in gtk.css");
    assert!(sb.user_templates().join("gtk3.css").is_file(), "seeded");
    assert!(sb.root.join("out/panel.scss").is_file());
    assert!(sb.root.join("out/color-schemes/lugwall.colors").is_file());

    // State is queryable and the theme variant is the resolved one.
    let get: Value = c
        .call(methods::WALLPAPER_GET, json!({"monitor": "TEST-0"}))
        .unwrap();
    assert!(get.to_string().contains("wall.png"), "{get}");
    let theme: Value = c.call(methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["variant"], json!("dark"));
    assert_eq!(theme["variant_mode"], json!("auto"));
    assert_eq!(theme["override"], Value::Null);

    // A second set of the same wallpaper is a cache hit but still correct.
    let second: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2"}),
        )
        .unwrap();
    assert_eq!(second["palette"], json!(true));
    let palette2: Value =
        serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(
        palette2["colors"], palette["colors"],
        "same image must yield the same palette"
    );

    let info: Value = c.call(methods::CACHE_INFO, json!({})).unwrap();
    assert!(info["palette"]["entries"].as_u64().unwrap() >= 1, "{info}");
    assert!(info["palette_json"]["bytes"].as_u64().unwrap() > 0);
}

/// Batch assignment validates the whole monitor slot set, persists it with one
/// operation, and emits one ordered batch of wallpaper events without running
/// the palette chain for a wallpaper-only randomization.
#[test]
fn wallpaper_set_batch_is_atomic_and_wallpaper_only() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let a = sb.root.join("walls/a.png");
    let b = sb.root.join("walls/b.png");
    if let Some(parent) = a.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    image::RgbImage::from_pixel(8, 8, image::Rgb([200, 20, 40]))
        .save(&a)
        .unwrap();
    image::RgbImage::from_pixel(8, 8, image::Rgb([20, 40, 200]))
        .save(&b)
        .unwrap();
    let entries = json!([
        {"workspace": "1", "path": a.display().to_string()},
        {"workspace": "2", "path": b.display().to_string()},
        {"workspace": "3", "path": a.display().to_string()},
    ]);
    let notes = subscribe_and_collect(&sb, &[], || {
        let reply: Value = c
            .call(
                methods::WALLPAPER_SET_BATCH,
                json!({"monitor": "TEST-0", "assignments": entries,
                       "wallpaper_only": true}),
            )
            .unwrap();
        assert_eq!(reply["applied"].as_array().unwrap().len(), 3, "{reply}");
        assert_eq!(reply["skipped"].as_array().unwrap().len(), 0, "{reply}");
        assert_eq!(reply["rendered"].as_array().unwrap().len(), 0, "{reply}");
        assert_eq!(reply["palette"], json!(false), "{reply}");
        assert_eq!(reply["theme"], json!(false), "{reply}");
        assert_eq!(reply["wallpaper_only"], json!(true), "{reply}");
    });
    assert!(
        !sb.palette_json().exists(),
        "batch wallpaper_only exported a palette"
    );
    let names: Vec<&str> = notes.iter().filter_map(|n| n["method"].as_str()).collect();
    assert_eq!(
        names.iter().filter(|n| **n == "wallpaper.changed").count(),
        3,
        "expected one event per assignment: {notes:?}"
    );
    assert!(names
        .iter()
        .all(|n| *n != "palette.changed" && *n != "theme.changed"));
    let seqs: std::collections::BTreeSet<u64> = notes
        .iter()
        .filter_map(|n| n["params"]["seq"].as_u64())
        .collect();
    assert_eq!(
        seqs.len(),
        1,
        "one batch must share one sequence: {notes:?}"
    );

    let list: Value = c.call(methods::WALLPAPER_LIST, json!({})).unwrap();
    let workspaces = &list["monitors"][0]["workspaces"];
    assert_eq!(workspaces["1"], json!(a.display().to_string()));
    assert_eq!(workspaces["2"], json!(b.display().to_string()));
    assert_eq!(workspaces["3"], json!(a.display().to_string()));

    // Invalid entries reject the whole batch before mutating assignments.
    let bad = c.call(
        methods::WALLPAPER_SET_BATCH,
        json!({"monitor": "TEST-0", "wallpaper_only": true, "assignments": [
            {"workspace": "1", "path": b.display().to_string()},
            {"workspace": "2", "path": sb.root.join("walls/missing.png").display().to_string()},
        ]}),
    );
    assert!(bad.is_err(), "a missing path must reject the batch");
    let duplicate = c.call(
        methods::WALLPAPER_SET_BATCH,
        json!({"monitor": "TEST-0", "wallpaper_only": true, "assignments": [
            {"workspace": "1", "path": b.display().to_string()},
            {"workspace": "1", "path": a.display().to_string()},
        ]}),
    );
    assert!(
        duplicate.is_err(),
        "duplicate workspaces must reject the batch"
    );
    let list: Value = c.call(methods::WALLPAPER_LIST, json!({})).unwrap();
    assert_eq!(
        list["monitors"][0]["workspaces"]["1"],
        json!(a.display().to_string()),
        "failed batch changed assignments"
    );

    // only_if_missing preserves existing slots and reports them as skipped.
    let reply: Value = c
        .call(
            methods::WALLPAPER_SET_BATCH,
            json!({"monitor": "TEST-0", "wallpaper_only": true,
                   "only_if_missing": true, "assignments": [
                {"workspace": "1", "path": b.display().to_string()},
                {"workspace": "4", "path": b.display().to_string()},
            ]}),
        )
        .unwrap();
    assert_eq!(reply["applied"].as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(reply["skipped"][0]["workspace"], json!("1"), "{reply}");
    let list: Value = c.call(methods::WALLPAPER_LIST, json!({})).unwrap();
    assert_eq!(
        list["monitors"][0]["workspaces"]["1"],
        json!(a.display().to_string())
    );
    assert_eq!(
        list["monitors"][0]["workspaces"]["4"],
        json!(b.display().to_string())
    );
}

/// A single-monitor batch must not alter another monitor's isolated
/// workspace map, even when the workspace numbers overlap.
#[test]
fn wallpaper_set_batch_keeps_other_monitors_isolated() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let reply: Value = c
        .call(
            methods::WALLPAPER_SET_BATCH,
            json!({"monitor": "OTHER-0", "wallpaper_only": true,
                   "assignments": [{"workspace": "1", "path": sb.wall()}]}),
        )
        .unwrap();
    assert_eq!(reply["applied"].as_array().unwrap().len(), 1, "{reply}");
    let _: Value = c
        .call(
            methods::WALLPAPER_SET_BATCH,
            json!({"monitor": "TEST-0", "wallpaper_only": true, "assignments": [
                {"workspace": "1", "path": sb.wall()},
                {"workspace": "2", "path": sb.wall()}
            ]}),
        )
        .unwrap();
    let list: Value = c.call(methods::WALLPAPER_LIST, json!({})).unwrap();
    let monitors = list["monitors"].as_array().unwrap();
    let by_name = |name: &str| {
        monitors
            .iter()
            .find(|m| m["name"] == json!(name))
            .unwrap_or_else(|| panic!("missing monitor {name}: {list}"))
    };
    assert_eq!(
        by_name("OTHER-0")["workspaces"],
        json!({"1": sb.wall()}),
        "batch on TEST-0 touched OTHER-0"
    );
    assert_eq!(
        by_name("TEST-0")["workspaces"].as_object().unwrap().len(),
        2
    );
}

/// `wallpaper_only` assigns and paints but must not publish a palette or
/// announce one.
#[test]
fn wallpaper_only_publishes_nothing() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let reply: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1",
                   "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(reply["wallpaper_only"], json!(true));
    assert_eq!(reply["palette"], json!(false), "{reply}");
    assert_eq!(reply["theme"], json!(false), "{reply}");
    assert!(
        !sb.palette_json().exists(),
        "a skipped palette was exported"
    );
    assert!(!sb.root.join("out/gtk-3.0/gtk.css").exists());

    let notes = subscribe_and_collect(&sb, &[], || {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2",
                       "wallpaper_only": true}),
            )
            .unwrap();
    });
    assert!(
        notes
            .iter()
            .all(|n| n["method"] != json!("palette.changed")),
        "palette.changed published for a skipped palette: {notes:?}"
    );
}

/// The chain emits the three notifications a client waits for.
#[test]
fn events_are_published_in_order_and_filtered() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let notes = subscribe_and_collect(&sb, &[], || {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
            )
            .unwrap();
    });
    let names: Vec<&str> = notes.iter().filter_map(|n| n["method"].as_str()).collect();
    for expected in ["wallpaper.changed", "palette.changed", "theme.changed"] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    assert!(
        names.iter().position(|n| *n == "wallpaper.changed")
            < names.iter().position(|n| *n == "palette.changed"),
        "wallpaper.changed must come before palette.changed: {names:?}"
    );

    // A filter is honoured, not merely accepted.
    let filtered = subscribe_and_collect(&sb, &["theme.changed"], || {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "3"}),
            )
            .unwrap();
    });
    assert!(!filtered.is_empty(), "no events under a filter");
    assert!(
        filtered
            .iter()
            .all(|n| n["method"] == json!("theme.changed")),
        "the filter was ignored: {filtered:?}"
    );
}

fn subscribe_and_collect(sb: &Sandbox, events: &[&str], trigger: impl FnOnce()) -> Vec<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(&sb.sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .unwrap();
    let req = json!({"jsonrpc": "2.0", "id": 1,
                     "method": methods::EVENTS_SUBSCRIBE,
                     "params": {"events": events}});
    writeln!(stream, "{req}").unwrap();
    let mut reader = BufReader::new(stream);
    let mut ack = String::new();
    reader.read_line(&mut ack).unwrap();
    trigger();
    let mut out = Vec::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
            out.push(value);
        }
    }
    out
}

/// Assignments, the exported palette and the sequence number survive a restart.
#[test]
fn state_palette_and_seq_survive_a_restart() {
    let mut sb = Sandbox::start();
    let mut c = sb.client();
    let first: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let seq = first["seq"].as_u64().expect("seq");
    let palette = std::fs::read_to_string(sb.palette_json()).unwrap();

    sb.restart();
    let mut c = sb.client();
    let list: Value = c.call(methods::WALLPAPER_LIST, json!({})).unwrap();
    assert_eq!(
        list["monitors"][0]["workspaces"]["1"],
        json!(sb.wall()),
        "assignments did not survive the restart: {list}"
    );
    // The palette is republished from the assignments at startup, and it is the
    // same palette as before (cache-backed, no re-extraction).
    assert_eq!(
        std::fs::read_to_string(sb.palette_json()).unwrap(),
        palette,
        "the primed palette differs from the published one"
    );
    let next: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "3"}),
        )
        .unwrap();
    assert!(
        next["seq"].as_u64().unwrap() > seq,
        "seq went backwards after a restart: {next} vs {seq}"
    );
}

/// The explicit variant is persisted, survives a restart, and `auto` clears it.
#[test]
fn variant_override_persists_and_auto_restores_the_config() {
    let mut sb = Sandbox::start();
    let mut c = sb.client();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();

    let set: Value = c
        .call(methods::THEME_SET, json!({"variant": "light"}))
        .unwrap();
    assert_eq!(set["override"], json!("light"), "{set}");
    assert_eq!(set["resolved"], json!("light"));
    let published: Value =
        serde_json::from_str(&std::fs::read_to_string(sb.palette_json()).unwrap()).unwrap();
    assert_eq!(published["mode"], json!("light"), "{published}");

    sb.restart();
    let mut c = sb.client();
    let theme: Value = c.call(methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["variant"], json!("light"), "{theme}");
    assert_eq!(theme["override"], json!("light"));

    let auto: Value = c
        .call(methods::THEME_SET, json!({"variant": "auto"}))
        .unwrap();
    assert_eq!(auto["override"], Value::Null, "{auto}");
    let published: Value =
        serde_json::from_str(&std::fs::read_to_string(sb.palette_json()).unwrap()).unwrap();
    assert_eq!(published["mode"], json!("dark"));
}

/// `theme set` before any palette must fail without publishing anything.
#[test]
fn theme_set_without_a_palette_fails_cleanly() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let err = c
        .call(methods::THEME_SET, json!({"variant": "light"}))
        .unwrap_err();
    assert!(err.to_string().contains("no palette"), "{err}");
    assert!(
        !sb.palette_json().exists(),
        "a failed set published a palette"
    );
    assert!(!sb.root.join("out/gtk-3.0/gtk.css").exists());
}

/// The seed sweep must never overwrite an existing assignment.
#[test]
fn only_if_missing_never_clobbers_an_assignment() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let other = sb.root.join("walls/second.png");
    image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 200, 30, 255]))
        .save(&other)
        .unwrap();

    let first: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1",
                   "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(first["applied"].as_array().unwrap().len(), 1);

    let skipped: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": other.display().to_string(), "monitor": "TEST-0",
                   "workspace": "1", "only_if_missing": true, "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(skipped["applied"], json!([]), "{skipped}");
    assert_eq!(skipped["skipped"][0]["reason"], json!("already assigned"));

    let got: Value = c
        .call(
            methods::WALLPAPER_GET,
            json!({"monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(got["entries"][0]["path"], json!(sb.wall()));
}

/// A file that exists but cannot be decoded must be an error, and must not
/// replace the existing assignment (a `set` that failed to paint is not a set).
#[test]
fn an_undecodable_wallpaper_is_an_error_and_keeps_the_assignment() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let empty = sb.root.join("walls/empty.png");
    std::fs::write(&empty, b"").unwrap();
    let err = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": empty.display().to_string(), "monitor": "TEST-0",
                   "workspace": "1"}),
        )
        .unwrap_err();
    match err {
        ipc::IpcError::Remote { code, message, .. } => {
            assert_eq!(code, -32000, "{message}");
            assert!(
                message.contains("decode") || message.contains("empty"),
                "{message}"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
    let got: Value = c
        .call(
            methods::WALLPAPER_GET,
            json!({"monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(got["entries"][0]["path"], json!(sb.wall()));
}

/// A wallpaper path that does not exist is a bad request, not a chain failure.
#[test]
fn a_missing_wallpaper_is_rejected() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let err = c
        .call(methods::WALLPAPER_SET, json!({"path": "/nonexistent.png"}))
        .unwrap_err();
    match err {
        ipc::IpcError::Remote { code, .. } => assert_eq!(code, -32602),
        other => panic!("unexpected error: {other}"),
    }
}

/// An unknown method is a typed error and an unknown transition a bad request.
#[test]
fn protocol_errors_are_typed() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    assert!(c.call("nope.nope", json!({})).is_err());
    let err = c
        .call(methods::WALLPAPER_TRANSITION, json!({"name": "spin"}))
        .unwrap_err();
    match err {
        ipc::IpcError::Remote { code, .. } => assert_eq!(code, -32602),
        other => panic!("unexpected error: {other}"),
    }
    let tr: Value = c
        .call(methods::WALLPAPER_TRANSITION, json!({"name": "fade"}))
        .unwrap();
    assert_eq!(tr["transition"], json!("fade"));
    assert_eq!(tr["easing"], json!("ease-in-out"));
    assert_eq!(tr["duration_ms"], json!(600));
    for field in ["supported_transitions", "supported_easings"] {
        assert!(tr[field].as_array().is_some_and(|a| !a.is_empty()), "{tr}");
    }
    for name in ["zoom", "blur", "wipe", "circle", "split", "none"] {
        let reply: Value = c
            .call(methods::WALLPAPER_TRANSITION, json!({"name": name}))
            .unwrap();
        assert_eq!(reply["transition"], json!(name));
    }
    let err = c
        .call(methods::WALLPAPER_TRANSITION, json!({"easing": "bounce"}))
        .unwrap_err();
    match err {
        ipc::IpcError::Remote { code, .. } => assert_eq!(code, -32602),
        other => panic!("unexpected error: {other}"),
    }
    let eased: Value = c
        .call(methods::WALLPAPER_TRANSITION, json!({"easing": "linear"}))
        .unwrap();
    assert_eq!(eased["easing"], json!("linear"));
    assert_eq!(eased["transition"], json!("none"), "name must be unchanged");
    let current: Value = c.call(methods::WALLPAPER_TRANSITION, json!({})).unwrap();
    assert_eq!(current["transition"], json!("none"));
    assert_eq!(current["easing"], json!("linear"));

    // Duration, easing and transition update atomically and reject invalid
    // values (out of range, wrong type, unknown names) without changing state.
    let before = current.clone();
    for bad in [
        json!({"duration_ms": 49}),
        json!({"duration_ms": 2001}),
        json!({"duration_ms": "600"}),
        json!({"duration_ms": 600.5}),
        json!({"name": 7}),
        json!({"easing": false}),
        json!({"name": "spin"}),
        json!({"easing": "bounce"}),
        json!({"name": "fade", "duration_ms": 20}),
    ] {
        let err = c
            .call(methods::WALLPAPER_TRANSITION, bad.clone())
            .expect_err(&format!("must reject {bad}"));
        match err {
            ipc::IpcError::Remote { code, .. } => assert_eq!(code, -32602, "{bad}"),
            other => panic!("unexpected error for {bad}: {other}"),
        }
        let now: Value = c.call(methods::WALLPAPER_TRANSITION, json!({})).unwrap();
        assert_eq!(now["transition"], before["transition"], "{bad}");
        assert_eq!(now["easing"], before["easing"], "{bad}");
        assert_eq!(now["duration_ms"], before["duration_ms"], "{bad}");
    }
    let updated: Value = c
        .call(
            methods::WALLPAPER_TRANSITION,
            json!({"name": "circle", "easing": "ease-in", "duration_ms": 1000}),
        )
        .unwrap();
    assert_eq!(updated["transition"], json!("circle"));
    assert_eq!(updated["easing"], json!("ease-in"));
    assert_eq!(updated["duration_ms"], json!(1000));
    let partial: Value = c
        .call(methods::WALLPAPER_TRANSITION, json!({"duration_ms": 750}))
        .unwrap();
    assert_eq!(partial["transition"], json!("circle"));
    assert_eq!(partial["easing"], json!("ease-in"));
    assert_eq!(partial["duration_ms"], json!(750));
    let status: Value = c.call(methods::STATUS, json!({})).unwrap();
    assert_eq!(status["animation"]["transition"], json!("circle"));
    assert_eq!(status["animation"]["easing"], json!("ease-in"));
    assert_eq!(status["animation"]["duration_ms"], json!(750));
}

/// Runtime animation settings are written to config.toml atomically (keeping
/// comments and unrelated keys), survive a daemon restart, and explicit values
/// in the file are loaded without being overwritten by defaults.
#[test]
fn animation_settings_persist_and_survive_daemon_restart() {
    let mut sb = Sandbox::start();
    let config_path = sb.root.join("home/.config/lugwall/config.toml");
    let original = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, format!("# keep this comment\n{original}")).unwrap();
    let mut c = sb.client();
    // Explicit transition from the file survives; missing duration/easing use
    // the new defaults.
    let initial: Value = c.call(methods::WALLPAPER_TRANSITION, json!({})).unwrap();
    assert_eq!(initial["transition"], json!("none"));
    assert_eq!(initial["easing"], json!("ease-in-out"));
    assert_eq!(initial["duration_ms"], json!(600));
    let changed: Value = c
        .call(
            methods::WALLPAPER_TRANSITION,
            json!({"name": "wipe", "easing": "linear", "duration_ms": 1250}),
        )
        .unwrap();
    assert_eq!(changed["transition"], json!("wipe"));
    assert_eq!(changed["easing"], json!("linear"));
    assert_eq!(changed["duration_ms"], json!(1250));
    let text = std::fs::read_to_string(&config_path).unwrap();
    assert!(text.contains("# keep this comment"), "{text}");
    assert!(text.contains("transition = \"wipe\""), "{text}");
    assert!(text.contains("duration_ms = 1250"), "{text}");
    assert!(text.contains("easing = \"linear\""), "{text}");
    assert!(
        text.contains("[templates.gtk3]"),
        "unrelated sections lost: {text}"
    );

    // Restart on the same sandbox: the persisted effective values load back.
    sb.restart();
    let mut c = sb.client();
    let restarted: Value = c.call(methods::WALLPAPER_TRANSITION, json!({})).unwrap();
    assert_eq!(restarted["transition"], json!("wipe"));
    assert_eq!(restarted["easing"], json!("linear"));
    assert_eq!(restarted["duration_ms"], json!(1250));
    let status: Value = c.call(methods::STATUS, json!({})).unwrap();
    assert_eq!(status["animation"]["transition"], json!("wipe"));
    assert_eq!(status["animation"]["easing"], json!("linear"));
    assert_eq!(status["animation"]["duration_ms"], json!(1250));
}

/// The user copy wins, and deleting it falls back to the system default.
#[test]
fn user_template_precedence_and_fallback_are_live() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let user = sb.user_templates().join("gtk3.css");

    // Make the user copy identifiable, then render.
    std::fs::write(
        &user,
        "/* mine */\n@define-color bg {{ colors.background.hex }};\n",
    )
    .unwrap();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let rendered = std::fs::read_to_string(sb.root.join("out/gtk-3.0/gtk.css")).unwrap();
    assert!(rendered.starts_with("/* mine */"), "{rendered}");

    // Deleting it falls back to the shipped default instead of failing.
    std::fs::remove_file(&user).unwrap();
    let applied: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2"}),
        )
        .unwrap();
    assert_eq!(applied["theme"], json!(true), "{applied}");
    let rendered = std::fs::read_to_string(sb.root.join("out/gtk-3.0/gtk.css")).unwrap();
    assert!(
        rendered.contains("GTK 3"),
        "fallback did not render: {rendered}"
    );
    assert!(
        !user.exists(),
        "the fallback must not write into the user dir"
    );
}

/// A broken template aborts the whole transactional theme publish and is
/// reported in status; no sibling output is left half-updated.
#[test]
fn a_broken_template_fails_the_theme_transaction() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    std::fs::write(
        sb.user_templates().join("gtk3.css"),
        "bg {{ colors.primry.hex }}\n",
    )
    .unwrap();
    let reply: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(reply["palette"], json!(true), "{reply}");
    assert_eq!(
        reply["theme"],
        json!(false),
        "a typo must fail the theme stage"
    );
    // The transaction aborted before publishing any sibling template.
    assert!(!sb.root.join("out/panel.scss").exists());
    assert!(!sb.root.join("out/color-schemes/lugwall.colors").exists());

    let status: Value = c.call(methods::STATUS, json!({})).unwrap();
    assert_eq!(status["engines"]["theme"], json!("failed"), "{status}");
    let detail = status["last_pipeline"]["theme"]["detail"]
        .as_str()
        .unwrap_or_default();
    assert!(detail.contains("render:fail"), "{detail}");
}

/// The detached start blocks until the daemon is ready, reports startup errors
/// and refuses a socket another daemon owns.
#[test]
fn detached_start_reports_readiness_and_failures() {
    let sb = Sandbox::start();
    // A second instance must fail and say why, leaving the first alone.
    let out = daemon_command(&sb.root, &sb.sock, false).output().unwrap();
    assert!(!out.status.success(), "a second daemon claimed success");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another daemon"),
        "stderr did not name the conflict: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ipc::is_live(&sb.sock), "the running daemon was disturbed");

    // An invalid config fails the detached start with a readable error.
    let root = sb.root.join("invalid");
    std::fs::create_dir_all(root.join("home/.config/lugwall")).unwrap();
    std::fs::write(
        root.join("home/.config/lugwall/config.toml"),
        "[palette]\ncontrast = 9.0\n",
    )
    .unwrap();
    let out = daemon_command(&root, &root.join("run/socket"), false)
        .output()
        .unwrap();
    assert!(!out.status.success(), "an invalid config reported success");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("contrast"),
        "stderr did not explain the failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Readiness waits for the startup palette and paint: the shell starts when
/// `lugwall daemon run` returns, so it must not find a daemon that will repaint
/// over its fallback afterwards. A slow hook makes the order observable.
#[test]
fn detached_start_returns_after_the_startup_chain() {
    let mut sb = Sandbox::start();
    let mut c = sb.client();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    sb.stop();
    let _ = std::fs::remove_file(&sb.sock);
    let _ = std::fs::remove_file(sb.palette_json());

    // A first render with a slow hook keeps the startup chain observable.
    let template = sb.root.join("fixtures/slow.css");
    let output = sb.root.join("out/slow.css");
    std::fs::write(&template, "slow {{ colors.background.hex }}\n").unwrap();
    let config_path = sb.root.join("home/.config/lugwall/config.toml");
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[templates.slow]\ninput_path = \"{}\"\noutput_path = \"{}\"\npost_hook = \"sleep 0.3\"\n",
        template.display(),
        output.display()
    ));
    std::fs::write(&config_path, config).unwrap();

    let start = Instant::now();
    let out = daemon_command(&sb.root, &sb.sock, false).output().unwrap();
    assert!(
        out.status.success(),
        "detached start failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        start.elapsed() >= Duration::from_millis(250),
        "readiness was published before the startup chain finished ({:?})",
        start.elapsed()
    );
    assert!(
        sb.palette_json().exists(),
        "the startup palette was not published before readiness"
    );
    assert!(
        output.exists(),
        "the startup templates were not rendered before readiness"
    );

    let _ = ipc::Client::connect(&sb.sock)
        .and_then(|mut client| client.call(methods::DAEMON_QUIT, json!({})));
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..150 {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

/// The daemon is the main executable in its hidden internal mode. Public
/// lifecycle commands spawn an independent process with that same binary, and
/// `start` is an alias of `run`.
#[test]
fn cli_daemon_lifecycle_spawns_the_same_executable() {
    let mut sb = Sandbox::start();
    sb.stop();
    let _ = std::fs::remove_file(&sb.sock);
    let sock = sb.sock.to_string_lossy().to_string();

    let out = cli(&sb.root, &["--socket", &sock, "daemon", "run"]);
    assert!(
        out.status.success(),
        "detached start failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ipc::is_live(&sb.sock), "daemon socket is not live");

    // The CLI has exited; the daemon keeps running as its own process.
    let out = cli(&sb.root, &["--socket", &sock, "daemon", "status", "--json"]);
    assert!(out.status.success());
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["version"], json!(env!("CARGO_PKG_VERSION")));

    let out = cli(&sb.root, &["--socket", &sock, "daemon", "stop"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait_until("daemon stop", || !ipc::is_live(&sb.sock));

    let out = cli(&sb.root, &["--socket", &sock, "daemon", "start"]);
    assert!(
        out.status.success(),
        "daemon start alias failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ipc::is_live(&sb.sock));

    let out = cli(&sb.root, &["--socket", &sock, "daemon", "restart"]);
    assert!(
        out.status.success(),
        "daemon restart failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ipc::is_live(&sb.sock));
    let out = cli(&sb.root, &["--socket", &sock, "daemon", "status"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = cli(&sb.root, &["--socket", &sock, "daemon", "stop"]);
    assert!(out.status.success());
    wait_until("daemon stop after restart", || !ipc::is_live(&sb.sock));
}

/// Foreground mode stays attached to the spawning CLI process and shuts down
/// cleanly when asked through IPC.
#[test]
fn cli_daemon_foreground_runs_attached() {
    let mut sb = Sandbox::start();
    sb.stop();
    let _ = std::fs::remove_file(&sb.sock);
    let sock = sb.sock.to_string_lossy().to_string();

    let mut child = cli_command(
        &sb.root,
        &["--socket", &sock, "daemon", "run", "--foreground"],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("spawn foreground daemon");
    wait_until("foreground daemon socket", || ipc::is_live(&sb.sock));

    let out = cli(&sb.root, &["--socket", &sock, "daemon", "stop"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait_until("foreground daemon exit", || {
        child.try_wait().ok().flatten().is_some()
    });
    let status = child.wait().unwrap();
    assert!(status.success(), "foreground daemon exit: {status}");
    assert!(!ipc::is_live(&sb.sock));
}

/// A clean quit removes the socket; SIGTERM is a clean shutdown too; a SIGKILLed
/// daemon leaves a stale socket that a restart recovers from.
#[test]
fn shutdown_and_stale_socket_recovery() {
    let mut sb = Sandbox::start();
    {
        let child = sb.daemon.as_ref().unwrap();
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }
    let mut exited = None;
    for _ in 0..100 {
        if let Some(child) = sb.daemon.as_mut() {
            if let Ok(Some(st)) = child.try_wait() {
                exited = Some(st);
                sb.daemon = None;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let exited = exited.expect("daemon did not exit on SIGTERM");
    assert!(
        exited.success(),
        "SIGTERM must be a clean shutdown: {exited}"
    );
    assert!(!sb.sock.exists(), "SIGTERM must remove the socket");

    // SIGKILL: the socket stays, and a fresh start takes it over.
    sb.restart();
    let child = sb.daemon.as_ref().unwrap();
    Command::new("kill")
        .args(["-KILL", &child.id().to_string()])
        .status()
        .unwrap();
    for _ in 0..100 {
        if let Some(child) = sb.daemon.as_mut() {
            if child.try_wait().ok().flatten().is_some() {
                sb.daemon = None;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(sb.sock.exists(), "SIGKILL cannot clean up the socket");
    sb.restart();
    let mut c = sb.client();
    let pong: Value = c.call(methods::PING, json!({})).unwrap();
    assert_eq!(pong, json!({"pong": true}));
}

/// `daemon.reload` re-reads the configuration and repaints.
#[test]
fn reload_applies_a_changed_template_configuration() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let extra = sb.root.join("fixtures/extra.css");
    let extra_out = sb.root.join("out/extra.css");
    std::fs::write(&extra, "extra {{ colors.tertiary.hex }}\n").unwrap();
    let mut config =
        std::fs::read_to_string(sb.root.join("home/.config/lugwall/config.toml")).unwrap();
    config.push_str(&format!(
        "\n[templates.extra]\ninput_path = \"{}\"\noutput_path = \"{}\"\n",
        extra.display(),
        extra_out.display()
    ));
    std::fs::write(sb.root.join("home/.config/lugwall/config.toml"), config).unwrap();

    let reload: Value = c.call(methods::DAEMON_RELOAD, json!({})).unwrap();
    assert_eq!(reload["ok"], json!(true));
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !extra_out.exists() {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        extra_out.exists(),
        "the reload did not render the new entry\n--- log ---\n{}",
        sb.log()
    );
}
