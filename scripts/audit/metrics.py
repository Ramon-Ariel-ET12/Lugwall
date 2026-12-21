"""Continuous Linux process and GPU metrics sampling for the production audit."""

from __future__ import annotations

import os
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

from gpu import GpuMonitor

PAGE_KB = 1024


@dataclass
class CpuTicks:
    total: float
    at: float


def parse_proc_stat(text: str) -> tuple[float, int]:
    """Return (user+system CPU seconds, threads) from /proc/<pid>/stat."""
    end = text.rfind(")")
    if end < 0:
        raise ValueError("malformed /proc stat")
    fields = text[end + 2 :].split()
    # fields[0] is state (field 3); utime/stime are fields 14/15.
    utime = int(fields[11])
    stime = int(fields[12])
    threads = int(fields[17])
    hz = os.sysconf("SC_CLK_TCK")
    return (utime + stime) / hz, threads


def parse_proc_status(text: str) -> dict[str, int]:
    wanted = {
        "VmRSS": "rss_kb",
        "VmHWM": "hwm_kb",
        "VmSize": "vmsize_kb",
        "RssAnon": "anon_kb",
        "RssFile": "file_kb",
        "RssShmem": "shmem_kb",
        "Threads": "threads",
    }
    out: dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, rest = line.split(":", 1)
        if key in wanted:
            try:
                out[wanted[key]] = int(rest.strip().split()[0])
            except (ValueError, IndexError):
                pass
    return out


def parse_smaps_rollup(text: str) -> dict[str, int]:
    wanted = {
        "Rss": "rollup_rss_kb",
        "Pss": "pss_kb",
        "Pss_Anon": "pss_anon_kb",
        "Pss_File": "pss_file_kb",
        "Private_Clean": "private_clean_kb",
        "Private_Dirty": "private_dirty_kb",
        "Shared_Clean": "shared_clean_kb",
        "Shared_Dirty": "shared_dirty_kb",
        "Swap": "swap_kb",
    }
    out: dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, rest = line.split(":", 1)
        if key in wanted:
            try:
                out[wanted[key]] = int(rest.strip().split()[0])
            except (ValueError, IndexError):
                pass
    return out


def mapped_libraries(pid: int) -> tuple[bool, bool, int]:
    """(ffmpeg_mapped, vulkan_mapped, mapping_count) from /proc/<pid>/maps."""
    ffmpeg = False
    vulkan = False
    count = 0
    try:
        for line in Path(f"/proc/{pid}/maps").read_text().splitlines():
            parts = line.split()
            if len(parts) < 6:
                continue
            path = parts[-1]
            base = os.path.basename(path)
            if base.startswith("libav") or base.startswith("libsw"):
                ffmpeg = True
            elif "libvulkan" in base or base.startswith("libLLVM"):
                vulkan = True
            count += 1
    except OSError:
        pass
    return ffmpeg, vulkan, count


def child_processes(pid: int) -> list[dict[str, Any]]:
    children: list[dict[str, Any]] = []
    try:
        for task in Path(f"/proc/{pid}/task").iterdir():
            child_file = task / "children"
            try:
                raw = child_file.read_text().split()
            except OSError:
                continue
            for child in raw:
                try:
                    cmdline = Path(f"/proc/{child}/cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace").strip()
                    children.append({"pid": int(child), "cmdline": cmdline})
                except (OSError, ValueError):
                    continue
    except OSError:
        pass
    return children


