"""Sample matching CS2 scenes in an isolated Android profile."""

from __future__ import annotations

import json
import re
import shlex
import subprocess
import sys
import threading
import time
from pathlib import Path

from android_phase_metrics import FRAME_SCHEMAS, report, summary
from android_surface_metrics import parse_snapshots, summarize

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
from android_input_photon_metrics import report as input_report


PACKAGE = "io.jingyue.shiori.perf"
ADB = Path.home() / "AppData/Local/Android/Sdk/platform-tools/adb.exe"
STORY = re.compile(r"v1 session=\d+ seq=(\d+) frame=(\d+) state=(\w+) scene=([\w.-]+) group=(-?\d+) record=(-?\d+)")


def parse_fields(line):
    return dict(re.findall(r"(\w+)=([^\s]+)", line))


def numbers(rows, name):
    return [int(row[name]) for row in rows if row.get(name, "").isdigit()]


def activity_windows(posted, unchanged):
    ticks = {(int(row["session"]), int(row["frame"])): (False, int(row["step_us"]))
             for row in unchanged if all(row.get(key, "").isdecimal() for key in ("session", "frame", "step_us"))}
    changed = {}
    for row in posted:
        key = row["session"], row["frame"]
        ticks[key] = True, row["step_us"]
        changed[key] = row
    windows = {"static": [], "active": []}
    previous = None
    for (session, tick), (active, step_us) in sorted(ticks.items()):
        kind = "active" if active else "static"
        current = windows[kind]
        if previous != (session, tick - 1, active):
            current.append([])
        current[-1].append((step_us, changed.get((session, tick))))
        previous = session, tick, active
    result = {}
    for kind, segments in windows.items():
        intervals = [after[1]["post_mono_us"] - before[1]["post_mono_us"] for segment in segments
                     for before, after in zip(segment, segment[1:]) if after[1]
                     and after[1]["post"] == before[1]["post"] + 1]
        result[kind] = {"windows": len(segments), "longest_window_ticks": max(map(len, segments), default=0),
                        "step_us": summary([step_us for segment in segments for step_us, _ in segment]),
                        "post_interval_us": summary(intervals)}
    return result


class Capture:
    def __init__(self, prefix, pid, log):
        self.entries = []
        self.story = None
        self.recent = {}
        self.stream = subprocess.Popen([*prefix, "logcat", f"--pid={pid}", "-T", "1", "-v", "raw",
            "CS2Story:D", "CS2Perf:D", "CS2Gpu:I", "CS2Hud:I", "CS2Diag:I", "CS2Player:I", "*:S"],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, encoding="utf-8", errors="replace")
        self.reader = threading.Thread(target=self.read, args=(log,), daemon=True)
        self.reader.start()

    def read(self, log):
        for line in self.stream.stdout:
            stamp = time.monotonic()
            line = line.strip()
            log.write(line + "\n")
            self.entries.append((stamp, line))
            match = STORY.fullmatch(line)
            if match:
                self.story = match.groups()
            if line.startswith("fes "):
                self.recent[parse_fields(line).get("name")] = (stamp, line)

    def close(self):
        self.stream.terminate()
        self.reader.join(5)
        self.stream.wait(timeout=5)


