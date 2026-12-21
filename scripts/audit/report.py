"""Render the latest production audit into the delimited README section."""

from __future__ import annotations

from pathlib import Path
from typing import Any

START_MARKER = "<!-- performance-audit:start -->"
END_MARKER = "<!-- performance-audit:end -->"


def _mib(kb: int | float | None) -> str:
    if kb is None:
        return "unavailable"
    return f"{float(kb) / 1024:.2f} MiB"


def _pct(value: float | int | None) -> str:
    if value is None:
        return "unavailable"
    return f"{float(value):.2f}%"


def _seconds(value: float | None) -> str:
    if value is None:
        return "unavailable"
    return f"{float(value):.2f}s"


def _bytes_mib(value: int | float | None) -> str:
    if value is None:
        return "unavailable"
    return f"{float(value) / (1024 * 1024):.1f} MiB"


def _metric_line(label: str, summary: dict[str, Any]) -> str:
    if not summary or not summary.get("samples"):
        return f"- **{label}**: no samples"
    vram = ""
    if summary.get("gpu_available") and summary.get("gpu_mem_peak_bytes") is not None:
        total = summary.get("gpu_mem_total_bytes")
        vram = (
            f", VRAM used peak {_bytes_mib(summary.get('gpu_mem_peak_bytes'))}"
            + (f" / {_bytes_mib(total)} total (host-wide)" if total is not None else "")
        )
    return (
        f"- **{label}**: RSS avg {_mib(summary.get('rss_avg_kb'))}, peak {_mib(summary.get('rss_peak_kb'))}, "
        f"min {_mib(summary.get('rss_min_kb'))}, growth {summary.get('max_growth_kb', 0)} KiB; "
        f"PSS avg {_mib(summary.get('pss_avg_kb'))}, peak {_mib(summary.get('pss_peak_kb'))}; "
        f"USS peak {_mib(summary.get('uss_peak_kb'))}; "
        f"CPU avg {_pct(summary.get('cpu_avg_percent'))}, peak {_pct(summary.get('cpu_peak_percent'))}; "
        f"GPU util avg {_pct(summary.get('gpu_util_avg_percent'))}, peak {_pct(summary.get('gpu_util_peak_percent'))}{vram}; "
        f"threads max {summary.get('threads_max')}; samples {summary.get('samples')} "
        f"over {_seconds(summary.get('duration_s'))}"
    )


def _transient_peaks(label: str, summaries: list[dict[str, Any]]) -> str:
    usable = [s for s in summaries if s and s.get("samples")]
    if not usable:
        return f"- **{label}**: no samples"
    rss_peak = max(s.get("rss_peak_kb", 0) for s in usable)
    cpu_peak = max((s.get("cpu_peak_percent") or 0.0) for s in usable)
    gpu_peak = max((s.get("gpu_util_peak_percent") or 0.0) for s in usable)
    return (
        f"- **{label}** ({len(usable)} windows, transient): max RSS peak {_mib(rss_peak)}, "
        f"max CPU peak {_pct(cpu_peak)}, max GPU util peak {_pct(gpu_peak)}"
    )


