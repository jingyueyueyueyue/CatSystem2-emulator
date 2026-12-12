"""Measure real DX12 game frames with isolated profiles and no file hashing.

Build both binaries with the same optimized Cargo profile. A route can finish
and then render a fixed, input-free tail through CS2_BENCHMARK_TAIL_FRAMES.
Logs, profiles, screenshots and measurements stay in the dated archive.
"""
from __future__ import annotations

import argparse
import csv
import ctypes
import io
import json
import math
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import time
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_OUTPUT = ROOT / "archive/2026-12/20261203_render_regression_benchmark"
DEFAULT_TARGET = Path("D:/cs2-render-regression-build-20261203")


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def build(source: Path, output: Path, label: str, target: Path) -> Path:
    cargo = Path.home() / ".cargo/bin/cargo.exe"
    gcc = Path("C:/msys64/mingw64/bin/gcc.exe")
    env = dict(os.environ)
    env["PATH"] = os.pathsep.join((str(cargo.parent), str(gcc.parent), env.get("PATH", "")))
    env["CARGO_TARGET_DIR"] = str(target)
    env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"] = str(gcc)
    env["CC_x86_64_pc_windows_gnu"] = str(gcc)
    command = [str(cargo), "build", "--manifest-path", str(source / "Cargo.toml"),
               "--profile", "perf", "--locked", "--target", "x86_64-pc-windows-gnu",
               "-p", "cs2-desktop", "--features", "diagnostics", "--example", "story_replay"]
    started = time.monotonic()
    with (output / f"{label}_build.log").open("wb") as log:
        result = subprocess.run(command, env=env, stdout=log, stderr=subprocess.STDOUT)
    if result.returncode:
        raise RuntimeError(f"Build failed; see {output / f'{label}_build.log'}")
    player = output / f"{label}_story_replay.exe"
    shutil.copy2(target / "x86_64-pc-windows-gnu/perf/examples/story_replay.exe", player)
    write_json(output / f"{label}_build.json", {
        "source": str(source), "command": command, "profile": "perf",
        "optimization": "opt-level=3, thin LTO, codegen-units=16",
        "elapsed_seconds": time.monotonic() - started,
        "binary_bytes": player.stat().st_size, "binary_mtime_ns": player.stat().st_mtime_ns,
        "file_hashing": False,
    })
    return player


def neko_route() -> dict:
    contract = json.loads((ROOT / "scripts/tools/pc_story_neko_startup_segments_candidate.json").read_text(encoding="utf-8"))
    route = contract["startup_title_probe"]["routes"]["jp"]
    route["label"] = "DX12 benchmark: cold start to kitchen page 337, then no input"
    route["idle_frames"] = 3600
    confirm = route["steps"][0]
    initial = [(page["group"], page["wait_record"]) for page in contract["pages"]]
    extension = json.loads((ROOT / "scripts/tools/pc_story_neko_scene01_to_kitchen_candidate.json").read_text(encoding="utf-8"))
    names = extension["page_fields"]
    suffix = [dict(zip(names, page)) for page in extension["pages"]]
    positions = initial + [(page["group"], page["wait_record"]) for page in suffix if 11 < page["group"] <= 25]
    pages = [{"state": "page", "scene": "01", "group": group,
              "record": record, "window": "meswnd"} for group, record in positions]
    title = contract["startup"]["title"]["new_game_step_without_language"]
    start = {**title, "neko_startup_language": "jp"}
    point = extension["guard"]["point"]
    guard = extension["guard"]
    press = {key: guard[key] for key in ("candidates", "key", "group", "response")}
    press["region"] = guard["receipt_region"]
    turns = [{"label": f"Turn at 01/{before['group']}/{before['record']}",
              "wait": {**before, "hit": {"point": point, "region": guard["hit_region"]}},
              "click": point, "mouse_press": press, "after": after,
              "probe_points": [point]} for before, after in zip(pages, pages[1:])]
    route["steps"] = [confirm, start, *turns,
                      {"label": "Settled kitchen page 337", "wait": pages[-1], "probe_points": [point]}]
    return route


def distribution(values) -> dict:
    ordered = sorted(values)
    if not ordered:
        return {"samples": 0}
    return {"samples": len(ordered), "p50": statistics.median(ordered),
            "p95": ordered[math.ceil(len(ordered) * .95) - 1],
            "p99": ordered[math.ceil(len(ordered) * .99) - 1], "max": ordered[-1],
            "mean": statistics.mean(ordered), "total": sum(ordered)}


def measurement_conditions() -> dict:
    listing = subprocess.check_output(["tasklist", "/FO", "CSV", "/NH"], text=True,
                                      encoding="utf-8", errors="replace")
    processes = [row[0].lower() for row in csv.reader(io.StringIO(listing)) if row]
    compiling = [name for name in processes if name in {
        "cargo.exe", "rustc.exe", "clang.exe", "ld.exe", "ld.lld.exe", "rust-lld.exe",
        "gcc.exe", "cc1.exe", "clang++.exe", "cmake.exe", "ninja.exe"}]
    if compiling:
        raise RuntimeError(f"Finish compilation before measuring: {compiling}")
    def cpu_times():
        values = [ctypes.c_uint64() for _ in range(3)]
        if not ctypes.windll.kernel32.GetSystemTimes(*(ctypes.byref(value) for value in values)):
            raise OSError("GetSystemTimes failed")
        return [value.value for value in values]
    first = cpu_times()
    time.sleep(.2)
    last = cpu_times()
    idle, kernel, user = (after - before for before, after in zip(first, last))
    total = kernel + user
    return {"logical_cpu_count": os.cpu_count(), "active_compiler_processes": compiling,
            "system_cpu_busy_percent_before_run": 100 * (total - idle) / total if total else None,
            "process_count": len(processes), "checked_at_unix": time.time(),
            "gpu_workloads": "one measured process at a time"}


