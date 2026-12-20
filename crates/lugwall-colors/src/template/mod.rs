//! Template rendering: the palette context, the color filters, and the
//! render-and-write pass over the configured entries.
//!
//! A template is a UTF-8 text file with `{{ colors.<role>.<format> }}`
//! keywords; where it lives and where the result goes is configuration. The
//! engine itself knows nothing about the technologies the rendered files belong
//! to.
//!
//! Context (and the exported palette JSON — they are the same document):
//!
//! ```json
//! {
//!   "mode": "dark",
//!   "is_dark_mode": true,
//!   "scheme": "default",
//!   "variant": "default",
//!   "image": "/path/to/wallpaper.jpg",
//!   "colors": { "<role>": { "hex": "#…", "hex_stripped": "…", "rgb": "r,g,b",
//!                            "rgba": "r,g,b,1", "hsl": "h,s%,l%", "red": 1,
//!                            "green": 2, "blue": 3,
//!                            "default": { … }, "light": { … }, "dark": { … } } },
//!   "base16": { "base00": { …same shape… }, … },
//!   "source": { …same shape, no modes… }
//! }
//! ```
//!
//! Each color also exposes `default` (the active mode) next to `dark`/`light`,
//! so both `{{ colors.primary.hex }}` and `{{ colors.primary.default.hex }}`
//! work, and a light/dark-agnostic template can read
//! `{{ colors.primary.light.hex }}`.
//!
//! Color filters: `lighten(color, amount?)`, `darken(color, amount?)`,
//! `mix(a, b, t?)`, `text_on(bg)`.

pub mod catalog;
pub mod fs;
pub mod hooks;
pub mod render;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use minijinja::Environment;
use serde_json::{Map, Value};

use crate::palette::Palette;
use crate::rgb::Rgb;
use crate::scheme::Mode;

pub use catalog::{Catalog, Origin, Resolved, Seeded, TemplateFile};
pub use render::{render_hook, TemplateError};

/// One `[templates.<name>]` entry, as the renderer needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateEntry {
    pub name: String,
    /// Explicit source file. `None` = look the name up in the catalog.
    pub input: Option<PathBuf>,
    /// `None` = include-only partial, never written.
    pub output: Option<PathBuf>,
    pub index: i32,
    pub in_place: bool,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
}

/// One stage result of a render pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// What a render pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub components: Vec<Component>,
    /// Every destination that was rendered (changed or already correct).
    pub outputs: Vec<PathBuf>,
    /// The destinations whose bytes were actually rewritten.
    pub written: Vec<PathBuf>,
    /// How many destination files were actually rewritten.
    pub changed: usize,
    /// How many templates rendered (written or include-only).
    pub rendered: usize,
}

impl Applied {
    pub fn all_ok(&self) -> bool {
        self.components.iter().all(|c| c.ok)
    }

    /// Every failure, for status/error reporting.
    pub fn failure_summary(&self) -> String {
        self.components
            .iter()
            .filter(|c| !c.ok)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// A non-template file staged in the same transaction as the theme outputs
/// (the exported palette JSON).
#[derive(Debug, Clone)]
pub struct ExtraOutput {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub component: String,
}

/// One entry as `lugwall template list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateInfo {
    pub name: String,
    pub input: Option<PathBuf>,
    pub origin: Option<Origin>,
    pub output: Option<PathBuf>,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
    pub error: Option<String>,
}

fn color_value(c: &Rgb) -> Value {
    let hex = c.hex();
    let stripped = hex[1..].to_string();
    serde_json::json!({
        "hex": hex,
        "hex_stripped": stripped,
        "rgb": c.rgb_text(),
        "rgba": c.rgba_text(),
        "hsl": c.hsl_text(),
        "red": c.r,
        "green": c.g,
        "blue": c.b,
    })
}

fn role_value(dark: &Rgb, light: &Rgb, active: Mode) -> Value {
    let mut m = Map::new();
    m.insert("light".into(), color_value(light));
    m.insert("dark".into(), color_value(dark));
    let def = match active {
        Mode::Dark => dark,
        Mode::Light => light,
    };
    let flat = color_value(def);
    if let Value::Object(flat) = &flat {
        m.extend(flat.clone());
    }
    // Mode-explicit templates address the active mode through `default`.
    m.insert("default".into(), flat);
    Value::Object(m)
}

/// Build the template context for `palette`.
pub fn context_json(palette: &Palette) -> Value {
    let mut colors = Map::new();
    let mut roles: Vec<&String> = palette.dark.roles.keys().collect();
    roles.sort();
    for role in roles {
        let dark = palette.dark.role(role).unwrap_or(Rgb::new(0, 0, 0));
        let light = palette.light.role(role).unwrap_or(Rgb::new(255, 255, 255));
        colors.insert(role.clone(), role_value(&dark, &light, palette.active_mode));
    }
    let mut base16 = Map::new();
    let mut slots: Vec<&String> = palette.base16.dark.keys().collect();
    slots.sort();
    for slot in slots {
        let dark = palette
            .base16
            .dark
            .get(slot)
            .copied()
            .unwrap_or(Rgb::new(0, 0, 0));
        let light = palette
            .base16
            .light
            .get(slot)
            .copied()
            .unwrap_or(Rgb::new(255, 255, 255));
        base16.insert(slot.clone(), role_value(&dark, &light, palette.active_mode));
    }
    // Templates interpolate this into comments and JSON: a newline inside a
    // file name would break every line-oriented output.
    let label = palette.origin.label().replace(['\n', '\r'], " ");
    let mut doc = serde_json::json!({
        "mode": palette.active_mode.as_str(),
        "is_dark_mode": matches!(palette.active_mode, Mode::Dark),
        "scheme": palette.variant,
        "variant": palette.variant,
        "image": label,
        "wallpaper": label,
        "colors": colors,
        "base16": base16,
        "source": color_value(&palette.source),
    });
    // How the palette was obtained, so a reader can regenerate it.
    if let crate::palette::Origin::Color(color) = &palette.origin {
        if let Some(object) = doc.as_object_mut() {
            object.insert("color".into(), Value::String(color.clone()));
        }
    }
    doc
}

/// The context as a MiniJinja value (converted once per render pass).
pub fn context_value(palette: &Palette) -> minijinja::Value {
    minijinja::Value::from_serialize(context_json(palette))
}

fn parse_filter_color(arg: &str) -> Result<Rgb, minijinja::Error> {
    Rgb::parse(arg).map_err(|_| {
        minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!("bad color '{arg}'"),
        )
    })
}