def render_markdown(report: dict[str, Any]) -> str:
    scenarios = {item["name"]: item for item in report["scenarios"]}
    static = scenarios.get("static", {})
    dynamic = scenarios.get("dynamic", {})
    mixed = scenarios.get("mixed", {})
    idle = scenarios.get("idle", {})
    static_metrics = static.get("metrics", {})
    dynamic_metrics = dynamic.get("metrics", {})
    mixed_metrics = mixed.get("metrics", {})
    idle_metrics = idle.get("metrics", {})

    status_icon = "PASS" if report["passed"] else "FAIL"
    lines: list[str] = []
    lines.append("## Production performance audit")
    lines.append("")
    lines.append(
        f"**Latest result: {status_icon}** — audit date {report['date']}; "
        f"commit `{report['commit']}`{report.get('dirty_suffix', '')} "
        f"(`{report['version']}`); production binary `{report['binary_path']}` ({report['binary_version']})."
    )
    lines.append("")
    lines.append(
        f"Environment: {report['hardware']['os']}, kernel `{report['hardware']['kernel']}`, "
        f"CPU {report['hardware']['cpu']}, GPU {', '.join(report['hardware']['gpus'])}; "
        f"compositor {report['compositor']}; renderer/backend "
        f"{report['renderer'].get('selected', '?')} / {report['renderer'].get('presentation', '?')} "
        f"(requested {report['renderer'].get('requested', '?')}); "
        f"monitors {report['monitor_count']} "
        f"({', '.join(f'{m['name']} {m['width']}x{m['height']}' for m in report['monitors'])})."
    )
    lines.append("")
    lines.append(
        f"Configuration: `{report['config_path']}`; static sample(s) "
        f"{len(report['wallpapers']['static'])}, animated sample(s) {len(report['wallpapers']['dynamic'])}; "
        f"thresholds: static < 10 MiB RSS (10,240 KiB), dynamic < 70 MiB RSS (71,680 KiB)."
    )
    if report.get("failures"):
        lines.append("")
        lines.append("**Failures:**")
        for failure in report["failures"]:
            lines.append(f"- {failure}")
    lines.append("")
    lines.append("| Scenario | Status | Key measurements |")
    lines.append("|---|---|---|")
    lines.append(
        f"| A. Static | {static.get('status', 'missing')} | "
        f"steady peak {_mib(static_metrics.get('steady_idle', {}).get('rss_peak_kb'))}, "
        f"startup peak {_mib(static_metrics.get('startup', {}).get('rss_peak_kb'))}, "
        f"idle CPU avg {_pct(static_metrics.get('steady_idle', {}).get('cpu_avg_percent'))} |"
    )
    lines.append(
        f"| B. Dynamic | {dynamic.get('status', 'missing')} | "
        f"playback peak {_mib(dynamic_metrics.get('playback', {}).get('rss_peak_kb'))}, "
        f"playback CPU avg {_pct(dynamic_metrics.get('playback', {}).get('cpu_avg_percent'))}, "
        f"GPU peak {_pct(dynamic_metrics.get('playback', {}).get('gpu_util_peak_percent'))}, "
        f"decoder frames +{dynamic_metrics.get('playback_counters', {}).get('presented_delta', '?')} |"
    )
    rapid = mixed_metrics.get("rapid", {})
    rapid_counters = mixed_metrics.get("rapid_counters", {})
    lines.append(
        f"| C. Mixed | {mixed.get('status', 'missing')} | "
        f"rapid peak {_mib(rapid.get('rss_peak_kb'))}, rapid CPU peak {_pct(rapid.get('cpu_peak_percent'))}, "
        f"rapid GPU peak {_pct(rapid.get('gpu_util_peak_percent'))}, "
        f"max active {rapid_counters.get('max_active', '?')}, "
        f"discarded +{rapid_counters.get('discarded_delta', 0)} |"
    )
    lines.append(
        f"| D. Idle | {idle.get('status', 'missing')} | "
        f"static idle peak {_mib(idle_metrics.get('static_idle', {}).get('rss_peak_kb'))}, "
        f"CPU avg {_pct(idle_metrics.get('static_idle', {}).get('cpu_avg_percent'))}, "
        f"GPU avg {_pct(idle_metrics.get('static_idle', {}).get('gpu_util_avg_percent'))} |"
    )
    lines.append("")
    lines.append("### Static wallpaper")
    lines.append(_metric_line("Startup / initial loading (transient)", static_metrics.get("startup", {})))
    lines.append(_metric_line("Steady-state static idle", static_metrics.get("steady_idle", {})))
    lines.append(_transient_peaks("During static switches", list((static_metrics.get("switches") or {}).values())))
    lines.append(_metric_line("After static switches", static_metrics.get("after_switches", {})))
    lines.append("")
    lines.append("### Dynamic wallpaper")
    lines.append(_metric_line("Initial loading (transient)", dynamic_metrics.get("initial_load", {})))
    lines.append(_metric_line("Continuous playback (active, not idle)", dynamic_metrics.get("playback", {})))
    growth = dynamic_metrics.get("playback_growth", {})
    if growth.get("available"):
        lines.append(
            f"- **Playback growth**: first-half avg {_mib(growth.get('first_half_avg_kb'))} -> "
            f"second-half avg {_mib(growth.get('second_half_avg_kb'))} "
            f"({growth.get('avg_growth_kb')} KiB); decoded/presented delta "
            f"{dynamic_metrics.get('playback_counters', {}).get('decoded_delta', '?')}/"
            f"{dynamic_metrics.get('playback_counters', {}).get('presented_delta', '?')}."
        )
    dynamic_transitions = [
        dynamic_metrics.get("dynamic_to_static_switch", {}),
        dynamic_metrics.get("static_to_dynamic_switch", {}),
        *list((dynamic_metrics.get("dynamic_to_dynamic") or {}).values()),
    ]
    lines.append(_transient_peaks("During dynamic/static switches", dynamic_transitions))
    lines.append(_metric_line("After returning to static", dynamic_metrics.get("after_dynamic_release", {})))
    lines.append("")
    lines.append("### Mixed workload")
    lines.append(_metric_line("Rapid mixed switching", rapid))
    if rapid_counters:
        lines.append(
            f"- **Transition stress**: {rapid_counters.get('requests', '?')} workspace requests, "
            f"max active {rapid_counters.get('max_active', '?')} "
            f"(one per output, limit {rapid_counters.get('concurrency_limit', 1)}), "
            f"completed +{rapid_counters.get('completed_delta', 0)}, "
            f"discarded +{rapid_counters.get('discarded_delta', 0)}, "
            f"released +{rapid_counters.get('released_delta', 0)}, "
            f"failed +{rapid_counters.get('failed_delta', 0)}."
        )
    lines.append(_metric_line("After rapid switching (static cleanup)", mixed_metrics.get("after_rapid", {})))
    lines.append("")
    lines.append("### Idle behavior")
    lines.append(_metric_line("Final static idle", idle_metrics.get("static_idle", {})))
    lines.append(
        "- Dynamic steady-state is continuous decoding/rendering (reported above as active playback, not idle)."
    )
    lines.append("")
    lines.append("### Thresholds")
    static_peak = static_metrics.get("steady_idle", {}).get("rss_peak_kb")
    dynamic_peak = dynamic_metrics.get("playback", {}).get("rss_peak_kb")
    static_ok = static_peak is not None and static_peak < 10 * 1024
    dynamic_ok = dynamic_peak is not None and dynamic_peak < 70 * 1024
    lines.append(
        f"- Static steady-state peak RSS: {_mib(static_peak)} — "
        f"{'PASS' if static_ok else 'FAIL'} (< 10 MiB)."
    )
    lines.append(
        f"- Dynamic playback steady-state peak RSS: {_mib(dynamic_peak)} — "
        f"{'PASS' if dynamic_ok else 'FAIL'} (< 70 MiB)."
    )
    lines.append(
        "- Transient startup/transition peaks are reported separately above and are not hidden; "
        "averages are never used for the threshold decision."
    )
    lines.append("")
    lines.append("### Skips, unavailable metrics and caveats")
    skipped = [
        f"{item['name']}: {item.get('skipped_reason') or 'skipped'}"
        for item in report["scenarios"]
        if item["status"] == "skipped"
    ]
    if skipped:
        for item in skipped:
            lines.append(f"- **Skipped scenario**: {item}")
    else:
        lines.append("- **Skipped scenarios**: none.")
    for note in report.get("skipped_subscenarios", []):
        lines.append(f"- **Skipped sub-scenario**: {note}")
    for unavailable in report.get("unavailable_metrics", []):
        lines.append(f"- **Unavailable metric**: {unavailable}")
    for caveat in report.get("caveats", []):
        lines.append(f"- {caveat}")
    lines.append(
        f"- Audit duration {_seconds(report.get('duration_s'))}; final daemon state: "
        f"{report.get('final_state', 'unknown')}."
    )
    return "\n".join(lines)


def update_readme(readme_path: Path, section_body: str) -> None:
    text = readme_path.read_text(encoding="utf-8")
    block = f"{START_MARKER}\n{section_body.strip()}\n{END_MARKER}"
    start = text.find(START_MARKER)
    end = text.find(END_MARKER)
    if start >= 0 and end > start:
        updated = text[:start] + block + text[end + len(END_MARKER) :]
    else:
        # Add the delimited section before the closing sections if markers were
        # removed manually. The rest of README is never rewritten.
        marker = "\n## Inspiration and acknowledgments"
        if marker in text:
            updated = text.replace(marker, f"\n{block}\n{marker}", 1)
        else:
            updated = text.rstrip() + f"\n\n{block}\n"
    readme_path.write_text(updated, encoding="utf-8")
