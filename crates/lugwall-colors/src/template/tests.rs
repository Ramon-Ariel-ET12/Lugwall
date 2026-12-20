use super::*;

use crate::palette::GenerateRequest;

fn palette() -> Palette {
    crate::generate(&GenerateRequest::color("#4a7ebb")).unwrap()
}
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wf-tpl-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn entry(name: &str, input: &Path, output: &Path) -> TemplateEntry {
    TemplateEntry {
        name: name.into(),
        input: Some(input.to_path_buf()),
        output: Some(output.to_path_buf()),
        ..Default::default()
    }
}

fn ctx() -> minijinja::Value {
    context_value(&palette())
}

#[test]
fn renders_roles_and_filters() {
    let out = render_string(
        &palette(),
        "bg={{ colors.background.hex }} fg={{ colors.on_background.hex }} \
             light={{ colors.primary.hex | lighten(0.2) }} \
             rgb={{ colors.primary.rgb }} hsl={{ colors.primary.hsl }}",
    )
    .unwrap();
    assert!(out.contains("bg=#"), "{out}");
    assert!(out.contains("rgb=") && out.contains(","), "{out}");
    assert!(out.contains("hsl=") && out.contains("%"), "{out}");
    assert!(out.contains("light=#"), "{out}");
}

#[test]
fn active_mode_aliases_match_and_expose_both_modes() {
    let out = render_string(
        &palette(),
        "{{ colors.primary.hex }} {{ colors.primary.default.hex }} \
             {{ colors.primary.dark.hex }} {{ colors.primary.light.hex }} \
             {{ is_dark_mode }} {{ image }} {{ scheme }}",
    )
    .unwrap();
    let fields: Vec<&str> = out.split(' ').collect();
    assert_eq!(fields[0], fields[1], "default alias: {out}");
    assert_eq!(fields[0], fields[2], "dark mode = active: {out}");
    assert_ne!(fields[2], fields[3], "light must differ: {out}");
    assert_eq!(fields[4], "True", "minijinja renders booleans capitalised");
    assert_eq!(fields[5], "#4a7ebb");
    assert_eq!(fields[6], "default");
}

#[test]
fn base16_slots_visible() {
    let out = render_string(
        &palette(),
        "{% for s in ['base00','base08'] %}{{ base16[s].hex }};{% endfor %}",
    )
    .unwrap();
    assert_eq!(out.matches('#').count(), 2, "{out}");
}

#[test]
fn bad_template_errors() {
    assert!(render_string(&palette(), "{{ colors.background.hex }").is_err());
    // A single-string render is strict too: a typo must not become "".
    let err = render_string(&palette(), "{{ colors.primry.hex }}")
        .unwrap_err()
        .to_string();
    assert!(err.contains("undefined"), "{err}");
}

