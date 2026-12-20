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

#[path = "integration/cli.rs"]
mod cli;
#[path = "integration/daemon.rs"]
mod daemon;
#[path = "integration/workspace.rs"]
mod workspace;
