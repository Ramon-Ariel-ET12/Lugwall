use super::*;
fn parse(args: &[&str]) -> Cli {
    let mut full = vec!["lugwall", "--socket", "/nonexistent-lugwall-test.sock"];
    full.extend_from_slice(args);
    Cli::try_parse_from(full).unwrap()
}

/// The CLI is the daemon's whole command surface.
#[test]
fn daemon_lifecycle_verbs_parse() {
    for (argv, expect) in [
        (vec!["daemon", "run"], "run"),
        (vec!["daemon", "start"], "run"),
        (vec!["daemon", "restart"], "restart"),
        (vec!["daemon", "status"], "status"),
        (vec!["daemon", "stop"], "stop"),
    ] {
        let Command::Daemon(d) = parse(&argv).cmd else {
            panic!("{argv:?} is not a daemon command");
        };
        let got = match d.cmd {
            DaemonSub::Run(_) => "run",
            DaemonSub::Restart(_) => "restart",
            DaemonSub::Status => "status",
            DaemonSub::Stop => "stop",
        };
        assert_eq!(got, expect);
    }
    let Command::Daemon(d) = parse(&["daemon", "run", "--foreground"]).cmd else {
        panic!("daemon run is not a daemon command");
    };
    let DaemonSub::Run(args) = d.cmd else {
        panic!("daemon run parsed as another verb");
    };
    assert!(args.foreground);
}

#[test]
fn set_params_shape() {
    let value = set_params(&SetArgs {
        path: PathBuf::from("/a.jpg"),
        monitor: Some("DP-1".into()),
        workspace: None,
        wallpaper_only: false,
        only_if_missing: false,
    })
    .unwrap();
    assert_eq!(value["only_if_missing"], serde_json::json!(false));
    assert_eq!(value["path"], json!("/a.jpg"));
    assert_eq!(value["monitor"], json!("DP-1"));
}

#[cfg(unix)]
#[test]
fn non_utf8_ipc_paths_return_a_usage_error_instead_of_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let args = SetArgs {
        path: PathBuf::from(OsString::from_vec(vec![b'/', 0xff, b'.', b'p', b'n', b'g'])),
        monitor: None,
        workspace: None,
        wallpaper_only: false,
        only_if_missing: false,
    };
    assert_eq!(set_params(&args).unwrap_err(), EXIT_USAGE);
}

#[test]
fn palette_mode_accepts_documented_auto() {
    let config = Config::default();
    assert_eq!(
        request_mode(Some("auto"), &config).unwrap(),
        RequestedMode::Auto
    );
    assert_eq!(
        request_mode(Some("dark"), &config).unwrap(),
        RequestedMode::Dark
    );
    assert!(request_mode(Some("bogus"), &config).is_err());
}

#[test]
fn transition_args_accept_name_and_easing() {
    let cli = parse(&[
        "wallpaper",
        "transition",
        "zoom",
        "--easing",
        "linear",
        "--duration-ms",
        "1000",
    ]);
    let Command::Wallpaper(w) = cli.cmd else {
        panic!("not a wallpaper command");
    };
    let WallpaperSub::Transition(a) = w.cmd else {
        panic!("not a transition command");
    };
    assert_eq!(a.name.as_deref(), Some("zoom"));
    assert_eq!(a.easing.as_deref(), Some("linear"));
    assert_eq!(a.duration_ms, Some(1000));

    let cli = parse(&["wallpaper", "transition", "--duration", "800"]);
    let Command::Wallpaper(w) = cli.cmd else {
        panic!("not a wallpaper command");
    };
    let WallpaperSub::Transition(a) = w.cmd else {
        panic!("not a transition command");
    };
    assert_eq!(a.duration_ms, Some(800));

    let cli = parse(&["wallpaper", "transition"]);
    let Command::Wallpaper(w) = cli.cmd else {
        panic!("not a wallpaper command");
    };
    let WallpaperSub::Transition(a) = w.cmd else {
        panic!("not a transition command");
    };
    assert!(a.name.is_none());
    assert!(a.easing.is_none());
    assert!(a.duration_ms.is_none());
}

#[test]
fn daemon_commands_need_a_socket() {
    let cli = parse(&["status"]);
    assert_eq!(
        dispatch(&cli).unwrap_err(),
        EXIT_UNREACHABLE,
        "status must be reported as unreachable, not as an engine error"
    );
    let cli = parse(&["theme", "set", "blue"]);
    assert_eq!(dispatch(&cli).unwrap_err(), EXIT_USAGE);
    let cli = parse(&["cache", "clear", "bogus"]);
    assert_eq!(dispatch(&cli).unwrap_err(), EXIT_USAGE);
    let cli = parse(&["wallpaper", "transition"]);
    assert_eq!(dispatch(&cli).unwrap_err(), EXIT_UNREACHABLE);
}