/// Order is `index` then name, and only declared entries exist.
#[test]
fn entries_are_ordered() {
    let dir = temp_dir("order");
    let mut a = entry("zzz", &dir.join("a.css"), &dir.join("out"));
    a.index = -5;
    let mut b = entry("aaa", &dir.join("b.css"), &dir.join("out"));
    b.index = 3;
    let mid = entry("mid", &dir.join("c.css"), &dir.join("out"));
    let entries = [mid, a, b];
    let names: Vec<&str> = ordered(&entries)
        .into_iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, vec!["zzz", "mid", "aaa"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn include_only_entries_have_no_output() {
    let dir = temp_dir("include");
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::write(dir.join("t/partial.css"), "{{ colors.primary.hex }}").unwrap();
    std::fs::write(dir.join("t/extra.css"), "{% include \"partial\" %}").unwrap();
    let catalog = Catalog::new(dir.join("t"), Vec::new());
    let entries = vec![
        TemplateEntry {
            name: "partial".into(),
            ..Default::default()
        },
        entry(
            "extra",
            &dir.join("t/extra.css"),
            &dir.join("out/extra.css"),
        ),
    ];
    let applied = apply(&entries, &catalog, &palette());
    assert!(applied.all_ok(), "{:?}", applied.components);
    assert_eq!(applied.rendered, 2);
    let body = std::fs::read_to_string(dir.join("out/extra.css")).unwrap();
    assert!(body.trim().starts_with('#'), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_template_aborts_the_whole_publish() {
    let dir = temp_dir("missing");
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::write(dir.join("t/real.css"), "ok {{ mode }}").unwrap();
    let catalog = Catalog::new(dir.join("t"), Vec::new());
    let entries = vec![
        entry("ghost", &dir.join("t/ghost.css"), &dir.join("out/ghost")),
        entry("real", &dir.join("t/real.css"), &dir.join("out/real")),
    ];
    let applied = apply(&entries, &catalog, &palette());
    assert!(!applied.all_ok());
    let render = applied
        .components
        .iter()
        .find(|c| c.name == "render")
        .expect("render component");
    assert!(render.detail.contains("ghost"), "{}", render.detail);
    assert!(
        !dir.join("out/real").exists(),
        "a failed template must not publish other outputs"
    );
    assert_eq!(applied.changed, 0);
    assert!(applied.written.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hooks fire only when the rendered bytes change, and `pre_hook` runs
/// before the write while `post_hook` runs after it.
#[test]
fn hooks_run_on_change_only_and_in_order() {
    let dir = temp_dir("hooks");
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::write(dir.join("t/panel.css"), "bg {{ colors.background.hex }}").unwrap();
    let dest = dir.join("out/panel.css");
    let pre = format!("echo pre >> {}", dir.join("order").display());
    let post = format!("echo post >> {}", dir.join("order").display());
    let spec = TemplateEntry {
        name: "panel".into(),
        input: Some(dir.join("t/panel.css")),
        output: Some(dest.clone()),
        pre_hook: Some(pre),
        post_hook: Some(post),
        ..Default::default()
    };
    let catalog = Catalog::new(dir.join("t"), Vec::new());
    let first = apply(std::slice::from_ref(&spec), &catalog, &palette());
    assert!(first.all_ok(), "{:?}", first.components);
    assert_eq!(first.changed, 1);
    let order = std::fs::read_to_string(dir.join("order")).unwrap();
    assert_eq!(order.lines().collect::<Vec<_>>(), vec!["pre", "post"]);

    let second = apply(&[spec], &catalog, &palette());
    assert!(second.all_ok());
    assert_eq!(second.changed, 0);
    assert_eq!(
        std::fs::read_to_string(dir.join("order"))
            .unwrap()
            .lines()
            .count(),
        2,
        "identical output must not run hooks again"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A failing post hook rolls back the whole publish and marks the pass failed.
#[test]
fn a_failing_post_hook_rolls_back_and_fails() {
    let dir = temp_dir("hookfail");
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::write(dir.join("t/x.css"), "x {{ mode }}").unwrap();
    let out = dir.join("out/x.css");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, b"old").unwrap();
    let spec = TemplateEntry {
        name: "x".into(),
        input: Some(dir.join("t/x.css")),
        output: Some(out.clone()),
        post_hook: Some("false".into()),
        ..Default::default()
    };
    let catalog = Catalog::new(dir.join("t"), Vec::new());
    let applied = apply(&[spec], &catalog, &palette());
    assert!(!applied.all_ok(), "{:?}", applied.components);
    let hooks = applied
        .components
        .iter()
        .find(|c| c.name == "hooks")
        .expect("hooks component");
    assert!(!hooks.ok);
    assert!(hooks.detail.contains("post_hook"), "{}", hooks.detail);
    assert_eq!(std::fs::read(&out).unwrap(), b"old", "output rolled back");
    assert_eq!(applied.changed, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failing_pre_hook_aborts_before_publishing_any_output() {
    let dir = temp_dir("prehookfail");
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::write(dir.join("t/a.css"), "a {{ mode }}").unwrap();
    std::fs::write(dir.join("t/b.css"), "b {{ mode }}").unwrap();
    let a = dir.join("out/a.css");
    let b = dir.join("out/b.css");
    std::fs::create_dir_all(a.parent().unwrap()).unwrap();
    std::fs::write(&a, b"old-a").unwrap();
    std::fs::write(&b, b"old-b").unwrap();
    let entries = vec![
        TemplateEntry {
            name: "a".into(),
            input: Some(dir.join("t/a.css")),
            output: Some(a.clone()),
            ..Default::default()
        },
        TemplateEntry {
            name: "b".into(),
            input: Some(dir.join("t/b.css")),
            output: Some(b.clone()),
            pre_hook: Some("false".into()),
            ..Default::default()
        },
    ];
    let catalog = Catalog::new(dir.join("t"), Vec::new());
    let applied = apply(&entries, &catalog, &palette());
    assert!(!applied.all_ok(), "{:?}", applied.components);
    assert_eq!(std::fs::read(&a).unwrap(), b"old-a");
    assert_eq!(std::fs::read(&b).unwrap(), b"old-b");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transaction_faults_roll_back_all_outputs() {
    let dir = temp_dir("txfault");
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::write(dir.join("t/a.css"), "a {{ mode }}").unwrap();
    std::fs::write(dir.join("t/b.css"), "b {{ mode }}").unwrap();
    let a = dir.join("out/a.css");
    let b = dir.join("out/b.css");
    std::fs::create_dir_all(a.parent().unwrap()).unwrap();
    let entries = vec![
        TemplateEntry {
            name: "a".into(),
            input: Some(dir.join("t/a.css")),
            output: Some(a.clone()),
            ..Default::default()
        },
        TemplateEntry {
            name: "b".into(),
            input: Some(dir.join("t/b.css")),
            output: Some(b.clone()),
            ..Default::default()
        },
    ];
    let catalog = Catalog::new(dir.join("t"), Vec::new());
    for fault in [
        fs::TransactionFault::Publish(1),
        fs::TransactionFault::Backup(1),
        fs::TransactionFault::Stage(1),
    ] {
        std::fs::write(&a, b"old-a").unwrap();
        std::fs::write(&b, b"old-b").unwrap();
        let applied = apply_in_impl(&entries, &catalog, &palette(), None, &[], fault);
        assert!(!applied.all_ok(), "{fault:?}: {:?}", applied.components);
        assert_eq!(std::fs::read(&a).unwrap(), b"old-a", "{fault:?}");
        assert_eq!(std::fs::read(&b).unwrap(), b"old-b", "{fault:?}");
        assert_eq!(applied.changed, 0, "{fault:?}");
        assert!(!dir.join("out/a.css.tmp").exists());
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("out"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{fault:?}: {leftovers:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn extra_outputs_share_the_transaction_and_roll_back() {
    let dir = temp_dir("txextra");
    std::fs::create_dir_all(dir.join("t")).unwrap();
    std::fs::write(dir.join("t/a.css"), "a {{ mode }}").unwrap();
    let out = dir.join("out/a.css");
    let extra_path = dir.join("out/palette.json");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, b"old-a").unwrap();
    std::fs::write(&extra_path, b"old-json").unwrap();
    let spec = TemplateEntry {
        name: "a".into(),
        input: Some(dir.join("t/a.css")),
        output: Some(out.clone()),
        ..Default::default()
    };
    let catalog = Catalog::new(dir.join("t"), Vec::new());
    let extra = vec![ExtraOutput {
        path: extra_path.clone(),
        bytes: b"new-json".to_vec(),
        component: "palette-json".into(),
    }];
    let applied = apply_in_impl(
        &[spec],
        &catalog,
        &palette(),
        None,
        &extra,
        fs::TransactionFault::Publish(1),
    );
    assert!(!applied.all_ok(), "{:?}", applied.components);
    assert_eq!(std::fs::read(&out).unwrap(), b"old-a");
    assert_eq!(std::fs::read(&extra_path).unwrap(), b"old-json");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hook_context_values_cannot_inject_shell_commands() {
    let dir = temp_dir("hookquote");
    let evil = format!("{}/wall'$(touch pwned);\"`id`\\n.jpg", dir.display());
    let mut p = palette();
    p.origin = crate::palette::Origin::Image(PathBuf::from(&evil));
    for (tag, command) in [
        ("plain", "printf '%s' {{ image }} > captured".to_string()),
        (
            "double",
            "printf '%s' \"{{ image }}\" > captured".to_string(),
        ),
        ("single", "printf '%s' '{{ image }}' > captured".to_string()),
        (
            "heredoc",
            "cat <<EOF > captured\n{{ image }}\nEOF".to_string(),
        ),
        (
            "subshell",
            "printf '%s' \"$(printf '%s' {{ image }})\" > captured".to_string(),
        ),
    ] {
        let out = dir.join(format!("out-{tag}.txt"));
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(dir.join("captured"));
        let input = dir.join(format!("in-{tag}.txt"));
        std::fs::write(&input, "x").unwrap();
        let entry = TemplateEntry {
            name: format!("h-{tag}"),
            input: Some(input),
            output: Some(out),
            post_hook: Some(command),
            ..Default::default()
        };
        let applied = apply_in(
            std::slice::from_ref(&entry),
            &Catalog::new(dir.clone(), Vec::new()),
            &p,
            Some(&dir),
        );
        assert!(applied.all_ok(), "{:?}", applied.components);
        assert!(
            !dir.join("pwned").exists(),
            "hook interpolation executed a command for {tag}"
        );
        let captured = std::fs::read_to_string(dir.join("captured")).unwrap_or_default();
        let expected = if tag == "heredoc" {
            format!("{evil}\n")
        } else {
            evil.clone()
        };
        assert_eq!(captured, expected, "{tag} hook received a rewritten path");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shell_quote_filter_quotes_posix_words() {
    let mut p = palette();
    p.origin = crate::palette::Origin::Image(PathBuf::from("/tmp/a b'c$d"));
    let out = render_string(&p, "{{ image | shell_quote }}").unwrap();
    assert_eq!(out, "'/tmp/a b'\\''c$d'");
}

/// An empty template list is a no-op, not a failure.
#[test]
fn no_templates_is_not_a_failure() {
    let applied = apply(
        &[],
        &Catalog::new(PathBuf::from("/nope"), Vec::new()),
        &palette(),
    );
    assert!(applied.all_ok());
    assert_eq!(applied.components[0].detail, "no templates configured");
}

#[test]
fn list_reports_origin_and_errors() {
    let dir = temp_dir("list");
    std::fs::create_dir_all(dir.join("user")).unwrap();
    std::fs::create_dir_all(dir.join("system")).unwrap();
    std::fs::write(dir.join("system/sys.css"), "sys").unwrap();
    std::fs::write(dir.join("user/mine.css"), "mine").unwrap();
    let catalog = Catalog::new(dir.join("user"), vec![dir.join("system")]);
    let entries = vec![
        TemplateEntry {
            name: "sys".into(),
            ..Default::default()
        },
        TemplateEntry {
            name: "mine".into(),
            ..Default::default()
        },
        TemplateEntry {
            name: "ghost".into(),
            ..Default::default()
        },
    ];
    let infos = list(&entries, &catalog);
    assert_eq!(infos.len(), 3);
    let by_name = |name: &str| infos.iter().find(|i| i.name == name).unwrap();
    assert_eq!(by_name("sys").origin, Some(Origin::System));
    assert_eq!(by_name("mine").origin, Some(Origin::User));
    assert!(by_name("ghost")
        .error
        .as_deref()
        .unwrap_or("")
        .contains("ghost"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn context_value_is_the_json_document() {
    let palette = palette();
    let json = context_json(&palette);
    let value = ctx();
    assert_eq!(
        value.get_attr("mode").unwrap().to_string(),
        json["mode"].as_str().unwrap()
    );
    assert!(json["colors"].as_object().unwrap().len() >= 36);
}
