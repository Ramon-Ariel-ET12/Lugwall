#!/usr/bin/env python3
"""Lugwall production performance audit.

Runs the real ``./target/release/lugwall`` daemon against the developer's real
configuration and wallpapers, executes static/dynamic/mixed/idle scenarios,
measures CPU/RAM/GPU continuously, writes the latest delimited result into
``README.md`` and exits nonzero unless both memory thresholds pass.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import os
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

from config import AuditConfigError, hardware_summary, hyprland_version, load_audit_config
from daemon import DaemonError, DaemonManager, default_socket_path, find_daemon_pid
from metrics import Recorder, summarize
from report import render_markdown, update_readme
from scenarios import AuditRunner, STATIC_LIMIT_KB, DYNAMIC_LIMIT_KB
from workspace import WorkspaceController, WorkspaceError


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Lugwall production performance audit")
    parser.add_argument(
        "--binary",
        default=None,
        help="production binary (default: ./target/release/lugwall)",
    )
    parser.add_argument("--socket", default=None, help="daemon IPC socket (default: production XDG path)")
    parser.add_argument("--static-idle-seconds", type=float, default=15.0)
    parser.add_argument("--dynamic-seconds", type=float, default=15.0)
    parser.add_argument("--idle-seconds", type=float, default=10.0)
    parser.add_argument(
        "--rapid-interval-ms",
        type=float,
        default=0.0,
        help="delay between rapid workspace focus calls; 0 (default) sends the stress burst in one compositor batch",
    )
    parser.add_argument("--sample-interval", type=float, default=0.05)
    parser.add_argument("--no-readme", action="store_true", help="do not update README.md")
    parser.add_argument(
        "--leave-stopped",
        action="store_true",
        help="stop the audit daemon after completion even if the audit passes",
    )
    return parser.parse_args(argv)


def _git_info(repo: Path) -> tuple[str, bool]:
    try:
        commit = subprocess.run(
            ["git", "-C", str(repo), "rev-parse", "--short=12", "HEAD"],
            capture_output=True,
            text=True,
            timeout=5,
        ).stdout.strip() or "unknown"
        dirty = bool(
            subprocess.run(
                ["git", "-C", str(repo), "status", "--porcelain"],
                capture_output=True,
                text=True,
                timeout=5,
            ).stdout.strip()
        )
        return commit, dirty
    except (OSError, subprocess.SubprocessError):
        return "unknown", True


def _version_from_binary(output: str) -> str:
    return output.strip()


def _quiet_failure_report(args: argparse.Namespace, message: str) -> None:
    if args.no_readme:
        return
    repo = Path(__file__).resolve().parents[2]
    commit, dirty = _git_info(repo)
    date = _dt.datetime.now().astimezone().strftime("%Y-%m-%d %H:%M:%S %Z")
    binary = str(Path(args.binary).resolve()) if args.binary else str(repo / "target" / "release" / "lugwall")
    hardware = hardware_summary()
    body = "\n".join(
        [
            "## Production performance audit",
            "",
            f"**Latest result: FAIL** — audit date {date}; commit `{commit}`"
            f"{' (dirty tree)' if dirty else ''}; production binary `{binary}`.",
            "",
            f"Audit could not start: {message}",
            "",
            "- **Static steady-state peak RSS**: not measured — FAIL (< 10 MiB not verified).",
            "- **Dynamic playback steady-state peak RSS**: not measured — FAIL (< 70 MiB not verified).",
            f"- Environment: {hardware['os']}, kernel `{hardware['kernel']}`, GPU {', '.join(hardware['gpus'])}.",
        ]
    )
    update_readme(repo / "README.md", body)


def build_report(
    args: argparse.Namespace,
    config: Any,
    commit: str,
    dirty: bool,
    scenarios: list[dict[str, Any]],
    failures: list[str],
    duration_s: float,
    final_state: str,
    status_snapshot: dict[str, Any] | None,
) -> dict[str, Any]:
    monitor = config.monitor
    status = status_snapshot or {}
    graphics = status.get("graphics") or {}
    date = _dt.datetime.now().astimezone().strftime("%Y-%m-%d %H:%M:%S %Z")
    skipped_subscenarios: list[str] = []
    caveats: list[str] = []
    for item in scenarios:
        for note in item.get("notes", []):
            if "skipped" in note.lower():
                skipped_subscenarios.append(f"{item['name']}: {note}")
            else:
                caveats.append(f"{item['name']}: {note}")
    unavailable: list[str] = []
    for item in scenarios:
        metrics = item.get("metrics", {})
        for key in ("startup", "steady_idle", "playback", "static_idle", "rapid"):
            summary = metrics.get(key)
            if isinstance(summary, dict) and summary.get("samples") and not summary.get("gpu_available"):
                reason = summary.get("gpu_reason") or "no supported GPU telemetry"
                text = f"GPU telemetry ({item['name']}/{key}): {reason}"
                if text not in unavailable:
                    unavailable.append(text)
    caveats.extend(
        [
            "RSS is the threshold metric from /proc/<pid>/status; PSS/USS from smaps_rollup are reported separately. Wayland compositor-shared buffers are not daemon RSS.",
            "Static startup/initial-loading and transition peaks are reported separately from steady-state windows and are not silently excluded.",
            "Dynamic continuous playback is an active decoding/rendering state, not idle; the idle scenario is measured on a static wallpaper after decoder release.",
            "GPU utilization/VRAM telemetry is host/system-wide when sampled from sysfs or vendor tools and may include other desktop clients; absent telemetry is reported unavailable, never zero.",
            "The audit runs the production binary against the real configuration and wallpapers, uses temporary in-memory data only, restores the original workspace, and does not create permanent report files.",
        ]
    )
    passed = (
        all(item["status"] != "failed" for item in scenarios)
        and any(item["name"] == "static" and item["status"] == "passed" for item in scenarios)
        and any(item["name"] == "dynamic" and item["status"] == "passed" for item in scenarios)
        and not failures
    )
    return {
        "date": date,
        "commit": commit,
        "dirty_suffix": " (dirty tree)" if dirty else "",
        "version": config.binary_version,
        "binary_path": str(config.binary),
        "binary_version": _version_from_binary(config.binary_version),
        "hardware": hardware_summary(),
        "compositor": hyprland_version(),
        "renderer": graphics,
        "monitor_count": len(config.monitors),
        "monitors": [
            {"name": m.name, "width": m.width, "height": m.height} for m in config.monitors
        ],
        "config_path": str(config.config_path),
        "wallpapers": {
            "static": [
                {"workspace": a.workspace, "path": str(a.path)} for a in config.static_assignments
            ],
            "dynamic": [
                {"workspace": a.workspace, "path": str(a.path)} for a in config.dynamic_assignments
            ],
        },
        "thresholds": {"static_kib": STATIC_LIMIT_KB, "dynamic_kib": DYNAMIC_LIMIT_KB},
        "scenarios": scenarios,
        "failures": failures,
        "skipped_subscenarios": skipped_subscenarios,
        "unavailable_metrics": unavailable,
        "caveats": caveats,
        "duration_s": duration_s,
        "final_state": final_state,
        "passed": passed,
    }


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    repo = Path(__file__).resolve().parents[2]
    commit, dirty = _git_info(repo)
    started = time.monotonic()
    try:
        config = load_audit_config(args.binary)
    except AuditConfigError as exc:
        message = str(exc)
        print(f"audit: {message}", file=sys.stderr)
        _quiet_failure_report(args, message)
        return 2

    socket_path = Path(args.socket).resolve() if args.socket else default_socket_path()
    workspace = WorkspaceController(config.monitor.name, config.workspace_original)
    daemon = DaemonManager(config.binary, config.config_path, socket_path=socket_path, log=lambda msg: print(f"audit: {msg}", flush=True))
    recorder = Recorder(
        pid_provider=lambda: find_daemon_pid(config.binary, config.config_path),
        interval=float(args.sample_interval),
    )
    handle = None
    leave_daemon = False
    failures: list[str] = []
    try:
        # Start on a known static workspace before launching the daemon so the
        # startup measurement is deterministic and belongs to scenario A.
        workspace.original_workspace = config.workspace_original
        base_static = config.static_assignments[0]
        try:
            workspace.focus(base_static.workspace_number)
            time.sleep(0.15)
        except WorkspaceError as exc:
            failures.append(f"preflight workspace focus failed: {exc}")
        old_daemons = daemon.stop_others()
        if old_daemons:
            print(f"audit: stopped prior daemon(s): {old_daemons}", flush=True)
        recorder.phase("static_startup")
        recorder.start()
        start_at = time.monotonic()
        try:
            handle = daemon.start()
        except DaemonError as exc:
            failures.append(str(exc))
            _quiet_failure_report(args, str(exc))
            print(f"audit: {exc}", file=sys.stderr)
            return 1
        startup_duration = time.monotonic() - start_at
        recorder.phase("static_ready")
        time.sleep(0.2)
        try:
            status = daemon.status()
            runtime_outputs = (status.get("runtime") or {}).get("outputs") or {}
            if config.monitor.name not in runtime_outputs:
                failures.append(
                    f"daemon status has no runtime output for {config.monitor.name}: {sorted(runtime_outputs)}"
                )
        except DaemonError as exc:
            failures.append(f"daemon health check failed: {exc}")

        runner = AuditRunner(
            config=config,
            daemon=daemon,
            handle=handle,
            recorder=recorder,
            workspace=workspace,
            startup_duration_s=startup_duration,
            args=args,
        )
        try:
            runner.run_all()
        except WorkspaceError as exc:
            failures.append(f"scenario failed: {exc}")
            runner.results.append(
                {
                    "name": "aborted",
                    "status": "failed",
                    "details": [str(exc)],
                    "checks": {},
                    "metrics": {},
                    "notes": [],
                }
            )
        except DaemonError as exc:
            failures.append(f"daemon failed during scenario: {exc}")
            runner.results.append(
                {
                    "name": "aborted",
                    "status": "failed",
                    "details": [str(exc)],
                    "checks": {},
                    "metrics": {},
                    "notes": [],
                }
            )
        except Exception as exc:
            failures.append(f"audit scenario error: {type(exc).__name__}: {exc}")
            runner.results.append(
                {
                    "name": "aborted",
                    "status": "failed",
                    "details": [f"{type(exc).__name__}: {exc}"],
                    "checks": {},
                    "metrics": {},
                    "notes": [],
                }
            )
        failures = list(dict.fromkeys([*failures, *runner.failures]))
        scenarios = [result.as_dict() for result in runner.results]
        try:
            final_status = daemon.status()
            final_snapshot = {
                "graphics": final_status.get("graphics"),
                "version": final_status.get("version"),
                "state": final_status.get("state"),
                "runtime": final_status.get("runtime"),
            }
        except DaemonError as exc:
            failures.append(f"final health check failed: {exc}")
            final_snapshot = {}
        passed = (
            not failures
            and any(item["name"] == "static" and item["status"] == "passed" for item in scenarios)
            and any(item["name"] == "dynamic" and item["status"] == "passed" for item in scenarios)
            and all(item["status"] != "failed" for item in scenarios if item.get("name") != "aborted")
        )
        if passed and not args.leave_stopped:
            leave_daemon = True
        final_state = (
            f"running (PID {handle.pid}, binary {config.binary})"
            if leave_daemon
            else "stopped"
        )
        report = build_report(
            args=args,
            config=config,
            commit=commit,
            dirty=dirty,
            scenarios=scenarios,
            failures=failures,
            duration_s=time.monotonic() - started,
            final_state=final_state,
            status_snapshot=final_snapshot,
        )
        report["passed"] = passed
        if not args.no_readme:
            update_readme(repo / "README.md", render_markdown(report))
        static = next((s for s in scenarios if s["name"] == "static"), {})
        dynamic = next((s for s in scenarios if s["name"] == "dynamic"), {})
        static_peak = static.get("metrics", {}).get("steady_idle", {}).get("rss_peak_kb")
        dynamic_peak = dynamic.get("metrics", {}).get("playback", {}).get("rss_peak_kb")
        print(
            f"audit: {'PASS' if passed else 'FAIL'} · static steady peak "
            f"{static_peak / 1024 if static_peak else 0:.2f} MiB · dynamic playback peak "
            f"{dynamic_peak / 1024 if dynamic_peak else 0:.2f} MiB · final daemon state: {final_state}",
            flush=True,
        )
        if failures:
            for failure in failures:
                print(f"audit: FAIL: {failure}", file=sys.stderr, flush=True)
        return 0 if passed else 1
    finally:
        recorder.stop()
        # Restore the user's original workspace even when a scenario failed or
        # the run was interrupted (Ctrl+C raises KeyboardInterrupt here).
        try:
            workspace.restore()
        except Exception as exc:
            print(f"audit: warning: could not restore workspace: {exc}", file=sys.stderr)
        if handle is not None and not leave_daemon:
            try:
                daemon.stop(handle)
            except Exception as exc:
                print(f"audit: warning: could not stop audit daemon: {exc}", file=sys.stderr)
        elif handle is not None and leave_daemon:
            # Verify the daemon left running is healthy.
            try:
                final = daemon.status()
                if final.get("state") != "running":
                    print("audit: warning: final daemon is not running", file=sys.stderr)
            except Exception as exc:
                print(f"audit: warning: final daemon health check failed: {exc}", file=sys.stderr)


if __name__ == "__main__":
    def _handle_signal(_signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt

    signal.signal(signal.SIGINT, _handle_signal)
    signal.signal(signal.SIGTERM, _handle_signal)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("audit: interrupted; cleaned up", file=sys.stderr)
        sys.exit(130)