#[test]
fn config_path_is_answered_locally() {
    let cli = parse(&["config", "path"]);
    let (_, value) = dispatch(&cli).unwrap();
    assert!(
        value
            .as_str()
            .is_some_and(|p| p.ends_with("lugwall/config.toml")),
        "{value}"
    );
}

#[test]
fn palette_generate_requires_a_source() {
    let cli = parse(&["palette", "generate"]);
    assert_eq!(dispatch(&cli).unwrap_err(), EXIT_USAGE);
    assert!(
        Cli::try_parse_from(["lugwall", "palette", "generate", "/w/a.jpg", "--color", "#000"])
            .is_err(),
        "--color conflicts with a wallpaper path"
    );
}

/// Human output for `config get` shows value and origin, not raw JSON.
#[test]
fn config_get_human_output_shows_origins() {
    let value = json!({"config": {
        "theme.variant_mode": ["true", "default"],
        "palette.scheme": ["vibrant", "env"],
    }});
    let out = render_human("config.get", &value);
    assert!(out.contains("palette.scheme = vibrant (env)"), "{out}");
    assert!(out.contains("theme.variant_mode = true (default)"), "{out}");

    let single = json!({"key": "palette.scheme", "value": "vibrant", "origin": "env"});
    assert_eq!(
        render_human("config.get", &single),
        "palette.scheme = vibrant (env)"
    );
    assert_eq!(
        render_human("config.path", &json!("/home/u/.config/lugwall/config.toml")),
        "/home/u/.config/lugwall/config.toml"
    );
}

#[test]
fn template_list_renders_name_origin_and_destination() {
    let value = json!({
        "templates_dir": "/home/u/.config/lugwall/templates",
        "templates": [
            {"name": "gtk3", "input": "/usr/share/lugwall/templates/gtk3.css",
             "origin": "system", "output": "/home/u/.config/gtk-3.0/gtk.css", "error": null},
            {"name": "waybar", "input": "/t/waybar.css", "origin": "user",
             "output": "/home/u/.config/waybar/colors.css",
             "post_hook": "pkill -USR2 waybar", "error": null},
            {"name": "broken", "input": null, "origin": null, "output": null,
             "error": "template 'broken' not found (looked in /a/broken)"}
        ],
        "defaults": ["gtk3.css", "waybar.css"]
    });
    let out = pretty_templates(&value);
    assert!(
        out.contains("gtk3: /usr/share/lugwall/templates/gtk3.css [system]"),
        "{out}"
    );
    assert!(out.contains("post_hook: pkill -USR2 waybar"), "{out}");
    assert!(out.contains("not found"), "{out}");
    assert!(
        out.contains("available defaults: gtk3.css, waybar.css"),
        "{out}"
    );
    assert!(pretty_templates(&json!({"templates": []})).contains("no templates configured"));
}

#[test]
fn palette_output_mentions_the_json_and_templates() {
    let value = json!({
        "mode": "dark",
        "scheme": "default",
        "source_color": "#4a7ebb",
        "image": "/w/a.jpg",
        "from_cache": true,
        "palette_json": "/home/u/.cache/lugwall/palette.json",
        "templates": {
            "components": [{"name": "render", "ok": true, "detail": "2 templates, 1 written"}],
            "outputs": ["/home/u/.config/gtk-3.0/gtk.css"],
            "written": ["/home/u/.config/gtk-3.0/gtk.css"]
        }
    });
    let out = pretty_palette(&value);
    assert!(out.contains("mode=dark"), "{out}");
    assert!(out.contains("(cached)"), "{out}");
    assert!(
        out.contains("json: /home/u/.cache/lugwall/palette.json"),
        "{out}"
    );
    assert!(out.contains("render: 2 templates, 1 written"), "{out}");
    assert!(
        out.contains("wrote /home/u/.config/gtk-3.0/gtk.css"),
        "{out}"
    );

    // An unchanged render must not claim a write.
    let mut unchanged = value.clone();
    unchanged["templates"]["written"] = json!([]);
    unchanged["templates"]["outputs"] = json!([]);
    let out = pretty_palette(&unchanged);
    assert!(
        !out.contains("wrote"),
        "an unchanged render claimed a write: {out}"
    );
}
use super::commands::*;
