"""Environment, configuration and wallpaper-assignment discovery for the audit.

The audit never invents fixtures or reads a private copy of the user's setup:
it reads the same production config and assignment files the daemon uses and
selects real wallpapers from them.  Pure parsing helpers are kept separate so
they can be unit-tested without a compositor.
"""

from __future__ import annotations

import os
import platform
import shutil
import subprocess
import tomllib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

ANIMATED_EXTENSIONS = {"gif", "mp4", "webm", "mkv", "avi", "mov", "m4v"}


class AuditConfigError(RuntimeError):
    """A required production input or environment condition is missing."""


@dataclass
class MonitorState:
    name: str
    width: int
    height: int
    workspace: int
    focused: bool = False
    description: str = ""


@dataclass
class WallpaperAssignment:
    monitor: str
    workspace: str
    raw_path: str
    path: Path

    @property
    def workspace_number(self) -> int:
        try:
            return int(self.workspace)
        except ValueError as exc:
            raise AuditConfigError(
                f"non-numeric workspace {self.workspace!r} for {self.monitor}"
            ) from exc

    @property
    def animated(self) -> bool:
        return self.path.suffix.lower().lstrip(".") in ANIMATED_EXTENSIONS

    @property
    def exists(self) -> bool:
        return self.path.is_file()


@dataclass
class AuditConfig:
    repo: Path
    binary: Path
    binary_version: str
    config_path: Path
    config_dir: Path
    wallpapers_dir: Path
    config: dict[str, Any]
    monitors: list[MonitorState]
    monitor: MonitorState
    assignments: list[WallpaperAssignment]
    static_assignments: list[WallpaperAssignment]
    dynamic_assignments: list[WallpaperAssignment]
    workspace_original: int
    env: dict[str, str] = field(default_factory=dict)

    def assignment_for(self, workspace: str) -> WallpaperAssignment | None:
        return next((a for a in self.assignments if a.workspace == workspace), None)


def expand_home(value: str) -> Path:
    if value == "~" or value.startswith("~/"):
        return Path(os.environ.get("HOME", "")).expanduser() / value[2:] if value != "~" else Path(os.environ.get("HOME", ""))
    return Path(value).expanduser()


def resolve_path(value: str, base: Path) -> Path:
    path = Path(value)
    if value == "~" or value.startswith("~/"):
        path = Path(os.environ.get("HOME", "")).expanduser()
        if value != "~":
            path = path / value[2:]
        return path
    return path if path.is_absolute() else base / path


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def verify_release_binary(path: Path) -> str:
    if not path.is_file():
        raise AuditConfigError(
            f"release binary missing: {path} (build it with "
            "`cargo build --release --locked -p lugwall --features live,gpu`)"
        )
    if not os.access(path, os.X_OK):
        raise AuditConfigError(f"binary is not executable: {path}")
    parts = set(path.resolve().parts)
    if "debug" in parts:
        raise AuditConfigError(f"refusing debug binary for a production audit: {path}")
    result = subprocess.run(
        [str(path), "--version"], capture_output=True, text=True, timeout=10
    )
    if result.returncode != 0:
        raise AuditConfigError(
            f"cannot run {path} --version: {result.stderr.strip() or result.returncode}"
        )
    return result.stdout.strip()


def default_config_path() -> Path:
    explicit = os.environ.get("LUGWALL_CONFIG")
    if explicit:
        path = expand_home(explicit)
        if path.is_absolute():
            return path
    base = Path(os.environ.get("XDG_CONFIG_HOME", ""))
    if not base.is_absolute() or not str(base):
        base = Path(os.environ.get("HOME", "")) / ".config"
    return base / "lugwall" / "config.toml"