class Recorder:
    """Background sampler tagging every sample with the current scenario phase."""

    def __init__(
        self,
        pid_provider: Callable[[], int | None],
        interval: float = 0.1,
        gpu: GpuMonitor | None = None,
    ) -> None:
        self.pid_provider = pid_provider
        self.interval = interval
        self.gpu = gpu or GpuMonitor()
        self._lock = threading.Lock()
        self._samples: list[dict[str, Any]] = []
        self._phase = "startup"
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._pid: int | None = None
        self._last_cpu: CpuTicks | None = None
        self._last_sample_at: float | None = None
        self.errors: list[str] = []

    def start(self) -> None:
        self._thread = threading.Thread(target=self._run, name="audit-sampler", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=5.0)
            self._thread = None

    def phase(self, name: str) -> None:
        with self._lock:
            self._phase = name

    def samples(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self._samples)

    def _run(self) -> None:
        while not self._stop.is_set():
            started = time.monotonic()
            try:
                self._sample_once()
            except Exception as exc:  # diagnostics must never crash sampling
                with self._lock:
                    message = f"sampler error: {exc}"
                    if message not in self.errors:
                        self.errors.append(message)
            elapsed = time.monotonic() - started
            self._stop.wait(max(0.01, self.interval - elapsed))

    def _sample_once(self) -> None:
        pid = self._pid
        if pid is None or not Path(f"/proc/{pid}").exists():
            pid = self.pid_provider()
            if pid is not None and pid != self._pid:
                self._pid = pid
                self._last_cpu = None
                self._last_sample_at = None
        now = time.monotonic()
        with self._lock:
            phase = self._phase
        if pid is None or not Path(f"/proc/{pid}").exists():
            sample = {
                "t": now,
                "phase": phase,
                "pid": pid,
                "alive": False,
                "rss_kb": 0,
                "pss_kb": 0,
                "uss_kb": 0,
                "cpu_percent": None,
                "gpu": self.gpu.sample().as_dict(),
            }
            with self._lock:
                self._samples.append(sample)
            return
        try:
            status_text = Path(f"/proc/{pid}/status").read_text()
            stat_text = Path(f"/proc/{pid}/stat").read_text()
        except OSError:
            return
        memory = parse_proc_status(status_text)
        try:
            rollup = parse_smaps_rollup(Path(f"/proc/{pid}/smaps_rollup").read_text())
        except OSError:
            rollup = {}
        cpu_seconds, _threads = parse_proc_stat(stat_text)
        cpu_percent: float | None = None
        if self._last_cpu is not None and self._last_sample_at is not None:
            dt = now - self._last_sample_at
            if dt > 0:
                cpu_percent = round(
                    max(0.0, (cpu_seconds - self._last_cpu.total) / dt * 100.0), 3
                )
        self._last_cpu = CpuTicks(total=cpu_seconds, at=now)
        self._last_sample_at = now
        uss_kb = rollup.get("private_clean_kb", 0) + rollup.get("private_dirty_kb", 0)
        try:
            fds = len(list(Path(f"/proc/{pid}/fd").iterdir()))
        except OSError:
            fds = -1
        ffmpeg_mapped, vulkan_mapped, mappings = mapped_libraries(pid)
        children = child_processes(pid)
        gpu_sample = self.gpu.sample().as_dict()
        sample = {
            "t": now,
            "phase": phase,
            "pid": pid,
            "alive": True,
            "rss_kb": memory.get("rss_kb", 0),
            "rss_mib": round(memory.get("rss_kb", 0) / 1024.0, 3),
            "pss_kb": rollup.get("pss_kb", 0),
            "pss_mib": round(rollup.get("pss_kb", 0) / 1024.0, 3),
            "uss_kb": uss_kb,
            "uss_mib": round(uss_kb / 1024.0, 3),
            "hwm_kb": memory.get("hwm_kb", 0),
            "hwm_mib": round(memory.get("hwm_kb", 0) / 1024.0, 3),
            "anon_kb": memory.get("anon_kb", 0),
            "file_kb": memory.get("file_kb", 0),
            "shmem_kb": memory.get("shmem_kb", 0),
            "threads": memory.get("threads", 0),
            "fds": fds,
            "cpu_percent": cpu_percent,
            "cpu_seconds": cpu_seconds,
            "ffmpeg_mapped": ffmpeg_mapped,
            "vulkan_mapped": vulkan_mapped,
            "mappings": mappings,
            "children": children,
            "gpu": gpu_sample,
        }
        with self._lock:
            self._samples.append(sample)


