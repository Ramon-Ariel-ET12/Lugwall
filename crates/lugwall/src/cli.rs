//! `lugwall` — the command-line interface.
//!
//! Commands split in two:
//!
//! - **local**: palette generation, palette JSON export and inspection,
//!   template listing/rendering/restoring, configuration reads. They run in the
//!   caller's process and need no daemon.
//! - **daemon**: painting a wallpaper, previews, transitions, the light/dark
//!   override, status, cache stats and events. They speak JSON-RPC to the
//!   daemon process, which is the same executable run in its internal
//!   `__daemon` mode.
//!
//! Exit codes: 0 ok, 1 engine error, 2 usage, 3 daemon unreachable.

use commands::{
    config_get, daemon_restart, daemon_run, events, palette_generate, render_human, template_init,
    template_list, template_render, template_restore,
};

use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};

use lugwall_colors::{Applied, Palette, RequestedMode, Source, TemplateEntry};
use lugwall_core::{paths, Config, VariantMode};

use crate::app;

#[derive(Debug, Parser)]
#[command(
    name = "lugwall",
    version,
    about = "Linux wallpaper, palette and template engine"
)]
struct Cli {
    /// Print raw JSON (for scripts).
    #[arg(long, global = true)]
    json: bool,
    /// Configuration file (default: $XDG_CONFIG_HOME/lugwall/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// IPC socket path (default: $XDG_RUNTIME_DIR/lugwall/lugwall.sock).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Paint a wallpaper and publish its palette and templates.
    Set(SetArgs),
    Wallpaper(WallpaperCmd),
    Palette(PaletteCmd),
    Template(TemplateCmd),
    Theme(ThemeCmd),
    /// Daemon status.
    Status,
    Cache(CacheCmd),
    Config(ConfigCmd),
    /// Subscribe to daemon events (prints lines until interrupted).
    Events(EventsArgs),
    Daemon(DaemonCmd),
    /// Re-read the daemon's configuration.
    Reload,
}

#[derive(Debug, Args)]
struct SetArgs {
    path: PathBuf,
    #[arg(short, long)]
    monitor: Option<String>,
    #[arg(short, long)]
    workspace: Option<String>,
    /// Paint only; do not generate a palette or render templates.
    #[arg(long)]
    wallpaper_only: bool,
    /// Seeding helper: do nothing when the workspace already has an assignment.
    #[arg(long)]
    only_if_missing: bool,
}

#[derive(Debug, Args)]
struct WallpaperCmd {
    #[command(subcommand)]
    cmd: WallpaperSub,
}

#[derive(Debug, Subcommand)]
enum WallpaperSub {
    Set(SetArgs),
    Get(GetArgs),
    List,
    Transition(TransitionArgs),
    Preview(PreviewArgs),
    PreviewClear(PreviewClearArgs),
}

#[derive(Debug, Args)]
struct GetArgs {
    #[arg(short, long)]
    monitor: Option<String>,
    #[arg(short, long)]
    workspace: Option<String>,
}

#[derive(Debug, Args)]
struct TransitionArgs {
    name: Option<String>,
    #[arg(long)]
    easing: Option<String>,
    /// Visible animation duration in milliseconds (50..=2000).
    #[arg(long = "duration-ms", alias = "duration")]
    duration_ms: Option<u64>,
}

#[derive(Debug, Args)]
struct PreviewArgs {
    path: PathBuf,
    #[arg(short, long)]
    monitor: Option<String>,
}

#[derive(Debug, Args)]
struct PreviewClearArgs {
    #[arg(short, long)]
    monitor: Option<String>,
}

#[derive(Debug, Args)]
struct PaletteCmd {
    #[command(subcommand)]
    cmd: PaletteSub,
}

