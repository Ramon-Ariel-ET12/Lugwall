#!/usr/bin/env python3
"""Live Hyprland memory/playback/timing regression probe for Lugwall.

Runs an isolated daemon over a real Hyprland session and enforces the strict
acceptance gates (binary MiB):

    STATIC_RSS_MIB   < 10
    ANIMATED_RSS_MIB < 70

It checks a clean 30-second static-startup window with no navigation, real
1080p MP4 playback during transitions and in a fresh animated daemon session,
return to static with decoder/live-frame cleanup, repeated animated/static
changes, rapid transitions, a final 30-second idle window, daemon process
identity/uniqueness, and continuously sampled RSS/PSS/USS/anon/file, Wayland
and GPU pool accounting, FFmpeg/Vulkan mappings, threads and children. It never
substitutes mock backends for the daemon.

Requirements: Linux, Hyprland (`hyprctl`), a running Wayland session, `ffmpeg`
(or `--video 1920x1080.mp4`), and no other running lugwall daemon. Test fixtures
are generated in a temporary directory; the user's wallpapers/configuration are
not modified. `grim` is used, when available, to verify the animated output
actually changes on screen. The full machine-readable report is written with
`--json-out`; exit status is nonzero on any failure.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
STATIC_LIMIT_KB = 10 * 1024
ANIMATED_LIMIT_KB = 70 * 1024
# Background-growth guard for the stabilized static idle window. This is a
# stability check in addition to the mandatory <10 MiB RSS ceiling, never a
# replacement for it.
STATIC_GROWTH_LIMIT_KB = 1024
STALL_SECONDS = 2.0


def write_png(path: Path, width: int, height: int, rgb: tuple[int, int, int]) -> None:
    row = b"\x00" + bytes(rgb) * width
    raw = row * height

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )
    path.write_bytes(png)


def make_video(path: Path, seconds: int = 4) -> bool:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        return False
    base = [
        ffmpeg,
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        f"testsrc2=size=1920x1080:rate=24:duration={seconds}",
        "-pix_fmt",
        "yuv420p",
    ]
    for codec in (["-c:v", "libx264", "-preset", "veryfast"], ["-c:v", "mpeg4"]):
        result = subprocess.run(base + codec + [str(path)], capture_output=True)
        if result.returncode == 0 and path.is_file() and path.stat().st_size > 0:
            return True
    return False


def video_dimensions(path: Path) -> tuple[int, int] | None:
    ffprobe = shutil.which("ffprobe")
    if not ffprobe:
        return None
    result = subprocess.run(
        [
            ffprobe,
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0:s=x",
            str(path),
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if result.returncode != 0:
        raise RuntimeError(f"ffprobe failed for {path}: {result.stderr.strip()}")
    parts = result.stdout.strip().split("x")
    if len(parts) != 2:
        return None
    try:
        return int(parts[0]), int(parts[1])
    except ValueError:
        return None


class Probe:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.binary = str(Path(args.binary).resolve())
        self.tmp = Path(tempfile.mkdtemp(prefix="lugwall-memory-regression-"))
        self.config_dir = self.tmp / "config" / "lugwall"
        self.cache_dir = self.tmp / "cache"
        self.run_dir = self.tmp / "run"
        self.wallpaper_dir = self.config_dir / "wallpapers"
        self.config_dir.mkdir(parents=True)
        self.wallpaper_dir.mkdir()
        self.cache_dir.mkdir()
        self.run_dir.mkdir()
        self.socket = self.run_dir / "lugwall.sock"
        self.state = self.cache_dir / "state.json"
        self.config = self.config_dir / "config.toml"
        self.log_path = self.tmp / "daemon.log"
        self.proc: subprocess.Popen[bytes] | None = None
        self.monitor = ""
        self.last_workspace = -1
        self.duration_ms = args.duration_ms
        self.images: dict[int, Path] = {}
        self.videos: dict[int, Path] = {}
        self.samples: dict[str, dict] = {}
        self.failures: list[str] = []
        self._log_handle = None
        self.identity: dict = {}
        self.daemon_sessions: list[dict] = []
        self.identity_failures: list[str] = []
        self.video_path: Path | None = None
        self.video_dims: tuple[int, int] | None = None
        self.video_source = args.video or "generated testsrc2 1920x1080"
        self.screen_hashes: dict[str, dict] = {}
        self.gate_status: dict[str, bool] = {
            "real_playback": True,
            "resource_cleanup": True,
            "daemon_unique": True,
        }

    # -- setup ---------------------------------------------------------------
    def discover_hyprland(self) -> None:
        result = subprocess.run(
            ["hyprctl", "monitors", "-j"], capture_output=True, text=True, timeout=5
        )
        if result.returncode != 0:
            raise RuntimeError(f"hyprctl monitors failed: {result.stderr.strip()}")
        monitors = json.loads(result.stdout)
        if not monitors:
            raise RuntimeError("Hyprland reports no monitors")
        chosen = next((m for m in monitors if m.get("focused")), monitors[0])
        self.monitor = chosen["name"]
        self.last_workspace = int(chosen.get("activeWorkspace", {}).get("id", 1))
        # Start every run from a known static workspace before launching the
        # daemon so the fresh-start sample is deterministic.
        self.focus(1)

    def prepare_fixtures(self) -> None:
        colors = [
            (180, 40, 40),
            (40, 160, 70),
            (40, 80, 190),
            (190, 130, 30),
            (150, 50, 160),
            (30, 150, 170),
            (110, 110, 40),
            (120, 60, 70),
            (60, 120, 110),
        ]
        for index, color in enumerate(colors, start=1):
            image = self.tmp / f"static-{index}.png"
            write_png(image, 1920, 1080, color)
            self.images[index] = image

        video_a = self.tmp / "anim-a.mp4"
        if self.args.video:
            shutil.copyfile(self.args.video, video_a)
        elif not make_video(video_a):
            raise RuntimeError(
                "ffmpeg could not generate the 1920x1080 test video; install ffmpeg "
                "or pass --video with a real 1080p MP4"
            )
        dims = video_dimensions(video_a)
        if dims is not None and dims != (1920, 1080):
            raise RuntimeError(
                f"animated test video must be 1920x1080, got {dims[0]}x{dims[1]}"
            )
        self.video_path = video_a
        self.video_dims = dims
        video_b = self.tmp / "anim-b.mp4"
        shutil.copyfile(video_a, video_b)
        gif = self.tmp / "anim.gif"
        gif_fixture = (
            REPO / "crates" / "lugwall-wallpaper" / "tests" / "fixtures" / "two_frame.gif"
        )
        if not gif_fixture.is_file():
            raise RuntimeError("repository GIF fixture is missing")
        shutil.copyfile(gif_fixture, gif)
        self.videos = {4: video_a, 5: video_b, 6: gif}

        mapping = {ws: str(path) for ws, path in self.images.items()}
        mapping.update({ws: str(path) for ws, path in self.videos.items()})
        lines = ["[workspaces]"] + [f'{ws} = "{path}"' for ws, path in mapping.items()]
        (self.wallpaper_dir / f"{self.monitor}.toml").write_text("\n".join(lines) + "\n")
        self.config.write_text(
            f"""[wallpaper]