fn lighten(color: String, amount: Option<f64>) -> Result<String, minijinja::Error> {
    Ok(parse_filter_color(&color)?
        .shift_lightness(amount.unwrap_or(0.1))
        .hex())
}

fn darken(color: String, amount: Option<f64>) -> Result<String, minijinja::Error> {
    Ok(parse_filter_color(&color)?
        .shift_lightness(-amount.unwrap_or(0.1))
        .hex())
}

fn mix(a: String, b: String, t: Option<f64>) -> Result<String, minijinja::Error> {
    Ok(parse_filter_color(&a)?
        .mix(&parse_filter_color(&b)?, t.unwrap_or(0.5))
        .hex())
}

fn text_on(bg: String) -> Result<String, minijinja::Error> {
    Ok(crate::scheme::best_text_on(&parse_filter_color(&bg)?).hex())
}

/// Register the Lugwall color filters on `env`.
pub fn install_filters(env: &mut Environment<'_>) {
    env.add_filter("lighten", lighten);
    env.add_filter("darken", darken);
    env.add_filter("mix", mix);
    env.add_filter("text_on", text_on);
    env.add_filter("shell_quote", |value: String| render::shell_quote(&value));
}

/// Render one template string against the palette context.
///
/// Uses the same strict environment as a configured template, so a typo
/// (`{{ colors.primry.hex }}`) is an error here too instead of an empty string.
pub fn render_string(palette: &Palette, body: &str) -> Result<String, crate::error::ColorError> {
    render::environment()
        .render_str(body, context_value(palette))
        .map_err(|e| crate::error::ColorError::Template(e.to_string()))
}

/// Entries in render order: `index` first, ties by name.
fn ordered(entries: &[TemplateEntry]) -> Vec<&TemplateEntry> {
    let mut ordered: Vec<&TemplateEntry> = entries
        .iter()
        .filter(|e| !e.name.trim().is_empty())
        .collect();
    ordered.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.name.cmp(&b.name)));
    ordered
}

/// A template that could not be resolved or compiled.
struct Job<'a> {
    entry: &'a TemplateEntry,
    error: Option<String>,
}

fn run_hook(
    env: &Environment<'_>,
    ctx: &minijinja::Value,
    hook_env: &[(&str, &str)],
    name: &str,
    when: &str,
    command: &str,
    cwd: Option<&Path>,
) -> Option<String> {
    let expanded = match render_hook(env, name, command, ctx) {
        Ok(expanded) => expanded,
        Err(e) => return Some(format!("{name} {when}_hook: {e}")),
    };
    match hooks::run_env(&expanded, cwd, hook_env) {
        Ok(()) => None,
        Err(detail) => Some(format!("{name} {when}_hook: {detail}: {expanded}")),
    }
}

/// Render every entry against `palette`, publish all destinations as one
/// transactional batch and run the hooks.
///
/// `cwd` is the directory hooks run from (the one holding `config.toml`).
/// Rendering or hook failures abort publication and roll back every file the
/// transaction already replaced, so a failed template cannot leave only part
/// of the theme updated.
pub fn apply(entries: &[TemplateEntry], catalog: &Catalog, palette: &Palette) -> Applied {
    apply_in(entries, catalog, palette, None)
}

