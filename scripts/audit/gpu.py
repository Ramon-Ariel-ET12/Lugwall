"""GPU telemetry detection and sampling.

Vendor tooling is optional.  We probe the common sources without assuming a
GPU vendor and explicitly report unavailability instead of fabricating zeros.
On this reference machine (AMD Cezanne/RADV) the kernel exposes
``gpu_busy_percent`` and ``mem_info_vram_*`` under ``/sys/class/drm``.
"""

from __future__ import annotations

import glob
import json
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Any


@dataclass
class GpuSample:
    available: bool
    source: str | None = None
    utilization_percent: float | None = None
    memory_used_bytes: int | None = None
    memory_total_bytes: int | None = None
    reason: str | None = None
    device: str | None = None

    def as_dict(self) -> dict[str, Any]:
        return {
            "available": self.available,
            "source": self.source,
            "utilization_percent": self.utilization_percent,
            "memory_used_bytes": self.memory_used_bytes,
            "memory_total_bytes": self.memory_total_bytes,
            "reason": self.reason,
            "device": self.device,
        }


def parse_nvidia_smi(text: str) -> tuple[float, int, int]:
    """Parse the first GPU row of nvidia-smi CSV output (util, used MiB, total MiB)."""
    line = next((row.strip() for row in text.splitlines() if row.strip()), "")
    if not line:
        raise ValueError("empty nvidia-smi output")
    fields = [part.strip() for part in line.split(",")]
    if len(fields) < 3:
        raise ValueError(f"unexpected nvidia-smi row: {line!r}")
    util = float(fields[0])
    used_mib = float(fields[1])
    total_mib = float(fields[2])
    return util, int(used_mib * 1024 * 1024), int(total_mib * 1024 * 1024)


def parse_intel_gpu_top(text: str) -> float:
    """Extract the maximum engine busy percentage from intel_gpu_top JSON output."""
    values: list[float] = []
    for line in text.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            doc = json.loads(line)
        except json.JSONDecodeError:
            continue
        engines = doc.get("engines") or {}
        for engine in engines.values():
            if isinstance(engine, dict):
                busy = engine.get("busy")
                if isinstance(busy, (int, float)):
                    values.append(float(busy))
    if not values:
        raise ValueError("no engine busy values in intel_gpu_top output")
    return max(values)


class GpuMonitor:
    def __init__(self) -> None:
        self._source: str | None = None
        self._sysfs_dirs: list[Path] = []
        self._reason: str | None = None
        self._device: str | None = None
        self._detect()

    def _detect(self) -> None:
        nvidia = shutil.which("nvidia-smi")
        if nvidia:
            try:
                result = subprocess.run(
                    [
                        nvidia,
                        "--query-gpu=utilization.gpu,memory.used,memory.total",
                        "--format=csv,noheader,nounits",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=4,
                )
                if result.returncode == 0 and result.stdout.strip():
                    self._source = "nvidia-smi"
                    self._device = "NVIDIA GPU (nvidia-smi)"
                    return
            except (OSError, subprocess.SubprocessError):
                pass
        for busy_file in sorted(glob.glob("/sys/class/drm/card*/device/gpu_busy_percent")):
            device_dir = Path(busy_file).parent
            try:
                int(Path(busy_file).read_text().strip())
            except (OSError, ValueError):
                continue
            self._sysfs_dirs.append(device_dir)
        if self._sysfs_dirs:
            self._source = "amd-sysfs"
            first = self._sysfs_dirs[0]
            vendor = _read_text(first / "vendor")
            device = _read_text(first / "device")
            self._device = (
                f"DRM sysfs {first.parent.name} (vendor {vendor or '?'} device {device or '?'})"
            )
            return
        if shutil.which("radeontop"):
            self._source = "radeontop"
            self._device = "AMD GPU (radeontop)"
            return
        if shutil.which("intel_gpu_top"):
            self._source = "intel_gpu_top"
            self._device = "Intel GPU (intel_gpu_top)"
            return
        self._reason = "no supported GPU telemetry (nvidia-smi, amdgpu sysfs, radeontop, intel_gpu_top)"

    def sample(self) -> GpuSample:
        if self._source is None:
            return GpuSample(available=False, reason=self._reason)
        if self._source == "nvidia-smi":
            exe = shutil.which("nvidia-smi")
            if not exe:
                return GpuSample(available=False, source=self._source, reason="nvidia-smi disappeared")
            try:
                result = subprocess.run(
                    [
                        exe,
                        "--query-gpu=utilization.gpu,memory.used,memory.total",
                        "--format=csv,noheader,nounits",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=3,
                )
                if result.returncode != 0:
                    raise RuntimeError(result.stderr.strip() or f"exit {result.returncode}")
                rows = [line for line in result.stdout.splitlines() if line.strip()]
                parsed = [parse_nvidia_smi(row) for row in rows]
                util = max(row[0] for row in parsed)
                used = sum(row[1] for row in parsed)
                total = sum(row[2] for row in parsed)
                return GpuSample(
                    available=True,
                    source=self._source,
                    utilization_percent=round(util, 2),
                    memory_used_bytes=used,
                    memory_total_bytes=total,
                    device=self._device,
                )
            except Exception as exc:  # telemetry failure must not break sampling
                return GpuSample(available=False, source=self._source, reason=str(exc), device=self._device)
        if self._source == "amd-sysfs":
            try:
                busy_values = []
                used = 0
                total = 0
                for directory in self._sysfs_dirs:
                    busy_values.append(int((directory / "gpu_busy_percent").read_text().strip()))
                    used += int((directory / "mem_info_vram_used").read_text().strip())
                    total += int((directory / "mem_info_vram_total").read_text().strip())
                return GpuSample(
                    available=True,
                    source=self._source,
                    utilization_percent=float(max(busy_values)),
                    memory_used_bytes=used,
                    memory_total_bytes=total,
                    device=self._device,
                )
            except (OSError, ValueError) as exc:
                return GpuSample(available=False, source=self._source, reason=str(exc), device=self._device)
        if self._source == "intel_gpu_top":
            exe = shutil.which("intel_gpu_top")
            if not exe:
                return GpuSample(available=False, source=self._source, reason="intel_gpu_top disappeared")
            try:
                result = subprocess.run(
                    [exe, "-J", "-l", "1", "-s", "200"],
                    capture_output=True,
                    text=True,
                    timeout=4,
                )
                if result.returncode != 0:
                    raise RuntimeError(result.stderr.strip() or f"exit {result.returncode}")
                util = parse_intel_gpu_top(result.stdout)
                return GpuSample(
                    available=True,
                    source=self._source,
                    utilization_percent=round(util, 2),
                    device=self._device,
                )
            except Exception as exc:
                return GpuSample(available=False, source=self._source, reason=str(exc), device=self._device)
        # radeontop needs a live TTY-oriented parser; report it as unavailable
        # rather than guessing metrics we could not verify.
        return GpuSample(
            available=False,
            source=self._source,
            reason="radeontop telemetry parser is not implemented in the audit",
            device=self._device,
        )


def _read_text(path: Path) -> str:
    try:
        return path.read_text().strip()
    except OSError:
        return ""
