"""Hyprland workspace control and daemon presentation verification."""

from __future__ import annotations

import hashlib
import json
import shutil
import subprocess
import time
from pathlib import Path
from typing import Any

from config import WallpaperAssignment
from daemon import IpcClient


class WorkspaceError(RuntimeError):
    pass


def _hyprctl(args: list[str], timeout: float = 5.0) -> str:
    exe = shutil.which("hyprctl")
    if not exe:
        raise WorkspaceError("hyprctl not found")
    result = subprocess.run([exe, *args], capture_output=True, text=True, timeout=timeout)
    text = (result.stdout + result.stderr).strip()
    if result.returncode != 0:
        raise WorkspaceError(f"hyprctl {' '.join(args)} failed: {text or result.returncode}")
    return text


class WorkspaceController:
    def __init__(self, monitor: str, original_workspace: int) -> None:
        self.monitor = monitor
        self.original_workspace = original_workspace
        self.current_workspace = original_workspace

    def focus(self, workspace: int) -> None:
        """Focus a workspace on the selected monitor using this compositor's API."""
        if workspace == self.current_workspace:
            return
        errors: list[str] = []
        commands = [
            [
                "dispatch",
                f"hl.dsp.focus({{ workspace = {workspace}, on_current_monitor = true }})",
            ],
            ["dispatch", "workspace", str(workspace)],
        ]
        for command in commands:
            try:
                text = _hyprctl(command)
            except (WorkspaceError, subprocess.TimeoutExpired) as exc:
                errors.append(str(exc))
                continue
            lowered = text.lower()
            if "error" not in lowered and "invalid" not in lowered:
                self.current_workspace = workspace
                return
            errors.append(text)
        raise WorkspaceError(
            f"hyprctl could not focus workspace {workspace}: {'; '.join(errors)}"
        )

    def focus_burst(self, workspaces: list[int]) -> None:
        """Focus a rapid sequence of workspaces in one compositor batch.

        Using one `hyprctl --batch` invocation removes per-call process latency
        so the daemon receives more than 10 workspace events faster than a
        typical transition duration, exercising concurrent transitions and
        oldest-active eviction rather than sparse sequential switches.
        """
        if not workspaces:
            return
        commands = [
            f"dispatch hl.dsp.focus({{ workspace = {workspace}, on_current_monitor = true }})"
            for workspace in workspaces
        ]
        text = _hyprctl(["--batch", "; ".join(commands)])
        lowered = text.lower()
        if "error" in lowered or "invalid" in lowered:
            raise WorkspaceError(
                f"hyprctl batch focus failed for {workspaces}: {text}"
            )
        self.current_workspace = workspaces[-1]

    def active_workspace(self) -> int:
        text = _hyprctl(["activeworkspace", "-j"])
        try:
            data = json.loads(text)
            return int(data.get("id", 0))
        except (json.JSONDecodeError, TypeError, ValueError) as exc:
            raise WorkspaceError(f"cannot parse activeworkspace: {text!r}") from exc

    def restore(self) -> None:
        self.focus(self.original_workspace)


def output_diagnostics(status: dict[str, Any], monitor: str) -> dict[str, Any]:
    outputs = (status.get("runtime") or {}).get("outputs") or {}
    if monitor not in outputs:
        raise WorkspaceError(
            f"status.runtime.outputs has no {monitor}: keys={sorted(outputs)}"
        )
    return outputs[monitor]


def _matches_wallpaper(out: dict[str, Any], assignment: WallpaperAssignment) -> bool:
    presented = out.get("presented_wallpaper")
    candidates = {assignment.raw_path, str(assignment.path)}
    return presented in candidates