def summarize_gpu(path: Path) -> dict:
    samples: dict[str, dict[str, list[int]]] = {}
    workload = None
    for line in path.read_text(encoding="utf-8-sig", errors="replace").splitlines():
        if line.startswith("render_regression "):
            fields = dict(re.findall(r"(\w+)=([\w-]+)", line))
            workload = fields["workload"]
            target = samples.setdefault(workload, {})
            for name in ("encode_us", "completed_us"):
                target.setdefault(name, []).append(int(fields[name]))
        elif workload and line.startswith(("gpu_commands ", "gpu_output ", "canvas_memory ")):
            kind = line.partition(" ")[0]
            fields = dict(re.findall(r"(\w+)=(\d+)", line))
            for name, value in fields.items():
                if name not in {"session", "frame", "call"}:
                    samples[workload].setdefault(f"{kind}.{name}", []).append(int(value))
    original = {"text_patch", "ordered_sprites", "live_leases", "scaled_tinted_message"}
    extended = original | {"slot_repeat", "slot_patch", "asset_reload"}
    if set(samples) not in (original, extended):
        raise RuntimeError(f"Missing hardware workloads in {path}")
    if any(len(values.get("completed_us", [])) != 300 for values in samples.values()):
        raise RuntimeError("Each hardware workload must contain exactly 300 samples")
    return {workload: {name: distribution(values) for name, values in fields.items()}
            for workload, fields in samples.items()}


def compare(before: dict, after: dict, metric: str) -> dict:
    result = {}
    for scenario in before.keys() & after.keys():
        left = before[scenario].get("metrics", before[scenario])
        right = after[scenario].get("metrics", after[scenario])
        if metric not in left or metric not in right:
            continue
        result[scenario] = {name: {"before": left[metric][name], "after": right[metric][name],
                                  "change_percent": (right[metric][name] / left[metric][name] - 1) * 100
                                  if left[metric][name] else None}
                            for name in ("p50", "p95", "p99", "mean")}
    return result


