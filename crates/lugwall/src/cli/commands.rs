use super::*;

pub(crate) fn palette_generate(config_override: Option<&Path>, args: &GenerateArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let mode = request_mode(args.mode.as_deref(), &config)?;
    let source = match (&args.path, &args.color) {
        (Some(path), None) => Source::Image(path.clone()),
        (None, Some(color)) => Source::Color(color.clone()),
        (None, None) => {
            eprintln!("lugwall: pass a wallpaper path or --color <HEX>");
            return Err(EXIT_USAGE);
        }
        (Some(_), Some(_)) => unreachable!("clap conflicts_with"),
    };
    // `--no-cache` skips the palette cache for this call; otherwise the
    // configured `[palette] cache` decides.
    let cache = if args.no_cache { Some(false) } else { None };
    let palette = match app::generate(&config, source, mode, cache) {
        Ok(palette) => palette,
        Err(e) => {
            eprintln!("lugwall: {e}");
            return Err(EXIT_ENGINE);
        }
    };
    let mut summary = palette_summary(&palette);
    if args.no_templates {
        let json_path = paths::palette_json_path();
        if let Err(e) = palette.export(&json_path) {
            eprintln!("lugwall: cannot export {}: {e}", json_path.display());
            return Err(EXIT_ENGINE);
        }
    } else {
        // One transaction publishes palette.json together with the templates
        // (matching the daemon path) instead of two independent writes.
        let published = app::publish(&config, &palette);
        summary["templates"] = json!({
            "components": published.components.iter().map(|c|
                json!({"name": c.name, "ok": c.ok, "detail": c.detail})).collect::<Vec<_>>(),
            "outputs": published.outputs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "changed": published.changed,
            "written": published.written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        });
    }
    Ok(("palette.generate", summary))
}

pub(crate) fn template_list(config_override: Option<&Path>, args: &ListArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let catalog = app::catalog(&config);
    let entries = app::template_entries(&config);
    let infos = lugwall_colors::template::list(&entries, &catalog);
    let mut out = json!({
        "templates_dir": catalog.user_dir().display().to_string(),
        "system_dirs": catalog.system_dirs().iter().map(|d| d.display().to_string()).collect::<Vec<_>>(),
        "templates": infos.iter().map(|i| json!({
            "name": i.name,
            "input": i.input.as_ref().map(|p| p.display().to_string()),
            "origin": i.origin.map(|o| o.as_str()),
            "output": i.output.as_ref().map(|p| p.display().to_string()),
            "pre_hook": i.pre_hook,
            "post_hook": i.post_hook,
            "error": i.error,
        })).collect::<Vec<_>>(),
    });
    if args.defaults {
        out["defaults"] = json!(catalog
            .system_files()
            .iter()
            .map(|f| f.file.clone())
            .collect::<Vec<_>>());
    }
    Ok(("template.list", out))
}

pub(crate) fn template_render(
    config_override: Option<&Path>,
    args: &TemplateRenderArgs,
    _json: bool,
) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let palette = read_palette(args.palette.as_deref())?;
    let mut entries: Vec<TemplateEntry> = app::template_entries(&config);
    if !args.names.is_empty() {
        let wanted: Vec<&str> = args.names.iter().map(String::as_str).collect();
        let missing: Vec<&str> = wanted
            .iter()
            .copied()
            .filter(|name| !entries.iter().any(|e| e.name == *name))
            .collect();
        if !missing.is_empty() {
            eprintln!(
                "lugwall: no such template entry: {} (see `lugwall template list`)",
                missing.join(", ")
            );
            return Err(EXIT_USAGE);
        }
        entries.retain(|e| wanted.contains(&e.name.as_str()));
    }
    let applied = lugwall_colors::apply_in(
        &entries,
        &app::catalog(&config),
        &palette,
        Some(&config.config_dir()),
    );
    let mut out = applied_json(&applied);
    out["mode"] = json!(palette.active_mode.as_str());
    Ok(("template.render", out))
}

