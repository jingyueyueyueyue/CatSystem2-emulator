"""Install one paired APK and sample an isolated Android game startup.

Only org.catsystem2.player is stopped/replaced. Official saves and all other
packages remain untouched. Existing library entries select the workload.
"""
from __future__ import annotations

import argparse
import json
import re
import subprocess
import time
from pathlib import Path
from xml.etree import ElementTree

from android_phase_metrics import FRAME_SCHEMAS, report, summary


def launch_isolated_library_game(adb, output: Path, title: str) -> None:
    def select(text: str, *, hold: bool = False) -> None:
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            adb("shell", "uiautomator", "dump", "/data/local/tmp/cs2-regression-ui.xml")
            xml = adb("shell", "cat", "/data/local/tmp/cs2-regression-ui.xml")
            (output / "ui.xml").write_text(xml, encoding="utf-8")
            for node in ElementTree.fromstring(xml).iter("node"):
                if node.get("text") == text:
                    x1, y1, x2, y2 = map(int, re.findall(r"\d+", node.attrib["bounds"]))
                    x, y = str((x1 + x2) // 2), str((y1 + y2) // 2)
                    if hold:
                        adb("shell", "input", "swipe", x, y, x, y, "900")
                    else:
                        adb("shell", "input", "tap", x, y)
                    return
            time.sleep(1)
        raise RuntimeError(f"Visible Android UI did not offer {text!r}; inspect {output / 'ui.xml'}")

    select(title, hold=True)
    select("\u9694\u79bb\u542f\u52a8")
    select("\u9694\u79bb\u542f\u52a8")


def archive_isolated_profile(prefix: list[str], output: Path, package: str, lines: str) -> str | None:
    isolated = re.search(
        rf"saves=/data/(?:user/0|data)/{re.escape(package)}/cache/isolated-profiles/(run-[A-Za-z0-9._-]+)",
        lines,
    )
    if isolated is None:
        return None
    profile = isolated.group(1)
    archive = output / f"{profile}.tar"
    root = "cache/isolated-profiles"
    with archive.open("wb") as stream:
        subprocess.run([*prefix, "exec-out", "run-as", package, "tar", "-C", root, "-cf", "-", profile],
                       stdout=stream, timeout=30, check=True)
    subprocess.run([*prefix, "shell", "run-as", package, "rm", "-rf", f"{root}/{profile}"],
                   timeout=30, check=True)
    return str(archive.resolve())


def sample(args: argparse.Namespace) -> None:
    args.output.mkdir(parents=True, exist_ok=True)
    prefix = ["adb", "-s", args.serial]
    def adb(*command: str, check: bool = True) -> str:
        result = subprocess.run([*prefix, *command], capture_output=True, encoding="utf-8",
                                errors="replace", timeout=60, check=check)
        return result.stdout
    install = adb("install", "-r", str(args.apk.resolve()))
    (args.output / "install.txt").write_text(install, encoding="utf-8")
    adb("shell", "am", "force-stop", "org.catsystem2.player")
    prior_perf_tag = adb("shell", "getprop", "log.tag.CS2Perf").strip()
    adb("shell", "setprop", "log.tag.CS2Perf", "D")
    adb("shell", "cmd", "statusbar", "collapse")
    (args.output / "thermal_start.txt").write_text(adb("shell", "dumpsys", "thermalservice"), encoding="utf-8")
    adb("shell", "am", "start", "-n", "org.catsystem2.player/.PlayerActivity")
    process_id = adb("shell", "pidof", "org.catsystem2.player").strip()
    if not process_id.isdigit():
        raise RuntimeError("The paired Android app did not start")
    log_path = args.output / "host.log"
    with log_path.open("w", encoding="utf-8") as log:
        capture = subprocess.Popen([*prefix, "logcat", f"--pid={process_id}", "-T", "1", "-v", "raw",
            "CS2Perf:I", "CS2Gpu:I", "CS2Story:I", "CS2Player:I", "CS2Diag:I", "*:S"],
            stdout=log, stderr=subprocess.STDOUT)
        try:
            launch_isolated_library_game(adb, args.output, args.game)
            start = time.monotonic()
            print(f"Capturing {args.game} for {args.seconds:g}s", flush=True)
            while time.monotonic() - start < args.seconds:
                time.sleep(1)
        finally:
            capture.terminate()
            capture.wait(timeout=10)
            with (args.output / "end_state.png").open("wb") as screenshot:
                subprocess.run([*prefix, "exec-out", "screencap", "-p"], stdout=screenshot, check=True)
            (args.output / "thermal_end.txt").write_text(adb("shell", "dumpsys", "thermalservice"), encoding="utf-8")
            adb("shell", "am", "force-stop", "org.catsystem2.player")
            if prior_perf_tag:
                adb("shell", "setprop", "log.tag.CS2Perf", prior_perf_tag)
            else:
                adb("shell", "setprop log.tag.CS2Perf ''")
            adb("shell", "rm", "-f", "/data/local/tmp/cs2-regression-ui.xml")
    lines = log_path.read_text(encoding="utf-8").splitlines()
    rows = []
    for line in lines:
        if not line.startswith("f,") or line.startswith("f,session,"):
            continue
        values = list(map(int, line.split(",")[1:]))
        fields = FRAME_SCHEMAS.get(len(values))
        if fields is not None:
            rows.append(dict(zip(fields, values, strict=True)))
    if not rows:
        raise RuntimeError(f"No frame timing rows captured; inspect {log_path}")
    # Drop opening/loading transients and report only a matching time window.
    first = rows[0]["post_mono_us"] + int(args.warmup * 1_000_000)
    selected = [row for row in rows if row["post_mono_us"] >= first]
    if not selected:
        raise RuntimeError("No frame timing rows remained after warmup")
    result = report(selected)
    first_frame, last_frame = min(row["frame"] for row in selected), max(row["frame"] for row in selected)
    gpu_rows, scene_rows, fallbacks = [], [], {}
    for line in lines:
        if not line.startswith(("gpu_commands ", "scene_render ", "emote_fallback ")):
            continue
        fields = dict(re.findall(r"(\w+)=(\w+)", line))
        if not first_frame <= int(fields.get("frame", "0")) <= last_frame:
            continue
        if line.startswith("gpu_commands "):
            gpu_rows.append(fields)
        elif line.startswith("scene_render "):
            scene_rows.append(fields)
        else:
            reason = fields["reason"]
            fallbacks[reason] = fallbacks.get(reason, 0) + int(fields["count"])
    if gpu_rows:
        result["gpu_commands"] = {key: sum(int(row.get(key, "0")) for row in gpu_rows)
            for key in gpu_rows[0] if key not in {"session", "frame", "call"}}
        result["gpu_command_rows"] = len(gpu_rows)
    result["emote_fallbacks"] = fallbacks
    if scene_rows:
        result["scene_render"] = {
            "samples": len(scene_rows),
            "encode_cpu_us": summary([int(row["encode_cpu_us"]) for row in scene_rows]),
            "queue_age_us": summary([int(row["queue_age_us"]) for row in scene_rows]),
            "max_replaced_previews": max(int(row["replaced_previews"]) for row in scene_rows),
        }
    result.update(game=args.game, serial=args.serial, package="org.catsystem2.player",
                  apk=str(args.apk.resolve()), isolated_saves=True, warmup_seconds=args.warmup,
                  capture_seconds=args.seconds, observed_posts=len(rows),
                  device_model=adb("shell", "getprop", "ro.product.model").strip(),
                  hardware=adb("shell", "getprop", "ro.hardware").strip())
    result["last_engine_state"] = next((line for line in reversed(lines)
        if line.startswith("session=") and "phase=" in line), None)
    result["last_scene_state"] = next((line for line in reversed(lines) if line.startswith("cst ")), None)
    profile = archive_isolated_profile(prefix, args.output, result["package"], "\n".join(lines))
    if profile:
        result["isolated_profile_archived"] = profile
    (args.output / "summary.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(result, ensure_ascii=True), flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apk", type=Path, required=True)
    parser.add_argument("--serial", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--game", default="ISLAND")
    parser.add_argument("--seconds", type=float, default=45)
    parser.add_argument("--warmup", type=float, default=5)
    parser.add_argument("--game-dir", help="Device game directory for the isolated Shiori benchmark")
    parser.add_argument("--viewport", nargs=4, type=int, default=(0, 212, 3200, 1800),
                        metavar=("X", "Y", "WIDTH", "HEIGHT"))
    parser.add_argument("--checkpoint", action="append", nargs=4, metavar=("LABEL", "SCENE", "GROUP", "RECORD"))
    parser.add_argument("--checkpoint-seconds", action="append", nargs=2, default=[], metavar=("LABEL", "SECONDS"))
    parser.add_argument("--paired-coverage", action="store_true")
    parser.add_argument("--async-submit", action=argparse.BooleanOptionalAction,
                        help="Override the E-mote mesh worker default for the Shiori benchmark")
    parser.add_argument("--trim-copy", action="store_true")
    parser.add_argument("--property", action="append", nargs=2, default=[], metavar=("DEBUG_PROPERTY", "VALUE"))
    parser.add_argument("--light-telemetry", action="store_true",
                        help="Measure the Shiori surface without per-tick native profiling")
    args = parser.parse_args()
    if args.game_dir or args.checkpoint:
        from sample_shiori_render_regression import sample as sample_shiori
        sample_shiori(args, launch_library_game=None if args.game_dir else launch_isolated_library_game,
                      archive_profile=archive_isolated_profile)
    else:
        sample(args)


if __name__ == "__main__":
    main()