def wait_presented(
    client: IpcClient,
    monitor: str,
    assignment: WallpaperAssignment,
    timeout: float = 15.0,
) -> tuple[dict[str, Any], dict[str, Any]]:
    deadline = time.monotonic() + timeout
    last: dict[str, Any] = {}
    while time.monotonic() < deadline:
        status = client.status()
        out = output_diagnostics(status, monitor)
        last = out
        settled = (
            out.get("presented_workspace") == assignment.workspace
            and _matches_wallpaper(out, assignment)
            and not out.get("active_transitions")
            and out.get("pending_transitions") == 0
        )
        if settled:
            if assignment.animated:
                if out.get("playback_frames_presented", 0) > 0 and out.get("playing_path") in {
                    assignment.raw_path,
                    str(assignment.path),
                }:
                    return status, out
            else:
                if (
                    not out.get("playback_paths")
                    and out.get("active_decoder_sessions", 0) == 0
                ):
                    return status, out
        time.sleep(0.05)
    raise WorkspaceError(
        f"workspace {assignment.workspace} ({assignment.path}) did not settle: {last}"
    )


def wait_playback_progress(
    client: IpcClient,
    monitor: str,
    assignment: WallpaperAssignment,
    timeout: float = 10.0,
) -> dict[str, Any]:
    """Wait until the native decoder presents an advancing frame and return its session."""
    deadline = time.monotonic() + timeout
    last: dict[str, Any] = {}
    while time.monotonic() < deadline:
        status = client.status()
        out = output_diagnostics(status, monitor)
        last = out
        for session in out.get("playback_sessions") or []:
            if session.get("path") in {assignment.raw_path, str(assignment.path)}:
                if (
                    session.get("decoder_running")
                    and session.get("frames_presented", 0) > 0
                    and session.get("frames_decoded", 0) > 0
                    and not session.get("error")
                ):
                    return session
        if out.get("playback_errors"):
            raise WorkspaceError(f"playback errors: {out['playback_errors']}")
        time.sleep(0.05)
    raise WorkspaceError(
        f"playback did not start/progress for {assignment.path}: {last}"
    )


def screen_sha256(monitor: str) -> tuple[str | None, str | None]:
    grim = shutil.which("grim")
    if not grim:
        return None, "grim not available"
    try:
        result = subprocess.run([grim, "-o", monitor, "-"], capture_output=True, timeout=5)
    except (OSError, subprocess.SubprocessError) as exc:
        return None, str(exc)
    if result.returncode != 0 or not result.stdout:
        return None, result.stderr.decode(errors="replace").strip() or f"exit {result.returncode}"
    return hashlib.sha256(result.stdout).hexdigest(), None


def screen_changes(monitor: str, delay: float = 0.5) -> dict[str, Any]:
    first, error = screen_sha256(monitor)
    if first is None:
        return {"available": False, "reason": error}
    time.sleep(delay)
    second, error = screen_sha256(monitor)
    if second is None:
        return {"available": False, "reason": error}
    return {
        "available": True,
        "first_sha256": first,
        "second_sha256": second,
        "changed": first != second,
    }


def status_snapshot(status: dict[str, Any], monitor: str) -> dict[str, Any]:
    try:
        out = output_diagnostics(status, monitor)
    except WorkspaceError:
        out = {}
    return {
        "state": status.get("state"),
        "degraded": status.get("degraded"),
        "version": status.get("version"),
        "graphics": status.get("graphics"),
        "animation": status.get("animation"),
        "counters": (status.get("runtime") or {}).get("counters"),
        "output": {
            key: out.get(key)
            for key in (
                "presented_workspace",
                "presented_wallpaper",
                "requested_workspace",
                "playing_path",
                "playback_paths",
                "playback_frames_decoded",
                "playback_frames_presented",
                "playback_frames_dropped",
                "playback_errors",
                "active_decoder_sessions",
                "live_frame_paths",
                "live_frame_bytes",
                "retired_shm_pool_bytes",
                "graveyard_shm_pool_bytes",
                "live_gpu_pool_bytes",
                "active_frame_bytes",
                "pending_prepared_bytes",
                "playing_path",
                "incomplete",
            )
        },
        "last_pipeline": status.get("last_pipeline"),
    }