pub(crate) fn template_init(config_override: Option<&Path>, args: &InitArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let catalog = app::catalog(&config);
    let seeded = catalog.seed(args.force);
    if !seeded.errors.is_empty() {
        for error in &seeded.errors {
            eprintln!("lugwall: {error}");
        }
        return Err(EXIT_ENGINE);
    }
    Ok((
        "template.init",
        json!({
            "templates_dir": catalog.user_dir().display().to_string(),
            "copied": seeded.copied.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "skipped": seeded.skipped.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        }),
    ))
}

pub(crate) fn template_restore(config_override: Option<&Path>, args: &RestoreArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let catalog = app::catalog(&config);
    match catalog.restore(&args.name) {
        Ok(path) => Ok((
            "template.restore",
            json!({"restored": path.display().to_string()}),
        )),
        Err(e) => {
            eprintln!("lugwall: {e}");
            Err(EXIT_ENGINE)
        }
    }
}

pub(crate) fn config_get(config_override: Option<&Path>, args: &ConfigGetArgs) -> Outcome {
    let (config, path) = load_config(config_override)?;
    let view = config.effective_view(&path);
    match &args.key {
        Some(key) => match view.get(key) {
            Some((value, origin)) => Ok((
                "config.get",
                json!({"key": key, "value": value, "origin": origin}),
            )),
            None => {
                eprintln!("lugwall: unknown config key '{key}'");
                Err(EXIT_USAGE)
            }
        },
        None => Ok(("config.get", json!({"config": view}))),
    }
}

