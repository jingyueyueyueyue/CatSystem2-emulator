"""Pair two optimized cs2-player-core test binaries with identical offline fixtures."""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts/tools"))
from benchmark_render_regressions import distribution, measurement_conditions, write_json


def measure(binary: Path, game: Path, output: Path) -> dict:
    conditions = measurement_conditions()
    command = [str(binary), "--ignored", "--nocapture", "--test-threads=1",
               "benchmark_session_and_report", "benchmark_repeated_fes_preload",
               "benchmark_tweet_host_transfer"]
    with output.open("xb") as log:
        subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=180,
                       cwd=ROOT, env=dict(os.environ, CS2_BENCH_GAME=str(game)))
    text = output.read_text(encoding="utf-8", errors="replace")
    samples = {}
    identities = {}
    for group, count, metrics in [
        ("startup", 8, ("open_us", "report_us", "bytes", "allocations", "reallocations")),
        ("fes_read", 32, ("us", "reused", "bytes")),
        ("transfer", 20, ("us", "bytes", "allocations", "reallocations")),
    ]:
        rows = [dict(re.findall(r"(\w+)=(\w+)", line))
                for line in text.splitlines() if f"{group} sample=" in line]
        if len({row["sample"] for row in rows}) != count or len(rows) != count:
            raise ValueError(f"Incomplete {group} samples in {output}")
        for metric in metrics:
            if any(metric not in row for row in rows):
                raise ValueError(f"Missing {metric} in {output}. Build with --features perf-allocations")
            values = [int(row[metric] == "true") if metric == "reused" else int(row[metric]) for row in rows]
            samples[f"{group}.{metric}"] = distribution(values)
        if group == "startup":
            signatures = {row["signature"] for row in rows}
            reports = [line for line in text.splitlines() if line.startswith("compatibility_fields ")]
            if len(signatures) != 1 or len(reports) != count or len(set(reports)) != 1:
                raise ValueError(f"Unstable or missing compatibility fields in {output}")
            identities = {"signature": signatures.pop(), "report": reports[0]}
    return {"measurements": samples, "identities": identities, "conditions": conditions,
            "command": command, "game": str(game), "log": str(output)}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--game", type=Path, required=True, action="append")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    result = []
    for index, game in enumerate(args.game):
        pair = {}
        order = ("before", "after") if index % 2 == 0 else ("after", "before")
        for side in order:
            binary = args.before if side == "before" else args.after
            pair[side] = measure(binary.resolve(), game.resolve(), output / f"{index}_{side}.log")
        if pair["before"]["identities"] != pair["after"]["identities"]:
            raise ValueError(f"Engine signature or compatibility report differs for {game}")
        comparison = {}
        for name, baseline in pair["before"]["measurements"].items():
            updated = pair["after"]["measurements"][name]
            comparison[name] = {
                stat: (updated[stat] / baseline[stat] - 1) * 100 if baseline[stat] else None
                for stat in ("p50", "p95", "mean")
            }
        pair["change_percent"] = comparison
        result.append(pair)
        write_json(output / "comparison.json", result)
        print(game.name, {key: round(comparison[key]["p50"], 2) for key in (
            "startup.open_us", "startup.report_us", "fes_read.us", "transfer.us")})


if __name__ == "__main__":
    main()