def markdown_report(paths: list[Path], destination: Path,
                    emote_path: Path | None = None, window_path: Path | None = None) -> None:
    before, after, gpu_before, gpu_after = (json.loads(path.read_text(encoding="utf-8-sig")) for path in paths)
    names = {"neko_menu": "NEKOPARA Vol.3 语言界面", "sengoku_title": "战国恋姬 EX1 启动与菜单过渡",
             "island_title": "ISLAND 启动与菜单过渡", "text_patch": "1024×256 文字逐字更新 16×32",
             "ordered_sprites": "64 个透明精灵", "live_leases": "同时保留 8 帧纹理租约",
             "scaled_tinted_message": "消息平面 1.5 倍缩放、负坐标裁剪和 ARGB 染色"}
    def timing(metrics, name):
        row = metrics[name]
        return " / ".join(f"{row[field] / 1000:.3f}" for field in ("p50", "p95", "p99"))
    def value(metrics, name, field="total"):
        return metrics.get(name, {}).get(field, 0)
    def change(left, right):
        return f"{(right / left - 1) * 100:+.1f}%" if left else "—"
    lines = ["# 2026-12-03 渲染性能实测数据", "",
             "两版均使用同一台 Windows 电脑的真实 DX12 适配器、Cargo `perf` 配置（opt-level=3、thin LTO、16 codegen units），以独立进程和独立存档目录运行。采样开始前拒绝编译器进程，并记录系统 CPU 忙占比。三款游戏按 A/B、B/A、A/B 顺序交替采集。基准脚本不运行文件 SHA 校验。", "",
             "**需要做：** 本轮渲染优化、相同诊断计数、真实硬件前后采样以及可复跑的主流程入口均已执行。", "",
             "**不需要做：** 文件哈希跑分、用近似硬件混合替换精确整数语义、复制或修改游戏资源、修改译文。", "",
             "## 三款真实游戏", "",
             "固定采样各游戏的引擎帧 180–479，共 300 帧；两版均固定同步场景渲染（`CS2_ASYNC_RENDER_THREAD=0`）。这里测量完整引擎步进的 CPU 墙钟时间；程序没有窗口交换链，因此这些数字不代表屏幕呈现 FPS。菜单和过渡演出仍使用游戏原始资源。", "",
             "| 场景 | 优化前 P50 / P95 / P99（ms） | 优化后 P50 / P95 / P99（ms） | P95 变化 | 帧中 GPU 同步读回次数（前 → 后） |",
             "| --- | ---: | ---: | ---: | ---: |"]
    for name in before:
        left, right = before[name]["metrics"], after[name]["metrics"]
        readbacks = lambda metrics: sum(value(metrics, f"gpu_output.{kind}_calls") for kind in ("device", "packed", "emote"))
        lines.append(f"| {names.get(name, name)} | {timing(left, 'replay_tick.ready_us')} | {timing(right, 'replay_tick.ready_us')} | "
                     f"{change(left['replay_tick.ready_us']['p95'], right['replay_tick.ready_us']['p95'])} | {readbacks(left):.0f} → {readbacks(right):.0f} |")
    if "sengoku_title" in before and "sengoku_title" in after:
        old = before["sengoku_title"]["metrics"]["replay_tick.ready_us"]
        new = after["sengoku_title"]["metrics"]["replay_tick.ready_us"]
        lines.extend(["", f"EX1 的 P50 变化为 {change(old['p50'], new['p50'])}，P99 为 {change(old['p99'], new['p99'])}，"
                      f"平均值 {old['mean'] / 1000:.3f} → {new['mean'] / 1000:.3f} ms（{change(old['mean'], new['mean'])}）。"
                      "本轮按各项指标分别报告，没有将 P95 下降描述为所有帧均改善。"])
    lines.extend(["", "## 可控 DX12 硬件负载", "",
                  "画布 1920×1080，每项先预热 120 帧，再测 300 帧。`completed_us` 包含提交编码与 GPU fence 完成等待；通过空提交 fence 确认实际 GPU 工作已完成，不通过读取像素充当完成计时。旧缩放染色消息路径自身要求的读回仍计入。该表覆盖真实渲染 API 的压力场景，不是实际剧情 E-mote 姿态或窗口 FPS 测试。", "",
                  "| 负载 | 优化前 P50 / P95 / P99（ms） | 优化后 P50 / P95 / P99（ms） | P95 变化 |",
                  "| --- | ---: | ---: | ---: |"])
    for name in gpu_before:
        left, right = gpu_before[name], gpu_after[name]
        lines.append(f"| {names.get(name, name)} | {timing(left, 'completed_us')} | {timing(right, 'completed_us')} | "
                     f"{change(left['completed_us']['p95'], right['completed_us']['p95'])} |")
    lines.extend(["", "| 负载 | 纹理创建总次数（前 → 后） | RenderPass / 帧（前 → 后） | 纹理上传有效像素 / 帧（KiB，前 → 后） | GPU 内纹理复制 / 帧（KiB，前 → 后） |",
                  "| --- | ---: | ---: | ---: | ---: |"])
    for name in gpu_before:
        left, right = gpu_before[name], gpu_after[name]
        pair = lambda field, scale=1, stat="mean": f"{value(left, field, stat) / scale:.2f} → {value(right, field, stat) / scale:.2f}"
        lines.append(f"| {names.get(name, name)} | {pair('gpu_commands.textures', stat='total')} | "
                     f"{pair('gpu_commands.render_passes')} | {pair('gpu_commands.texture_upload_bytes', 1024)} | "
                     f"{pair('gpu_commands.texture_copy_bytes', 1024)} |")
    lines.extend(["", "上传数据是有效 RGBA 像素字节，不包括 staging 行对齐、CPU 复制或驱动总线开销。staging 分配与行对齐由 `gpu_commands.belt_bytes` 另计，完整数值保留在 JSON；当前表格不是总线带宽实测。GPU 内纹理复制另列，未声称全部路径零拷贝。", "",
                  "NEKOPARA 的既有厨房剧情路由在本轮优化前的语言确认回执处结束，未形成可用于性能比较的剧情样本；因此本报告没有宣称实际剧情 E-mote 或 Windows/Android 屏幕恢复到 60 FPS。这个限制不影响上述已执行的三款游戏和四项 GPU 负载数据。", "",
                  "原始日志、独立存档、截图、编译参数和测量条件均归档于 `archive/2026-12/20261203_render_regression_benchmark/`。功能脚本归类于 `scripts/tools/benchmark_render_regressions.py`，硬件负载归入播放器的可显式运行测试模块。失败的中文路径 GNU 编译缓存已移至同一日期归档。游戏文件和译文均未修改。", "",
                  "数据来源：", "", *(f"- `{path}`" for path in paths), ""])
    supplements = {}
    if window_path:
        window = json.loads(window_path.read_text(encoding="utf-8-sig"))
        supplements["ex1_frame_window"] = {"source": str(window_path), "data": window}
        if len(window["cases"]) != 3:
            raise ValueError("The EX1 diagnostic supplement requires before, original cache and fixed cache logs")
        lines.extend(["## EX1 同帧回归诊断与修复", "",
                      f"固定逻辑帧 {window['first']}–{window['last']}，共 {window['frames']} 帧。原缓存实现的日志来自先前复测，"
                      "优化前和最终修复后来自本轮 quiet_seedAB。三列用于定位并记录已处理的中途回归；跨轮运行条件不完全相同，正式前后收益仍以本报告的最终配对表为准。", "",
                      "| 指标 | 本轮优化前 | 原缓存实现 | 共享快照修复后 |", "| --- | ---: | ---: | ---: |"])
        for label, metric, stat in (("完整引擎步进 P50，ms", "replay_tick.ready_us", "p50"),
                                    ("RASTER CPU hold P50，ms", "gpu_commands.raster_hold_us", "p50"),
                                    ("RASTER CPU hold 平均，ms", "gpu_commands.raster_hold_us", "mean"),
                                    ("ComposePlane 平均，ms", "host_phase.ComposePlane_us", "mean"),
                                    ("设备读回 P50，ms", "gpu_output.device_us", "p50")):
            values = [row["metrics"][metric][stat] / 1000 for row in window["cases"]]
            lines.append(f"| {label} | " + " | ".join(f"{value:.3f}" for value in values) + " |")
        lines.extend(["", "原实现每次 native 前缀缓存未命中时复制 8,294,400 字节 CPU seed；该窗口 31 次合计 257,126,400 字节。"
                      "正式流程已改用 `Canvas::share_snapshot()`，共享原 CPU 分配，同时保留精确内容 key、失效规则与资源预算。"
                      "表中 CPU hold 和 ComposePlane 随修复下降，但最终 EX1 中位数仍高于优化前，未声称残余开销全部消除。", "",
                      f"逐帧计数与全部 host phases：`{window_path}`。", ""])
    if emote_path:
        emote = json.loads(emote_path.read_text(encoding="utf-8-sig"))
        supplements["real_psz_emote"] = {"source": str(emote_path), "data": emote}
        lines.extend(["## 真实 PSZ 模型 1–4 角色", "",
                      f"每版 {emote['rounds_per_version']} 轮，每轮每个角色数运行 3 个 tick。先在每轮取同角色数的中位数，再取各轮中位数。"
                      "这里测量 CPU 求值、准备与编码，现有接口不提供 GPU 执行耗时；该路径在最后一次 seed 快照修复中未改，因此保留此前三轮配对。", "",
                      "| 角色数 | 优化前准备与编码，ms | 优化后准备与编码，ms | 变化 |", "| --- | ---: | ---: | ---: |"])
        for row in emote["poses"]:
            metric = row["metrics"]["gpu_evaluate_prepare_encode_us"]
            lines.append(f"| {row['poses']} | {metric['before'] / 1000:.3f} | {metric['after'] / 1000:.3f} | {metric['delta_percent']:+.1f}% |")
        quality = emote["quality"]
        lines.extend(["", f"优化前后各 {quality['before']['comparisons']} / {quality['after']['comparisons']} 次 CPU 参考对照均达到既有 40 dB 门限，"
                      f"最低 PSNR 为 {quality['before']['minimum_psnr']:.3f} / {quality['after']['minimum_psnr']:.3f} dB。"
                      "这组计时未显示整体提速，也不代表逐像素相同或剧情 60 FPS。", "",
                      f"逐轮、逐 tick 计时与精度：`{emote_path}`。", ""])
    destination.write_text("\n".join(lines), encoding="utf-8")
    changes = {}
    for category, left_cases, right_cases in (("games", before, after), ("gpu", gpu_before, gpu_after)):
        changes[category] = {}
        for scenario in left_cases.keys() & right_cases.keys():
            left = left_cases[scenario].get("metrics", left_cases[scenario])
            right = right_cases[scenario].get("metrics", right_cases[scenario])
            changes[category][scenario] = {}
            for metric in left.keys() & right.keys():
                if not isinstance(left[metric], dict) or not isinstance(right[metric], dict):
                    continue
                changes[category][scenario][metric] = {
                    field: {"before": left[metric][field], "after": right[metric][field],
                            "delta": right[metric][field] - left[metric][field],
                            "delta_percent": (right[metric][field] / left[metric][field] - 1) * 100
                                             if left[metric][field] else None}
                    for field in ("p50", "p95", "p99", "max", "mean", "total")
                    if field in left[metric] and field in right[metric]}
    write_json(destination.with_suffix(".json"), {"date": "2026-12-03", "sources": [str(path) for path in paths],
               "scope": {"games": "300 synchronous engine frames per game, no display FPS",
                         "gpu": "120 warmup plus 300 GPU-fenced hardware frames per workload"},
               "comparison": changes, "supplements": supplements})