/// [`apply`] with an explicit hook working directory (tests, and the daemon
/// passing the config directory).
pub fn apply_in(
    entries: &[TemplateEntry],
    catalog: &Catalog,
    palette: &Palette,
    cwd: Option<&Path>,
) -> Applied {
    apply_in_with_extra(entries, catalog, palette, cwd, &[])
}

/// [`apply_in`] with extra files (the palette JSON) staged and published in the
/// same transaction.
pub fn apply_in_with_extra(
    entries: &[TemplateEntry],
    catalog: &Catalog,
    palette: &Palette,
    cwd: Option<&Path>,
    extra: &[ExtraOutput],
) -> Applied {
    apply_in_impl(
        entries,
        catalog,
        palette,
        cwd,
        extra,
        fs::TransactionFault::None,
    )
}

pub(crate) fn apply_in_impl(
    entries: &[TemplateEntry],
    catalog: &Catalog,
    palette: &Palette,
    cwd: Option<&Path>,
    extra: &[ExtraOutput],
    fault: fs::TransactionFault,
) -> Applied {
    let ctx = context_value(palette);
    let origin_label = palette.origin.label();
    let hook_env = [
        ("LUGWALL_IMAGE", origin_label.as_str()),
        ("LUGWALL_WALLPAPER", origin_label.as_str()),
    ];
    let mut env = render::environment();
    let mut jobs: Vec<Job<'_>> = Vec::new();
    for entry in ordered(entries) {
        match catalog.resolve(entry) {
            Err(e) => jobs.push(Job {
                entry,
                error: Some(e.to_string()),
            }),
            Ok(resolved) => {
                let error = match std::fs::read_to_string(&resolved.path) {
                    Ok(body) => env
                        .add_template_owned(entry.name.clone(), body)
                        .err()
                        .map(|e| format!("{}: {e}", resolved.path.display())),
                    Err(e) => Some(format!("cannot read {}: {e}", resolved.path.display())),
                };
                jobs.push(Job { entry, error });
            }
        }
    }

    // Best-effort sweep of stale transaction residue in directories this pass
    // writes to (transaction temp/backup names contain `.tmp.` and are only
    // removed after 60 s of age by `cleanup_temp_files`).
    let mut touched_dirs: Vec<PathBuf> = Vec::new();
    for item in extra {
        if let Some(parent) = item.path.parent() {
            if !parent.as_os_str().is_empty() && !touched_dirs.iter().any(|d| d == parent) {
                touched_dirs.push(parent.to_path_buf());
            }
        }
    }
    for entry in ordered(entries) {
        if let Some(parent) = entry.output.as_ref().and_then(|p| p.parent()) {
            if !parent.as_os_str().is_empty() && !touched_dirs.iter().any(|d| d == parent) {
                touched_dirs.push(parent.to_path_buf());
            }
        }
    }
    for dir in &touched_dirs {
        fs::cleanup_temp_files(dir);
    }

    let mut failures: Vec<String> = Vec::new();
    let mut outputs: Vec<PathBuf> = Vec::new();
    let mut rendered = 0usize;
    struct Rendered<'a> {
        entry: &'a TemplateEntry,
        path: PathBuf,
        body: String,
        changed: bool,
    }
    let mut changed_entries: Vec<Rendered<'_>> = Vec::new();

    // Phase 1: resolve, compile and render every output in memory. Nothing is
    // written when any template fails to resolve or render.
    for job in &jobs {
        let name = &job.entry.name;
        if let Some(error) = &job.error {
            failures.push(format!("{name}: {error}"));
            continue;
        }
        let Some(path) = job.entry.output.clone() else {
            // Include-only template: available to `{% include %}`, never written.
            rendered += 1;
            continue;
        };
        let body = match render::render_named(&env, name, &ctx) {
            Ok(body) => body,
            Err(e) => {
                failures.push(e.to_string());
                continue;
            }
        };
        rendered += 1;
        outputs.push(path.clone());
        let changed = fs::differs(&path, body.as_bytes());
        changed_entries.push(Rendered {
            entry: job.entry,
            path,
            body,
            changed,
        });
    }

    let changed_count = changed_entries.iter().filter(|r| r.changed).count();
    let mut extra_components: Vec<Component> = Vec::new();
    let mut writes: Vec<fs::TransactionWrite> = Vec::new();
    let mut hook_slots: Vec<Option<&TemplateEntry>> = Vec::new();
    let mut extra_changed: Vec<bool> = Vec::new();

    if failures.is_empty() {
        for item in extra {
            let changed = fs::differs(&item.path, &item.bytes);
            extra_changed.push(changed);
            extra_components.push(Component {
                name: item.component.clone(),
                ok: true,
                detail: item.path.display().to_string(),
            });
            if changed {
                writes.push(fs::TransactionWrite {
                    path: item.path.clone(),
                    bytes: item.bytes.clone(),
                    in_place: false,
                });
                hook_slots.push(None);
            }
        }
        for item in changed_entries.iter().filter(|r| r.changed) {
            writes.push(fs::TransactionWrite {
                path: item.path.clone(),
                bytes: item.body.as_bytes().to_vec(),
                in_place: item.entry.in_place,
            });
            hook_slots.push(Some(item.entry));
        }
    } else {
        for item in extra {
            extra_changed.push(false);
            extra_components.push(Component {
                name: item.component.clone(),
                ok: false,
                detail: format!(
                    "{}: not published: theme rendering failed",
                    item.path.display()
                ),
            });
        }
    }

    let mut hook_failures: Vec<String> = Vec::new();
    let mut transaction_error: Option<String> = None;
    let mut written: Vec<PathBuf> = Vec::new();

    if failures.is_empty() && !writes.is_empty() {
        let result = fs::commit_transaction(&writes, fault, |index, phase| {
            let Some(entry) = hook_slots[index] else {
                return Ok(());
            };
            let (when, command) = match phase {
                fs::HookPhase::Before => ("pre", entry.pre_hook.as_deref()),
                fs::HookPhase::After => ("post", entry.post_hook.as_deref()),
            };
            if let Some(command) = command {
                if let Some(failure) =
                    run_hook(&env, &ctx, &hook_env, &entry.name, when, command, cwd)
                {
                    hook_failures.push(failure.clone());
                    return Err(failure);
                }
            }
            Ok(())
        });
        match result {
            Ok(paths) => {
                for path in paths {
                    if changed_entries.iter().any(|r| r.path == path && r.changed) {
                        written.push(path);
                    }
                }
            }
            Err(e) => {
                transaction_error = Some(e.clone());
                if hook_failures.is_empty() {
                    failures.push(format!("transaction: {e}"));
                }
                for (index, component) in extra_components.iter_mut().enumerate() {
                    if extra_changed.get(index).copied().unwrap_or(false) {
                        component.ok = false;
                        component.detail = format!("{}: {e}", component.detail);
                    }
                }
            }
        }
    } else if failures.is_empty() {
        // Every output already has the desired bytes (or there are no output
        // templates): no write, no hook.
    }

    let render_ok = failures.is_empty() && transaction_error.is_none();
    let render_detail = if render_ok {
        if jobs.is_empty() {
            "no templates configured".into()
        } else {
            let changed = if transaction_error.is_some() {
                0
            } else {
                changed_count
            };
            format!("{rendered} templates, {changed} written")
        }
    } else if !failures.is_empty() {
        failures.join("; ")
    } else {
        format!("{rendered} templates, 0 written (rolled back)")
    };
    let mut components = extra_components;
    components.push(Component {
        name: "render".into(),
        ok: render_ok,
        detail: render_detail,
    });
    if !hook_failures.is_empty() {
        components.push(Component {
            name: "hooks".into(),
            ok: false,
            detail: hook_failures.join("; "),
        });
    }
    let (changed, written) = if render_ok {
        (changed_count, written)
    } else {
        (0, Vec::new())
    };
    Applied {
        components,
        outputs,
        written,
        changed,
        rendered,
    }
}

