"""Unit tests for pure audit helpers (no compositor or daemon required)."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import config  # noqa: E402
import gpu  # noqa: E402
import metrics  # noqa: E402
import report  # noqa: E402


class ConfigParsingTests(unittest.TestCase):
    def test_parse_monitors_json(self) -> None:
        monitors = config.parse_monitors_json(
            '[{"name":"DP-1","width":2560,"height":1440,"focused":true,'
            '"activeWorkspace":{"id":3},"description":"test"}]'
        )
        self.assertEqual(len(monitors), 1)
        self.assertEqual(monitors[0].name, "DP-1")
        self.assertEqual(monitors[0].workspace, 3)
        self.assertTrue(monitors[0].focused)

    def test_assignment_classification(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            static = root / "a.jpg"
            video = root / "b.mp4"
            gif = root / "c.gif"
            for path in (static, video, gif):
                path.write_bytes(b"x")
            (root / "DP-1.toml").write_text(
                '[workspaces]\n1 = "%s"\n2 = "%s"\n3 = "%s"\n'
                % (static, video, gif)
            )
            items = config.load_assignments(root, "DP-1", root)
            self.assertEqual(len(items), 3)
            self.assertFalse(items[0].animated)
            self.assertTrue(items[1].animated)
            self.assertTrue(items[2].animated)
            self.assertTrue(all(item.exists for item in items))

    def test_resolve_path_expands_home_and_relative(self) -> None:
        base = Path("/tmp/config")
        self.assertEqual(
            config.resolve_path("/abs/w.jpg", base), Path("/abs/w.jpg")
        )
        self.assertEqual(
            config.resolve_path("rel/w.jpg", base), base / "rel/w.jpg"
        )
        self.assertTrue(str(config.resolve_path("~/w.jpg", base)).startswith("/"))


class GpuParsingTests(unittest.TestCase):
    def test_nvidia_smi_parser(self) -> None:
        util, used, total = gpu.parse_nvidia_smi("12, 512, 8192\n")
        self.assertEqual(util, 12.0)
        self.assertEqual(used, 512 * 1024 * 1024)
        self.assertEqual(total, 8192 * 1024 * 1024)

    def test_intel_gpu_top_parser(self) -> None:
        text = '{"engines":{"Render/3D":{"busy":41.5},"Blitter":{"busy":10}}}\n'
        self.assertEqual(gpu.parse_intel_gpu_top(text), 41.5)

    def test_invalid_gpu_output_raises(self) -> None:
        with self.assertRaises(ValueError):
            gpu.parse_nvidia_smi("not,a,row")
        with self.assertRaises(ValueError):
            gpu.parse_intel_gpu_top("{}")


class MetricsTests(unittest.TestCase):
    def test_parse_proc_stat(self) -> None:
        # Fields after comm: state, ppid, pgrp, session, tty, tpgid, flags,
        # minflt, cminflt, majflt, cmajflt, utime, stime, cutime, cstime, prio, nice, threads
        text = "123 (lugwall) S " + " ".join(["0"] * 10) + " 100 50 0 0 0 0 7"
        seconds, threads = metrics.parse_proc_stat(text)
        hz = metrics.os.sysconf("SC_CLK_TCK")
        self.assertAlmostEqual(seconds, 150 / hz)
        self.assertEqual(threads, 7)

    def test_summarize_uses_peaks_not_averages(self) -> None:
        samples = [
            {"alive": True, "t": 0.0, "rss_kb": 1000, "pss_kb": 900, "uss_kb": 800, "cpu_percent": 1.0, "threads": 3, "gpu": {"available": False}},
            {"alive": True, "t": 1.0, "rss_kb": 5000, "pss_kb": 4000, "uss_kb": 3000, "cpu_percent": 20.0, "threads": 5, "gpu": {"available": True, "source": "amd-sysfs", "utilization_percent": 7.0, "memory_used_bytes": 123}},
        ]
        summary = metrics.summarize(samples)
        self.assertEqual(summary["rss_peak_kb"], 5000)
        self.assertEqual(summary["rss_avg_kb"], 3000.0)
        self.assertEqual(summary["cpu_peak_percent"], 20.0)
        self.assertEqual(summary["gpu_util_peak_percent"], 7.0)
        self.assertTrue(summary["gpu_available"])

    def test_split_half_growth(self) -> None:
        samples = [
            {"alive": True, "t": float(i), "rss_kb": 1000 + i * 100}
            for i in range(8)
        ]
        growth = metrics.split_half_growth(samples)
        self.assertTrue(growth["available"])
        self.assertGreater(growth["avg_growth_kb"], 0)


class ReportTests(unittest.TestCase):
    def test_update_readme_replaces_only_delimited_section(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "README.md"
            path.write_text(
                "before\n<!-- performance-audit:start -->\nold\n"
                "<!-- performance-audit:end -->\nafter\n"
            )
            report.update_readme(path, "## New\nresult")
            text = path.read_text()
            self.assertIn("before", text)
            self.assertIn("after", text)
            self.assertIn("## New", text)
            self.assertNotIn("old", text)
            self.assertEqual(text.count("<!-- performance-audit:start -->"), 1)

    def test_render_markdown_reports_failure_and_thresholds(self) -> None:
        report_data = {
            "date": "2026-01-01 00:00:00 UTC",
            "commit": "abc123",
            "dirty_suffix": "",
            "version": "lugwall 0.2.3",
            "binary_path": "/repo/target/release/lugwall",
            "binary_version": "lugwall 0.2.3",
            "hardware": {"os": "Arch", "kernel": "7.0", "cpu": "CPU", "gpus": ["GPU"]},
            "compositor": "Hyprland",
            "renderer": {"selected": "cpu", "presentation": "wl_shm", "requested": "auto"},
            "monitor_count": 1,
            "monitors": [{"name": "HDMI-A-1", "width": 1920, "height": 1080}],
            "config_path": "/home/u/.config/lugwall/config.toml",
            "wallpapers": {"static": [{"workspace": "1", "path": "/a.jpg"}], "dynamic": [{"workspace": "2", "path": "/b.mp4"}]},
            "thresholds": {"static_kib": 10240, "dynamic_kib": 71680},
            "scenarios": [
                {"name": "static", "status": "failed", "metrics": {"steady_idle": {"rss_peak_kb": 20000, "samples": 2}}},
                {"name": "dynamic", "status": "passed", "metrics": {"playback": {"rss_peak_kb": 50000, "samples": 2}}},
                {
                    "name": "mixed",
                    "status": "passed",
                    "metrics": {
                        "rapid": {"rss_peak_kb": 40000, "samples": 2},
                        "rapid_counters": {
                            "requests": 14,
                            "max_active": 10,
                            "concurrency_limit": 10,
                            "completed_delta": 10,
                            "discarded_delta": 4,
                            "released_delta": 14,
                            "failed_delta": 0,
                        },
                    },
                },
            ],
            "failures": ["static/steady_idle_rss_limit: too big"],
            "skipped_subscenarios": [],
            "unavailable_metrics": [],
            "caveats": [],
            "duration_s": 1.0,
            "final_state": "stopped",
            "passed": False,
        }
        markdown = report.render_markdown(report_data)
        self.assertIn("Latest result: FAIL", markdown)
        self.assertIn("19.53 MiB", markdown)
        self.assertIn("too big", markdown)
        self.assertIn("max active 10", markdown)
        self.assertIn("discarded +4", markdown)
        self.assertIn("Transition stress", markdown)


if __name__ == "__main__":
    unittest.main()
