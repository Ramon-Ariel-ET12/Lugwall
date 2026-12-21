"""Production audit scenarios for static, dynamic, mixed and idle behavior."""

from __future__ import annotations

import hashlib
import json
import os
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from config import AuditConfig, WallpaperAssignment
from daemon import DaemonHandle, DaemonManager
from metrics import Recorder, child_processes, split_half_growth, summarize
from workspace import (
    WorkspaceController,
    WorkspaceError,
    output_diagnostics,
    screen_changes,
    status_snapshot,
    wait_playback_progress,
    wait_presented,
)

STATIC_LIMIT_KB = 10 * 1024
DYNAMIC_LIMIT_KB = 70 * 1024
STATIC_GROWTH_LIMIT_KB = 1024
DYNAMIC_GROWTH_LIMIT_KB = 4096
RAPID_GROWTH_LIMIT_KB = 4096


@dataclass
class ScenarioResult:
    name: str
    status: str = "passed"  # passed | failed | skipped
    details: list[str] = field(default_factory=list)
    skipped_reason: str | None = None
    checks: dict[str, bool] = field(default_factory=dict)
    metrics: dict[str, Any] = field(default_factory=dict)
    notes: list[str] = field(default_factory=list)

    def as_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "status": self.status,
            "details": self.details,
            "skipped_reason": self.skipped_reason,
            "checks": self.checks,
            "metrics": self.metrics,
            "notes": self.notes,
        }