/// Resolve every entry for `lugwall template list`.
pub fn list(entries: &[TemplateEntry], catalog: &Catalog) -> Vec<TemplateInfo> {
    ordered(entries)
        .into_iter()
        .map(|entry| match catalog.resolve(entry) {
            Ok(resolved) => {
                let error = std::fs::read_to_string(&resolved.path)
                    .err()
                    .map(|e| format!("cannot read {}: {e}", resolved.path.display()));
                TemplateInfo {
                    name: entry.name.clone(),
                    input: Some(resolved.path),
                    origin: Some(resolved.origin),
                    output: entry.output.clone(),
                    pre_hook: entry.pre_hook.clone(),
                    post_hook: entry.post_hook.clone(),
                    error,
                }
            }
            Err(e) => TemplateInfo {
                name: entry.name.clone(),
                input: None,
                origin: None,
                output: entry.output.clone(),
                pre_hook: entry.pre_hook.clone(),
                post_hook: entry.post_hook.clone(),
                error: Some(e.to_string()),
            },
        })
        .collect()
}

/// Convenience: build a map of role → hex for the active (or requested) mode.
pub fn flat_colors(palette: &Palette, mode: Option<Mode>) -> BTreeMap<String, String> {
    palette
        .scheme_for(mode.unwrap_or(palette.active_mode))
        .roles
        .iter()
        .map(|(k, v)| (k.clone(), v.hex()))
        .collect()
}

#[cfg(test)]
mod tests;
