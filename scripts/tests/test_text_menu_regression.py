"""Verify shared FES control placement and native read-color configuration."""
from __future__ import annotations

import argparse
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from zoneinfo import ZoneInfo

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts/build"))
from android_workspace import build_cache_directory, host_c_compiler, source_snapshot

EXPECTED = {
    "text_menu_slider_projects_into_canvas_vram_and_tracks_value",
    "text_menu_controls_rebind_plane_without_double_screen_translation",
    "text_menu_unbound_and_native_control_offsets_remain_explicit",
    "text_menu_read_color_uses_startup_instead_of_legacy_synthetic_white",
    "text_menu_read_toggle_exports_to_kcs_and_survives_configuration_reload",
    "text_menu_missing_read_defaults_keep_fallback_and_runtime_color_property",
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    stamp = datetime.now(ZoneInfo("Asia/Shanghai"))
    evidence = ROOT / "archive" / stamp.strftime("%Y-%m") / stamp.strftime("%Y%m%d_%H%M%S_text_menu_regression")
    evidence.mkdir(parents=True)
    before = source_snapshot(root)
    compiler = host_c_compiler()
    env = os.environ.copy()
    env["PATH"] = os.pathsep.join([str(Path.home() / ".cargo/bin"), str(compiler.parent), env.get("PATH", "")])
    # Share the host-test binary cache with the transition gate.
    env["CARGO_TARGET_DIR"] = str(build_cache_directory("transition_tests", True) / "target")
    env["CARGO_INCREMENTAL"] = "0"
    env["CC_x86_64_pc_windows_gnu"] = str(compiler)
    env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"] = str(compiler)
    env.pop("RUSTFLAGS", None)
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    command = [str(Path.home() / ".cargo/bin/cargo.exe"), "test", "--locked", "-p", "cs2-player-core",
               "--no-default-features", "--lib", "text_menu_", "--", "--nocapture"]
    log = evidence / (stamp.strftime("%Y%m%d_") + "cargo.log")
    with log.open("wb") as stream:
        result = subprocess.run(command, cwd=root / "simulator", env=env, stdout=stream, stderr=subprocess.STDOUT)
    output = log.read_text(encoding="utf8", errors="replace")
    completed = set(re.findall(r"^test \S+::(text_menu_\w+) \.\.\. ok$", output, re.MULTILINE))
    match = re.search(r"test result: ok\. (\d+) passed; (\d+) failed", output)
    after = source_snapshot(root)
    consistent = before["sha256"] == after["sha256"]
    passed = result.returncode == 0 and match is not None and EXPECTED <= completed and consistent
    report = {"status": "passed" if passed else "failed", "timestamp": stamp.isoformat(timespec="seconds"),
              "source": str(root), "source_sha256": before["sha256"], "source_consistent": consistent,
              "command": command, "exit_code": result.returncode, "tests_passed": len(completed),
              "missing_tests": sorted(EXPECTED - completed), "tests": sorted(completed),
              "source_after_sha256": after["sha256"], "log": str(log),
              "log_sha256": hashlib.sha256(log.read_bytes()).hexdigest(), "evidence": str(evidence)}
    text = json.dumps(report, ensure_ascii=True, indent=2) + "\n"
    (evidence / "report.json").write_text(text, encoding="utf8")
    for path in [ROOT / "reports/text_menu_regression.json", args.output]:
        if path is not None:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf8")
    print(text)
    if not passed:
        print(output[-10000:], file=sys.stderr)
        raise SystemExit(1)


if __name__ == "__main__":
    main()