#[derive(Debug, Subcommand)]
enum PaletteSub {
    /// Extract colors from a wallpaper (or a color) and publish the palette.
    Generate(GenerateArgs),
    /// Show the exported palette (no image is read).
    Show(ShowArgs),
    /// Render one template string against the exported palette.
    Render(RenderStringArgs),
}

#[derive(Debug, Args)]
struct GenerateArgs {
    /// Wallpaper (image, GIF or video).
    path: Option<PathBuf>,
    /// Use an explicit color instead of an image (#rrggbb or a CSS name).
    #[arg(long, conflicts_with = "path")]
    color: Option<String>,
    /// Palette variant: auto (follow the image), dark or light.
    #[arg(long)]
    mode: Option<String>,
    /// Ignore the palette cache.
    #[arg(long)]
    no_cache: bool,
    /// Export the JSON only; do not render templates.
    #[arg(long)]
    no_templates: bool,
}

#[derive(Debug, Args)]
struct ShowArgs {
    /// Palette JSON (default: the exported palette).
    #[arg(long)]
    path: Option<PathBuf>,
    /// Which assignment to show: dark or light (default: the active one).
    #[arg(long)]
    mode: Option<String>,
}

#[derive(Debug, Args)]
struct RenderStringArgs {
    /// Template source, e.g. 'bg={{ colors.background.hex }}'.
    template: String,
    #[arg(long)]
    path: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct TemplateCmd {
    #[command(subcommand)]
    cmd: TemplateSub,
}

#[derive(Debug, Subcommand)]
enum TemplateSub {
    /// Show every configured template, where it comes from and where it goes.
    List(ListArgs),
    /// Render configured templates from the exported palette.
    Render(TemplateRenderArgs),
    /// Copy the system default templates into your template directory.
    Init(InitArgs),
    /// Put one system default back (overwrites your copy).
    Restore(RestoreArgs),
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Also list the system default templates that are available.
    #[arg(long)]
    defaults: bool,
}

#[derive(Debug, Args)]
struct TemplateRenderArgs {
    /// Only these template names (default: all configured).
    names: Vec<String>,
    /// Palette JSON (default: the exported palette).
    #[arg(long)]
    palette: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Overwrite existing user templates with the default examples.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct RestoreArgs {
    /// Template file name (e.g. gtk3.css) or entry name (e.g. gtk3).
    name: String,
}

#[derive(Debug, Args)]
struct ThemeCmd {
    #[command(subcommand)]
    cmd: ThemeSub,
}

#[derive(Debug, Subcommand)]
enum ThemeSub {
    /// Show the active variant and who owns it.
    Get,
    /// Force a variant (persisted) or return to [theme] variant_mode.
    Set(ThemeSetArgs),
}

#[derive(Debug, Args)]
struct ThemeSetArgs {
    /// auto, dark or light.
    variant: String,
}

#[derive(Debug, Args)]
struct CacheCmd {
    #[command(subcommand)]
    cmd: CacheSub,
}

#[derive(Debug, Subcommand)]
enum CacheSub {
    Info,
    Clear(CacheClearArgs),
}

#[derive(Debug, Args)]
struct CacheClearArgs {
    scope: String,
}

#[derive(Debug, Args)]
struct ConfigCmd {
    #[command(subcommand)]
    cmd: ConfigSub,
}

#[derive(Debug, Subcommand)]
enum ConfigSub {
    Get(ConfigGetArgs),
    /// Print the configuration file path.
    Path,
}

#[derive(Debug, Args)]
struct ConfigGetArgs {
    key: Option<String>,
}

#[derive(Debug, Args)]
struct EventsArgs {
    #[arg(long)]
    event: Vec<String>,
}

#[derive(Debug, Args)]
struct DaemonCmd {
    #[command(subcommand)]
    cmd: DaemonSub,
}

#[derive(Debug, Subcommand)]
enum DaemonSub {
    /// Start the daemon (detached unless --foreground)
    #[command(visible_alias = "start")]
    Run(DaemonRunArgs),
    /// Stop the daemon if it is running, then start it again
    Restart(DaemonRunArgs),
    /// Ask the running daemon for its version, uptime and engine state
    Status,
    /// Stop the running daemon and its native playback decoders
    Stop,
}

#[derive(Debug, Args)]
struct DaemonRunArgs {
    #[arg(long)]
    foreground: bool,
}

/// Where a local command's answer comes from.
type Outcome = Result<(&'static str, Value), i32>;

const EXIT_ENGINE: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_UNREACHABLE: i32 = 3;

fn socket_path(override_: Option<PathBuf>) -> PathBuf {
    override_.unwrap_or_else(crate::ipc::socket_path)
}

fn call(socket: &Path, method: &str, params: Value) -> Result<Value, crate::ipc::IpcError> {
    crate::ipc::Client::connect(socket)?.call(method, params)
}

fn load_config(override_: Option<&Path>) -> Result<(Config, PathBuf), i32> {
    let path = override_
        .map(Path::to_path_buf)
        .unwrap_or_else(Config::default_path);
    match Config::load(&path) {
        Ok(config) => Ok((config, path)),
        Err(e) => {
            eprintln!("lugwall: {e}");
            Err(EXIT_ENGINE)
        }
    }
}

fn request_mode(text: Option<&str>, config: &Config) -> Result<RequestedMode, i32> {
    match text {
        // No flag: whatever the daemon would use, including an explicit
        // `lugwall theme set light|dark` recorded in the state file. Otherwise
        // `palette generate` would flip the variant back on every workspace
        // switch while the daemon keeps the chosen one.
        None => Ok(persisted_mode().unwrap_or_else(|| app::variant_mode(config))),
        Some(text) => match text.to_ascii_lowercase().as_str() {
            "auto" => Ok(RequestedMode::Auto),
            "dark" => Ok(RequestedMode::Dark),
            "light" => Ok(RequestedMode::Light),
            _ => {
                eprintln!("lugwall: --mode must be auto, dark or light");
                Err(EXIT_USAGE)
            }
        },
    }
}

/// The variant override persisted by `lugwall theme set`, if any.
fn persisted_mode() -> Option<RequestedMode> {
    let state = crate::state::AppliedState::load(&paths::state_path()).ok()?;
    match state.variant_override.as_deref() {
        Some("light") => Some(RequestedMode::Light),
        Some("dark") => Some(RequestedMode::Dark),
        _ => None,
    }
}

/// Read the exported palette (or an explicit file).
fn read_palette(path: Option<&Path>) -> Result<Palette, i32> {
    let path = path
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::palette_json_path);
    app::read_palette(&path).map_err(|e| {
        eprintln!("lugwall: {e}");
        if !path.exists() {
            eprintln!("lugwall: run `lugwall palette generate <wallpaper>` first");
        }
        EXIT_ENGINE
    })
}

fn palette_summary(palette: &Palette) -> Value {
    let colors = lugwall_colors::template::flat_colors(palette, None);
    let base16: std::collections::BTreeMap<String, String> = palette
        .active_base16()
        .iter()
        .map(|(k, v)| (k.clone(), v.hex()))
        .collect();
    json!({
        "mode": palette.active_mode.as_str(),
        "scheme": palette.variant,
        "source_color": palette.source.hex(),
        "image": palette.origin.label(),
        "from_cache": palette.from_cache,
        "colors": colors,
        "base16": base16,
        "palette_json": paths::palette_json_path().display().to_string(),
    })
}

fn applied_json(applied: &Applied) -> Value {
    json!({
        "components": applied.components.iter().map(|c|
            json!({"name": c.name, "ok": c.ok, "detail": c.detail})).collect::<Vec<_>>(),
        "outputs": applied.outputs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "changed": applied.changed,
        // The destinations that were actually rewritten, so `wrote …` is not
        // printed for files whose content was already correct.
        "written": applied.written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
    })
}

fn ipc_path(path: &Path) -> Result<String, i32> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        eprintln!("lugwall: path is not valid UTF-8 and cannot be sent over JSON-RPC");
        EXIT_USAGE
    })
}