class AuditRunner:
    def __init__(
        self,
        config: AuditConfig,
        daemon: DaemonManager,
        handle: DaemonHandle,
        recorder: Recorder,
        workspace: WorkspaceController,
        startup_duration_s: float,
        args: Any,
    ) -> None:
        self.config = config
        self.daemon = daemon
        self.handle = handle
        self.recorder = recorder
        self.workspace = workspace
        self.startup_duration_s = startup_duration_s
        self.args = args
        self.results: list[ScenarioResult] = []
        self.failures: list[str] = []
        self.client = daemon.client(timeout=10.0)
        self.base_static = config.static_assignments[0]
        self.dynamic = config.dynamic_assignments[0] if config.dynamic_assignments else None
        self.fingerprints = self._fingerprints()

    def _fingerprints(self) -> dict[str, str]:
        files = [self.config.config_path]
        if self.config.wallpapers_dir.is_dir():
            files.extend(sorted(self.config.wallpapers_dir.glob("*.toml")))
        out: dict[str, str] = {}
        for path in files:
            try:
                out[str(path)] = hashlib.sha256(path.read_bytes()).hexdigest()
            except OSError:
                pass
        return out

    def check(self, result: ScenarioResult, condition: bool, label: str, message: str) -> bool:
        result.checks[label] = bool(condition)
        if not condition:
            text = f"{result.name}/{label}: {message}"
            result.details.append(text)
            self.failures.append(text)
        return bool(condition)

    def skip(self, name: str, reason: str) -> ScenarioResult:
        result = ScenarioResult(name=name, status="skipped", skipped_reason=reason)
        self.results.append(result)
        return result

    def _phase_window(self, phase: str, seconds: float) -> dict[str, Any]:
        self.recorder.phase(phase)
        time.sleep(seconds)
        self.recorder.phase("between")
        return summarize(self._phase_samples(phase))

    def _phase_samples(self, phase: str) -> list[dict[str, Any]]:
        return [sample for sample in self.recorder.samples() if sample.get("phase") == phase]

    def _palette_json_path(self) -> Path:
        cache = Path(os.environ.get("XDG_CACHE_HOME", ""))
        if not cache.is_absolute() or not str(cache):
            cache = Path(os.environ.get("HOME", "")) / ".cache"
        return cache / "lugwall" / "palette.json"

    def _wait_theme_settled(self, assignment: WallpaperAssignment, baseline_seq: int, timeout: float = 12.0) -> None:
        """Wait until the async palette/template sync for this target finished.

        The engine settles before the theme worker finishes (palette cache/JSON
        rendering and hooks); measuring static idle before that reports the
        transient theme peak as steady-state memory, which is not correct.
        """
        deadline = time.monotonic() + timeout
        stable_key: tuple[Any, ...] | None = None
        stable_since = 0.0
        palette_path = self._palette_json_path()
        candidates = {assignment.raw_path, str(assignment.path)}
        while time.monotonic() < deadline:
            status = self.client.status()
            out = output_diagnostics(status, self.config.monitor.name)
            children = child_processes(self.handle.pid)
            idle = (
                not out.get("active_transitions")
                and out.get("pending_transitions") == 0
                and not children
            )
            last_pipeline = status.get("last_pipeline") or {}
            seq = int(last_pipeline.get("seq", 0))
            detail_matches = (
                (last_pipeline.get("wallpaper") or {}).get("detail") in candidates
            )
            palette_match = False
            if not assignment.animated and palette_path.is_file():
                try:
                    doc = json.loads(palette_path.read_text())
                    palette_match = doc.get("image") in candidates
                except (OSError, json.JSONDecodeError):
                    palette_match = False
            if idle and detail_matches and (seq > baseline_seq or palette_match):
                key = (
                    seq,
                    out.get("presented_workspace"),
                    out.get("presented_wallpaper"),
                    bool(palette_match),
                )
                now = time.monotonic()
                if key == stable_key:
                    if now - stable_since >= 0.4:
                        return
                else:
                    stable_key = key
                    stable_since = now
            else:
                stable_key = None
            time.sleep(0.05)
        raise WorkspaceError(
            f"palette/theme sync for workspace {assignment.workspace} did not settle within {timeout}s"
        )

    def _switch(self, assignment: WallpaperAssignment, label: str, timeout: float = 15.0) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
        phase = f"switch_{label}"
        baseline_seq = int((self.client.status().get("last_pipeline") or {}).get("seq", 0))
        self.recorder.phase(phase)
        self.workspace.focus(assignment.workspace_number)
        status, out = wait_presented(self.client, self.config.monitor.name, assignment, timeout=timeout)
        if assignment.animated:
            wait_playback_progress(self.client, self.config.monitor.name, assignment, timeout=timeout)
        self._wait_theme_settled(assignment, baseline_seq, timeout=timeout)
        # Keep the phase briefly so the sampler captures the transition/cleanup.
        time.sleep(0.1)
        self.recorder.phase("between")
        summary = summarize(self._phase_samples(phase))
        return status, out, summary

    # -- A. Static -----------------------------------------------------------
    def run_static(self) -> ScenarioResult:
        result = ScenarioResult("static")
        config = self.config
        monitor = config.monitor.name
        base = self.base_static

        # Startup samples were collected from the first process appearance
        # until daemon readiness. They are reported separately from steady state.
        startup = summarize(self._phase_samples("static_startup"))
        result.metrics["startup"] = startup
        result.metrics["startup_duration_s"] = round(self.startup_duration_s, 3)
        status, out = wait_presented(self.client, monitor, base, timeout=10.0)
        self.check(
            result,
            out.get("presented_wallpaper") in {base.raw_path, str(base.path)},
            "startup_presented",
            f"startup wallpaper mismatch: presented={out.get('presented_wallpaper')} expected={base.path}",
        )
        self.check(
            result,
            not out.get("playback_paths") and out.get("active_decoder_sessions", 0) == 0,
            "startup_no_decoder",
            f"static startup kept decoder sessions: {out.get('playback_paths')}",
        )

        steady_seconds = float(self.args.static_idle_seconds)
        steady = self._phase_window("static_idle", steady_seconds)
        result.metrics["steady_idle"] = steady
        self._check_static_window(result, "steady_idle", steady, base)
        status_after = self.daemon.status()
        out_after = output_diagnostics(status_after, monitor)
        result.metrics["steady_status"] = status_snapshot(status_after, monitor)
        self.check(
            result,
            out_after.get("presented_wallpaper") in {base.raw_path, str(base.path)}
            and out_after.get("presented_workspace") == base.workspace,
            "steady_wallpaper",
            f"static idle changed the presented wallpaper: {out_after.get('presented_workspace')} {out_after.get('presented_wallpaper')}",
        )

        # Several static workspaces: switch, verify presentation and cleanup.
        others = [a for a in config.static_assignments if a.workspace != base.workspace]
        visit = ([base] if not others else others[:3]) + [base]
        switch_metrics: dict[str, Any] = {}
        for index, assignment in enumerate(visit):
            _, out, summary = self._switch(assignment, f"static_{index}_{assignment.workspace}")
            switch_metrics[f"{assignment.workspace}_{index}"] = summary
            self.check(
                result,
                out.get("presented_workspace") == assignment.workspace
                and out.get("presented_wallpaper") in {assignment.raw_path, str(assignment.path)},
                f"switch_presented_{index}",
                f"switch to ws {assignment.workspace} presented {out.get('presented_workspace')} / {out.get('presented_wallpaper')}",
            )
        result.metrics["switches"] = switch_metrics

        after_seconds = min(3.0, max(1.0, steady_seconds / 3.0))
        after = self._phase_window("static_after_switches", after_seconds)
        result.metrics["after_switches"] = after
        self._check_static_window(result, "after_switches", after, base, require_wallpaper=False)
        status_final = self.daemon.status()
        out_final = output_diagnostics(status_final, monitor)
        self.check(
            result,
            out_final.get("presented_workspace") == base.workspace
            and out_final.get("presented_wallpaper") in {base.raw_path, str(base.path)},
            "final_static_presented",
            f"final static workspace mismatch: {out_final.get('presented_workspace')} {out_final.get('presented_wallpaper')}",
        )
        result.notes.append(
            "Static startup peak is a transient initial-loading peak; steady-state and post-switch idle windows are the acceptance basis (both reported)."
        )
        result.status = "failed" if any(not v for v in result.checks.values()) else "passed"
        self.results.append(result)
        return result

    def _check_static_window(
        self,
        result: ScenarioResult,
        label: str,
        summary: dict[str, Any],
        assignment: WallpaperAssignment | None,
        require_wallpaper: bool = False,
    ) -> None:
        if not summary or summary.get("samples", 0) == 0:
            self.check(result, False, f"{label}_samples", "no samples collected")
            return
        self.check(
            result,
            summary["rss_peak_kb"] < STATIC_LIMIT_KB,
            f"{label}_rss_limit",
            f"max RSS {summary['rss_peak_kb'] / 1024:.2f} MiB >= 10 MiB",
        )
        self.check(
            result,
            summary["max_growth_kb"] <= STATIC_GROWTH_LIMIT_KB,
            f"{label}_growth",
            f"static idle RSS range {summary['max_growth_kb']} KiB > {STATIC_GROWTH_LIMIT_KB} KiB",
        )
        self.check(
            result,
            not summary.get("ffmpeg_mapped_any") and not summary.get("vulkan_mapped_any"),
            f"{label}_libraries_unmapped",
            f"inactive static daemon kept FFmpeg/Vulkan mappings: ffmpeg={summary.get('ffmpeg_mapped_any')} vulkan={summary.get('vulkan_mapped_any')}",
        )
        self.check(
            result,
            not summary.get("children_any"),
            f"{label}_no_children",
            f"unexpected child process(es): {summary.get('children')}",
        )

    # -- B. Dynamic ----------------------------------------------------------
    def run_dynamic(self) -> ScenarioResult:
        if self.dynamic is None:
            return self.skip(
                "dynamic",
                "no existing animated (GIF/video) wallpaper is assigned in the production configuration",
            )
        result = ScenarioResult("dynamic")
        config = self.config
        monitor = config.monitor.name
        dynamic = self.dynamic
        static_workspaces = config.static_assignments

        baseline_seq = int((self.client.status().get("last_pipeline") or {}).get("seq", 0))
        phase = "dynamic_initial_load"
        self.recorder.phase(phase)
        self.workspace.focus(dynamic.workspace_number)
        status, out = wait_presented(self.client, monitor, dynamic, timeout=20.0)
        session = wait_playback_progress(self.client, monitor, dynamic, timeout=15.0)
        self._wait_theme_settled(dynamic, baseline_seq, timeout=20.0)
        load_summary = summarize(self._phase_samples(phase))
        self.recorder.phase("between")
        result.metrics["initial_load"] = load_summary
        result.metrics["initial_session"] = session
        self.check(
            result,
            out.get("presented_workspace") == dynamic.workspace
            and out.get("presented_wallpaper") in {dynamic.raw_path, str(dynamic.path)},
            "initial_presented",
            f"dynamic wallpaper not presented: {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
        )

        # Continuous playback steady-state window (not classified as idle).
        seconds = float(self.args.dynamic_seconds)
        self.recorder.phase("dynamic_playback")
        status_start = self.daemon.status()
        out_start = output_diagnostics(status_start, monitor)
        time.sleep(seconds)
        status_end = self.daemon.status()
        out_end = output_diagnostics(status_end, monitor)
        self.recorder.phase("between")
        playback_summary = summarize(self._phase_samples("dynamic_playback"))
        result.metrics["playback"] = playback_summary
        result.metrics["playback_growth"] = split_half_growth(self._phase_samples("dynamic_playback"))
        result.metrics["playback_status_end"] = status_snapshot(status_end, monitor)
        result.notes.append(
            "Continuous dynamic playback is an active decoding/rendering state, not idle; it is reported separately from static idle."
        )
        self.check(
            result,
            playback_summary.get("rss_peak_kb", DYNAMIC_LIMIT_KB) < DYNAMIC_LIMIT_KB,
            "playback_rss_limit",
            f"playback peak RSS {playback_summary.get('rss_peak_kb', 0) / 1024:.2f} MiB >= 70 MiB",
        )
        decoded_delta = int(out_end.get("playback_frames_decoded", 0)) - int(
            out_start.get("playback_frames_decoded", 0)
        )
        presented_delta = int(out_end.get("playback_frames_presented", 0)) - int(
            out_start.get("playback_frames_presented", 0)
        )
        result.metrics["playback_counters"] = {
            "decoded_delta": decoded_delta,
            "presented_delta": presented_delta,
            "dropped_start": out_start.get("playback_frames_dropped"),
            "dropped_end": out_end.get("playback_frames_dropped"),
            "errors": out_end.get("playback_errors"),
        }
        sessions = [
            s
            for s in (out_end.get("playback_sessions") or [])
            if s.get("path") in {dynamic.raw_path, str(dynamic.path)}
        ]
        self.check(
            result,
            decoded_delta > 0 and presented_delta > 0,
            "playback_progress",
            f"decoder did not advance during steady playback: decoded+{decoded_delta} presented+{presented_delta}",
        )
        self.check(
            result,
            bool(sessions)
            and any(s.get("decoder_running") for s in sessions)
            and not out_end.get("playback_errors"),
            "playback_session_healthy",
            f"playback session unhealthy: sessions={sessions} errors={out_end.get('playback_errors')}",
        )
        self.check(
            result,
            not playback_summary.get("children_any"),
            "playback_no_children",
            f"unexpected child process(es): {playback_summary.get('children')}",
        )
        growth = result.metrics["playback_growth"]
        if growth.get("available"):
            self.check(
                result,
                growth["avg_growth_kb"] <= DYNAMIC_GROWTH_LIMIT_KB,
                "playback_growth",
                f"dynamic playback RSS grew {growth['avg_growth_kb']} KiB between halves (> {DYNAMIC_GROWTH_LIMIT_KB} KiB)",
            )
        screen = screen_changes(monitor)
        result.metrics["screen_changes"] = screen
        if screen.get("available"):
            self.check(
                result,
                bool(screen.get("changed")),
                "animated_screen_changes",
                "screen content did not change during animated playback",
            )

        # Dynamic workspace switching: multiple dynamic workspaces when configured.
        if len(config.dynamic_assignments) > 1:
            dyn_metrics: dict[str, Any] = {}
            for index, other in enumerate(config.dynamic_assignments[1:3]):
                _, out, summary = self._switch(other, f"dynamic_{index}_{other.workspace}")
                dyn_metrics[other.workspace] = summary
                self.check(
                    result,
                    out.get("presented_wallpaper") in {other.raw_path, str(other.path)},
                    f"dynamic_switch_presented_{index}",
                    f"dynamic->dynamic switch mismatch: {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
                )
            result.metrics["dynamic_to_dynamic"] = dyn_metrics
        else:
            result.notes.append(
                "dynamic->dynamic switch skipped: only one existing animated wallpaper is configured for this monitor."
            )

        # Dynamic -> static, verify decoder and FFmpeg resources are released.
        static_target = static_workspaces[0]
        _, out, switch_summary = self._switch(static_target, "dynamic_to_static")
        result.metrics["dynamic_to_static_switch"] = switch_summary
        self.check(
            result,
            out.get("presented_wallpaper") in {static_target.raw_path, str(static_target.path)},
            "dynamic_to_static_presented",
            f"dynamic->static presented {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
        )
        release_seconds = min(3.0, max(1.0, seconds / 4.0))
        release = self._phase_window("dynamic_to_static_release", release_seconds)
        result.metrics["after_dynamic_release"] = release
        self._check_static_window(result, "after_dynamic_release", release, static_target)
        status_release = self.daemon.status()
        out_release = output_diagnostics(status_release, monitor)
        self.check(
            result,
            not out_release.get("playback_paths")
            and out_release.get("active_decoder_sessions", 0) == 0
            and not out_release.get("live_frame_paths"),
            "decoder_released",
            f"dynamic decoder/live frames retained after switch: paths={out_release.get('playback_paths')} live={out_release.get('live_frame_paths')}",
        )

        # Static -> dynamic again, then leave dynamic active in steady playback.
        self.recorder.phase("static_to_dynamic")
        self.workspace.focus(dynamic.workspace_number)
        wait_presented(self.client, monitor, dynamic, timeout=20.0)
        wait_playback_progress(self.client, monitor, dynamic, timeout=15.0)
        time.sleep(0.5)
        self.recorder.phase("between")
        result.metrics["static_to_dynamic_switch"] = summarize(self._phase_samples("static_to_dynamic"))
        result.notes.append(
            "The daemon is left on the dynamic wallpaper after this scenario; the mixed scenario switches back before idle measurement."
        )
        result.status = "failed" if any(not v for v in result.checks.values()) else "passed"
        self.results.append(result)
        return result

    # -- C. Mixed ------------------------------------------------------------
    def run_mixed(self) -> ScenarioResult:
        result = ScenarioResult("mixed")
        config = self.config
        monitor = config.monitor.name
        static = config.static_assignments
        dynamic = config.dynamic_assignments
        base = static[0]
        other_static = static[1] if len(static) > 1 else static[0]
        transitions: dict[str, Any] = {}

        # Static -> static.
        _, out, summary = self._switch(other_static, "mixed_static_static")
        transitions["static_to_static"] = summary
        self.check(
            result,
            out.get("presented_workspace") == other_static.workspace
            and out.get("presented_wallpaper") in {other_static.raw_path, str(other_static.path)},
            "static_to_static",
            f"static->static mismatch: {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
        )

        if dynamic:
            dyn = dynamic[0]
            # Static -> dynamic.
            _, out, summary = self._switch(dyn, "mixed_static_dynamic")
            transitions["static_to_dynamic"] = summary
            self.check(
                result,
                out.get("presented_workspace") == dyn.workspace
                and out.get("presented_wallpaper") in {dyn.raw_path, str(dyn.path)},
                "static_to_dynamic",
                f"static->dynamic mismatch: {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
            )
            # Dynamic -> static.
            _, out, summary = self._switch(base, "mixed_dynamic_static")
            transitions["dynamic_to_static"] = summary
            self.check(
                result,
                out.get("presented_workspace") == base.workspace
                and out.get("presented_wallpaper") in {base.raw_path, str(base.path)},
                "dynamic_to_static",
                f"dynamic->static mismatch: {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
            )
            # Dynamic -> dynamic when configured.
            if len(dynamic) > 1:
                dyn2 = dynamic[1]
                self._switch(dyn, "mixed_dynamic_seed")
                _, out, summary = self._switch(dyn2, "mixed_dynamic_dynamic")
                transitions["dynamic_to_dynamic"] = summary
                self.check(
                    result,
                    out.get("presented_workspace") == dyn2.workspace
                    and out.get("presented_wallpaper") in {dyn2.raw_path, str(dyn2.path)},
                    "dynamic_to_dynamic",
                    f"dynamic->dynamic mismatch: {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
                )
            else:
                result.notes.append(
                    "dynamic->dynamic switch skipped: only one animated wallpaper is configured for this monitor."
                )
            # Rapid mixed burst larger than the global concurrency limit,
            # ending on a static workspace. Events alternate between distinct
            # workspaces so the compositor emits one event per request.
            before = self.daemon.status()
            before_counters = (before.get("runtime") or {}).get("counters") or {}
            baseline_seq = int((before.get("last_pipeline") or {}).get("seq", 0))
            self.recorder.phase("mixed_rapid")
            cycle = [dyn, other_static, base]
            burst = [cycle[index % len(cycle)] for index in range(14)]
            if burst[-1].workspace_number != base.workspace_number:
                burst[-1] = base
            interval_ms = float(self.args.rapid_interval_ms)
            if interval_ms <= 0:
                self.workspace.focus_burst([a.workspace_number for a in burst])
            else:
                for assignment in burst:
                    self.workspace.focus(assignment.workspace_number)
                    time.sleep(interval_ms / 1000.0)
            wait_presented(self.client, monitor, base, timeout=20.0)
            self._wait_theme_settled(base, baseline_seq, timeout=20.0)
            time.sleep(0.2)
            self.recorder.phase("between")
            status = self.daemon.status()
            out = output_diagnostics(status, monitor)
            rapid_summary = summarize(self._phase_samples("mixed_rapid"))
            transitions["rapid"] = rapid_summary
            result.metrics["rapid"] = rapid_summary
            after_counters = (status.get("runtime") or {}).get("counters") or {}
            failed_before = (
                int(before_counters.get("failed_transitions", 0)),
                int(before_counters.get("failed_requests", 0)),
            )
            failed_after = (
                int(after_counters.get("failed_transitions", 0)),
                int(after_counters.get("failed_requests", 0)),
            )
            deltas = {
                "started": int(after_counters.get("started_transitions", 0))
                - int(before_counters.get("started_transitions", 0)),
                "completed": int(after_counters.get("completed_transitions", 0))
                - int(before_counters.get("completed_transitions", 0)),
                "discarded": int(after_counters.get("discarded_transitions", 0))
                - int(before_counters.get("discarded_transitions", 0)),
                "released": int(after_counters.get("released_transitions", 0))
                - int(before_counters.get("released_transitions", 0)),
                "failed": failed_after[0] - failed_before[0],
            }
            max_active = (status.get("runtime") or {}).get("counters", {}).get(
                "max_concurrent_transitions"
            )
            result.metrics["rapid_counters"] = {
                "requests": len(burst),
                "before": {"failed_transitions": failed_before[0], "failed_requests": failed_before[1]},
                "after": {"failed_transitions": failed_after[0], "failed_requests": failed_after[1]},
                "started_delta": deltas["started"],
                "completed_delta": deltas["completed"],
                "discarded_delta": deltas["discarded"],
                "released_delta": deltas["released"],
                "failed_delta": deltas["failed"],
                "max_active": max_active,
                "concurrency_limit": 10,
            }
            result.notes.append(
                "Rapid mixed stress submits more than the global limit of 10 active transitions; the oldest active transition is discarded so survivors keep progressing independently."
            )
            self.check(
                result,
                out.get("presented_workspace") == base.workspace
                and out.get("presented_wallpaper") in {base.raw_path, str(base.path)},
                "rapid_final_wallpaper",
                f"rapid burst ended on wrong wallpaper: {out.get('presented_workspace')} {out.get('presented_wallpaper')}",
            )
            self.check(
                result,
                not out.get("active_transitions") and out.get("pending_transitions") == 0,
                "rapid_no_stale_transitions",
                f"rapid burst left transitions active/pending: {out.get('active_transitions')} pending={out.get('pending_transitions')}",
            )
            self.check(
                result,
                failed_after == failed_before,
                "rapid_no_failures",
                f"rapid burst increased failure counters: before={failed_before} after={failed_after}",
            )
            self.check(
                result,
                deltas["started"] == deltas["completed"] + deltas["discarded"]
                and deltas["released"] == deltas["started"]
                and deltas["failed"] == 0,
                "rapid_lifecycles_closed",
                "transition lifecycles did not all close: "
                f"started=+{deltas['started']} completed=+{deltas['completed']} "
                f"discarded=+{deltas['discarded']} released=+{deltas['released']} "
                f"failed=+{deltas['failed']}",
            )
            self.check(
                result,
                max_active is not None and int(max_active) <= 10,
                "rapid_concurrency_bounded",
                f"transition concurrency exceeded the global limit: max_active={max_active}",
            )
            self.check(
                result,
                deltas["discarded"] > 0 and max_active == 10,
                "rapid_eviction_observed",
                "rapid stress did not exercise the global transition limit: "
                f"requests={len(burst)} max_active={max_active} discarded=+{deltas['discarded']}",
            )
            # Rapid burst cleanup back to static.
            cleanup = self._phase_window("mixed_after_rapid", min(3.0, max(1.0, float(self.args.idle_seconds) / 4)))
            result.metrics["after_rapid"] = cleanup
            self._check_static_window(result, "after_rapid", cleanup, base)
        else:
            result.notes.append("Dynamic transitions skipped: no existing animated wallpaper configured.")
            result.checks["static_to_static"] = result.checks.get("static_to_static", True)

        result.metrics["transitions"] = transitions
        if len(config.monitors) > 1:
            result.notes.append(
                f"Multi-monitor switching not executed: configured assignments exist only for focused monitor {monitor}; monitors={[m.name for m in config.monitors]}."
            )
        else:
            result.notes.append("Multi-monitor scenario skipped: only one monitor is active in this session.")
        result.status = "failed" if any(not v for v in result.checks.values()) else "passed"
        self.results.append(result)
        return result

    # -- D. Idle -------------------------------------------------------------
    def run_idle(self) -> ScenarioResult:
        result = ScenarioResult("idle")
        config = self.config
        monitor = config.monitor.name
        original_assignment = next(
            (a for a in config.assignments if a.workspace_number == config.workspace_original),
            None,
        )
        baseline_seq = int((self.client.status().get("last_pipeline") or {}).get("seq", 0))
        self.workspace.restore()
        if original_assignment is not None:
            wait_presented(self.client, monitor, original_assignment, timeout=20.0)
        else:
            time.sleep(0.5)
        # Ensure the final idle target is a static assignment (the audit must
        # prove static idle cleanup even when the original workspace is animated).
        final_assignment = original_assignment if original_assignment and not original_assignment.animated else self.base_static
        if original_assignment is None or original_assignment.animated:
            self.workspace.focus(final_assignment.workspace_number)
            wait_presented(self.client, monitor, final_assignment, timeout=20.0)
        self._wait_theme_settled(final_assignment, baseline_seq, timeout=20.0)
        self.recorder.phase("final_static_idle")
        status_before = self.daemon.status()
        time.sleep(float(self.args.idle_seconds))
        status_after = self.daemon.status()
        self.recorder.phase("between")
        summary = summarize(self._phase_samples("final_static_idle"))
        result.metrics["static_idle"] = summary
        result.metrics["status"] = status_snapshot(status_after, monitor)
        # Always restore the user's original workspace; if it is animated this
        # changes the daemon from static idle back to active playback after the
        # static idle measurement window.
        if original_assignment is not None and original_assignment.animated:
            self.workspace.restore()
            wait_presented(self.client, monitor, original_assignment, timeout=20.0)
            result.notes.append(
                f"Original workspace {config.workspace_original} is animated; restored after the static idle window."
            )
        result.notes.append(
            "Dynamic playback steady-state was measured in scenario B as active playback; this idle window is static (no decoder/render work)."
        )
        self._check_static_window(result, "final_idle", summary, final_assignment)
        out = output_diagnostics(status_after, monitor)
        self.check(
            result,
            not out.get("active_transitions")
            and out.get("pending_transitions") == 0
            and not out.get("playback_paths")
            and out.get("active_decoder_sessions", 0) == 0
            and not out.get("live_frame_paths"),
            "idle_no_active_work",
            f"idle daemon still has work: active={bool(out.get('active_transitions'))} pending={out.get('pending_transitions')} playback={out.get('playback_paths')} live={out.get('live_frame_paths')}",
        )
        self.check(
            result,
            summary.get("cpu_avg_percent") is not None,
            "idle_cpu_measured",
            "CPU utilization could not be measured",
        )
        if not summary.get("gpu_available"):
            result.notes.append(
                f"GPU telemetry unavailable: {summary.get('gpu_reason') or 'unknown reason'}"
            )
        self.check(
            result,
            self._fingerprints() == self.fingerprints,
            "config_unchanged",
            "the audit changed the production config or assignment files",
        )
        result.status = "failed" if any(not v for v in result.checks.values()) else "passed"
        self.results.append(result)
        return result

    def run_all(self) -> list[ScenarioResult]:
        self.run_static()
        self.run_dynamic()
        self.run_mixed()
        self.run_idle()
        return self.results