def emote_run(player: Path, output: Path, label: str) -> dict:
    conditions = measurement_conditions()
    root = next(path / "nekopara_vol3" for path in (ROOT / "games").iterdir() if "NEKO WORKs" in path.name)
    command = [str(player), "--ignored", "--exact",
               "gpu_raster::emote_raster::tests::gpu_mesh_preview_error_profile_for_one_to_four_poses",
               "--nocapture", "--test-threads=1"]
    env = dict(os.environ, CS2_EMOTE_FIXTURE_ROOT=str(root), CS2_EMOTE_DEVICE_BLEND="1")
    log_path = output / f"{label}_emote.log"
    started = time.monotonic()
    with log_path.open("wb") as log:
        result = subprocess.run(command, env=env, stdout=log, stderr=subprocess.STDOUT, timeout=600)
    if result.returncode:
        raise RuntimeError(f"Real-model benchmark failed; see {log_path}")
    cases = []
    quality = []
    for line in log_path.read_text(encoding="utf-8-sig", errors="replace").splitlines():
        if line.startswith("mesh_preview_wall "):
            fields = dict(re.findall(r"(\w+)=([^\s]+)", line))
            cases.append({name: int(value) if value.isdecimal() else value for name, value in fields.items()})
        elif line.startswith("mesh_preview "):
            fields = dict(re.findall(r"(\w+)=([^\s]+)", line))
            quality.append({name: float(value) if name == "psnr" and value not in {"inf", "Infinity"}
                            else int(value) if value.isdecimal() else value for name, value in fields.items()})
    if len(cases) != 12 or len(quality) != 30:
        raise RuntimeError("Expected 12 real-model timing cases and 30 CPU-oracle comparisons")
    report = {"command": command, "fixture_root": str(root), "measurement_conditions": conditions,
              "elapsed_seconds": time.monotonic() - started,
              "scope": "real PSZ model, CPU evaluate/prepare/encode timing; GPU execution time unavailable",
              "cases": cases, "quality": quality}
    write_json(output / f"{label}_emote.metrics.json", report)
    return report


