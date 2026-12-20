use super::process::{parse_args, DaemonArgs, ParsedDaemonArgs};
use super::*;

fn os_args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

#[test]
fn parses_foreground_and_path_flags() {
    let parsed = parse_args(os_args(&[
        "--foreground",
        "--socket",
        "/tmp/lugwall.sock",
        "--config",
        "/tmp/config.toml",
        "--state",
        "/tmp/state.json",
    ]))
    .unwrap();
    assert_eq!(
        parsed,
        ParsedDaemonArgs::Run(DaemonArgs {
            foreground: true,
            socket: Some(PathBuf::from("/tmp/lugwall.sock")),
            config: Some(PathBuf::from("/tmp/config.toml")),
            state: Some(PathBuf::from("/tmp/state.json")),
        })
    );
}

#[test]
fn defaults_and_help_are_preserved() {
    assert_eq!(
        parse_args(Vec::new()).unwrap(),
        ParsedDaemonArgs::Run(DaemonArgs::default())
    );
    assert_eq!(
        parse_args(os_args(&["--foreground"])).unwrap(),
        ParsedDaemonArgs::Run(DaemonArgs {
            foreground: true,
            socket: None,
            config: None,
            state: None,
        })
    );
    assert_eq!(
        parse_args(os_args(&["--help"])).unwrap(),
        ParsedDaemonArgs::Help
    );
    assert_eq!(
        parse_args(os_args(&["-h"])).unwrap(),
        ParsedDaemonArgs::Help
    );
    // Help stops parsing when it appears after other options.
    assert_eq!(
        parse_args(os_args(&["--socket", "/tmp/s", "--help"])).unwrap(),
        ParsedDaemonArgs::Help
    );
}

#[test]
fn rejects_unknown_arguments() {
    assert_eq!(parse_args(os_args(&["run"])), Err(OsString::from("run")));
    assert_eq!(
        parse_args(os_args(&["--foreground", "--bogus"])),
        Err(OsString::from("--bogus"))
    );
}

#[cfg(unix)]
#[test]
fn preserves_non_utf8_paths_unchanged() {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let non_utf8 = |prefix: &str| {
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.extend_from_slice(&[0x80, 0xff, 0xfe, b'x']);
        OsString::from_vec(bytes)
    };
    let socket = non_utf8("/tmp/wf-socket-");
    let config = non_utf8("/tmp/wf-config-");
    let state = non_utf8("/tmp/wf-state-");

    // Flags after values must still parse; the non-UTF-8 value is consumed
    // verbatim as the option's value.
    let parsed = parse_args(vec![
        OsString::from("--socket"),
        socket.clone(),
        OsString::from("--foreground"),
        OsString::from("--config"),
        config.clone(),
        OsString::from("--state"),
        state.clone(),
    ])
    .unwrap();
    let ParsedDaemonArgs::Run(DaemonArgs {
        foreground,
        socket: parsed_socket,
        config: parsed_config,
        state: parsed_state,
    }) = parsed
    else {
        panic!("expected a run invocation");
    };
    assert!(foreground);
    let parsed_socket = parsed_socket.expect("socket path");
    let parsed_config = parsed_config.expect("config path");
    let parsed_state = parsed_state.expect("state path");
    assert_eq!(parsed_socket.as_os_str().as_bytes(), socket.as_bytes());
    assert_eq!(parsed_config.as_os_str().as_bytes(), config.as_bytes());
    assert_eq!(parsed_state.as_os_str().as_bytes(), state.as_bytes());

    // Unknown non-UTF-8 arguments are rejected without lossy rewriting.
    let bad_flag = OsString::from_vec(vec![b'-', b'-', 0xff]);
    assert_eq!(parse_args(vec![bad_flag.clone()]), Err(bad_flag));
}