def sample(args, launch_library_game=None, archive_profile=None):
    if args.warmup < 0 or args.seconds <= 0:
        raise ValueError("Expected a nonnegative warmup and a positive capture duration")
    durations = {label: float(seconds) for label, seconds in args.checkpoint_seconds}
    if any(not 0 < seconds < float("inf") for seconds in durations.values()):
        raise ValueError("Checkpoint durations must be positive and finite")
    args.output.mkdir(parents=True, exist_ok=True)
    prefix = [str(ADB) if ADB.exists() else "adb", "-s", args.serial]
    package = PACKAGE if launch_library_game is None else "org.catsystem2.player"
    process = f"{package}:cs2" if launch_library_game is None else package

    def adb(*command, check=True):
        return subprocess.run([*prefix, *command], check=check, capture_output=True,
                              timeout=45, encoding="utf-8", errors="replace").stdout

    def wait_for(read, seconds, label):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if value := read():
                return value
            time.sleep(.1)
        raise RuntimeError(f"No {label} before timeout")

    def has_fes(name, block):
        return block in capture.recent.get(f'"{name}"', (0, ""))[1]

    def point(x, y):
        left, top, width, height = args.viewport
        adb("shell", "input", "tap", str(left + round(x * width / 1280)),
            str(top + round(y * height / 720)))

    def active_story():
        row = capture.story
        return row if row and row[2] in ("active", "page") and row[3] == "01" and int(row[5]) >= 0 else None

    def next_page(row):
        # The freshly opened isolated profile starts in scene 01. Advance a
        # single confirmed ordinary story token, and wait for a successor.
        if not row or row[3] != "01" or row[2] not in ("active", "page") or int(row[5]) < 0:
            raise RuntimeError(f"Cannot advance story at {row}")
        time.sleep(2.6)
        for attempt in range(4):
            current = active_story()
            if current is None:
                raise RuntimeError(f"Story left the ordinary page at {capture.story}")
            if current[0] != row[0]:
                return current
            late_transition = int(current[4]) in (23, 24)
            point(*((625, 478) if late_transition or attempt >= 2 else (600, 595)))
            deadline = time.monotonic() + (10 if late_transition else 3.5)
            transition_deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                if (new := active_story()) and new[0] != row[0]:
                    return new
                # The input was consumed. Some pages have scripted waits
                # before they publish the next ordinary dialog token.
                if capture.story and capture.story[0] != row[0]:
                    deadline = transition_deadline
                time.sleep(.1)
        raise RuntimeError(f"No successor to {row[3:]}")

    def thermal(name):
        (args.output / f"thermal_{name}.txt").write_text(adb("shell", "dumpsys", "thermalservice"), encoding="utf-8")

    def screenshot(name):
        with (args.output / f"{name}.png").open("wb") as image:
            subprocess.run([*prefix, "exec-out", "screencap", "-p"], stdout=image, timeout=15, check=True)

    def record(name, row, start, seconds, *, surface=None):
        surface = surface or surface_name()
        snapshots = []
        deadline = start + seconds
        while time.monotonic() < deadline:
            if surface:
                snapshots.append(adb("shell", f"dumpsys SurfaceFlinger --latency {shlex.quote(surface)}"))
            # Keep polling below the 128-entry SurfaceFlinger history window,
            # including command and host scheduling overhead.
            time.sleep(min(.6, max(0, deadline - time.monotonic())))
        lines = [line for stamp, line in capture.entries if start <= stamp < deadline]
        if snapshots:
            (args.output / f"{name}.surface.txt").write_text("\n".join(snapshots), encoding="utf-8")
        result = metrics(lines, snapshots)
        result.update(seconds=seconds, story=list(row[3:]) if row else None, surface=surface)
        if row:
            story_states = [match.groups()[3:] for line in lines if (match := STORY.fullmatch(line))]
            result["story_end"] = list(capture.story[3:]) if capture.story else None
            result["story_stable"] = result["story_end"] == result["story"] and all(
                state == row[3:] for state in story_states)
        (args.output / f"{name}.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
        screenshot(name)
        actual_fps = result.get("display_intervals", {}).get("actual_fps")
        if actual_fps is None and result["displayed_fps"] is None and not result.get("samples"):
            raise RuntimeError(f"No gameplay samples in {name}; see the host log and screenshot")
        if row and not result["story_stable"]:
            raise RuntimeError(f"Story changed during {name}; see the capture log and screenshots")
        print(f"{name}: surface={actual_fps} FPS, HUD={result['displayed_fps']} FPS, ticks={result['logic_tps']} TPS",
              flush=True)

    def surface_name():
        layers = adb("shell", "dumpsys", "SurfaceFlinger", "--list").splitlines()
        pattern = re.compile(rf"(?:RequestedLayerState\{{)?([^{{]*SurfaceView\[{re.escape(package)}/[^]]+\]\(BLAST\)#\d+)")
        matches = [match[1] for line in layers if (match := pattern.match(line))]
        return matches[0] if len(matches) == 1 else None

    adb("install", "-r", str(args.apk.resolve()))
    adb("shell", "am", "force-stop", package)
    adb("shell", "appops", "set", package, "MANAGE_EXTERNAL_STORAGE", "allow")
    properties = {"debug.cs2.emote_pair": "1" if args.paired_coverage else "",
                  "debug.cs2.emote_async": "" if args.async_submit is None else str(int(args.async_submit)),
                  "debug.cs2.emote_copy": "1" if args.trim_copy else "",
                  "log.tag.CS2Perf": "I" if args.light_telemetry else "D",
                  "log.tag.CS2Story": "D"}
    for name, value in args.property:
        if not re.fullmatch(r"debug\.cs2\.[a-z0-9_]+", name) or not re.fullmatch(r"[a-zA-Z0-9_.-]+", value):
            raise ValueError(f"Invalid CS2 debug property {name!r}={value!r}")
        properties[name] = value
    prior = {key: adb("shell", "getprop", key).strip() for key in properties}
    disabled = package == PACKAGE and f"package:{PACKAGE}" in adb("shell", "pm", "list", "packages", "-d", PACKAGE).splitlines()
    try:
        if disabled:
            adb("shell", "pm", "enable", "--user", "current", package)
        for key, value in properties.items():
            adb("shell", f"setprop {key} {shlex.quote(value)}")
        thermal("start")
        display = adb("shell", "dumpsys", "display")
        (args.output / "display.txt").write_text(display, encoding="utf-8")
        started = time.monotonic()
        activity = ("shell", "am", "start", "-n", f"{package}/org.catsystem2.player.PlayerActivity")
        if launch_library_game is None:
            adb(*activity, "--es", "extra_game_path", shlex.quote(args.game_dir),
                "--es", "extra_saves_path", f"/data/user/0/{package}/files/saves/benchmark",
                "--ez", "extra_isolated", "true", "--ez", "extra_hud_enabled", "true")
        else:
            adb("shell", "cmd", "statusbar", "collapse")
            adb(*activity)
        pid = wait_for(lambda: adb("shell", "pidof", process, check=False).strip(),
                       15, "CS2 process")
        if not pid.isdecimal():
            raise RuntimeError(f"Expected one CS2 process, got {pid!r}")
        with (args.output / "host.log").open("w", encoding="utf-8") as log:
            capture = Capture(prefix, pid, log)
            try:
                if launch_library_game is not None:
                    launch_library_game(adb, args.output, args.game)
                surface = surface_name()
                metadata = {"pid": pid, "startup_to_surface_s": time.monotonic() - started,
                            "surface": surface, "options": properties, "apk": str(args.apk.resolve()),
                            "package": package}
                (args.output / "run.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
                if not args.checkpoint:
                    time.sleep(args.warmup)
                    record("startup", None, time.monotonic(), args.seconds, surface=surface)
                    return
                wait_for(lambda: has_fes("langselect", 'block="WAIT"'), 30, "language modal")
                point(784, 405)
                wait_for(lambda: has_fes("title", 'block="WAIT"'), 30, "title menu")
                point(1155, 235)
                row = wait_for(active_story, 30, "first NEKO3 story token")
                checkpoints = [(label, scene, int(group), int(record_id))
                               for label, scene, group, record_id in args.checkpoint]
                for label, scene, group, record_id in checkpoints:
                    for _ in range(90):
                        if (row[3], int(row[4]), int(row[5])) == (scene, group, record_id):
                            break
                        if row[3] != scene or int(row[4]) > group:
                            raise RuntimeError(f"Story passed {label}: {row[3:]}")
                        try:
                            row = next_page(row)
                        except RuntimeError:
                            screenshot(f"{label}.route_failure")
                            raise
                    else:
                        raise RuntimeError(f"Story did not reach {label}: {row}")
                    print(f"Reached {label}: {row[3:]}", flush=True)
                    time.sleep(args.warmup)
                    screenshot(f"{label}.start")
                    thermal(f"{label}_start")
                    record(label, row, time.monotonic(), durations.get(label, args.seconds), surface=surface)
                    thermal(f"{label}_end")
                text = "\n".join(line for _, line in capture.entries)
                input_summary = input_report(text, 1, 250., True)
                (args.output / "input.json").write_text(json.dumps(input_summary, indent=2) + "\n", encoding="utf-8")
            finally:
                capture.close()
    finally:
        try:
            thermal("end")
            adb("shell", "am", "force-stop", package)
        finally:
            if disabled:
                adb("shell", "pm", "disable-user", "--user", "current", package)
        if launch_library_game is not None:
            adb("shell", "rm", "-f", "/data/local/tmp/cs2-regression-ui.xml")
        for key, value in prior.items():
            adb("shell", f"setprop {key} {shlex.quote(value)}")
        log = args.output / "host.log"
        if archive_profile is not None and log.exists():
            archive_profile(prefix, args.output, package, log.read_text(encoding="utf-8"))


def metrics(lines, snapshots):
    rows = []
    for line in lines:
        if line.startswith("f,") and not line.startswith("f,session,"):
            values = line.split(",")[1:]
            if (fields := FRAME_SCHEMAS.get(len(values))) and all(value.isdecimal() for value in values):
                rows.append(dict(zip(fields, map(int, values), strict=True)))
    result = report(rows) if rows else {}
    result["activity_windows"] = activity_windows(rows, [parse_fields(line) for line in lines
                                                        if line.startswith("unchanged ")])
    hud = [parse_fields(line) for line in lines if line.startswith("session=") and "displayed_fps=" in line]
    for key in ("displayed_fps", "logic_tps"):
        samples = [float(row[key]) for row in hud if row.get(key, "na") != "na"]
        result[key] = sum(samples) / len(samples) if samples else None
        result[f"{key}_sample_count"] = len(samples)
        result[f"{key}_missing"] = len(hud) - len(samples)
    for kind, fields in {
        "emote_mesh_batch": ("cpu_finish_us", "cpu_submit_us", "cpu_record_us"),
        "emote_scene": ("max_age_us",),
    }.items():
        samples = [parse_fields(line) for line in lines if line.startswith(kind + " ")]
        result[kind] = {field: summary(numbers(samples, field)) for field in fields}
        if kind == "emote_mesh_batch":
            result[kind]["cpu_finish_submit_us"] = summary([
                int(row["cpu_finish_us"]) + int(row["cpu_submit_us"]) for row in samples
                if row.get("cpu_finish_us", "").isdigit() and row.get("cpu_submit_us", "").isdigit()])
            for name in ("coverage_passes", "coverage_raster_passes", "coverage_compute_passes", "coverage_extra_bytes"):
                values = sorted(numbers(samples, name))
                result[kind][name] = {"count": len(values), "median": values[len(values) // 2],
                                      "max": values[-1]} if values else None
    pose_counts = {}
    for line in lines:
        if line.startswith("emote_gpu "):
            poses = parse_fields(line).get("poses")
            if poses is not None and poses.isdecimal():
                pose_counts[poses] = pose_counts.get(poses, 0) + 1
    result["emote_pose_counts"] = pose_counts
    for kind, field in (("emote_canvas_copy", "bytes"), ("gpu_commands", "texture_copy_bytes")):
        values = numbers([parse_fields(line) for line in lines if line.startswith(kind + " ")], field)
        result[kind] = {"samples": len(values), "total_bytes": sum(values), "max_bytes": max(values, default=0)}
    result["emote_fallbacks"] = sum(line.startswith("emote_fallback ") for line in lines)
    if snapshots:
        history = parse_snapshots("\n".join(snapshots).encode("utf-8"))
        boundary = max(history[0], default=0)
        current = [{stamp for stamp in snapshot if stamp >= boundary} for snapshot in history]
        result["display_intervals"] = summarize(current, 10, "60hz")
    return result