def emote_comparison(paths: list[Path], destination: Path) -> dict:
    left, right = (json.loads(path.read_text(encoding="utf-8-sig")) for path in paths)
    key = lambda row: (row["poses"], row["tick"])
    before = {key(row): row for row in left["cases"]}
    after = {key(row): row for row in right["cases"]}
    if before.keys() != after.keys():
        raise RuntimeError("Real-model case keys changed between versions")
    cases = []
    for case in sorted(before):
        fields = {}
        for field in ("cpu_reference_us", "gpu_evaluate_prepare_encode_us", "parallel_prepare_us", "ordered_encode_us"):
            old, new = before[case][field], after[case][field]
            fields[field] = {"before": old, "after": new, "delta": new - old,
                             "delta_percent": (new / old - 1) * 100 if old else None}
        cases.append({"poses": case[0], "tick": case[1], "metrics": fields})
    report = {"sources": [str(path) for path in paths], "cases": cases,
              "quality": {"before": left["quality"], "after": right["quality"]},
              "scope": "12 paired real PSZ model cases; CPU prepare/encode only, GPU execution unavailable"}
    write_json(destination, report)
    return report


def emote_series(before_paths: list[Path], after_paths: list[Path], destination: Path) -> dict:
    """Keep the round and pose hierarchy instead of pooling unequal pose work."""
    if len(before_paths) != len(after_paths) or len(before_paths) < 2:
        raise ValueError("Use equally many before/after rounds, at least two per version")
    sources = {"before": before_paths, "after": after_paths}
    rounds = {side: [json.loads(path.read_text(encoding="utf-8-sig")) for path in paths]
              for side, paths in sources.items()}
    case_key = lambda row: (row["poses"], row["tick"])
    expected = {(poses, tick) for poses in range(1, 5) for tick in range(3)}
    fields = ("cpu_reference_us", "gpu_evaluate_prepare_encode_us", "parallel_prepare_us", "ordered_encode_us")
    for reports in rounds.values():
        for report in reports:
            if {case_key(row) for row in report["cases"]} != expected or len(report["cases"]) != 12:
                raise ValueError("Each E-mote round must contain all 12 unique pose/tick cases")
            if len(report["quality"]) != 30:
                raise ValueError("Each E-mote round must contain 30 CPU-oracle comparisons")
    def delta(old, new):
        return {"before": old, "after": new, "delta": new - old,
                "delta_percent": (new / old - 1) * 100 if old else None}
    poses = []
    for count in range(1, 5):
        metrics = {}
        for field in fields:
            medians = {side: [statistics.median(row[field] for row in report["cases"]
                                               if row["poses"] == count) for report in reports]
                       for side, reports in rounds.items()}
            metrics[field] = {**delta(statistics.median(medians["before"]),
                                     statistics.median(medians["after"])),
                              "round_medians": medians,
                              "paired_round_changes": [delta(old, new) for old, new in
                                                       zip(medians["before"], medians["after"])]}
        poses.append({"poses": count, "samples_per_version": len(before_paths) * 3, "metrics": metrics})
    cases = []
    for key in sorted(expected):
        metrics = {}
        for field in fields:
            samples = {side: [next(row[field] for row in report["cases"] if case_key(row) == key)
                              for report in reports] for side, reports in rounds.items()}
            metrics[field] = {**delta(statistics.median(samples["before"]),
                                     statistics.median(samples["after"])), "round_values": samples}
        cases.append({"poses": key[0], "tick": key[1], "metrics": metrics})
    quality = {}
    for side, reports in rounds.items():
        values = [float(row["psnr"]) for report in reports for row in report["quality"]]
        quality[side] = {"comparisons": len(values), "minimum_psnr": min(values),
                         "psnr_at_least_40": all(value >= 40 for value in values)}
        if not quality[side]["psnr_at_least_40"]:
            raise RuntimeError(f"{side} E-mote quality fell below the existing 40 dB oracle threshold")
    result = {"date": "2026-12-03", "sources": {side: [str(path) for path in paths]
              for side, paths in sources.items()}, "rounds_per_version": len(before_paths),
              "scope": "real PSZ model, CPU evaluate/prepare/encode only; GPU execution time unavailable",
              "aggregation": "median of three ticks within each round and pose count, then median across rounds; no pooled P95 or display FPS",
              "poses": poses, "cases": cases, "quality": quality,
              "raw_rounds": rounds}
    write_json(destination.with_suffix(".json"), result)
    count = len(before_paths)
    lines = [f"# 2026-12-03 真实 PSZ 模型 {count} 轮配对数据", "",
             f"同一台 Windows DX12 电脑、同一原始 PSZ 模型，1–4 个角色分别在 3 个 tick 上取样；每个版本重复 {count} 轮。采样前检查无编译器进程。这里记录 CPU 参考、求值、准备与编码耗时；现有接口没有 GPU 执行计时，不代表剧情或窗口 FPS。", "",
             f"每轮先在同角色数的三个 tick 中取中位数，再取 {count} 轮中位数。每个角色数、每版共 {count * 3} 个原始计时；不把不同角色工作量混成 P95。各轮数值和逐 tick 配对保留在相邻 JSON 中；源文件列表按轮次配对，实际执行顺序可由每轮 checked_at_unix 读取。", "",
             "| 角色数 | 优化前准备与编码（ms） | 优化后准备与编码（ms） | 变化 | 前各轮中位数（ms） | 后各轮中位数（ms） |",
             "| --- | ---: | ---: | ---: | --- | --- |"]
    for row in poses:
        values = row["metrics"]["gpu_evaluate_prepare_encode_us"]
        fmt = lambda side: " / ".join(f"{value / 1000:.3f}" for value in values["round_medians"][side])
        lines.append(f"| {row['poses']} | {values['before'] / 1000:.3f} | {values['after'] / 1000:.3f} | "
                     f"{values['delta_percent']:+.1f}% | {fmt('before')} | {fmt('after')} |")
    lines.extend(["", f"CPU 参考对照：优化前 {quality['before']['comparisons']} 次、优化后 {quality['after']['comparisons']} 次，"
                  f"最低 PSNR 分别为 {quality['before']['minimum_psnr']:.3f} / {quality['after']['minimum_psnr']:.3f} dB；"
                  "全部达到现有测试的 40 dB 门限。这里保留原有栅格精度约束，不将其描述为逐像素相同。", "",
                  "数据来源：", "", *(f"- `{path}`" for paths in sources.values() for path in paths), ""])
    destination.with_suffix(".md").write_text("\n".join(lines), encoding="utf-8")
    return result


