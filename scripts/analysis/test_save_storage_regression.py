"""Verify compact saves, legacy reads, atomic writes and native CSS/graph recovery."""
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="source tree, including a frozen build snapshot")
    parser.add_argument("--output", type=Path, help="write the report here as well as the dated evidence folder")
    args = parser.parse_args()
    root = args.root.resolve()
    stamp = datetime.now(ZoneInfo("Asia/Shanghai"))
    evidence = ROOT / "archive" / stamp.strftime("%Y-%m") / stamp.strftime("%Y%m%d_%H%M%S_save_storage_regression")
    evidence.mkdir(parents=True)
    before = source_snapshot(root)
    compiler = host_c_compiler()
    env = os.environ.copy()
    env["PATH"] = os.pathsep.join([str(Path.home() / ".cargo/bin"), str(compiler.parent), env.get("PATH", "")])
    env["CARGO_TARGET_DIR"] = str(build_cache_directory("save_storage_tests", True) / "target")
    env["CARGO_INCREMENTAL"] = "0"
    env["CC_x86_64_pc_windows_gnu"] = str(compiler)
    env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"] = str(compiler)
    # Android's link/page-size flags must not leak into this host test binary.
    env.pop("RUSTFLAGS", None)
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    base = [str(Path.home() / ".cargo/bin/cargo.exe"), "test", "--locked"]
    suites = [("cs2-runtime", "save::", []), ("cs2-formats", "save::", []),
              ("cs2-player-core", "save_native::", ["--no-default-features"]),
              ("cs2-player-core", "object_graph::tests::", ["--no-default-features"])]
    total=0;commands=[];succeeded=True;logs=[]
    for number,(package,pattern,options) in enumerate(suites):
        command=base+["-p",package,*options,"--lib",pattern,"--","--nocapture","--test-threads=1"]
        log=evidence/f"{number}_cargo.log"
        with log.open("wb") as stream:
            result=subprocess.run(command,cwd=root/"simulator",env=env,stdout=stream,stderr=subprocess.STDOUT)
        output=log.read_text(encoding="utf8",errors="replace")
        match=re.search(r"test result: ok\. (\d+) passed; (\d+) failed",output)
        ok=result.returncode==0 and match is not None and int(match[1])>0
        commands.append({"command":command,"exit_code":result.returncode,"passed":int(match[1]) if match else 0,"log":str(log)})
        logs.append(log);total+=int(match[1]) if match else 0;succeeded=succeeded and ok
        if not ok:break
    after = source_snapshot(root)
    consistent = before["sha256"] == after["sha256"]
    passed = succeeded and len(commands)==len(suites) and consistent
    report = {"status": "passed" if passed else "failed", "timestamp": stamp.isoformat(timespec="seconds"),
              "source": str(root), "source_sha256": before["sha256"], "source_consistent": consistent,
              "suites": commands, "tests_passed": total,
              "source_after_sha256": after["sha256"], "log": str(log),
              "log_sha256": hashlib.sha256(log.read_bytes()).hexdigest(), "evidence": str(evidence)}
    text = json.dumps(report, ensure_ascii=True, indent=2) + "\n"
    (evidence / "report.json").write_text(text, encoding="utf8")
    for path in [ROOT / "reports/save_storage_regression.json", args.output]:
        if path is not None:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf8")
    print(text)
    if not passed:
        print(output[-10000:], file=sys.stderr)
        raise SystemExit(1)


if __name__ == "__main__":
    main()