fn run(cli: Cli) -> i32 {
    // `daemon run`/`daemon start` and `daemon restart` manage the process;
    // they need no socket RPC.
    if let Command::Daemon(d) = &cli.cmd {
        match &d.cmd {
            DaemonSub::Run(args) => return daemon_run(args, cli.socket, cli.config),
            DaemonSub::Restart(args) => return daemon_restart(args, cli.socket, cli.config),
            _ => {}
        }
    }
    let outcome = dispatch(&cli);
    match outcome {
        Ok((method, value)) => {
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&value).unwrap());
            } else {
                println!("{}", render_human(method, &value));
            }
            0
        }
        Err(code) => code,
    }
}

fn dispatch(cli: &Cli) -> Outcome {
    let sock = socket_path(cli.socket.clone());
    let config_override = cli.config.as_deref();
    match &cli.cmd {
        Command::Set(a) => remote(&sock, crate::ipc::methods::WALLPAPER_SET, set_params(a)?),
        Command::Wallpaper(w) => match &w.cmd {
            WallpaperSub::Set(a) => {
                remote(&sock, crate::ipc::methods::WALLPAPER_SET, set_params(a)?)
            }
            WallpaperSub::Get(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_GET,
                json!({"monitor": a.monitor, "workspace": a.workspace}),
            ),
            WallpaperSub::List => remote(&sock, crate::ipc::methods::WALLPAPER_LIST, json!({})),
            WallpaperSub::Transition(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_TRANSITION,
                json!({
                    "name": a.name,
                    "easing": a.easing,
                    "duration_ms": a.duration_ms
                }),
            ),
            WallpaperSub::Preview(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_PREVIEW,
                json!({"monitor": a.monitor, "path": ipc_path(&a.path)?}),
            ),
            WallpaperSub::PreviewClear(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_PREVIEW_CLEAR,
                json!({"monitor": a.monitor}),
            ),
        },
        Command::Palette(p) => match &p.cmd {
            PaletteSub::Generate(a) => palette_generate(config_override, a),
            PaletteSub::Show(a) => {
                let palette = read_palette(a.path.as_deref())?;
                let mode = match a.mode.as_deref() {
                    None => None,
                    Some(text) => match lugwall_colors::Mode::parse(text) {
                        Some(mode) => Some(mode),
                        None => {
                            eprintln!("lugwall: --mode must be dark or light");
                            return Err(EXIT_USAGE);
                        }
                    },
                };
                let colors = lugwall_colors::template::flat_colors(&palette, mode);
                let base16: std::collections::BTreeMap<String, String> = palette
                    .base16_for(mode.unwrap_or(palette.active_mode))
                    .iter()
                    .map(|(k, v)| (k.clone(), v.hex()))
                    .collect();
                Ok((
                    "palette.show",
                    json!({
                        "mode": mode.unwrap_or(palette.active_mode).as_str(),
                        "scheme": palette.variant,
                        "source_color": palette.source.hex(),
                        "image": palette.origin.label(),
                        "colors": colors,
                        "base16": base16,
                    }),
                ))
            }
            PaletteSub::Render(a) => {
                let palette = read_palette(a.path.as_deref())?;
                match lugwall_colors::template::render_string(&palette, &a.template) {
                    Ok(output) => Ok(("palette.render", json!({"output": output}))),
                    Err(e) => {
                        eprintln!("lugwall: {e}");
                        Err(EXIT_ENGINE)
                    }
                }
            }
        },
        Command::Template(t) => match &t.cmd {
            TemplateSub::List(a) => template_list(config_override, a),
            TemplateSub::Render(a) => template_render(config_override, a, cli.json),
            TemplateSub::Init(a) => template_init(config_override, a),
            TemplateSub::Restore(a) => template_restore(config_override, a),
        },
        Command::Theme(t) => match &t.cmd {
            ThemeSub::Get => remote(&sock, crate::ipc::methods::THEME_GET, json!({})),
            ThemeSub::Set(a) => {
                if VariantMode::parse(&a.variant).is_none()
                    && !matches!(a.variant.as_str(), "auto" | "dark" | "light")
                {
                    eprintln!("lugwall: variant must be auto, dark or light");
                    return Err(EXIT_USAGE);
                }
                remote(
                    &sock,
                    crate::ipc::methods::THEME_SET,
                    json!({"variant": a.variant}),
                )
            }
        },
        Command::Status => remote(&sock, crate::ipc::methods::STATUS, json!({})),
        Command::Cache(c) => match &c.cmd {
            CacheSub::Info => remote(&sock, crate::ipc::methods::CACHE_INFO, json!({})),
            CacheSub::Clear(a) => {
                if !matches!(a.scope.as_str(), "palette" | "posters" | "all") {
                    eprintln!("lugwall: scope must be palette|posters|all");
                    return Err(EXIT_USAGE);
                }
                remote(
                    &sock,
                    crate::ipc::methods::CACHE_CLEAR,
                    json!({"scope": a.scope}),
                )
            }
        },
        Command::Config(c) => match &c.cmd {
            ConfigSub::Get(a) => config_get(config_override, a),
            // Answered locally: it is a property of the caller's environment.
            ConfigSub::Path => Ok((
                "config.path",
                json!(config_override
                    .map(Path::to_path_buf)
                    .unwrap_or_else(Config::default_path)
                    .display()
                    .to_string()),
            )),
        },
        Command::Events(a) => events(&sock, a),
        Command::Daemon(d) => match &d.cmd {
            DaemonSub::Status => remote(&sock, crate::ipc::methods::STATUS, json!({})),
            DaemonSub::Stop => remote(&sock, crate::ipc::methods::DAEMON_QUIT, json!({})),
            DaemonSub::Run(_) | DaemonSub::Restart(_) => {
                unreachable!("handled in run()")
            }
        },
        Command::Reload => remote(&sock, crate::ipc::methods::DAEMON_RELOAD, json!({})),
    }
}