def frame_window_report(paths: list[Path], first: int, last: int, destination: Path) -> dict:
    """Compare the same logical frames, including retry calls and host phases."""
    if first < 0 or last < first:
        raise ValueError("Expected a nonnegative inclusive frame interval")
    phase_source = (ROOT / "simulator/crates/player/src/portable_host.rs").read_text(encoding="utf-8")
    phase_match = re.search(r"host_phases!\s*\{(.*?)\}", phase_source, re.S)
    if phase_match is None:
        raise RuntimeError("Host phase order is unavailable")
    phase_names = re.findall(r"\b[A-Za-z]\w*\b", phase_match[1])
    cases = []
    for path in paths:
        frames: dict[int, dict[str, int | float]] = {frame: {} for frame in range(first, last + 1)}
        for line in path.read_text(encoding="utf-8-sig", errors="replace").splitlines():
            kind = line.partition(" ")[0]
            if kind not in {"replay_perf", "replay_tick", "gpu_commands", "gpu_output", "emote_gpu", "scene_render"}:
                continue
            fields = dict(re.findall(r"(\w+)=([\w-]+)", line))
            frame = int(fields.get("frame", "-1"))
            if frame not in frames:
                continue
            target = frames[frame]
            for name, value in fields.items():
                if name not in {"frame", "session", "call"} and value.isdecimal():
                    metric = f"{kind}.{name}"
                    target[metric] = target.get(metric, 0) + int(value)
            if kind == "replay_perf":
                match = re.search(r"phase_ns=\[([^]]+)\]", line)
                if match:
                    values = [int(value.strip()) for value in match[1].split(",")]
                    if len(values) != len(phase_names):
                        raise RuntimeError(f"Host phase ABI mismatch in {path}")
                    for name, value in zip(phase_names, values):
                        metric = f"host_phase.{name}_us"
                        target[metric] = target.get(metric, 0) + value / 1000
        if any("replay_tick.ready_us" not in values for values in frames.values()):
            raise RuntimeError(f"Incomplete frame interval in {path}")
        fields = set().union(*(values.keys() for values in frames.values()))
        cases.append({"source": str(path), "metrics": {name: distribution(values.get(name, 0)
                      for values in frames.values()) for name in sorted(fields)}, "frames": frames})
    result = {"first": first, "last": last, "frames": last - first + 1,
              "scope": "same logical engine frames; all retry call counters summed per frame; CPU wall time, no display FPS",
              "cases": cases}
    write_json(destination, result)
    return result


def summarize(host: Path, events: Path, tail: int) -> dict:
    text = host.read_text(encoding="utf-8-sig", errors="replace")
    rows: dict[str, dict[int, float]] = {}
    fallbacks: dict[str, dict[int, int]] = {}
    for line in text.splitlines():
        kind = line.partition(" ")[0]
        if kind not in {"replay_perf", "replay_tick", "gpu_commands", "gpu_output",
                        "emote_gpu", "emote_scene", "scene_render", "emote_fallback"}:
            continue
        fields = dict(re.findall(r"(\w+)=([\w-]+)", line))
        if "frame" not in fields:
            continue
        frame = int(fields.pop("frame"))
        fields.pop("session", None)
        fields.pop("call", None)
        if kind == "emote_fallback":
            values = fallbacks.setdefault(fields["reason"], {})
            values[frame] = values.get(frame, 0) + int(fields["count"])
            continue
        for field, value in fields.items():
            if not value.isdecimal():
                continue
            values = rows.setdefault(f"{kind}.{field}", {})
            values[frame] = values.get(frame, 0) + int(value)
    marker = re.search(r"benchmark_tail first=(\d+) frames=(\d+)", text)
    completed = sorted(rows.get("replay_tick.ready_us", rows.get("replay_perf.elapsed_us", {})))
    if not completed:
        raise RuntimeError(f"No frame timing samples in {host}")
    if marker:
        first = int(marker[1]) + max(0, int(marker[2]) - tail)
        stop = int(marker[1]) + int(marker[2])
    else:
        stop = completed[-1] + 1
        first = max(completed[0], stop - tail)
    frames = range(first, stop)
    timing = rows.get("replay_tick.ready_us", rows.get("replay_perf.elapsed_us", {}))
    if any(frame not in timing for frame in frames):
        raise RuntimeError("Frame timing sample range is incomplete")
    metrics = {name: distribution(values.get(frame, 0) for frame in frames)
               for name, values in rows.items()}
    return {"scope": "real DX12 engine frame completion; no swapchain or display FPS",
            "sample_frames": {"first": first, "last": stop - 1, "count": len(frames)},
            "route_completed": marker is not None,
            "replay_status": re.findall(r"replay_status=(\w+)", events.read_text(encoding="utf-8-sig", errors="replace")),
            "metrics": metrics,
            "fallbacks": {reason: sum(values.get(frame, 0) for frame in frames)
                          for reason, values in fallbacks.items()},
            "adapter": next((line for line in text.splitlines() if "backend=" in line and "adapter=" in line), None),
            "all_frame_metrics": {name: distribution(values.values()) for name, values in rows.items()},
            "screenshots": [str(path) for path in host.parent.glob(host.stem.removesuffix('.host') + '.*.png')]}