def summarize(samples: list[dict[str, Any]]) -> dict[str, Any]:
    """Aggregate a sample window without hiding peaks or growth."""
    alive = [s for s in samples if s.get("alive")]
    if not alive:
        return {"samples": 0}
    rss = [int(s.get("rss_kb", 0)) for s in alive]
    pss = [int(s.get("pss_kb", 0)) for s in alive]
    uss = [int(s.get("uss_kb", 0)) for s in alive]
    cpu = [float(s["cpu_percent"]) for s in alive if s.get("cpu_percent") is not None]
    gpu = [s.get("gpu") or {} for s in alive]
    gpu_available = [g for g in gpu if g.get("available")]
    gpu_util = [
        float(g["utilization_percent"])
        for g in gpu_available
        if isinstance(g.get("utilization_percent"), (int, float))
    ]
    gpu_mem = [
        int(g["memory_used_bytes"])
        for g in gpu_available
        if isinstance(g.get("memory_used_bytes"), (int, float))
    ]
    duration = max(float(alive[-1].get("t", 0)) - float(alive[0].get("t", 0)), 0.0)
    return {
        "samples": len(alive),
        "duration_s": round(duration, 3),
        "rss_avg_kb": round(sum(rss) / len(rss), 1),
        "rss_peak_kb": max(rss),
        "rss_min_kb": min(rss),
        "rss_last_kb": rss[-1],
        "rss_peak_mib": round(max(rss) / 1024.0, 2),
        "pss_avg_kb": round(sum(pss) / len(pss), 1),
        "pss_peak_kb": max(pss),
        "pss_peak_mib": round(max(pss) / 1024.0, 2),
        "uss_avg_kb": round(sum(uss) / len(uss), 1),
        "uss_peak_kb": max(uss),
        "uss_peak_mib": round(max(uss) / 1024.0, 2),
        "hwm_kb": max(int(s.get("hwm_kb", 0)) for s in alive),
        "hwm_mib": round(max(int(s.get("hwm_kb", 0)) for s in alive) / 1024.0, 2),
        "growth_kb": rss[-1] - rss[0],
        "max_growth_kb": max(rss) - min(rss),
        "cpu_avg_percent": round(sum(cpu) / len(cpu), 3) if cpu else None,
        "cpu_peak_percent": round(max(cpu), 3) if cpu else None,
        "threads_max": max(int(s.get("threads", 0)) for s in alive),
        "fds_max": max(int(s.get("fds", 0)) for s in alive),
        "ffmpeg_mapped_any": any(bool(s.get("ffmpeg_mapped")) for s in alive),
        "vulkan_mapped_any": any(bool(s.get("vulkan_mapped")) for s in alive),
        "children_any": any(bool(s.get("children")) for s in alive),
        "children": next((s["children"] for s in alive if s.get("children")), []),
        "gpu_available": bool(gpu_available),
        "gpu_source": next((g.get("source") for g in gpu if g.get("source")), None),
        "gpu_reason": next((g.get("reason") for g in gpu if g.get("reason")), None),
        "gpu_device": next((g.get("device") for g in gpu if g.get("device")), None),
        "gpu_util_avg_percent": round(sum(gpu_util) / len(gpu_util), 2) if gpu_util else None,
        "gpu_util_peak_percent": round(max(gpu_util), 2) if gpu_util else None,
        "gpu_mem_peak_bytes": max(gpu_mem) if gpu_mem else None,
        "gpu_mem_total_bytes": next(
            (
                int(g["memory_total_bytes"])
                for g in gpu_available
                if isinstance(g.get("memory_total_bytes"), (int, float))
            ),
            None,
        ),
        "first_t": float(alive[0].get("t", 0)),
        "last_t": float(alive[-1].get("t", 0)),
    }


def window_slice(samples: list[dict[str, Any]], since: float, until: float | None = None) -> list[dict[str, Any]]:
    return [
        sample
        for sample in samples
        if float(sample.get("t", 0)) >= since and (until is None or float(sample.get("t", 0)) <= until)
    ]


def split_half_growth(samples: list[dict[str, Any]]) -> dict[str, Any]:
    alive = [s for s in samples if s.get("alive")]
    if len(alive) < 4:
        return {"samples": len(alive), "available": False}
    mid = len(alive) // 2
    first = summarize(alive[:mid])
    second = summarize(alive[mid:])
    first_avg = first.get("rss_avg_kb", 0)
    second_avg = second.get("rss_avg_kb", 0)
    return {
        "available": True,
        "first_half_avg_kb": first_avg,
        "second_half_avg_kb": second_avg,
        "avg_growth_kb": round(second_avg - first_avg, 1),
        "first_half_peak_kb": first.get("rss_peak_kb", 0),
        "second_half_peak_kb": second.get("rss_peak_kb", 0),
    }