fn remote(socket: &Path, method: &'static str, params: Value) -> Outcome {
    call(socket, method, params)
        .map(|value| (method, value))
        .map_err(|e| match e {
            crate::ipc::IpcError::Unreachable(_) => {
                eprintln!(
                    "lugwall: daemon unreachable at {} (start it with `lugwall daemon run`)",
                    socket.display()
                );
                EXIT_UNREACHABLE
            }
            crate::ipc::IpcError::Remote { message, .. } => {
                eprintln!("lugwall: {message}");
                EXIT_ENGINE
            }
            other => {
                eprintln!("lugwall: {other}");
                EXIT_ENGINE
            }
        })
}

fn set_params(a: &SetArgs) -> Result<Value, i32> {
    Ok(json!({
        "path": ipc_path(&a.path)?,
        "monitor": a.monitor,
        "workspace": a.workspace,
        "wallpaper_only": a.wallpaper_only,
        "only_if_missing": a.only_if_missing,
    }))
}

pub fn main() {
    // The hidden internal daemon mode bypasses clap and the public command
    // handlers: it is a transport entry point for the spawned daemon process.
    let mut args = std::env::args_os();
    let _ = args.next();
    if args.next().as_deref() == Some(std::ffi::OsStr::new("__daemon")) {
        // Keep the remaining arguments as native OS strings: path options may
        // contain non-UTF-8 bytes on Unix and must reach the daemon unchanged.
        crate::daemon::main(args);
        return;
    }
    let cli = Cli::parse();
    std::process::exit(run(cli));
}

mod commands;
#[cfg(test)]
mod tests;
