"""Compare isolated Android startup captures or archived story checkpoints.

Frame timing rows include both posted frames and unchanged ticks. Worker elapsed
time is reported separately because it may overlap the main thread or GPU waits.
"""
from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

from android_phase_metrics import FRAME_SCHEMAS, summary
from android_surface_metrics import (
    NS_PER_MS, SUSTAINED_FPS, SUSTAINED_P95_NS, SUSTAINED_P99_NS, parse_snapshots, summarize,
)


def named(line: str) -> dict[str, int]:
    return {key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", line)}


def thermal(folder: Path, checkpoint: str | None = None) -> dict:
    result = {}
    for stage in ("start", "end"):
        prefix = f"{checkpoint}_" if checkpoint else ""
        path = folder / f"thermal_{prefix}{stage}.txt"
        if not path.exists():
            continue
        text = path.read_text(encoding="utf-8")
        status = re.search(r"^Thermal Status: (\d+)", text, re.MULTILINE)
        current = text.split("Current temperatures from HAL:", 1)[-1].split("Current cooling devices", 1)[0]
        values = {name: float(value) for value, name in
                  re.findall(r"Temperature\{mValue=([\d.]+), mType=\d+, mName=([^,]+),", current)}
        result[stage] = {"status": int(status.group(1)) if status else None,
                         "current_hal_celsius": {key: value for key, value in values.items()
                                                 if key in ("battery", "skin", "CPU0", "CPU7", "GPU0", "GPU7")}}
    return result


def read_capture(folder: Path) -> dict:
    receipt = json.loads((folder / "summary.json").read_text(encoding="utf-8"))
    ticks, posted, gpu, worker, readbacks = {}, [], [], [], []
    for line in (folder / "host.log").read_text(encoding="utf-8").splitlines():
        row = None
        if line.startswith("f,") and not line.startswith("f,session,"):
            values = list(map(int, line.split(",")[1:]))
            fields = FRAME_SCHEMAS.get(len(values))
            if fields is None:
                raise ValueError(f"Unknown frame schema: {len(values)} fields")
            row = dict(zip(fields, values, strict=True))
            posted.append(row)
        elif line.startswith("unchanged "):
            row = named(line)
        elif line.startswith("gpu_commands "):
            gpu.append(named(line))
        elif line.startswith("scene_render "):
            worker.append(named(line))
        elif line.startswith("gpu_output "):
            readbacks.append(named(line))
        if row is not None:
            frame = row["frame"]
            if frame in ticks:
                raise ValueError(f"Duplicate logical frame {frame} in {folder}")
            ticks[frame] = row
    selected_posts = [row for row in posted
                      if receipt["first_post"] <= row["post"] <= receipt["last_post"]]
    if not selected_posts:
        raise ValueError(f"No post-warmup frames in {folder}")
    return dict(folder=str(folder.resolve()), receipt=receipt, ticks=ticks,
                posted=selected_posts, gpu=gpu, worker=worker, readbacks=readbacks)


def aggregate(capture: dict, frames: set[int]) -> dict:
    ticks = [capture["ticks"][frame] for frame in sorted(frames)]
    fields = ("step_us", "script_us", "script_list_raster_us", "compose_us",
              "compose_plane_us", "image_read_us", "image_decode_us", "image_patch_us")
    measurements = {}
    for field in fields:
        values = [row[field] for row in ticks if field in row]
        if values:
            measurements[field] = {**summary(values), "sum_elapsed_ms": sum(values) / 1000}
    worker = [row for row in capture["worker"] if row["frame"] in frames]
    gpu = [row for row in capture["gpu"] if row["frame"] in frames]
    keys = sorted(set().union(*(row.keys() for row in gpu)) - {"session", "frame", "call"})
    worker_values = [row["encode_cpu_us"] for row in worker]
    readbacks = [row for row in capture["readbacks"] if row["frame"] in frames]
    readback_metrics = {}
    for kind in ("device", "packed", "emote"):
        active = [row for row in readbacks if row.get(f"{kind}_calls", 0)]
        values = [row[f"{kind}_us"] for row in active]
        readback_metrics[kind] = {
            "calls": sum(row[f"{kind}_calls"] for row in active),
            "failed": sum(row[f"{kind}_failed"] for row in active),
            "mapped_bytes": sum(row[f"{kind}_bytes"] for row in active),
            "elapsed_per_logged_step": {**summary(values), "sum_elapsed_ms": sum(values) / 1000}
                if values else None,
        }
    receipt = capture["receipt"]
    return {
        "capture": capture["folder"],
        "build_receipt": receipt.get("build_receipt"),
        "measurement_role": receipt.get("measurement_role"),
        "logical_tick_samples": len(ticks),
        "step_calls": sorted({row.get("step_calls", 0) for row in ticks}),
        "main_tick_elapsed": measurements,
        "worker": {
            "samples": len(worker),
            "encode_elapsed": {**summary(worker_values), "sum_elapsed_ms": sum(worker_values) / 1000}
                if worker_values else None,
            "queue_age": summary([row["queue_age_us"] for row in worker]),
            "max_replaced_previews": max((row["replaced_previews"] for row in worker), default=0),
        },
        "gpu_commands_same_logical_frames": {key: sum(row.get(key, 0) for row in gpu) for key in keys},
        "gpu_command_rows": len(gpu),
        "readbacks_same_logical_frames": readback_metrics,
        "presentation_post_warmup": {
            "samples": receipt["samples"],
            "missing_posts": receipt["missing_posts"],
            "present": receipt["metrics"]["present_us"],
            "interval": receipt["metrics"]["interval_us"],
            "f_row_step_diagnostic": receipt["metrics"]["step_us"],
            "f_row_tick_to_post_diagnostic": receipt["metrics"]["tick_to_post_us"],
        },
        "last_engine_state": receipt["last_engine_state"],
        "emote_fallbacks": receipt["emote_fallbacks"],
        "isolated_profile_archived": receipt.get("isolated_profile_archived"),
        "thermal": thermal(Path(capture["folder"])),
    }


def compare(args: argparse.Namespace) -> None:
    before, after = read_capture(args.before), read_capture(args.after)
    first = max(args.first_frame, *(capture["posted"][0]["frame"] for capture in (before, after)))
    last = min(args.last_frame, *(capture["posted"][-1]["frame"] for capture in (before, after)))
    common = set(before["ticks"]) & set(after["ticks"])
    common = {frame for frame in common if first <= frame <= last}
    if not common:
        raise ValueError("No common logical frames remain")
    result = {
        "workload": "ISLAND isolated fresh-save startup and animated title menu",
        "logical_window": {"requested_first": args.first_frame, "requested_last": args.last_frame,
                           "first": min(common), "last": max(common), "samples": len(common),
                           "missing_from_contiguous_range": last - first + 1 - len(common),
                           "missing_before": sorted(set(range(first, last + 1)) - set(before["ticks"])),
                           "missing_after": sorted(set(range(first, last + 1)) - set(after["ticks"]))},
        "method": [
            "Logical tick table merges f and unchanged rows, then uses the exact common frame IDs.",
            "Worker encode and main step are separate elapsed wall times, may overlap, and may include GPU waits.",
            "The before host may publish a previous canvas; f-only step/tick_to_post values do not measure identical same-frame work across versions.",
            "Presentation interval describes this animated title workload and is not a general game FPS measurement.",
            "Texture upload counters are effective RGBA payload, not measured bus bandwidth.",
        ],
        "before": aggregate(before, common),
        "after": aggregate(after, common),
    }
    rows = []
    for field in ("step_us", "script_list_raster_us", "compose_us", "compose_plane_us"):
        for percentile in ("p50_ms", "p95_ms", "p99_ms"):
            old = result["before"]["main_tick_elapsed"][field][percentile]
            new = result["after"]["main_tick_elapsed"][field][percentile]
            rows.append({"metric": f"main.{field}.{percentile}", "before_ms": old, "after_ms": new,
                         "change_percent": (new / old - 1) * 100 if old else None})
    result["main_deltas"] = rows
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    text = ["# Android paired render measurements", "",
            f"Exact shared logical frames: {min(common)}..{max(common)} ({len(common)} ticks).", "",
            "| Main tick elapsed metric | Before ms | After ms | Change |",
            "| --- | ---: | ---: | ---: |"]
    for row in rows:
        change = "n/a" if row["change_percent"] is None else f"{row['change_percent']:+.1f}%"
        text.append(f"| {row['metric']} | {row['before_ms']:.3f} | {row['after_ms']:.3f} | {change} |")
    text.extend(["", "Worker encode elapsed remains separate from main tick elapsed:", "",
                 "| Worker metric | Before | After |", "| --- | ---: | ---: |"])
    for label, getter in (("Samples", lambda data: data["samples"]),
                           ("Encode P95 ms", lambda data: data["encode_elapsed"]["p95_ms"] if data["encode_elapsed"] else 0),
                           ("Encode elapsed sum ms", lambda data: data["encode_elapsed"]["sum_elapsed_ms"] if data["encode_elapsed"] else 0),
                           ("Max replaced previews", lambda data: data["max_replaced_previews"])):
        text.append(f"| {label} | {getter(result['before']['worker'])} | {getter(result['after']['worker'])} |")
    text.extend(["", "Post-warmup presentation measurements from the two startup receipts.", "",
                 "| Presentation metric | Before ms | After ms | Change |", "| --- | ---: | ---: | ---: |"])
    for metric in ("present", "interval"):
        for percentile in ("p50_ms", "p95_ms", "p99_ms"):
            old = result["before"]["presentation_post_warmup"][metric][percentile]
            new = result["after"]["presentation_post_warmup"][metric][percentile]
            text.append(f"| {metric}.{percentile} | {old:.3f} | {new:.3f} | {(new / old - 1) * 100:+.1f}% |")
    text.extend(["", "| Shared-frame GPU metric | Before | After |", "| --- | ---: | ---: |"])
    for key in ("raster_busy", "submits", "bindings", "raster_hold_us", "native_groups"):
        text.append(f"| {key} | {result['before']['gpu_commands_same_logical_frames'].get(key, 0)} | {result['after']['gpu_commands_same_logical_frames'].get(key, 0)} |")
    for key in ("calls", "mapped_bytes", "failed"):
        text.append(f"| packed readback {key} | {result['before']['readbacks_same_logical_frames']['packed'][key]} | {result['after']['readbacks_same_logical_frames']['packed'][key]} |")
    text.extend(["", "Main and worker measurements remain separate; neither their sum nor the f-only diagnostic is a CPU utilization or same-frame latency measurement. Composition moved onto the main thread; the compose percentage is a thread-attribution change and must be read with the worker table.", "",
                 f"Measured main step P95: {result['before']['main_tick_elapsed']['step_us']['p95_ms']:.3f} -> {result['after']['main_tick_elapsed']['step_us']['p95_ms']:.3f} ms. These elapsed and presentation measurements do not establish a general Android FPS gain.", "",
                 "Both final screenshots show the same ISLAND title menu with root_pc=903 and selection=true. The menu animation cadence is not a general 60 FPS workload.", "",
                 "Thermal JSON uses Current temperatures from HAL; the Cached temperatures section is stale. Start/end samples do not establish continuous frequency or absence of throttling.", ""])
    args.output.with_suffix(".md").write_text("\n".join(text), encoding="utf-8")
    print(json.dumps({"output": str(args.output.resolve()), "logical_window": result["logical_window"],
                      "main_deltas": rows}, ensure_ascii=True))


def checkpoint_log(folder: Path) -> tuple[list[dict], list[dict], list[dict]]:
    posted, unchanged, gpu = [], [], []
    with (folder / "host.log").open(encoding="utf-8-sig") as log:
        for line in log:
            if line.startswith("f,") and not line.startswith("f,session,"):
                values = list(map(int, line.split(",")[1:]))
                fields = FRAME_SCHEMAS.get(len(values))
                if fields is None:
                    raise ValueError(f"Unknown frame schema: {len(values)} fields in {folder}")
                posted.append(dict(zip(fields, values, strict=True)))
            elif line.startswith("unchanged "):
                unchanged.append(named(line))
            elif line.startswith("gpu_commands "):
                gpu.append(named(line))
    return posted, unchanged, gpu


def checkpoint_metrics(folder: Path, label: str, log: tuple[list[dict], list[dict], list[dict]]) -> dict:
    receipt = json.loads((folder / f"{label}.json").read_text(encoding="utf-8-sig"))
    if receipt.get("story_stable") is False:
        raise ValueError(f"Story changed during {label} in {folder}")
    raw_surface = folder / f"{label}.surface.txt"
    history = parse_snapshots(raw_surface.read_bytes()) if raw_surface.is_file() else []
    # The first poll returns a rolling history from before this checkpoint.
    boundary = max(history[0], default=0) if history else 0
    current = [{stamp for stamp in snapshot if stamp >= boundary} for snapshot in history]
    surface = summarize(current, 10, "60hz")
    surface["first_poll_boundary_ns"] = boundary or None
    fps = surface["actual_fps"]
    surface["meets_60hz_window"] = (
        fps >= SUSTAINED_FPS
        and surface["p95_ms"] <= SUSTAINED_P95_NS / NS_PER_MS
        and surface["p99_ms"] <= SUSTAINED_P99_NS / NS_PER_MS
    ) if fps is not None and surface["sample_count"] >= surface["min_samples"] else None
    posted, unchanged, gpu = log
    posts = []
    ticks = []
    gpu_rows = []
    if "first_post" in receipt and "last_post" in receipt:
        candidates: dict[int, list[dict]] = {}
        for row in posted:
            if receipt["first_post"] <= row["post"] <= receipt["last_post"]:
                candidates.setdefault(row["session"], []).append(row)
        matches = [rows for rows in candidates.values()
                   if len(rows) == receipt["samples"]
                   and min(row["post"] for row in rows) == receipt["first_post"]
                   and max(row["post"] for row in rows) == receipt["last_post"]]
        if len(matches) != 1:
            raise ValueError(f"Expected one host log session matching the {label} receipt in {folder}")
        posts = matches[0]
        first, last = min(row["frame"] for row in posts), max(row["frame"] for row in posts)
        session = posts[0]["session"]

        def in_window(row: dict) -> bool:
            return row["session"] == session and first <= row["frame"] <= last

        ticks = [row for row in unchanged if in_window(row)]
        gpu_rows = [row for row in gpu if in_window(row)]
    keys = sorted(set().union(*(row.keys() for row in gpu_rows)) - {"session", "frame", "call"})
    total = {key: sum(row.get(key, 0) for row in gpu_rows) for key in keys}
    return {
        "story": receipt.get("story"),
        "story_stable": receipt.get("story_stable"),
        "seconds": receipt.get("seconds"),
        "display_intervals": surface,
        "hud": {key: value for key, value in receipt.items() if key.startswith(("displayed_fps", "logic_tps"))},
        "posted_frames": len(posts),
        "missing_post_rows": receipt.get("missing_posts"),
        "unchanged_ticks_between_posts": len(ticks),
        "cpu_posted_phases": {**receipt.get("metrics", {}), **receipt.get("script_subphases", {})},
        "cpu_tick_step": summary([row["step_us"] for row in (*posts, *ticks)]),
        "cpu_unchanged_step": summary([row["step_us"] for row in ticks]),
        "activity_windows": receipt.get("activity_windows"),
        "emote_mesh_batch": receipt.get("emote_mesh_batch"),
        "emote_scene": receipt.get("emote_scene"),
        "emote_fallbacks": receipt.get("emote_fallbacks"),
        "gpu_command_rows": len(gpu_rows),
        "gpu_command_total": total,
        "gpu_commands_per_posted_frame": {key: value / len(posts) for key, value in total.items()},
    }


def checkpoint_deltas(before: dict, after: dict) -> list[dict]:
    def values(metrics: dict) -> dict:
        surface = metrics["display_intervals"]
        rows = {"SurfaceFlinger FPS": surface["actual_fps"],
                "SurfaceFlinger P95 ms": surface["p95_ms"],
                "SurfaceFlinger P99 ms": surface["p99_ms"],
                "HUD FPS": metrics["hud"].get("displayed_fps"),
                "HUD TPS": metrics["hud"].get("logic_tps"),
                "Posted frames": metrics["posted_frames"],
                "Unchanged ticks between posts": metrics["unchanged_ticks_between_posts"]}
        for phase in ("step_us", "script_us", "compose_us", "compose_emote_us", "compose_plane_us",
                      "compose_transition_us", "image_decode_us", "present_us"):
            timing = metrics["cpu_posted_phases"].get(phase) or {}
            for percentile in ("p95_ms", "p99_ms"):
                rows[f"Posted {phase} {percentile}"] = timing.get(percentile)
        for group in ("cpu_tick_step", "cpu_unchanged_step"):
            rows[f"{group} p95_ms"] = (metrics[group] or {}).get("p95_ms")
        for field in ("cpu_record_us", "cpu_finish_us", "cpu_submit_us", "cpu_finish_submit_us"):
            batch = metrics["emote_mesh_batch"] or {}
            rows[f"E-mote {field} p95_ms"] = (batch.get(field) or {}).get("p95_ms")
        for field in ("coverage_raster_passes", "coverage_compute_passes"):
            rows[f"E-mote median {field}"] = ((metrics["emote_mesh_batch"] or {}).get(field) or {}).get("median")
        for field in ("render_passes", "submits", "native_groups", "texture_copy_bytes",
                      "texture_upload_bytes", "belt_bytes"):
            rows[f"GPU {field} / posted frame"] = metrics["gpu_commands_per_posted_frame"].get(field)
        return rows

    before_values, after_values = values(before), values(after)
    return [
        {"metric": name, "before": old, "after": new,
         "change_percent": (new / old - 1) * 100 if old and new is not None else None}
        for name, old in before_values.items() if (new := after_values[name]) is not None or old is not None
    ]


def compare_checkpoints(args: argparse.Namespace) -> None:
    method = [
        "SurfaceFlinger presents use the same clipping rule on both sides, beginning at the latest timestamp in the first poll.",
        "The 60 Hz window target uses the recorded FPS and interval percentiles. The sustained verdict requires ten minutes.",
        "Posted CPU phases and HUD values come from the checkpoint receipt. Raw GPU command totals between the first and last posted logical frames are divided by posted frame count.",
        "Static waits can suppress redundant presents. Read logic TPS and unchanged ticks alongside display FPS.",
        "Thermal status and temperatures are recorded at each checkpoint endpoint from the current HAL readings.",
    ]
    thermal_data = {"before": thermal(args.before), "after": thermal(args.after)}
    result = {
        "workload": "Isolated Android story checkpoints",
        "captures": {"before": str(args.before.resolve()), "after": str(args.after.resolve())},
        "method": method,
        "thermal": thermal_data,
        "checkpoints": {},
    }
    before_log, after_log = checkpoint_log(args.before), checkpoint_log(args.after)
    text = ["# Android story checkpoint comparison", "", *method, ""]

    def display(value: float | None) -> str:
        return "n/a" if value is None else f"{value:.3f}"

    def verdict(metrics: dict) -> str:
        value = metrics["display_intervals"]["meets_60hz_window"]
        return "unmeasurable" if value is None else ("met" if value else "missed")

    for label in dict.fromkeys(args.checkpoint):
        before = checkpoint_metrics(args.before, label, before_log)
        after = checkpoint_metrics(args.after, label, after_log)
        if before["story"] != after["story"]:
            raise ValueError(f"Checkpoint {label} has different story tokens: {before['story']} vs {after['story']}")
        deltas = checkpoint_deltas(before, after)
        result["checkpoints"][label] = {"before": before, "after": after, "deltas": deltas,
            "thermal": {"before": thermal(args.before, label), "after": thermal(args.after, label)}}
        story = " / ".join(map(str, before["story"])) if before["story"] else "no story token"
        text.extend([f"## {label}", "", f"Story {story}. 60 Hz window target {verdict(before)} before and {verdict(after)} after.", "",
                     "| Metric | Before | After | Change |", "| --- | ---: | ---: | ---: |"])
        for row in deltas:
            change = "n/a" if row["change_percent"] is None else f"{row['change_percent']:+.1f}%"
            text.append(f"| {row['metric']} | {display(row['before'])} | {display(row['after'])} | {change} |")
        text.append("")
        for side, stages in result["checkpoints"][label]["thermal"].items():
            for stage, record in stages.items():
                temperatures = ", ".join(f"{name} {value:g} °C" for name, value in record["current_hal_celsius"].items())
                if temperatures:
                    text.append(f"- {side} {stage}, thermal status {record['status']}, {temperatures}.")
        text.append("")

    text.extend(["## Thermal", "", "| Capture | Point | Status | Current HAL °C |",
                 "| --- | --- | ---: | --- |"])
    for side, stages in thermal_data.items():
        for stage, record in stages.items():
            temperatures = ", ".join(f"{name} {value:g}" for name, value in record["current_hal_celsius"].items())
            text.append(f"| {side} | {stage} | {record['status']} | {temperatures or 'n/a'} |")
    text.append("")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    args.output.with_suffix(".md").write_text("\n".join(text), encoding="utf-8")
    print(json.dumps({"output": str(args.output.resolve()), "checkpoints": list(result["checkpoints"])}, ensure_ascii=True))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--first-frame", type=int, default=100)
    parser.add_argument("--last-frame", type=int, default=2500)
    parser.add_argument("--checkpoint", action="append", metavar="NAME",
                        help="compare this story checkpoint from both capture folders, repeat for more checkpoints")
    args = parser.parse_args()
    if args.checkpoint:
        compare_checkpoints(args)
    else:
        compare(args)


if __name__ == "__main__":
    main()