/// Render one JSON-RPC reply whose shape the CLI knows.
pub(crate) fn render_human(method: &str, value: &Value) -> String {
    match method {
        crate::ipc::methods::STATUS => {
            let up = value.get("uptime_s").and_then(Value::as_u64).unwrap_or(0);
            let engines = value.get("engines");
            let graphics = value.get("graphics");
            let renderer = graphics
                .and_then(|g| g.get("selected"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let presentation = graphics
                .and_then(|g| g.get("presentation"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let device = graphics
                .and_then(|g| g.get("device"))
                .and_then(Value::as_str)
                .map(|name| format!(" ({name})"))
                .unwrap_or_default();
            let wallpaper_state = engines
                .and_then(|e| e.get("wallpaper"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let wallpaper_backend = engines
                .and_then(|e| e.get("wallpaper_backend"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let animation = value.get("animation");
            let animation_line = animation
                .map(|a| {
                    format!(
                        "\nanimation: {} / {} / {}ms",
                        a.get("transition").and_then(Value::as_str).unwrap_or("?"),
                        a.get("easing").and_then(Value::as_str).unwrap_or("?"),
                        a.get("duration_ms").and_then(Value::as_u64).unwrap_or(0),
                    )
                })
                .unwrap_or_default();
            format!(
                "lugwall {} · daemon up {}s · degraded: {}\nwallpaper: {wallpaper_state} ({wallpaper_backend}){animation_line}\ngraphics: {renderer}{device} · presentation: {presentation}\ncolor: {}\ntheme: {}\nlast pipeline seq: {}",
                value.get("version").and_then(Value::as_str).unwrap_or("?"),
                up,
                value.get("degraded").and_then(Value::as_bool).unwrap_or(false),
                engines.and_then(|e| e.get("color")).and_then(Value::as_str).unwrap_or("?"),
                engines.and_then(|e| e.get("theme")).and_then(Value::as_str).unwrap_or("?"),
                value.pointer("/last_pipeline/seq").and_then(Value::as_u64).unwrap_or(0),
            )
        }
        crate::ipc::methods::WALLPAPER_SET => pretty_set(value),
        crate::ipc::methods::WALLPAPER_GET => pretty_entries(value),
        crate::ipc::methods::WALLPAPER_LIST => pretty_monitors(value),
        crate::ipc::methods::WALLPAPER_TRANSITION => format!(
            "transition={} easing={} duration={}ms",
            value.get("transition").and_then(Value::as_str).unwrap_or("?"),
            value.get("easing").and_then(Value::as_str).unwrap_or("?"),
            value
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        crate::ipc::methods::THEME_GET => {
            let variant = value.get("variant").and_then(Value::as_str).unwrap_or("?");
            match value.get("override").and_then(Value::as_str) {
                Some(explicit) => format!("variant={variant} (explicit override: {explicit})"),
                None => format!(
                    "variant={variant} (mode: {})",
                    value
                        .get("variant_mode")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                ),
            }
        }
        crate::ipc::methods::THEME_SET => format!(
            "variant={} resolved={} override={}",
            value.get("variant").and_then(Value::as_str).unwrap_or("?"),
            value.get("resolved").and_then(Value::as_str).unwrap_or("?"),
            value
                .get("override")
                .and_then(Value::as_str)
                .unwrap_or("(config)"),
        ),
        "config.get" => pretty_config(value),
        "config.path" => value.as_str().unwrap_or("?").to_string(),
        "palette.generate" => pretty_palette(value),
        "palette.show" => pretty_colors(value),
        "palette.render" => value
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "template.list" => pretty_templates(value),
        "template.render" => pretty_applied(value),
        "template.init" => pretty_seeded(value),
        "template.restore" => format!(
            "restored {}",
            value.get("restored").and_then(Value::as_str).unwrap_or("?")
        ),
        crate::ipc::methods::CACHE_INFO => format!(
            "palette cache: {} entries ({} bytes) · posters: {} ({} bytes) · palette.json: {} bytes · state: {} bytes",
            value.pointer("/palette/entries").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/palette/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/posters/entries").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/posters/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/palette_json/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.get("state_bytes").and_then(Value::as_u64).unwrap_or(0),
        ),
        _ => serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
    }
}

/// `lugwall set`: which outputs changed, and whether the chain followed.
pub(crate) fn pretty_set(value: &Value) -> String {
    let applied = value
        .get("applied")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| {
                    Some(format!(
                        "{} ws {}",
                        e.get("monitor")?.as_str()?,
                        e.get("workspace")?.as_str()?
                    ))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let skipped = value
        .get("skipped")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.get("reason").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if !skipped.is_empty() {
        return format!("skipped: {skipped}");
    }
    if value
        .get("wallpaper_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return format!("applied {applied} (wallpaper only)");
    }
    format!(
        "applied {applied} · palette: {} · theme: {}",
        match value.get("palette").and_then(Value::as_bool) {
            Some(true) => "ok",
            _ => "failed",
        },
        match value.get("theme").and_then(Value::as_bool) {
            Some(true) => "ok",
            _ => "failed",
        }
    )
}

pub(crate) fn pretty_palette(value: &Value) -> String {
    let mut out = pretty_colors(value);
    out.push_str(&format!(
        "\njson: {}",
        value
            .get("palette_json")
            .and_then(Value::as_str)
            .unwrap_or("?")
    ));
    if let Some(templates) = value.get("templates") {
        out.push('\n');
        out.push_str(&pretty_applied(templates));
    }
    out
}

pub(crate) fn pretty_colors(value: &Value) -> String {
    format!(
        "mode={} scheme={} source={} image={}{}",
        value.get("mode").and_then(Value::as_str).unwrap_or("?"),
        value.get("scheme").and_then(Value::as_str).unwrap_or("?"),
        value
            .get("source_color")
            .and_then(Value::as_str)
            .unwrap_or("?"),
        value.get("image").and_then(Value::as_str).unwrap_or("?"),
        match value.get("from_cache").and_then(Value::as_bool) {
            Some(true) => " (cached)",
            _ => "",
        }
    )
}

pub(crate) fn pretty_applied(value: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(components) = value.get("components").and_then(Value::as_array) {
        for c in components {
            lines.push(format!(
                "{}: {}",
                c.get("name").and_then(Value::as_str).unwrap_or("?"),
                c.get("detail").and_then(Value::as_str).unwrap_or("")
            ));
        }
    }
    if let Some(written) = value.get("written").and_then(Value::as_array) {
        for path in written {
            if let Some(path) = path.as_str() {
                lines.push(format!("  wrote {path}"));
            }
        }
    }
    if lines.is_empty() {
        "(nothing to do)".into()
    } else {
        lines.join("\n")
    }
}

pub(crate) fn pretty_templates(value: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(dir) = value.get("templates_dir").and_then(Value::as_str) {
        lines.push(format!("user templates: {dir}"));
    }
    if let Some(templates) = value.get("templates").and_then(Value::as_array) {
        for t in templates {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("?");
            let input = t
                .get("input")
                .and_then(Value::as_str)
                .unwrap_or("(unresolved)");
            let origin = t.get("origin").and_then(Value::as_str).unwrap_or("-");
            match t.get("error").and_then(Value::as_str) {
                Some(error) => lines.push(format!("{name}: {error}")),
                None => lines.push(format!(
                    "{name}: {input} [{origin}] → {}",
                    t.get("output")
                        .and_then(Value::as_str)
                        .unwrap_or("(include only)")
                )),
            }
            for hook in ["pre_hook", "post_hook"] {
                if let Some(cmd) = t.get(hook).and_then(Value::as_str) {
                    lines.push(format!("    {hook}: {cmd}"));
                }
            }
        }
    }
    if lines.len() <= 1 {
        lines.push(
            "(no templates configured: add a [templates.<name>] entry to config.toml)".into(),
        );
    }
    if let Some(defaults) = value.get("defaults").and_then(Value::as_array) {
        let names: Vec<&str> = defaults.iter().filter_map(Value::as_str).collect();
        if names.is_empty() {
            lines.push(
                "available defaults: none (no system template directory found; see \
                 the Templates guide in the documentation)"
                    .into(),
            );
        } else {
            lines.push(format!("available defaults: {}", names.join(", ")));
        }
    }
    lines.join("\n")
}

pub(crate) fn pretty_seeded(value: &Value) -> String {
    let copied = value
        .get("copied")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let skipped = value
        .get("skipped")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    format!(
        "seeded {copied} templates into {} ({skipped} already present)",
        value
            .get("templates_dir")
            .and_then(Value::as_str)
            .unwrap_or("?")
    )
}

pub(crate) fn pretty_monitors(value: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(monitors) = value.get("monitors").and_then(Value::as_array) {
        for m in monitors {
            let name = m.get("name").and_then(Value::as_str).unwrap_or("?");
            match m.get("workspaces").and_then(Value::as_object) {
                Some(ws) if !ws.is_empty() => {
                    let mut entries: Vec<_> = ws.iter().collect();
                    entries.sort_by_key(|(k, _)| k.parse::<i64>().unwrap_or(i64::MAX));
                    for (workspace, path) in entries {
                        lines.push(format!(
                            "{name} workspace {workspace} → {}",
                            path.as_str().unwrap_or("(unset)")
                        ));
                    }
                }
                _ => lines.push(format!("{name} (no assignments)")),
            }
        }
    }
    if lines.is_empty() {
        return "(no wallpapers set)".into();
    }
    lines.join("\n")
}

/// `(value, origin)` from one `config.get` entry. A single-key query returns an
/// object; the whole-config view serialises `BTreeMap<String, (String, String)>`
/// as `[value, origin]` pairs.
pub(crate) fn config_entry(entry: &Value) -> (&str, &str) {
    if let Some(pair) = entry.as_array() {
        return (
            pair.first().and_then(Value::as_str).unwrap_or("?"),
            pair.get(1).and_then(Value::as_str).unwrap_or("?"),
        );
    }
    (
        entry.get("value").and_then(Value::as_str).unwrap_or("?"),
        entry.get("origin").and_then(Value::as_str).unwrap_or("?"),
    )
}

pub(crate) fn pretty_config(value: &Value) -> String {
    if let Some(key) = value.get("key").and_then(Value::as_str) {
        let (v, origin) = (
            value.get("value").and_then(Value::as_str).unwrap_or("?"),
            value.get("origin").and_then(Value::as_str).unwrap_or("?"),
        );
        return format!("{key} = {v} ({origin})");
    }
    let Some(config) = value.get("config").and_then(Value::as_object) else {
        return serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    };
    config
        .iter()
        .map(|(key, entry)| {
            let (v, origin) = config_entry(entry);
            format!("{key} = {v} ({origin})")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn pretty_entries(value: &Value) -> String {
    let entries = value.get("entries").and_then(Value::as_array);
    if let Some(entries) = entries {
        let mut lines = Vec::new();
        for e in entries {
            lines.push(format!(
                "{} workspace {} → {}",
                e.get("monitor").and_then(Value::as_str).unwrap_or("?"),
                e.get("workspace").and_then(Value::as_str).unwrap_or("?"),
                e.get("path").and_then(Value::as_str).unwrap_or("(unset)")
            ));
        }
        if lines.is_empty() {
            return "(no wallpapers set)".into();
        }
        return lines.join("\n");
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

pub(crate) fn events(socket: &Path, args: &EventsArgs) -> Outcome {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket).map_err(|_| {
        eprintln!("lugwall: daemon unreachable at {}", socket.display());
        EXIT_UNREACHABLE
    })?;
    let req = json!({"jsonrpc": "2.0", "id": 1,
        "method": crate::ipc::methods::EVENTS_SUBSCRIBE,
        "params": {"events": args.event}});
    writeln!(stream, "{}", req).map_err(|e| {
        eprintln!("lugwall: {e}");
        EXIT_ENGINE
    })?;
    let reader = std::io::BufReader::new(stream);
    for line in std::io::BufRead::lines(reader) {
        match line {
            // The subscribe ack is a response, not an event: printing it as the
            // first line breaks scripts that parse every line as a notification.
            Ok(l) => match serde_json::from_str::<Value>(&l) {
                Ok(v) if v.get("result").is_some() || v.get("error").is_some() => {}
                _ => println!("{l}"),
            },
            Err(_) => break,
        }
    }
    Ok(("events", json!({})))
}

/// Stop the daemon if it is running, then start it again. The stop is
/// best-effort: a restart must also work when nothing was running.
pub(crate) fn daemon_restart(
    args: &DaemonRunArgs,
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
) -> i32 {
    let sock = socket.clone().unwrap_or_else(crate::ipc::socket_path);
    let _ = call(&sock, crate::ipc::methods::DAEMON_QUIT, json!({}));
    // Give the old process time to stop its worker/players and release the
    // exclusive startup lock; `is_live` becomes false as soon as the accept
    // loop stops, so wait on the lock that actually guards the next bind.
    // Shutdown can legitimately wait for a bounded 5 s GPU fence plus the 6 s
    // worker join window.
    for _ in 0..750 {
        if !crate::ipc::startup_lock_busy(&sock) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    daemon_run(args, socket, config)
}

pub(crate) fn daemon_run(
    args: &DaemonRunArgs,
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("lugwall: cannot locate own binary: {e}");
            return EXIT_ENGINE;
        }
    };
    // The daemon is a separate process run by this same executable in its
    // internal `__daemon` mode. Keeping the mode off the public command tree
    // avoids a second binary while preserving detached/foreground behavior.
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__daemon");
    if args.foreground {
        cmd.arg("--foreground");
    }
    if let Some(s) = socket {
        cmd.arg("--socket").arg(s);
    }
    if let Some(c) = config {
        cmd.arg("--config").arg(c);
    }
    // The daemon's background path only exits once the child reported readiness
    // (or a startup error), so its status is the real outcome.
    match cmd.status() {
        Ok(st) if st.success() => 0,
        Ok(st) => st.code().unwrap_or(EXIT_ENGINE),
        Err(e) => {
            eprintln!("lugwall: cannot start the daemon: {e}");
            EXIT_ENGINE
        }
    }
}
