"""Audit FES receiver routing and strict/tolerant boundaries without execution."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
from player_source_paths import player_source_dir

ROOT = Path(__file__).resolve().parents[2]
SRC = player_source_dir(ROOT)


def report() -> dict:
    runtime = (ROOT / "simulator/crates/runtime/src/fes.rs").read_text(encoding="utf-8")
    parser = runtime[runtime.index("impl FesObjectKind"):runtime.index("#[derive(Clone, Debug", runtime.index("impl FesObjectKind"))]
    declared = re.findall(r'case\(b"([^\"]+)"', parser)
    groups = [
        ("BASE DRAW", "fes_motion.rs", "apply_effect", "motion base banks; shared transforms and lifetime are retained"),
        ("PLANE CPLANE IMAGE CIMAGE DIFIMAGE BUTTON BGTABLE2 CHTABLE2 CHTABLE3", "fes_task_platform.rs", "create_objects", "real graphics banks; BUTTON lower task/input and gallery bindings are retained"),
        ("VIEWPORT IMGWND SLIDER SCROLL2 SCROLL", "fes_controls.rs", "apply_effect", "dedicated geometry/input controls; lower identities and query destinations are retained"),
        ("STRING STRING8 LOGSTRING LOGSTRING8 NVSTRING NVSTRING8", "fes_text.rs", "apply_effect", "dedicated message reveal, history, input wait and shared string services"),
        ("SOUND SNDTABLE", "fes_sound.rs", "apply_effect", "dedicated audio clocks, playlists, task state and queries"),
        ("PARTICLE", "fes_particle.rs", "apply_effect", "dedicated lower task and independently recovered SDK callback algorithms"),
        ("SAVEPANEL", "fes_save_panel_host.rs", "apply_effect", "dedicated CSS cells, actual saves, shared query outputs and input"),
        ("STRTABLE TIPS", "fes_string_table.rs", "apply_effect", "adapter table banks consumed by dedicated get/result service"),
        ("WIPE", "fes_draw.rs", "apply_effect", "internal PLANE wipe constructs __wipeobj__ with native transition owner; public arbitrary construction remains required"),
    ]
    routes = {}
    for kinds, filename, function, reason in groups:
        source = (SRC / filename).read_text(encoding="utf-8")
        assert re.search(r"\bfn\s+" + function + r"\b", source), (filename, function)
        line = source[:re.search(r"\bfn\s+" + function + r"\b", source).start()].count("\n") + 1
        for kind in kinds.split():
            assert kind not in routes
            routes[kind] = {"kind": kind, "source": (SRC / filename).relative_to(ROOT).as_posix(),
                            "function": function, "line": line, "reason": reason,
                            "empty_placeholder_is_safe": False,
                            "public_construction": "internal_transition_only" if kind == "WIPE" else "dedicated_receiver"}
    assert set(declared) == set(routes), (set(declared) - set(routes), set(routes) - set(declared))
    return {"schema_version": 1, "original_code_executed": False,
            "declared_kind_count": len(declared), "receiver_routes": [routes[kind] for kind in declared],
            "required_boundaries": [
                {"boundary": "unknown_media_command", "reason": "may write shared query destinations, replace image sources or start a timeline handler"},
                {"boundary": "unknown_control_command", "reason": "may change input capture, named values, lower-task identity or shared query destinations"},
                {"boundary": "unknown_particle_algorithm", "reason": "SDK parameter width is shared by distinct algorithms and cannot prove callback semantics; structural layout/family recognition already precedes exact digest fallback"},
                {"boundary": "unknown_feature_body", "reason": "call widths do not prove status/result slot behavior; registered complete body takes priority over declarative or exact identity data"},
            ],
            "recoverable_boundaries": ["sound_registration_after_file_export", "sound_notice_after_commit",
                "removed_model_kind42_output_preserving_default", "preload_cache_miss",
                "exact_identity_declared_non_input_pixel_decoration"],
            "diagnostics": {"retained_limit": 256, "per_operation_retention": "first4_then_power_of_two",
                            "occurrence_counts": "all occurrences including suppressed events",
                            "required_action_in_both_modes": "reject"}}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = report()
    args.output.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"output": str(args.output), "declared_kinds": result["declared_kind_count"],
                      "required_boundaries": len(result["required_boundaries"]),
                      "recoverable_boundaries": len(result["recoverable_boundaries"])}))


if __name__ == "__main__":
    main()
