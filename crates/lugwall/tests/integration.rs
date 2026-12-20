//! End-to-end tests for the application layer: the daemon chain, the exported
//! palette, the template distribution and the CLI's local commands.
//!
//! Everything runs in a sandbox: temp HOME/XDG roots, a fake `PATH` for
//! `hyprctl`/`ffmpeg`, and system templates pointed at this repository's
//! `assets/templates`. Nothing touches the host session.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lugwall::ipc::{self, methods};

fn assets() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/templates")
}

/// One sandbox root, its socket and the running daemon.
struct Sandbox {
    root: PathBuf,
    sock: PathBuf,
    daemon: Option<Child>,
}

impl Sandbox {
    fn start() -> Self {
        Self::start_with(|_root| {})
    }

    fn start_with(prepare: impl FnOnce(&Path)) -> Self {
        Self::start_full("#!/bin/sh\nexit 0\n", prepare)
    }

    /// `hyprctl_script` is installed as the fake compositor before the config is
    /// written; `prepare` may add more fixtures.
    fn start_full(hyprctl_script: &str, prepare: impl FnOnce(&Path)) -> Self {
        let root = std::env::temp_dir().join(format!("wf-e2e-{}-{}", std::process::id(), unique()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "home/.config/lugwall",
            "run",
            "cache",
            "fakebin",
            "walls",
            "data",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        fake_bin(&root.join("fakebin"), "hyprctl", hyprctl_script);
        // A video's first frame is not available in the sandbox.
        fake_bin(&root.join("fakebin"), "ffmpeg", "#!/bin/sh\nexit 1\n");

        // Wallpaper fixture: a teal gradient with one vivid patch.
        let wall = root.join("walls/wall.png");
        let mut img = image::RgbImage::new(48, 48);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([40, (100 + x) as u8, (140 + y) as u8]);
        }
        for x in 16..32 {
            for y in 16..32 {
                img.put_pixel(x, y, image::Rgb([200, 50, 70]));
            }
        }
        img.save(&wall).unwrap();

        let config = format!(
            "[wallpaper]\ndir = \"{}\"\ntransition = \"none\"\n\n[palette]\ncache = true\n\n\
             [templates.gtk3]\noutput_path = \"{}\"\n\n\
             [templates.kde]\noutput_path = \"{}\"\n\n\
             [templates.panel]\ninput_path = \"{}\"\noutput_path = \"{}\"\nin_place = true\n",
            root.join("walls/assignments").display(),
            root.join("out/gtk-3.0/gtk.css").display(),
            root.join("out/color-schemes/lugwall.colors").display(),
            root.join("fixtures/panel.scss").display(),
            root.join("out/panel.scss").display(),
        );
        std::fs::create_dir_all(root.join("fixtures")).unwrap();
        std::fs::write(
            root.join("fixtures/panel.scss"),
            "$bg: {{ colors.background.hex }};\n",
        )
        .unwrap();
        std::fs::write(root.join("home/.config/lugwall/config.toml"), config).unwrap();

        prepare(&root);
        let sock = root.join("run/lugwall.sock");
        let daemon = spawn_daemon(&root, &sock);
        Self {
            root,
            sock,
            daemon: Some(daemon),
        }
    }

    fn wall(&self) -> String {
        self.root.join("walls/wall.png").display().to_string()
    }

    fn client(&self) -> ipc::Client {
        ipc::Client::connect(&self.sock).expect("connect to the daemon")
    }

    fn palette_json(&self) -> PathBuf {
        self.root.join("cache/lugwall/palette.json")
    }

    fn user_templates(&self) -> PathBuf {
        self.root.join("home/.config/lugwall/templates")
    }

    /// Stop and start the daemon on the same root: state and outputs must be on
    /// disk, not in memory.
    fn restart(&mut self) {
        self.stop();
        let _ = std::fs::remove_file(&self.sock);
        self.daemon = Some(spawn_daemon(&self.root, &self.sock));
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = ipc::Client::connect(&self.sock)
                .and_then(|mut c| c.call(methods::DAEMON_QUIT, json!({})));
            for _ in 0..100 {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

fn daemon_command(root: &Path, sock: &Path, foreground: bool) -> Command {
    // The daemon is the main executable in its hidden internal mode; it takes
    // transport options only and the CLI is its public interface.
    let mut command = Command::new(env!("CARGO_BIN_EXE_lugwall"));
    command.arg("__daemon");
    if foreground {
        command.arg("--foreground");
    }
    command
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "--config",
            &root
                .join("home/.config/lugwall/config.toml")
                .to_string_lossy(),
            "--state",
            &root.join("cache/state.json").to_string_lossy(),
        ])
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home/.config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        // The shipped examples are the system-wide defaults.
        .env("LUGWALL_SYSTEM_TEMPLATES_DIR", assets())
        .env(
            "LUGWALL_TEMPLATES_DIR",
            root.join("home/.config/lugwall/templates"),
        )
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("fakebin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("LUGWALL_DEBUG", "1")
        // The fake compositor's event socket lives under this signature.
        .env("HYPRLAND_INSTANCE_SIGNATURE", "testsig");
    command
}

fn spawn_daemon(root: &Path, sock: &Path) -> Child {
    let mut child = daemon_command(root, sock, true)
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            std::fs::File::create(root.join("daemon.log")).unwrap(),
        ))
        .spawn()
        .expect("spawn daemon");
    for _ in 0..200 {
        if ipc::is_live(sock) {
            return child;
        }
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "daemon did not come up\n--- log ---\n{}",
        std::fs::read_to_string(root.join("daemon.log")).unwrap_or_default()
    );
}

fn fake_bin(dir: &Path, name: &str, script: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(script.as_bytes()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A sandboxed `lugwall` command builder (same roots as the daemon).
fn cli_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lugwall"));
    command
        .args(args)
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home/.config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("LUGWALL_SYSTEM_TEMPLATES_DIR", assets())
        .env(
            "LUGWALL_TEMPLATES_DIR",
            root.join("home/.config/lugwall/templates"),
        )
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("fakebin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
    command
}

/// A CLI command in the sandbox environment.
fn cli(root: &Path, args: &[&str]) -> std::process::Output {
    cli_command(root, args).output().expect("run lugwall")
}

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
    assert_eq!(tr["easing"], json!("ease-out"));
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
/// 4 -> 3 -> 4 -> 5 -> 6 -> 7 -> 4 must overlap without cancelling, finish on
/// workspace 4, and synchronize the palette/theme for the final destination.
#[test]
fn rapid_workspace_events_overlap_and_finish_on_the_last_workspace() {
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
                            >= baseline_started + 7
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
            && counters["started_transitions"].as_u64().unwrap_or(0) >= baseline_started + 7
            && counters["started_transitions"] == counters["completed_transitions"]
            && counters["released_transitions"] == counters["completed_transitions"]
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
        counters["started_transitions"], counters["completed_transitions"],
        "{status}"
    );
    assert_eq!(
        counters["released_transitions"], counters["completed_transitions"],
        "{status}"
    );
    assert!(
        counters["started_transitions"].as_u64().unwrap() >= baseline_started + 7,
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
