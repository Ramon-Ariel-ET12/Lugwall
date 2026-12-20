use super::*;

// ---------------------------------------------------------------------------
// CLI: the local commands need no daemon
// ---------------------------------------------------------------------------

#[test]
fn cli_generates_a_palette_without_a_daemon() {
    let mut sb = Sandbox::start();
    sb.stop();
    let out = cli(&sb.root, &["palette", "generate", &sb.wall(), "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["mode"], json!("dark"));
    assert!(!value["source_color"].as_str().unwrap().is_empty());
    assert!(sb.palette_json().is_file(), "palette.json was not exported");
    // Templates were rendered as part of the generate.
    assert!(sb.root.join("out/gtk-3.0/gtk.css").is_file());
}

#[test]
fn cli_renders_templates_from_an_existing_palette_without_extraction() {
    let mut sb = Sandbox::start();
    sb.stop();
    let generate = cli(&sb.root, &["palette", "generate", &sb.wall(), "--json"]);
    assert!(generate.status.success());
    let json = sb.palette_json();
    let before = std::fs::metadata(&json).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));

    // The wallpaper is gone: rendering must not need it.
    std::fs::remove_file(sb.wall()).unwrap();
    let rendered = cli(&sb.root, &["template", "render", "--json"]);
    assert!(
        rendered.status.success(),
        "{}",
        String::from_utf8_lossy(&rendered.stderr)
    );
    let value: Value = serde_json::from_slice(&rendered.stdout).unwrap();
    assert_eq!(value["mode"], json!("dark"));
    assert!(
        value["components"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["ok"] == json!(true)),
        "{value}"
    );

    // The exported JSON is untouched: no extraction, no rewrite.
    assert_eq!(
        std::fs::metadata(&json).unwrap().modified().unwrap(),
        before,
        "rendering rewrote the palette JSON"
    );
    // A CLI-rendered string uses the same palette.
    let out = cli(
        &sb.root,
        &["palette", "render", "primary={{ colors.primary.hex }}"],
    );
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("primary=#"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn cli_lists_restores_and_seeds_templates() {
    let mut sb = Sandbox::start();
    sb.stop();

    // Start from an empty user directory so the entries resolve to the shipped
    // defaults (the daemon seeded a copy at startup).
    let _ = std::fs::remove_dir_all(sb.user_templates());
    let listed = cli(&sb.root, &["template", "list", "--defaults", "--json"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let value: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let names: Vec<&str> = value["defaults"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "gtk3.css",
        "gtk4.css",
        "kde.colors",
        "waybar.css",
        "zellij.kdl",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    let entries = value["templates"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "{value}");
    let gtk3 = entries.iter().find(|e| e["name"] == json!("gtk3")).unwrap();
    assert_eq!(gtk3["origin"], json!("system"));

    // A clean user directory is seeded by init; a second init skips everything.
    let seeded = cli(&sb.root, &["template", "init", "--json"]);
    assert!(seeded.status.success());
    let value: Value = serde_json::from_slice(&seeded.stdout).unwrap();
    assert!(value["copied"].as_array().unwrap().len() >= 15, "{value}");
    let again = cli(&sb.root, &["template", "init", "--json"]);
    let value: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(value["copied"], json!([]));
    assert!(!value["skipped"].as_array().unwrap().is_empty());

    // Restore puts a default back over an edited copy.
    let user = sb.user_templates().join("gtk3.css");
    std::fs::write(&user, "/* edited */\n").unwrap();
    let restored = cli(&sb.root, &["template", "restore", "gtk3", "--json"]);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert!(
        std::fs::read_to_string(&user).unwrap().contains("GTK 3"),
        "restore did not put the default back"
    );
    let missing = cli(&sb.root, &["template", "restore", "nope"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("not found"));
}

/// A missing system-wide default is a clear, actionable error — never a silent
/// empty file.
#[test]
fn a_missing_template_is_a_clear_error() {
    let mut sb = Sandbox::start();
    sb.stop();
    let _ = std::fs::remove_dir_all(sb.user_templates());
    let out = Command::new(env!("CARGO_BIN_EXE_lugwall"))
        .args(["template", "list", "--json"])
        .env("HOME", sb.root.join("home"))
        .env("XDG_CONFIG_HOME", sb.root.join("home/.config"))
        .env("XDG_CACHE_HOME", sb.root.join("cache"))
        .env("LUGWALL_SYSTEM_TEMPLATES_DIR", sb.root.join("nothing-here"))
        .env(
            "LUGWALL_TEMPLATES_DIR",
            sb.root.join("home/.config/lugwall/templates"),
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "listing must still answer");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let gtk3 = value["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == json!("gtk3"))
        .unwrap();
    let error = gtk3["error"].as_str().unwrap_or_default();
    assert!(error.contains("not found"), "{error}");
    assert!(
        error.contains("templates"),
        "the error names no directory: {error}"
    );

    // Rendering reports it per template instead of failing everything.
    let rendered = Command::new(env!("CARGO_BIN_EXE_lugwall"))
        .args(["palette", "generate", &sb.wall(), "--json"])
        .env("HOME", sb.root.join("home"))
        .env("XDG_CONFIG_HOME", sb.root.join("home/.config"))
        .env("XDG_CACHE_HOME", sb.root.join("cache"))
        .env("LUGWALL_SYSTEM_TEMPLATES_DIR", sb.root.join("nothing-here"))
        .env(
            "LUGWALL_TEMPLATES_DIR",
            sb.root.join("home/.config/lugwall/templates"),
        )
        .output()
        .unwrap();
    assert!(
        rendered.status.success(),
        "the palette itself must still work"
    );
    let value: Value = serde_json::from_slice(&rendered.stdout).unwrap();
    let render = value["templates"]["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == json!("render"))
        .unwrap();
    assert_eq!(render["ok"], json!(false), "{render}");
}

#[test]
fn cli_config_get_reports_value_and_origin() {
    let mut sb = Sandbox::start();
    sb.stop();
    let out = cli(
        &sb.root,
        &["config", "get", "wallpaper.transition", "--json"],
    );
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["value"], json!("none"));
    assert!(
        value["origin"].as_str().unwrap().starts_with("file:"),
        "{value}"
    );
    let typed = cli(&sb.root, &["config", "get", "theme.gtkk"]);
    assert!(!typed.status.success(), "a typo must fail");
    let path = cli(&sb.root, &["config", "path", "--json"]);
    let value: Value = serde_json::from_slice(&path.stdout).unwrap();
    assert!(value.as_str().unwrap().ends_with("lugwall/config.toml"));
}

/// The hidden `__daemon` mode takes transport options only: the error for the
/// old `run` verb points at the public command that does exist.
#[test]
fn the_internal_daemon_rejects_a_command_verb() {
    let out = Command::new(env!("CARGO_BIN_EXE_lugwall"))
        .args(["__daemon", "run"])
        .output()
        .expect("run lugwall __daemon");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unexpected argument 'run'"), "{stderr}");
    assert!(stderr.contains("lugwall daemon run"), "{stderr}");

    let help = Command::new(env!("CARGO_BIN_EXE_lugwall"))
        .args(["__daemon", "--help"])
        .output()
        .expect("lugwall __daemon --help");
    assert!(help.status.success());
    let usage =
        String::from_utf8_lossy(&help.stderr).to_string() + &String::from_utf8_lossy(&help.stdout);
    assert!(usage.contains("lugwall __daemon [--foreground]"), "{usage}");
    // No public verb in the usage line: the internal mode is not a CLI.
    assert!(!usage.contains("lugwall __daemon run"), "{usage}");
}

/// The daemon commands report an unreachable daemon with exit code 3.
#[test]
fn cli_reports_an_unreachable_daemon() {
    let mut sb = Sandbox::start();
    sb.stop();
    let out = cli(&sb.root, &["status"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unreachable"));
    // The CLI is the interface: it tells you how to start the daemon instead of
    // naming a second binary at the user.
    assert!(stderr.contains("lugwall daemon run"));
}
