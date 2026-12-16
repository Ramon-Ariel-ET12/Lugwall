//! Template compilation and rendering (MiniJinja).
//!
//! All entries are compiled into one environment so `{% include "name" %}` can
//! reach any other entry. Undefined variables and syntax errors are errors: a
//! typo like `{{ colors.primry }}` must not silently produce a broken theme
//! file. The filter set is shared with [`crate::template::render_string`], so a
//! template behaves identically wherever it is rendered.

use minijinja::{Environment, UndefinedBehavior};
use thiserror::Error;

/// Quote an arbitrary value as one POSIX shell word (single quotes, with
/// embedded single quotes closed and escaped).
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Replace the sentinel used while rendering a hook with a shell expansion of
/// `WALLFLUX_IMAGE`/`WALLFLUX_WALLPAPER`. The path is passed through the
/// process environment and never parsed as shell source, so quotes,
/// `$()`, backticks, semicolons, newlines and heredoc bodies cannot execute
/// commands from a crafted filename.
fn expand_hook_sentinel(rendered: &str, sentinel: &str) -> Option<String> {
    if !rendered.contains(sentinel) {
        return Some(rendered.to_string());
    }
    let var = "${WALLFLUX_IMAGE}";
    #[derive(Clone, Copy)]
    enum Quote {
        Unquoted,
        Single,
        Double,
    }
    // A frame remembers the outer quoting state and the character that closes
    // a nested command substitution (`$(...)` or backticks). Inside it the
    // shell starts a fresh unquoted command context.
    struct Frame {
        outer: Quote,
        close: char,
        paren_depth: usize,
    }
    struct Heredoc {
        delimiter: String,
        quoted: bool,
        strip_tabs: bool,
    }
    let mut out = String::with_capacity(rendered.len() + 64);
    let mut state = Quote::Unquoted;
    let mut frames: Vec<Frame> = Vec::new();
    let mut pending_heredocs: std::collections::VecDeque<Heredoc> =
        std::collections::VecDeque::new();
    let mut heredoc: Option<Heredoc> = None;
    let mut i = 0usize;

    while i < rendered.len() {
        if let Some(doc) = heredoc.as_ref() {
            // Here-document bodies are line-oriented: quotes are literal; only
            // an unquoted delimiter expands parameters.
            let end = rendered[i..]
                .find('\n')
                .map(|n| i + n + 1)
                .unwrap_or(rendered.len());
            let line = &rendered[i..end];
            let body = line.strip_suffix('\n').unwrap_or(line);
            let mut body = body.strip_suffix('\r').unwrap_or(body);
            if doc.strip_tabs {
                body = body.trim_start_matches('\t');
            }
            if body == doc.delimiter {
                out.push_str(line);
                i = end;
                heredoc = pending_heredocs.pop_front();
                continue;
            }
            if line.contains(sentinel) {
                if doc.quoted {
                    return None;
                }
                // No quoting is added in a heredoc; parameter expansion there
                // is not word-split or re-parsed.
                out.push_str(&line.replace(sentinel, var));
            } else {
                out.push_str(line);
            }
            i = end;
            continue;
        }
        // Skip shell comments so a `<<` inside one is not taken as a heredoc.
        if matches!(state, Quote::Unquoted) && rendered[i..].starts_with('#') {
            let at_word_start = i == 0
                || rendered[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'));
            if at_word_start {
                let end = rendered[i..]
                    .find('\n')
                    .map(|n| i + n + 1)
                    .unwrap_or(rendered.len());
                out.push_str(&rendered[i..end]);
                i = end;
                continue;
            }
        }
        if rendered[i..].starts_with(sentinel) {
            match state {
                Quote::Unquoted => {
                    out.push('"');
                    out.push_str(var);
                    out.push('"');
                }
                Quote::Single => {
                    out.push('\'');
                    out.push('"');
                    out.push_str(var);
                    out.push('"');
                    out.push('\'');
                }
                Quote::Double => out.push_str(var),
            }
            i += sentinel.len();
            continue;
        }
        // Detect a here-document introducer (`<<EOF`, `<<-EOF`, `<<'EOF'`)
        // while in unquoted shell context, outside command substitutions.
        if matches!(state, Quote::Unquoted)
            && frames.is_empty()
            && rendered[i..].starts_with("<<")
            && !rendered[i..].starts_with("<<<")
        {
            let start = i;
            i += 2;
            let mut strip_tabs = false;
            if rendered[i..].starts_with('-') {
                strip_tabs = true;
                i += 1;
            }
            while i < rendered.len() {
                let ch = rendered[i..].chars().next()?;
                if ch == ' ' || ch == '\t' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            let mut delimiter = String::new();
            let mut quoted = false;
            while i < rendered.len() {
                let ch = rendered[i..].chars().next()?;
                if matches!(
                    ch,
                    ' ' | '\t' | '\n' | ';' | '|' | '&' | '<' | '>' | '(' | ')'
                ) {
                    break;
                }
                match ch {
                    '\'' | '"' => {
                        quoted = true;
                        let close = ch;
                        i += ch.len_utf8();
                        while i < rendered.len() {
                            let inner = rendered[i..].chars().next()?;
                            if inner == close {
                                i += inner.len_utf8();
                                break;
                            }
                            if close == '"' && inner == '\\' {
                                out.push(inner);
                                i += inner.len_utf8();
                                if i < rendered.len() {
                                    let escaped = rendered[i..].chars().next()?;
                                    delimiter.push(escaped);
                                    i += escaped.len_utf8();
                                }
                                continue;
                            }
                            delimiter.push(inner);
                            i += inner.len_utf8();
                        }
                    }
                    '\\' => {
                        quoted = true;
                        i += ch.len_utf8();
                        if i < rendered.len() {
                            let escaped = rendered[i..].chars().next()?;
                            delimiter.push(escaped);
                            i += escaped.len_utf8();
                        }
                    }
                    _ => {
                        delimiter.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            out.push_str(&rendered[start..i]);
            if !delimiter.is_empty() {
                pending_heredocs.push_back(Heredoc {
                    delimiter,
                    quoted,
                    strip_tabs,
                });
            }
            continue;
        }
        let ch = rendered[i..].chars().next()?;
        match state {
            Quote::Unquoted => match ch {
                '\'' => state = Quote::Single,
                '"' => state = Quote::Double,
                '\\' => {
                    out.push(ch);
                    i += ch.len_utf8();
                    if i < rendered.len() {
                        let next = rendered[i..].chars().next()?;
                        out.push(next);
                        i += next.len_utf8();
                    }
                    continue;
                }
                '`' => {
                    if frames.last().is_some_and(|f| f.close == '`') {
                        if let Some(frame) = frames.pop() {
                            state = frame.outer;
                        }
                    } else {
                        frames.push(Frame {
                            outer: state,
                            close: '`',
                            paren_depth: 0,
                        });
                        state = Quote::Unquoted;
                    }
                }
                '$' if rendered[i + 1..].starts_with('(') => {
                    out.push('$');
                    out.push('(');
                    i += 2;
                    frames.push(Frame {
                        outer: state,
                        close: ')',
                        paren_depth: 0,
                    });
                    state = Quote::Unquoted;
                    continue;
                }
                '(' if frames.last().is_some_and(|f| f.close == ')') => {
                    if let Some(frame) = frames.last_mut() {
                        frame.paren_depth += 1;
                    }
                }
                ')' if frames.last().is_some_and(|f| f.close == ')') => {
                    if frames.last().is_some_and(|f| f.paren_depth > 0) {
                        if let Some(frame) = frames.last_mut() {
                            frame.paren_depth -= 1;
                        }
                    } else if let Some(frame) = frames.pop() {
                        state = frame.outer;
                    }
                }
                _ => {}
            },
            Quote::Single => {
                if ch == '\'' {
                    state = Quote::Unquoted;
                }
            }
            Quote::Double => match ch {
                '"' => state = Quote::Unquoted,
                '\\' => {
                    out.push(ch);
                    i += ch.len_utf8();
                    if i < rendered.len() {
                        let next = rendered[i..].chars().next()?;
                        out.push(next);
                        i += next.len_utf8();
                    }
                    continue;
                }
                '`' => {
                    frames.push(Frame {
                        outer: state,
                        close: '`',
                        paren_depth: 0,
                    });
                    state = Quote::Unquoted;
                }
                '$' if rendered[i + 1..].starts_with('(') => {
                    out.push('$');
                    out.push('(');
                    i += 2;
                    frames.push(Frame {
                        outer: state,
                        close: ')',
                        paren_depth: 0,
                    });
                    state = Quote::Unquoted;
                    continue;
                }
                _ => {}
            },
        }
        out.push(ch);
        i += ch.len_utf8();
        if ch == '\n' && !pending_heredocs.is_empty() {
            heredoc = pending_heredocs.pop_front();
        }
    }
    Some(out)
}

/// Where a template problem came from.
#[derive(Debug, Error)]
pub enum TemplateError {
    #[error("template '{name}': {detail}")]
    Render { name: String, detail: String },
    #[error("template '{name}' not found (looked in {tried})")]
    NotFound { name: String, tried: String },
    #[error("template '{name}': {detail}")]
    Io { name: String, detail: String },
}

impl TemplateError {
    pub fn render(name: &str, detail: impl Into<String>) -> Self {
        Self::Render {
            name: name.to_string(),
            detail: detail.into(),
        }
    }
}

/// A fresh environment for one render pass: strict undefined, Wallflux filters.
pub fn environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    super::install_filters(&mut env);
    env
}

/// Render one compiled template.
pub fn render_named(
    env: &Environment<'_>,
    name: &str,
    ctx: &minijinja::Value,
) -> Result<String, TemplateError> {
    let template = env
        .get_template(name)
        .map_err(|e| TemplateError::render(name, e.to_string()))?;
    template
        .render(ctx)
        .map_err(|e| TemplateError::render(name, e.to_string()))
}

/// Expand template keywords inside a hook command.
///
/// A `post_hook` may say
/// `hyprctl keyword general:col.active_border "rgba({{ colors.primary.hex_stripped }}ee)"`.
pub fn render_hook(
    env: &Environment<'_>,
    name: &str,
    command: &str,
    ctx: &minijinja::Value,
) -> Result<String, TemplateError> {
    let mut json = serde_json::to_value(ctx)
        .map_err(|e| TemplateError::render(&format!("{name} hook"), e.to_string()))?;
    let has_path_value = json.as_object().is_some_and(|object| {
        let image = object.get("image");
        let wallpaper = object.get("wallpaper");
        image.is_some_and(|v| !v.is_string()) || wallpaper.is_some_and(|v| !v.is_string())
    });
    if has_path_value {
        return Err(TemplateError::render(
            &format!("{name} hook"),
            "hook image/wallpaper context values must be strings",
        ));
    }
    let has_image = json
        .as_object()
        .is_some_and(|object| object.get("image").is_some_and(|v| v.is_string()));
    if has_image {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sentinel = format!("__WALLFLUX_SHELL_VALUE_{}_{}__", std::process::id(), n);
        if let Some(object) = json.as_object_mut() {
            object.insert("image".into(), serde_json::Value::String(sentinel.clone()));
            object.insert(
                "wallpaper".into(),
                serde_json::Value::String(sentinel.clone()),
            );
        }
        let value = minijinja::Value::from_serialize(&json);
        let rendered = env
            .render_str(command, value)
            .map_err(|e| TemplateError::render(&format!("{name} hook"), e.to_string()))?;
        return expand_hook_sentinel(&rendered, &sentinel).ok_or_else(|| {
            TemplateError::render(&format!("{name} hook"), "invalid shell template")
        });
    }
    env.render_str(command, ctx.clone())
        .map_err(|e| TemplateError::render(&format!("{name} hook"), e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{GenerateRequest, Palette};
    use crate::template::context_value;

    fn palette() -> Palette {
        crate::generate(&GenerateRequest::color("#4a7ebb")).unwrap()
    }

    fn ctx() -> minijinja::Value {
        context_value(&palette())
    }

    #[test]
    fn hook_keywords_expand() {
        let env = environment();
        let out = render_hook(&env, "t", "echo {{ mode }}", &ctx()).unwrap();
        assert_eq!(out, "echo dark");
    }

    #[test]
    fn hook_paths_are_quoted_in_every_shell_context() {
        let env = environment();
        let mut p = palette();
        let value = r#"/tmp/a b'$(id);"`x`\y.jpg"#;
        p.origin = crate::palette::Origin::Image(value.into());
        let ctx = context_value(&p);
        assert_eq!(
            render_hook(&env, "t", "echo {{ image }}", &ctx).unwrap(),
            "echo \"${WALLFLUX_IMAGE}\""
        );
        assert_eq!(
            render_hook(&env, "t", "echo \"{{ image }}\"", &ctx).unwrap(),
            "echo \"${WALLFLUX_IMAGE}\""
        );
        assert_eq!(
            render_hook(&env, "t", "echo '{{ image }}'", &ctx).unwrap(),
            "echo ''\"${WALLFLUX_IMAGE}\"''"
        );
    }

    /// A typo is an error, while text that merely contains `{{` (how a template
    /// writes a literal, or a wallpaper path with braces) passes through.
    #[test]
    fn undefined_is_an_error_and_literal_braces_are_allowed() {
        let mut env = environment();
        env.add_template_owned("typo", "{{ colors.primry.hex }}")
            .unwrap();
        env.add_template_owned("literal", "a {{ \"{{\" }} b")
            .unwrap();
        let err = render_named(&env, "typo", &ctx()).unwrap_err().to_string();
        assert!(err.contains("undefined"), "{err}");
        assert_eq!(render_named(&env, "literal", &ctx()).unwrap(), "a {{ b");
    }

    #[test]
    fn syntax_errors_name_the_template() {
        let mut env = environment();
        let err = env
            .add_template_owned("broken", "{{ colors.primary.hex ")
            .unwrap_err()
            .to_string();
        assert!(err.contains("broken"), "{err}");
    }
}