def load_config_file(path: Path) -> dict[str, Any]:
    if not path.is_file():
        raise AuditConfigError(
            f"Lugwall configuration is missing: {path}\n"
            "Create it (see /usr/share/doc/lugwall/config.toml.example) before auditing."
        )
    try:
        raw = path.read_bytes()
    except OSError as exc:
        raise AuditConfigError(f"cannot read configuration {path}: {exc}") from exc
    if not raw.strip():
        raise AuditConfigError(f"Lugwall configuration is empty: {path}")
    try:
        data = tomllib.loads(raw.decode("utf-8"))
    except (tomllib.TOMLDecodeError, UnicodeDecodeError) as exc:
        raise AuditConfigError(f"invalid TOML in {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise AuditConfigError(f"configuration {path} is not a TOML table")
    # The daemon refuses unknown value types/out-of-range values. Mirror the
    # keys that matter for a usable production configuration.
    palette = data.get("palette", {})
    if isinstance(palette, dict):
        contrast = palette.get("contrast", 0.0)
        if not isinstance(contrast, (int, float)) or not (-1.0 <= float(contrast) <= 1.0):
            raise AuditConfigError(f"invalid palette.contrast in {path}: {contrast!r}")
    templates = data.get("templates", {})
    if templates is not None and not isinstance(templates, dict):
        raise AuditConfigError(f"[templates] must be a table in {path}")
    return data


def wallpapers_dir_for(config: dict[str, Any], config_dir: Path) -> Path:
    wallpaper = config.get("wallpaper", {})
    if isinstance(wallpaper, dict) and wallpaper.get("dir"):
        value = wallpaper["dir"]
        if not isinstance(value, str):
            raise AuditConfigError("[wallpaper] dir must be a string")
        return resolve_path(value, config_dir)
    base = Path(os.environ.get("XDG_CONFIG_HOME", ""))
    if not base.is_absolute() or not str(base):
        base = Path(os.environ.get("HOME", "")) / ".config"
    return base / "lugwall" / "wallpapers"


def load_assignments(
    wallpapers_dir: Path, monitor: str, config_dir: Path
) -> list[WallpaperAssignment]:
    file = wallpapers_dir / f"{monitor}.toml"
    if not file.is_file():
        return []
    try:
        data = tomllib.loads(file.read_text(encoding="utf-8"))
    except (tomllib.TOMLDecodeError, UnicodeDecodeError) as exc:
        raise AuditConfigError(f"invalid assignment file {file}: {exc}") from exc
    workspaces = data.get("workspaces", {})
    if not isinstance(workspaces, dict):
        raise AuditConfigError(f"{file} has no [workspaces] table")
    out: list[WallpaperAssignment] = []
    for workspace, raw in workspaces.items():
        if not isinstance(raw, str):
            raise AuditConfigError(f"{file}: workspace {workspace!r} path is not a string")
        out.append(
            WallpaperAssignment(
                monitor=monitor,
                workspace=str(workspace),
                raw_path=raw,
                path=resolve_path(raw, config_dir),
            )
        )
    out.sort(key=lambda a: (a.workspace_number, a.workspace))
    return out


def parse_monitors_json(text: str) -> list[MonitorState]:
    import json

    try:
        raw = json.loads(text)
    except json.JSONDecodeError as exc:
        raise AuditConfigError(f"cannot parse `hyprctl monitors -j`: {exc}") from exc
    if not isinstance(raw, list):
        raise AuditConfigError("`hyprctl monitors -j` did not return a list")
    monitors: list[MonitorState] = []
    for entry in raw:
        if not isinstance(entry, dict) or not entry.get("name"):
            continue
        active = entry.get("activeWorkspace") or {}
        monitors.append(
            MonitorState(
                name=str(entry["name"]),
                width=int(entry.get("width", 0)),
                height=int(entry.get("height", 0)),
                workspace=int(active.get("id", 0)),
                focused=bool(entry.get("focused", False)),
                description=str(entry.get("description", "")),
            )
        )
    return monitors


def discover_monitors() -> list[MonitorState]:
    executable = shutil.which("hyprctl")
    if not executable:
        raise AuditConfigError(
            "hyprctl not found: the audit requires a running Hyprland session"
        )
    result = subprocess.run(
        [executable, "monitors", "-j"], capture_output=True, text=True, timeout=10
    )
    if result.returncode != 0:
        raise AuditConfigError(
            f"hyprctl monitors -j failed: {result.stderr.strip() or result.returncode}"
        )
    monitors = parse_monitors_json(result.stdout)
    if not monitors:
        raise AuditConfigError("Hyprland reports no monitors")
    return monitors


def hyprland_version() -> str:
    executable = shutil.which("hyprctl")
    if not executable:
        return "unknown (hyprctl missing)"
    try:
        result = subprocess.run(
            [executable, "version"], capture_output=True, text=True, timeout=5
        )
    except (OSError, subprocess.SubprocessError):
        return "unknown"
    if result.returncode != 0:
        return "unknown"
    lines = result.stdout.splitlines()
    return lines[0].strip() if lines else "unknown"


def hardware_summary() -> dict[str, Any]:
    cpu = "unknown"
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.lower().startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    gpus: list[str] = []
    if shutil.which("lspci"):
        try:
            result = subprocess.run(
                ["lspci", "-nn"], capture_output=True, text=True, timeout=5
            )
            for line in result.stdout.splitlines():
                if any(token in line.lower() for token in ("vga", "3d controller", "display controller")):
                    gpus.append(line.split(": ", 1)[-1].strip())
        except (OSError, subprocess.SubprocessError):
            pass
    kernel = platform.release()
    pretty = ""
    try:
        for line in Path("/etc/os-release").read_text().splitlines():
            if line.startswith("PRETTY_NAME="):
                pretty = line.split("=", 1)[1].strip().strip('"')
                break
    except OSError:
        pass
    return {
        "cpu": cpu,
        "gpus": gpus or ["unknown"],
        "kernel": kernel,
        "os": pretty or platform.platform(),
        "python": platform.python_version(),
    }


def load_audit_config(binary_override: str | None = None) -> AuditConfig:
    repo = repo_root()
    binary = Path(binary_override).resolve() if binary_override else repo / "target" / "release" / "lugwall"
    version = verify_release_binary(binary)
    config_path = default_config_path()
    config = load_config_file(config_path)
    config_dir = config_path.parent
    wallpapers_dir = wallpapers_dir_for(config, config_dir)
    monitors = discover_monitors()
    focused = next((m for m in monitors if m.focused), monitors[0])
    assignments = load_assignments(wallpapers_dir, focused.name, config_dir)
    if not assignments:
        raise AuditConfigError(
            f"no configured wallpapers for focused monitor {focused.name} in "
            f"{wallpapers_dir / (focused.name + '.toml')}"
        )
    existing = [a for a in assignments if a.exists]
    missing = [a for a in assignments if not a.exists]
    if not existing:
        raise AuditConfigError(
            "none of the configured wallpaper files exist for monitor "
            f"{focused.name}: {[str(a.path) for a in assignments]}"
        )
    static = [a for a in existing if not a.animated]
    dynamic = [a for a in existing if a.animated]
    if not static:
        raise AuditConfigError(
            f"no existing static wallpaper configured for monitor {focused.name}"
        )
    return AuditConfig(
        repo=repo,
        binary=binary,
        binary_version=version,
        config_path=config_path,
        config_dir=config_dir,
        wallpapers_dir=wallpapers_dir,
        config=config,
        monitors=monitors,
        monitor=focused,
        assignments=existing,
        static_assignments=static,
        dynamic_assignments=dynamic,
        workspace_original=focused.workspace,
        env=dict(os.environ),
    )