def run(player: Path, output: Path, label: str, scenario: str, scene_thread: str, tail: int,
        interactive: str = "1") -> dict:
    prefix = output / f"{label}_{scenario}"
    profile = prefix.with_suffix(".profile")
    profile.mkdir()
    flags = ["capture-every:0", "no-final-capture"]
    if scenario in {"neko_kitchen", "neko_menu"}:
        game = next(path / "nekopara_vol3" for path in (ROOT / "games").iterdir() if "NEKO WORKs" in path.name)
        document = ET.Element("document")
        language = ET.SubElement(ET.SubElement(document, "language"), "id")
        ET.SubElement(language, "UI").text = "0"
        ET.SubElement(language, "main").text = "1"
        ET.ElementTree(document).write(profile / "setup.xml", encoding="utf-8", xml_declaration=True)
        if scenario == "neko_kitchen":
            route_path = output / "neko_kitchen.route.json"
            if not route_path.exists():
                write_json(route_path, neko_route())
            flags = ["--route-json", str(route_path)]
            frames = 12000
        else:
            frames = tail + 180
    elif scenario == "sengoku_title":
        game = next(path for path in (ROOT / "games").iterdir() if "EX" in path.name and "恋" in path.name)
        frames = tail + 180
    elif scenario == "island_title":
        game = ROOT / "games/ISLAND"
        frames = tail + 180
    else:
        raise ValueError(f"Unknown scenario {scenario}")
    env = dict(os.environ, CS2_REPLAY_PERF="1", CS2_REPLAY_PERF_DETAIL="1",
               CS2_REPLAY_INTERACTIVE=interactive, CS2_REPLAY_DEVICE_OUTPUT="1",
               CS2_EMOTE_GPU="1", CS2_REPLAY_EMOTE_PREVIEW="1",
               CS2_EMOTE_DEVICE_BLEND="1", CS2_EMOTE_BATCH="1",
               CS2_GPU_TEXTURED_PLANES="1", CS2_GPU_NATIVE_RASTER="1",
               CS2_BENCHMARK_SCENE_RENDER="1",
               CS2_BENCHMARK_TAIL_FRAMES=str(tail + 60), CS2_ASYNC_RENDER_THREAD=scene_thread)
    if scenario != "neko_kitchen":
        flags.append(f"capture:{frames}")
    command = [str(player), str(game), str(prefix), str(frames), *flags]
    conditions = measurement_conditions()
    started = time.monotonic()
    with prefix.with_suffix(".events.log").open("wb") as events, prefix.with_suffix(".host.log").open("wb") as host:
        result = subprocess.run(command, env=env, stdout=events, stderr=host, timeout=900)
    if result.returncode:
        raise RuntimeError(f"Replay failed {result.returncode}; see {prefix.with_suffix('.host.log')}")
    report = summarize(prefix.with_suffix(".host.log"), prefix.with_suffix(".events.log"), tail)
    if scenario == "neko_kitchen" and not report["route_completed"]:
        raise RuntimeError("Kitchen route did not finish; this run is not an E-mote performance sample")
    if scene_thread == "1":
        report["scope"] = "asynchronous logical tick and observed completed-worker statistics; tick is not complete render latency"
    report.update(command=command, elapsed_seconds=time.monotonic() - started,
                  scene_description="cold start and menu transition at fixed engine frames" if scenario != "neko_kitchen"
                                    else "settled kitchen E-mote scene after verified route completion",
                  scene_thread=scene_thread, measurement_conditions=conditions,
                  environment={key: value for key, value in env.items() if key.startswith("CS2_")})
    write_json(prefix.with_suffix(".metrics.json"), report)
    return report


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-root", type=Path, default=ROOT / "simulator")
    parser.add_argument("--player", type=Path)
    parser.add_argument("--pair-before", type=Path, help="Measure two archived players with alternating A/B order")
    parser.add_argument("--pair-after", type=Path)
    parser.add_argument("--label", required=True)
    parser.add_argument("--output-root", type=Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--target-root", type=Path, default=DEFAULT_TARGET)
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--gpu-log", type=Path, help="Summarize an already collected hardware benchmark log")
    parser.add_argument("--gpu-player", type=Path, help="Run the archived core test binary's hardware benchmark")
    parser.add_argument("--emote-player", type=Path, help="Run the existing real-model 1–4 pose benchmark and CPU oracle")
    parser.add_argument("--compare-emote", type=Path, nargs=2)
    parser.add_argument("--aggregate-emote-before", type=Path, nargs="+")
    parser.add_argument("--aggregate-emote-after", type=Path, nargs="+")
    parser.add_argument("--window-logs", type=Path, nargs="+")
    parser.add_argument("--window-frames", type=int, nargs=2, metavar=("FIRST", "LAST"))
    parser.add_argument("--compare", type=Path, nargs=2, metavar=("BEFORE_JSON", "AFTER_JSON"))
    parser.add_argument("--metric", default="replay_tick.ready_us")
    parser.add_argument("--report", type=Path, nargs=4,
                        metavar=("GAME_BEFORE", "GAME_AFTER", "GPU_BEFORE", "GPU_AFTER"))
    parser.add_argument("--emote-series-report", type=Path)
    parser.add_argument("--frame-window-report", type=Path)
    parser.add_argument("--scene-thread", choices=("0", "1"), default="0")
    parser.add_argument("--interactive", choices=("0", "1"), default="1")
    parser.add_argument("--scenario", choices=("neko_kitchen", "neko_menu", "sengoku_title", "island_title"), action="append")
    parser.add_argument("--tail-frames", type=int, default=300)
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9_-]+", args.label) or args.tail_frames < 1:
        parser.error("Expected ASCII label and positive tail frames")
    args.output_root.mkdir(parents=True, exist_ok=True)
    if args.window_logs:
        if args.window_frames is None:
            parser.error("--window-logs requires an inclusive --window-frames FIRST LAST")
        report = frame_window_report(args.window_logs, *args.window_frames,
                                      args.output_root / f"{args.label}_frame_window.json")
        fields = ("replay_tick.ready_us", "gpu_commands.raster_hold_us", "gpu_output.device_us",
                  "host_phase.Compose_us", "host_phase.ComposePlane_us", "host_phase.ComposeLayers_us")
        print(json.dumps([{ "source": row["source"], "metrics": {field: row["metrics"].get(field)
                           for field in fields}} for row in report["cases"]], indent=2))
        return
    if args.aggregate_emote_before or args.aggregate_emote_after:
        if not args.aggregate_emote_before or not args.aggregate_emote_after:
            parser.error("Both E-mote aggregate source lists are required")
        report = emote_series(args.aggregate_emote_before, args.aggregate_emote_after,
                              ROOT / f"reports/{args.label}")
        print(json.dumps({"poses": report["poses"], "quality": report["quality"]}, indent=2))
        return
    if args.compare_emote:
        report = emote_comparison(args.compare_emote, args.output_root / f"{args.label}_emote.comparison.json")
        print(json.dumps(report["cases"], indent=2))
        return
    if args.emote_player:
        report = emote_run(args.emote_player, args.output_root, args.label)
        print(json.dumps({"elapsed_seconds": report["elapsed_seconds"], "cases": report["cases"]}, indent=2))
        return
    if args.report:
        path = ROOT / f"reports/{args.label}.md"
        markdown_report(args.report, path, args.emote_series_report, args.frame_window_report)
        print(path)
        return
    if bool(args.pair_before) != bool(args.pair_after):
        parser.error("--pair-before and --pair-after must be used together")
    if args.pair_before:
        summaries = {"before": {}, "after": {}}
        players = {"before": args.pair_before, "after": args.pair_after}
        scenarios = args.scenario or ("neko_menu", "sengoku_title", "island_title")
        for index, scenario in enumerate(scenarios):
            order = ("before", "after") if index % 2 == 0 else ("after", "before")
            for side in order:
                summaries[side][scenario] = run(players[side], args.output_root,
                    f"{args.label}_{side}", scenario, args.scene_thread, args.tail_frames, args.interactive)
        for side, report in summaries.items():
            write_json(args.output_root / f"{args.label}_{side}_summary.json", report)
        report = compare(summaries["before"], summaries["after"], "replay_tick.ready_us")
        write_json(args.output_root / f"{args.label}_comparison.json", report)
        print(json.dumps(report, indent=2))
        return
    if args.gpu_player:
        conditions = measurement_conditions()
        log_path = args.output_root / f"{args.label}_gpu.log"
        command = [str(args.gpu_player), "--ignored", "--exact",
                   "gpu_raster::regression_benchmark::render_regression_hardware_benchmark",
                   "--nocapture", "--test-threads=1"]
        env = dict(os.environ, CS2_GPU_NATIVE_RASTER="1", CS2_REPLAY_DEVICE_OUTPUT="1")
        with log_path.open("wb") as log:
            completed = subprocess.run(command, env=env, stdout=log,
                                       stderr=subprocess.STDOUT, timeout=600)
        if completed.returncode:
            raise RuntimeError(f"Hardware benchmark failed; see {log_path}")
        report = summarize_gpu(log_path)
        write_json(args.output_root / f"{args.label}_gpu.metrics.json", report)
        write_json(args.output_root / f"{args.label}_gpu.conditions.json", {
            "command": command, "measurement_conditions": conditions,
            "scope": "DX12 hardware workload; 120 warmup frames excluded, 300 measured frames per workload",
            "pixel_readback": "none except the baseline scaled-message API's required fallback",
        })
        print(json.dumps({name: values["completed_us"] for name, values in report.items()}, indent=2))
        return
    if args.compare:
        before, after = (json.loads(path.read_text(encoding="utf-8-sig")) for path in args.compare)
        report = compare(before, after, args.metric)
        write_json(args.output_root / f"{args.label}_comparison.json", report)
        print(json.dumps(report, indent=2))
        return
    if args.gpu_log:
        report = summarize_gpu(args.gpu_log)
        write_json(args.output_root / f"{args.label}_gpu.metrics.json", report)
        print(json.dumps(report, indent=2))
        return
    player = args.player or build(args.source_root, args.output_root, args.label, args.target_root)
    if args.build_only:
        print(player)
        return
    reports = {scenario: run(player, args.output_root, args.label, scenario,
                             args.scene_thread, args.tail_frames, args.interactive)
               for scenario in args.scenario or ("neko_menu", "sengoku_title", "island_title")}
    write_json(args.output_root / f"{args.label}_summary.json", reports)
    print(json.dumps({scenario: {"frames": report["sample_frames"],
                                "timing_us": report["metrics"].get("replay_tick.ready_us"),
                                "fallbacks": report["fallbacks"]} for scenario, report in reports.items()}, indent=2))


if __name__ == "__main__":
    main()