transition = "circle"
duration_ms = {self.duration_ms}
easing = "linear"
preload_threads = 0

[graphics]
backend = "auto"

[palette]
cache = false
"""
        )

    def daemon_processes(self) -> list[dict]:
        """Every running lugwall `__daemon` process from /proc."""
        found: list[dict] = []
        proc_root = Path("/proc")
        for entry in proc_root.iterdir():
            if not entry.name.isdigit():
                continue
            try:
                args = [
                    part.decode(errors="replace")
                    for part in (entry / "cmdline").read_bytes().split(b"\0")
                    if part
                ]
                if "__daemon" not in args[1:]:
                    continue
                exe = os.readlink(entry / "exe")
                if not (
                    os.path.basename(exe).startswith("lugwall")
                    or (args and os.path.basename(args[0]).startswith("lugwall"))
                ):
                    continue
                socket = ""
                for i, arg in enumerate(args[:-1]):
                    if arg == "--socket":
                        socket = args[i + 1]
                        break
                found.append(
                    {
                        "pid": int(entry.name),
                        "exe": exe,
                        "cmdline": args,
                        "socket": socket,
                    }
                )
            except (FileNotFoundError, ProcessLookupError, PermissionError, OSError):
                continue
        return sorted(found, key=lambda item: item["pid"])

    def _identity_snapshot(self) -> dict:
        """Read /proc state for this test daemon (and detect duplicates)."""
        if self.proc is None:
            return {"pid": None, "exe": "", "cmdline": [], "unique": False, "count": 0}
        pid = self.proc.pid
        try:
            exe = os.readlink(f"/proc/{pid}/exe")
            cmdline = [
                part.decode(errors="replace")
                for part in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
                if part
            ]
        except OSError as exc:
            return {
                "pid": pid,
                "exe": "",
                "cmdline": [],
                "unique": False,
                "count": 0,
                "error": str(exc),
            }
        exe_clean = exe.removesuffix(" (deleted)")
        exe_matches = os.path.realpath(exe_clean) == os.path.realpath(self.binary)
        cmd_ok = (
            len(cmdline) >= 2
            and cmdline[1] == "__daemon"
            and "--foreground" in cmdline
            and "--socket" in cmdline
            and str(self.socket) in cmdline
        )
        procs = self.daemon_processes()
        own = [p for p in procs if p["pid"] == pid]
        others = [p for p in procs if p["pid"] != pid]
        unique = len(procs) == 1 and len(own) == 1 and not others
        return {
            "pid": pid,
            "exe": exe,
            "exe_matches_binary": exe_matches,
            "cmdline_ok": cmd_ok,
            "cmdline": cmdline,
            "daemon_processes": procs,
            "other_daemons": others,
            "count": len(procs),
            "unique": unique,
            "identity_ok": exe_matches and cmd_ok and unique,
        }

    def require_unique_identity(self) -> dict:
        snap = self._identity_snapshot()
        if not snap.get("identity_ok"):
            failures = []
            if not snap.get("exe_matches_binary"):
                failures.append(f"exe {snap.get('exe')!r} != {self.binary!r}")
            if not snap.get("cmdline_ok"):
                failures.append(f"unexpected cmdline {snap.get('cmdline')!r}")
            if not snap.get("unique"):
                failures.append(
                    f"expected one daemon, saw {snap.get('count')}: {snap.get('daemon_processes')}"
                )
            raise RuntimeError("daemon identity/uniqueness failure: " + "; ".join(failures))
        return snap

    def start(self) -> None:
        existing = self.daemon_processes()
        if existing:
            raise RuntimeError(
                "refusing to start a regression daemon while another lugwall daemon is "
                f"running (stop it first with `lugwall daemon stop`): {existing}"
            )
        if self.socket.exists():
            self.socket.unlink()
        env = os.environ.copy()
        env["XDG_CONFIG_HOME"] = str(self.tmp / "config")
        env["XDG_CACHE_HOME"] = str(self.cache_dir)
        # Keep XDG_RUNTIME_DIR/WAYLAND_DISPLAY from the live session so the
        # daemon binds its layer surface to the real compositor socket.
        env.setdefault("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
        env["LUGWALL_DEBUG"] = "1"
        mode = "ab" if self.log_path.exists() else "wb"
        self._log_handle = self.log_path.open(mode)
        self.proc = subprocess.Popen(
            [
                self.binary,
                "__daemon",
                "--foreground",
                "--config",
                str(self.config),
                "--socket",
                str(self.socket),
                "--state",
                str(self.state),
            ],
            env=env,
            stdout=self._log_handle,
            stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"daemon exited early:\n{self.log_tail()}")
            if self.socket.exists():
                try:
                    status = self.status()
                    outputs = status.get("runtime", {}).get("outputs", {})
                    if outputs:
                        self.monitor = sorted(outputs)[0]
                        self.identity = self.require_unique_identity()
                        self.daemon_sessions.append(
                            {
                                "pid": self.identity["pid"],
                                "exe": self.identity["exe"],
                                "cmdline": self.identity["cmdline"],
                            }
                        )
                        return
                except Exception:
                    pass
            time.sleep(0.05)
        raise RuntimeError(f"daemon socket did not become ready:\n{self.log_tail()}")

    def stop(self, cleanup: bool = True) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=3)
        self.proc = None
        if self._log_handle is not None:
            self._log_handle.close()
            self._log_handle = None
        if cleanup:
            leftovers = self.daemon_processes()
            if leftovers:
                self.identity_failures.append(
                    f"daemon process remained after stop: {leftovers}"
                )
            if not self.args.keep:
                shutil.rmtree(self.tmp, ignore_errors=True)

    # -- daemon helpers ------------------------------------------------------
    def status(self) -> dict:
        result = subprocess.run(
            [
                self.binary,
                "--config",
                str(self.config),
                "--socket",
                str(self.socket),
                "status",
                "--json",
            ],
            capture_output=True,
            text=True,
            timeout=5,
        )
        if result.returncode != 0:
            raise RuntimeError(f"status failed: {result.stderr.strip()}")
        return json.loads(result.stdout)

    def log_tail(self, lines: int = 40) -> str:
        if not self.log_path.is_file():
            return ""
        return "\n".join(self.log_path.read_text(errors="replace").splitlines()[-lines:])

    def focus(self, workspace: int) -> None:
        if workspace == self.last_workspace:
            return
        commands = [
            [
                "hyprctl",
                "dispatch",
                f"hl.dsp.focus({{ workspace = {workspace}, on_current_monitor = true }})",
            ],
            ["hyprctl", "dispatch", "workspace", str(workspace)],
        ]
        last_error = ""
        for command in commands:
            result = subprocess.run(command, capture_output=True, text=True)
            text = (result.stdout + result.stderr).strip()
            if result.returncode == 0 and "error" not in text.lower() and "invalid" not in text.lower():
                self.last_workspace = workspace
                return
            last_error = text
        raise RuntimeError(f"hyprctl could not focus workspace {workspace}: {last_error}")

    def output_status(self, status: dict | None = None) -> dict:
        status = status or self.status()
        return status["runtime"]["outputs"][self.monitor]

    def wait_settled(self, timeout: float = 20.0, expect_workspace: int | None = None) -> dict:
        deadline = time.monotonic() + timeout
        last = {}
        stable_since: float | None = None
        target = str(expect_workspace) if expect_workspace is not None else str(self.last_workspace)
        while time.monotonic() < deadline:
            status = self.status()
            out = self.output_status(status)
            last = out
            settled = (
                out["requested_workspace"] == target
                and out["presented_workspace"] == target
                and not out["active_transitions"]
                and out["pending_transitions"] == 0
                and not out["playback_paths"]
            )
            if settled:
                # Hyprland can deliver a trailing duplicate workspace event
                # after the first visually settled poll; require a short quiet
                # window so checks observe the quiescent daemon.
                if stable_since is None:
                    stable_since = time.monotonic()
                elif time.monotonic() - stable_since >= 0.35:
                    return status
            else:
                stable_since = None
            time.sleep(0.05)
        raise RuntimeError(f"did not settle on workspace {expect_workspace}: {last}")

    def wait_workspace_visible(self, workspace: int, timeout: float = 12.0) -> dict:
        deadline = time.monotonic() + timeout
        last = {}
        while time.monotonic() < deadline:
            status = self.status()
            out = self.output_status(status)
            last = out
            if (
                out["requested_workspace"] == str(workspace)
                and out["presented_workspace"] == str(workspace)
                and not out["active_transitions"]
                and out["pending_transitions"] == 0
            ):
                return status
            time.sleep(0.05)
        raise RuntimeError(f"workspace {workspace} did not become visible: {last}")

    def memory(self) -> dict:
        assert self.proc is not None
        pid = self.proc.pid
        identity = self._identity_snapshot()
        if not identity.get("identity_ok"):
            self.gate_status["daemon_unique"] = False
            msg = (
                "daemon identity/uniqueness failure: "
                f"pid={pid} exe={identity.get('exe')} count={identity.get('count')} "
                f"other={identity.get('other_daemons')} cmd_ok={identity.get('cmdline_ok')}"
            )
            if msg not in self.identity_failures:
                self.identity_failures.append(msg)
        status_fields: dict[str, int] = {}
        wanted = {
            "VmRSS": "rss_kb",
            "VmHWM": "hwm_kb",
            "VmPeak": "peak_kb",
            "VmSize": "vmsize_kb",
            "RssAnon": "anon_kb",
            "RssFile": "file_kb",
            "RssShmem": "shmem_kb",
            "Threads": "threads",
        }
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            key = line.split(":", 1)[0]
            if key in wanted:
                value = line.split(":", 1)[1].strip().split()[0]
                status_fields[wanted[key]] = int(value)
        rollup: dict[str, int] = {}
        rollup_wanted = {
            "Rss": "rollup_rss_kb",
            "Pss": "pss_kb",
            "Pss_Anon": "pss_anon_kb",
            "Pss_File": "pss_file_kb",
            "Pss_Shmem": "pss_shmem_kb",
            "Private_Clean": "private_clean_kb",
            "Private_Dirty": "private_dirty_kb",
            "Shared_Clean": "shared_clean_kb",
            "Shared_Dirty": "shared_dirty_kb",
            "Anonymous": "rollup_anon_kb",
            "Swap": "swap_kb",
        }
        for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            key = line.split(":", 1)[0]
            if key in rollup_wanted:
                rollup[rollup_wanted[key]] = int(line.split(":", 1)[1].split()[0])
        uss_kb = rollup.get("private_clean_kb", 0) + rollup.get("private_dirty_kb", 0)
        heap_rss_kb = 0
        ffmpeg_rss_kb = 0
        gpu_libs_rss_kb = 0
        ffmpeg_libraries: set[str] = set()
        gpu_libraries: set[str] = set()
        current_path = ""
        for line in Path(f"/proc/{pid}/smaps").read_text().splitlines():
            if "-" in line and " " in line and line[0].isdigit():
                parts = line.split()
                current_path = parts[5] if len(parts) > 5 else "[anonymous]"
            elif line.startswith("Rss:"):
                rss = int(line.split()[1])
                if current_path == "[heap]":
                    heap_rss_kb += rss
                base = os.path.basename(current_path)
                if base.startswith("libav") or base.startswith("libsw"):
                    ffmpeg_rss_kb += rss
                    if rss:
                        ffmpeg_libraries.add(base)
                elif "libvulkan" in base or base.startswith("libLLVM"):
                    gpu_libs_rss_kb += rss
                    if rss:
                        gpu_libraries.add(base)
        children = []
        for task in Path(f"/proc/{pid}/task").iterdir():
            child_file = task / "children"
            if child_file.is_file():
                for child in child_file.read_text().split():
                    cmdline = Path(f"/proc/{child}/cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")
                    children.append({"pid": int(child), "cmdline": cmdline.strip()})
        try:
            daemon_status = self.status()
            out = self.output_status(daemon_status)
            counters = daemon_status["runtime"]["counters"]
        except Exception as exc:  # pragma: no cover - diagnostics must not crash measurement
            daemon_status = {}
            out = {}
            counters = {}
            msg = f"status failed during memory sample: {exc}"
            if msg not in self.failures:
                self.failures.append(msg)
        try:
            fds = len(list(Path(f"/proc/{pid}/fd").iterdir()))
        except OSError:
            fds = -1
        try:
            thread_names = sorted(
                (Path(f"/proc/{pid}/task/{task.name}/comm").read_text().strip() for task in Path(f"/proc/{pid}/task").iterdir())
            )
        except OSError:
            thread_names = []
        return {
            **status_fields,
            **rollup,
            "uss_kb": uss_kb,
            "rss_mib": round(status_fields.get("rss_kb", 0) / 1024, 2),
            "pss_mib": round(rollup.get("pss_kb", 0) / 1024, 2),
            "uss_mib": round(uss_kb / 1024, 2),
            "hwm_mib": round(status_fields.get("hwm_kb", 0) / 1024, 2),
            "heap_rss_kb": heap_rss_kb,
            "ffmpeg_rss_kb": ffmpeg_rss_kb,
            "ffmpeg_mapped": bool(ffmpeg_libraries),
            "ffmpeg_libraries": sorted(ffmpeg_libraries),
            "gpu_libs_rss_kb": gpu_libs_rss_kb,
            "gpu_libs_mapped": bool(gpu_libraries),
            "gpu_libraries": sorted(gpu_libraries),
            "fds": fds,
            "thread_names": thread_names,
            "children": children,
            "daemon_pid": pid,
            "daemon_exe": identity.get("exe"),
            "daemon_exe_matches_binary": identity.get("exe_matches_binary", False),
            "daemon_cmdline": identity.get("cmdline"),
            "daemon_cmdline_ok": identity.get("cmdline_ok", False),
            "daemon_process_count": identity.get("count", 0),
            "daemon_unique": identity.get("unique", False),
            "daemon_other_processes": identity.get("other_daemons", []),
            "daemon_identity_ok": identity.get("identity_ok", False),
            "active_transitions": len(out.get("active_transitions", [])),
            "active_frame_bytes": out.get("active_frame_bytes", 0),
            "pending_transitions": out.get("pending_transitions", 0),
            "pending_prepared_bytes": out.get("pending_prepared_bytes", 0),
            "playback_paths": out.get("playback_paths", []),
            "playback_sessions": out.get("playback_sessions", []),
            "active_decoder_sessions": out.get("active_decoder_sessions", 0),
            "live_frame_paths": out.get("live_frame_paths", []),
            "live_frame_bytes": out.get("live_frame_bytes", 0),
            "live_shm_pool_bytes": out.get("live_shm_pool_bytes", 0),
            "retired_shm_pool_bytes": out.get("retired_shm_pool_bytes", 0),
            "graveyard_shm_pool_bytes": out.get("graveyard_shm_pool_bytes", 0),
            "live_gpu_pool_bytes": out.get("live_gpu_pool_bytes", 0),
            "retired_gpu_pool_bytes": out.get("retired_gpu_pool_bytes", 0),
            "graveyard_gpu_pool_bytes": out.get("graveyard_gpu_pool_bytes", 0),
            "frame_callbacks_outstanding": out.get("frame_callbacks_outstanding", 0),
            "callback_timed_out": out.get("callback_timed_out", False),
            "playing_path": out.get("playing_path"),
            "presented_wallpaper": out.get("presented_wallpaper"),
            "presented_workspace": out.get("presented_workspace"),
            "requested_workspace": out.get("requested_workspace"),
            "last_completed_sequence": out.get("last_completed_sequence"),
            "playback_frames_decoded": out.get("playback_frames_decoded", 0),
            "playback_frames_presented": out.get("playback_frames_presented", 0),
            "playback_frames_dropped": out.get("playback_frames_dropped", 0),
            "playback_errors": out.get("playback_errors", []),
            "counters": counters,
        }

    def sample(self, name: str) -> dict:
        sample = self.memory()
        self.samples[name] = sample
        return sample

    def screen_sha256(self) -> str | None:
        grim = shutil.which("grim")
        if not grim:
            return None
        result = subprocess.run(
            [grim, "-o", self.monitor, "-"], capture_output=True, timeout=5
        )
        if result.returncode != 0 or not result.stdout:
            return None
        return hashlib.sha256(result.stdout).hexdigest()

    def verify_screen_changes(self, label: str, delay: float = 0.6) -> bool:
        first = self.screen_sha256()
        if first is None:
            self.screen_hashes[label] = {"available": False}
            return True
        time.sleep(delay)
        second = self.screen_sha256()
        changed = second is not None and second != first
        self.screen_hashes[label] = {
            "available": True,
            "first_sha256": first,
            "second_sha256": second,
            "changed": changed,
        }
        self.check(changed, f"{label}: animated screen content did not change")
        return changed

    def sample_window(
        self,
        name: str,
        seconds: float,
        limit_kb: int,
        interval: float = 1.0,
        *,
        expect_static: bool = False,
    ) -> list[dict]:
        start = time.monotonic()
        samples: list[dict] = []
        while True:
            elapsed = time.monotonic() - start
            if elapsed >= seconds:
                break
            sample = self.memory()
            sample["t_s"] = round(elapsed, 3)
            samples.append(sample)
            time.sleep(min(interval, max(0.02, seconds - (time.monotonic() - start))))
        if not samples or samples[-1]["t_s"] < seconds - 0.05:
            sample = self.memory()
            sample["t_s"] = round(time.monotonic() - start, 3)
            samples.append(sample)
        worst = max(samples, key=lambda item: item["rss_kb"])
        max_rss_kb = worst["rss_kb"]
        min_rss_kb = min(s["rss_kb"] for s in samples)
        growth_kb = max_rss_kb - min_rss_kb
        self.samples[f"{name}_window"] = samples
        self.samples[name] = worst
        self.samples[f"{name}_summary"] = {
            "samples": len(samples),
            "seconds": seconds,
            "first_rss_kb": samples[0]["rss_kb"],
            "min_rss_kb": min_rss_kb,
            "max_rss_kb": max_rss_kb,
            "last_rss_kb": samples[-1]["rss_kb"],
            "growth_kb": growth_kb,
            "max_pss_kb": max(s["pss_kb"] for s in samples),
            "max_uss_kb": max(s["uss_kb"] for s in samples),
            "max_anon_kb": max(s["anon_kb"] for s in samples),
            "max_file_kb": max(s["file_kb"] for s in samples),
            "threads": sorted({s["threads"] for s in samples}),
        }
        self.check(
            max_rss_kb < limit_kb,
            f"{name}: max RSS {max_rss_kb / 1024:.2f} MiB >= {limit_kb / 1024:.0f} MiB "
            f"at t={worst.get('t_s')}s",
        )
        bad_identity = [s for s in samples if not s.get("daemon_identity_ok")]
        if bad_identity:
            self.check(False, f"{name}: daemon identity/uniqueness failed: {bad_identity[0]}")
        if any(s["children"] for s in samples):
            self.check(False, f"{name}: child processes present: {next(s['children'] for s in samples if s['children'])}")
        if expect_static:
            bad_static = [
                s
                for s in samples
                if s["playback_paths"]
                or s["playback_sessions"]
                or s["active_decoder_sessions"]
                or s["live_frame_paths"]
                or s["active_transitions"]
                or s["pending_transitions"]
                or s["active_frame_bytes"]
                or s["pending_prepared_bytes"]
                or s["playback_errors"]
            ]
            if bad_static:
                first = bad_static[0]
                self.gate_status["resource_cleanup"] = False
                self.check(
                    False,
                    f"{name}: static window retained resources at t={first.get('t_s')}s: "
                    f"paths={first['playback_paths']} sessions={first['playback_sessions']} "
                    f"live={first['live_frame_paths']} active={first['active_transitions']} "
                    f"pending={first['pending_transitions']} bytes={first['active_frame_bytes']}",
                )
            mapped_ffmpeg = [s for s in samples if s["ffmpeg_mapped"]]
            mapped_gpu = [s for s in samples if s["gpu_libs_mapped"]]
            if mapped_ffmpeg:
                self.gate_status["resource_cleanup"] = False
                self.check(
                    False,
                    f"{name}: static path mapped FFmpeg libraries: {mapped_ffmpeg[0]['ffmpeg_libraries']}",
                )
            if mapped_gpu:
                self.gate_status["resource_cleanup"] = False
                self.check(
                    False,
                    f"{name}: static path mapped Vulkan/LLVM libraries: {mapped_gpu[0]['gpu_libraries']}",
                )
            if growth_kb > STATIC_GROWTH_LIMIT_KB:
                self.check(
                    False,
                    f"{name}: background RSS growth {growth_kb} KiB > {STATIC_GROWTH_LIMIT_KB} KiB "
                    f"over {seconds}s",
                )
            if any(s["counters"].get("playback_frames_decoded", 0) for s in samples) or any(
                s["counters"].get("playback_frames_presented", 0) for s in samples
            ):
                self.samples[f"{name}_summary"]["note"] = "cumulative playback counters non-zero"
        return samples

    # -- assertions / scenarios ---------------------------------------------
    def check(self, condition: bool, message: str) -> None:
        if not condition:
            self.failures.append(message)
            print(f"FAIL: {message}", file=sys.stderr)

    def require(self, condition: bool, message: str) -> None:
        if not condition:
            raise RuntimeError(message)

    def run_timing_probe(self, target_workspace: int) -> None:
        """Capture live transition diagnostics for one clean switch."""
        # Start from a static workspace and switch back to another static one.
        self.focus(target_workspace)
        observed = []
        completed = None
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            status = self.status()
            out = self.output_status(status)
            for transition in out["active_transitions"]:
                observed.append(dict(transition))
            log = self.log_path.read_text(errors="replace").splitlines()
            for line in reversed(log):
                if (
                    f"transition: completed seq={out['last_completed_sequence']}" in line
                    and "kind=Workspace" in line
                ):
                    completed = line
                    break
            if completed and not out["active_transitions"]:
                break
            time.sleep(0.02)
        timed = [t for t in observed if t.get("started_at_ms") is not None and t["duration_ms"] > 0]
        self.samples.setdefault("timing", {})["active_samples"] = timed
        self.samples["timing"]["completion_log"] = completed or ""
        if completed:
            import re

            match = re.search(r"visible=([0-9.]+)ms admitted_elapsed=([0-9.]+)ms", completed)
            if match:
                self.samples["timing"]["completed_visible_ms"] = float(match.group(1))
                self.check(
                    float(match.group(1)) >= self.duration_ms - 20,
                    f"visible transition duration {match.group(1)}ms is shorter than configured {self.duration_ms}ms",
                )
        if timed:
            first_presented = next(
                (t for t in timed if t["presented_frames"] >= 1 and t["current_progress"] <= 0.35),
                None,
            )
            if first_presented:
                self.samples["timing"]["first_visible_progress"] = min(
                    t["current_progress"] for t in timed if t["presented_frames"] >= 1
                )
                self.samples["timing"]["admission_to_first_submit_ms"] = first_presented[
                    "admission_to_first_submit_ms"
                ]
                self.samples["timing"]["first_submit_to_present_ms"] = first_presented[
                    "first_submit_to_present_ms"
                ]
                self.samples["timing"]["event_to_first_visible_ms"] = first_presented[
                    "event_to_first_visible_ms"
                ]
                self.samples["timing"]["prep_duration_ms"] = first_presented[
                    "prep_duration_ms"
                ]
            self.check(
                any(t["presented_frames"] >= 1 and t["current_progress"] < 0.5 for t in timed),
                "no transition was observed presenting its first frame near progress zero",
            )

    def playback_window_checks(
        self, name: str, window: list[dict], expected_video: Path
    ) -> None:
        """Assert real, advancing, non-stalled animated presentation."""
        if len(window) < 2:
            self.gate_status["real_playback"] = False
            self.check(False, f"{name}: insufficient playback samples")
            return
        ok = True
        first, last = window[0], window[-1]
        decoded_delta = last["playback_frames_decoded"] - first["playback_frames_decoded"]
        presented_delta = last["playback_frames_presented"] - first["playback_frames_presented"]
        max_present_gap = 0.0
        last_present = first["playback_frames_presented"]
        last_change_t = first["t_s"]
        for sample in window[1:]:
            presented = sample["playback_frames_presented"]
            if presented > last_present:
                last_present = presented
                last_change_t = sample["t_s"]
            else:
                max_present_gap = max(max_present_gap, sample["t_s"] - last_change_t)
        max_present_gap = max(max_present_gap, last["t_s"] - last_change_t)
        video = str(expected_video)
        checks = {
            "has_playback_path": all(bool(s["playback_paths"]) for s in window),
            "playing_video_path": all(s["playing_path"] == video for s in window),
            "presented_video": all(s["presented_wallpaper"] == video for s in window),
            "decoder_running": all(
                bool(s["playback_sessions"])
                and all(sess.get("decoder_running") for sess in s["playback_sessions"])
                for s in window
            ),
            "no_playback_errors": all(not s["playback_errors"] for s in window),
            "decoded_advanced": decoded_delta > 0,
            "presented_advanced": presented_delta > 0,
            "not_stalled": max_present_gap <= STALL_SECONDS,
            "no_children": all(not s["children"] for s in window),
        }
        self.samples[f"{name}_playback"] = {
            "decoded_delta": decoded_delta,
            "presented_delta": presented_delta,
            "max_present_gap_s": round(max_present_gap, 3),
            "stall_limit_s": STALL_SECONDS,
            "checks": checks,
        }
        for key, passed in checks.items():
            if not passed:
                ok = False
                self.check(False, f"{name}: playback check failed: {key}")
        if ok:
            self.verify_screen_changes(name)
            if not self.screen_hashes.get(name, {}).get("changed", True):
                ok = False
        if not ok:
            self.gate_status["real_playback"] = False

    def verify_clean_static(self, name: str, sample: dict, expected_image: Path) -> bool:
        ok = (
            sample["rss_kb"] < STATIC_LIMIT_KB
            and sample["pss_kb"] < STATIC_LIMIT_KB
            and sample["uss_kb"] < STATIC_LIMIT_KB
            and not sample["playback_paths"]
            and not sample["playback_sessions"]
            and sample["active_decoder_sessions"] == 0
            and not sample["live_frame_paths"]
            and sample["active_transitions"] == 0
            and sample["pending_transitions"] == 0
            and sample["active_frame_bytes"] == 0
            and sample["pending_prepared_bytes"] == 0
            and not sample["ffmpeg_mapped"]
            and not sample["gpu_libs_mapped"]
            and not sample["children"]
            and sample["daemon_identity_ok"]
            and sample["presented_workspace"] == "2"
            and sample["presented_wallpaper"] == str(expected_image)
        )
        if not ok:
            self.gate_status["resource_cleanup"] = False
            self.check(False, f"{name}: static cleanup/wallpaper mismatch: {sample}")
        return ok

    def run(self) -> int:
        self.discover_hyprland()
        self.prepare_fixtures()
        self.start()
        try:
            # A. Fresh static startup: no workspace navigation, no artificial
            # transitions, no decoder. Continuous 30-second stability window.
            static_window = self.sample_window(
                "fresh_static",
                self.args.static_seconds,
                STATIC_LIMIT_KB,
                interval=1.0,
                expect_static=True,
            )
            fresh = self.samples["fresh_static"]
            fresh_end = static_window[-1]
            self.samples["fresh"] = fresh
            self.check(
                fresh_end["presented_workspace"] == "1"
                and fresh_end["presented_wallpaper"] == str(self.images[1]),
                f"fresh static wallpaper not presented: {fresh_end['presented_workspace']} "
                f"{fresh_end['presented_wallpaper']}",
            )
            self.check(
                fresh_end["playback_frames_decoded"] == 0
                and fresh_end["playback_frames_presented"] == 0,
                "fresh static startup started a playback decoder",
            )
            self.samples["fresh_static_summary"]["presented_wallpaper"] = fresh_end[
                "presented_wallpaper"
            ]

            # 1. Static -> static navigation.
            for ws in (2, 3, 9, 5, 2, 1):
                self.focus(ws)
                time.sleep(0.22)
            self.wait_workspace_visible(1)
            time.sleep(0.5)
            static_only = self.sample("static_only")
            self.check(
                static_only["rss_kb"] < STATIC_LIMIT_KB
                and not static_only["playback_paths"]
                and not static_only["playback_sessions"]
                and not static_only["live_frame_paths"]
                and not static_only["ffmpeg_mapped"]
                and not static_only["gpu_libs_mapped"],
                f"static navigation memory/cleanup invalid: {static_only}",
            )

            # 2. Static -> animated 1080p A -> continuous playback window.
            self.focus(4)
            active_seen = False
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline:
                out = self.output_status()
                if out["active_transitions"]:
                    active_seen = True
                if (
                    out["presented_workspace"] == "4"
                    and not out["active_transitions"]
                    and out["playback_frames_presented"] > 0
                ):
                    break
                time.sleep(0.04)
            self.check(active_seen, "animated workspace switch had no active transition")
            time.sleep(0.8)
            animated_window = self.sample_window(
                "animated",
                self.args.animated_seconds,
                ANIMATED_LIMIT_KB,
                interval=0.25,
            )
            self.samples["animated_playing"] = max(
                animated_window, key=lambda item: item["rss_kb"]
            )
            self.playback_window_checks("animated", animated_window, self.videos[4])

            # 3. Animated -> static while the transition references the source;
            #    the decoder must keep producing frames until release.
            before_leave = self.output_status()
            before_decoded = before_leave["playback_frames_decoded"]
            self.focus(2)
            kept_playing = False
            deadline = time.monotonic() + self.duration_ms / 1000 + 1.0
            while time.monotonic() < deadline:
                out = self.output_status()
                if out["active_transitions"] and out["playback_paths"]:
                    if out["playback_frames_decoded"] > before_decoded:
                        kept_playing = True
                if (
                    out["presented_workspace"] == "2"
                    and not out["active_transitions"]
                    and not out["playback_paths"]
                ):
                    break
                time.sleep(0.03)
            self.wait_workspace_visible(2)
            self.wait_settled(expect_workspace=2)
            time.sleep(0.3)
            after_anim = self.sample("after_animated_static")
            self.check(kept_playing, "animated decoder did not continue during outgoing transition")
            self.verify_clean_static("after_animated_static", after_anim, self.images[2])

            # 4. Fresh animated daemon startup on a 1080p MP4 (the reboot
            #    scenario): restart with workspace 4 active before launch.
            self.stop(cleanup=False)
            self.focus(4)
            self.start()
            deadline = time.monotonic() + 4.0
            while time.monotonic() < deadline:
                out = self.output_status()
                if (
                    out["presented_workspace"] == "4"
                    and out["presented_wallpaper"] == str(self.videos[4])
                    and not out["active_transitions"]
                    and out["playback_frames_presented"] > 0
                ):
                    break
                time.sleep(0.05)
            fresh_anim_window = self.sample_window(
                "fresh_animated",
                self.args.animated_seconds,
                ANIMATED_LIMIT_KB,
                interval=0.25,
            )
            self.samples["fresh_animated_playing"] = max(
                fresh_anim_window, key=lambda item: item["rss_kb"]
            )
            self.playback_window_checks("fresh_animated", fresh_anim_window, self.videos[4])
            self.focus(2)
            self.wait_settled(expect_workspace=2)
            time.sleep(0.3)
            fresh_release = self.sample("fresh_animated_release")
            self.verify_clean_static("fresh_animated_release", fresh_release, self.images[2])

            # 5. Static -> animated A -> animated B -> static.
            self.focus(5)
            time.sleep(self.duration_ms / 1000 + 0.7)
            second = self.sample("animated_b_playing")
            self.samples["animated_b_playing"] = second
            self.check(
                second["rss_kb"] < ANIMATED_LIMIT_KB,
                f"animated B RSS {second['rss_mib']} MiB >= 70 MiB",
            )
            self.check(
                second["playback_paths"] == [str(self.videos[5])]
                and second["playing_path"] == str(self.videos[5])
                and all(
                    sess.get("decoder_running")
                    for sess in second["playback_sessions"]
                )
                and not second["playback_errors"],
                f"animated B playback invalid: {second}",
            )
            self.focus(2)
            self.wait_settled(expect_workspace=2)
            time.sleep(0.3)
            after_b = self.sample("after_animated_b_static")
            self.verify_clean_static("after_animated_b_static", after_b, self.images[2])

            # 6. Repeated visits to animated files and static returns, plus GIF.
            for ws in (5, 6, 2, 4, 6, 2):
                self.focus(ws)
                time.sleep(self.duration_ms / 1000 + 0.45)
            self.wait_settled(expect_workspace=2)
            repeated = self.sample("after_repeated_visits")
            self.verify_clean_static("after_repeated_visits", repeated, self.images[2])

            # 7. Rapid workspace bursts with latest-request-wins transitions.
            for _ in range(4):
                for ws in (1, 2, 3, 4, 5, 6, 7, 8, 9):
                    self.focus(ws)
                    time.sleep(0.03)
            self.wait_workspace_visible(9, timeout=25)
            self.wait_settled(expect_workspace=9, timeout=25)
            burst = self.sample("after_rapid_burst")
            counters = burst["counters"]
            self.check(
                counters.get("failed_transitions", 0) == 0,
                f"rapid burst had failed transitions: {counters}",
            )
            self.check(
                counters.get("started_transitions", 0)
                == counters.get("completed_transitions", 0)
                + counters.get("discarded_transitions", 0)
                and counters.get("released_transitions", 0)
                == counters.get("started_transitions", 0),
                f"rapid burst leaked transition lifecycles: {counters}",
            )
            self.check(
                burst["active_transitions"] == 0
                and burst["pending_transitions"] == 0
                and burst["active_frame_bytes"] == 0
                and not burst["playback_paths"]
                and not burst["playback_sessions"]
                and burst["rss_kb"] < STATIC_LIMIT_KB,
                f"rapid burst left active/pending state: {burst}",
            )

            # 8. Transition timing on a clean static switch.
            self.wait_settled(expect_workspace=9, timeout=25)
            self.focus(3)
            self.run_timing_probe(3)
            self.wait_settled(expect_workspace=3)

            # 9. Long idle after all transitions and playback stopped on static.
            self.focus(1)
            self.wait_settled(expect_workspace=1, timeout=20)
            idle_window = self.sample_window(
                "idle",
                self.args.idle_seconds,
                STATIC_LIMIT_KB,
                interval=1.0,
                expect_static=True,
            )
            idle = idle_window[-1]
            self.samples["idle_final"] = idle
            self.check(
                idle["rss_kb"] < STATIC_LIMIT_KB
                and idle["pss_kb"] < STATIC_LIMIT_KB
                and idle["uss_kb"] < STATIC_LIMIT_KB,
                f"long-idle RSS/PSS/USS exceeds static budget: {idle}",
            )
            self.check(
                idle["presented_workspace"] == "1"
                and idle["presented_wallpaper"] == str(self.images[1]),
                f"long idle left wrong wallpaper: {idle['presented_workspace']} {idle['presented_wallpaper']}",
            )
            self.samples["idle_final"]["idle_seconds"] = self.args.idle_seconds
        finally:
            self.stop()

        static_candidates: list[dict] = []
        for key in (
            "fresh_static",
            "static_only",
            "after_animated_static",
            "fresh_animated_release",
            "after_animated_b_static",
            "after_repeated_visits",
            "after_rapid_burst",
            "idle_final",
        ):
            sample = self.samples.get(key)
            if isinstance(sample, dict) and "rss_kb" in sample:
                static_candidates.append(sample)
        for key in ("fresh_static_window", "idle_window"):
            static_candidates.extend(self.samples.get(key, []))
        animated_candidates: list[dict] = []
        for key in ("animated_playing", "animated_b_playing", "fresh_animated_playing"):
            sample = self.samples.get(key)
            if isinstance(sample, dict) and "rss_kb" in sample:
                animated_candidates.append(sample)
        for key in ("animated_window", "fresh_animated_window"):
            animated_candidates.extend(self.samples.get(key, []))
        static_max_kb = max((s["rss_kb"] for s in static_candidates), default=0)
        animated_max_kb = max((s["rss_kb"] for s in animated_candidates), default=0)
        static_gate = bool(static_candidates) and static_max_kb < STATIC_LIMIT_KB
        animated_gate = bool(animated_candidates) and animated_max_kb < ANIMATED_LIMIT_KB
        if not static_gate:
            self.check(
                False,
                f"STATIC_RSS_MIB gate failed: max {static_max_kb / 1024:.2f} MiB >= 10 MiB",
            )
        if not animated_gate:
            self.check(
                False,
                f"ANIMATED_RSS_MIB gate failed: max {animated_max_kb / 1024:.2f} MiB >= 70 MiB",
            )
        unique_gate = not self.identity_failures
        if not unique_gate:
            for failure in self.identity_failures:
                if failure not in self.failures:
                    self.failures.append(failure)
            self.check(False, "daemon process identity/uniqueness gate failed")
        self.gate_status["daemon_unique"] = unique_gate
        self.gate_status["resource_cleanup"] = self.gate_status["resource_cleanup"] and not any(
            "cleanup" in failure or "retained resources" in failure or "mapped FFmpeg" in failure
            for failure in self.failures
        )
        gates = {
            "STATIC_RSS_MIB": {
                "limit": 10,
                "value": round(static_max_kb / 1024, 2),
                "max_kb": static_max_kb,
                "pass": static_gate,
            },
            "ANIMATED_RSS_MIB": {
                "limit": 70,
                "value": round(animated_max_kb / 1024, 2),
                "max_kb": animated_max_kb,
                "pass": animated_gate,
            },
            "REAL_PLAYBACK": {"pass": self.gate_status["real_playback"]},
            "RESOURCE_CLEANUP": {"pass": self.gate_status["resource_cleanup"]},
            "DAEMON_UNIQUE": {"pass": self.gate_status["daemon_unique"]},
        }
        report = {
            "binary": self.binary,
            "resolved_binary": str(Path(self.binary).resolve()),
            "monitor": self.monitor,
            "duration_ms": self.duration_ms,
            "static_stability_seconds": self.args.static_seconds,
            "animated_stability_seconds": self.args.animated_seconds,
            "idle_seconds": self.args.idle_seconds,
            "video_1080p_source": self.video_source,
            "video_dimensions": list(self.video_dims) if self.video_dims else None,
            "limits_kb": {"static": STATIC_LIMIT_KB, "animated": ANIMATED_LIMIT_KB},
            "limits_bytes": {
                "static": STATIC_LIMIT_KB * 1024,
                "animated": ANIMATED_LIMIT_KB * 1024,
            },
            "daemon_sessions": self.daemon_sessions,
            "gates": gates,
            "samples": self.samples,
            "screen_hashes": self.screen_hashes,
            "failures": self.failures,
            "passed": not self.failures and all(g["pass"] for g in gates.values()),
        }
        report_path = Path(self.args.json_out) if self.args.json_out else None
        if report_path:
            report_path.write_text(json.dumps(report, indent=2))
        print("=== Lugwall memory regression gates ===")
        for name, gate in gates.items():
            extra = []
            if "value" in gate:
                extra.append(f"value={gate['value']:.2f} MiB")
            if "limit" in gate:
                extra.append(f"limit<{gate['limit']} MiB")
            print(f"{name}: {'PASS' if gate['pass'] else 'FAIL'} {' '.join(extra)}".rstrip())
        print(
            json.dumps(
                {
                    "fresh_static_max_mib": self.samples.get("fresh_static_summary", {}).get("max_rss_kb", 0) / 1024,
                    "fresh_static_first_mib": self.samples.get("fresh_static_summary", {}).get("first_rss_kb", 0) / 1024,
                    "fresh_static_last_mib": self.samples.get("fresh_static_summary", {}).get("last_rss_kb", 0) / 1024,
                    "static_only_mib": self.samples.get("static_only", {}).get("rss_mib"),
                    "animated_max_mib": gates["ANIMATED_RSS_MIB"]["value"],
                    "animated_b_mib": self.samples.get("animated_b_playing", {}).get("rss_mib"),
                    "fresh_animated_max_mib": self.samples.get("fresh_animated_summary", {}).get("max_rss_kb", 0) / 1024,
                    "after_animated_mib": self.samples.get("after_animated_static", {}).get("rss_mib"),
                    "fresh_animated_release_mib": self.samples.get("fresh_animated_release", {}).get("rss_mib"),
                    "repeated_mib": self.samples.get("after_repeated_visits", {}).get("rss_mib"),
                    "burst_mib": self.samples.get("after_rapid_burst", {}).get("rss_mib"),
                    "idle_mib": self.samples.get("idle_final", {}).get("rss_mib"),
                    "idle_max_mib": self.samples.get("idle_summary", {}).get("max_rss_kb", 0) / 1024,
                    "idle_pss_mib": self.samples.get("idle_final", {}).get("pss_mib"),
                    "idle_uss_mib": self.samples.get("idle_final", {}).get("uss_mib"),
                    "idle_anon_kb": self.samples.get("idle_final", {}).get("anon_kb"),
                    "idle_file_kb": self.samples.get("idle_final", {}).get("file_kb"),
                    "idle_live_shm_pool_bytes": self.samples.get("idle_final", {}).get("live_shm_pool_bytes"),
                    "idle_retired_shm_pool_bytes": self.samples.get("idle_final", {}).get("retired_shm_pool_bytes"),
                    "idle_graveyard_shm_pool_bytes": self.samples.get("idle_final", {}).get("graveyard_shm_pool_bytes"),
                    "peak_hwm_mib": self.samples.get("idle_final", {}).get("hwm_mib"),
                    "gates": gates,
                    "failures": self.failures,
                },
                indent=2,
            )
        )
        if self.failures:
            print("\n".join(self.failures), file=sys.stderr)
            return 1
        return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default=str(REPO / "target" / "release" / "lugwall"))
    parser.add_argument("--video", help="existing 1920x1080 MP4 to use instead of generating one")
    parser.add_argument("--duration-ms", type=int, default=300)
    parser.add_argument(
        "--static-seconds",
        type=float,
        default=30.0,
        help="fresh static startup stability window in seconds (default 30)",
    )
    parser.add_argument(
        "--animated-seconds",
        type=float,
        default=10.0,
        help="continuous animated playback window in seconds (default 10)",
    )
    parser.add_argument("--idle-seconds", type=float, default=30.0)
    parser.add_argument("--json-out", help="write the full sample report to this JSON file")
    parser.add_argument("--keep", action="store_true", help="keep temporary config/assets/log")
    args = parser.parse_args()
    if not Path(args.binary).is_file():
        print(f"binary not found: {args.binary}", file=sys.stderr)
        return 2
    probe = Probe(args)
    try:
        return probe.run()
    except Exception as exc:
        print(f"probe error: {exc}", file=sys.stderr)
        if probe.log_path.is_file():
            print(probe.log_tail(), file=sys.stderr)
        if probe.proc and probe.proc.poll() is None:
            probe.stop()
        if args.json_out:
            Path(args.json_out).write_text(
                json.dumps(
                    {
                        "binary": str(Path(args.binary).resolve()),
                        "passed": False,
                        "error": str(exc),
                        "failures": [str(exc)],
                    },
                    indent=2,
                )
            )
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
