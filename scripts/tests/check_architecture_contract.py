"""Check static player/platform boundaries without compiling or running a game.

This is a source contract, not a proof of behavior, borrow safety or rendering
equivalence. Existing panic/unwrap sites are not rewritten or globally banned.
Added/edited production exits require a bounded, exact statement registration.
"""
from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import tarfile
import tomllib

ROOT = Path(__file__).resolve().parents[2]
REGISTRY = Path(__file__).with_suffix(".json")
HEX = re.compile(r'"([0-9a-fA-F]{64})"')
UNSAFE_EXIT = re.compile(r"\.\s*(?:unwrap|expect)\s*\(|\b(?:panic|unreachable|todo|unimplemented)\s*!")
EXCLUDED = re.compile(r'#\[\s*(?:test|cfg\s*\(\s*(?:test|feature\s*=\s*"diagnostics")\s*\))\s*\]')
TOKENS = re.compile(r'(?P<line>//[^\n]*)|(?P<block>/\*)|(?<![A-Za-z0-9_])(?P<raw>(?:b|c)?r(?P<hashes>#+)?")'
    r'|(?P<string>"(?:\\.|[^"\\])*")'
    r"|(?P<char>'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])')", re.DOTALL)


def blank(value: str) -> str:
    return "".join("\n" if char == "\n" else " " for char in value)


def rust_mask(source: str, *, strings: bool) -> str:
    """Preserve offsets while ignoring nested comments and Rust string bodies."""
    pieces, at = [], 0
    while at < len(source):
        token = TOKENS.search(source, at)
        if token is None:
            pieces.append(source[at:]); break
        start = token.start()
        pieces.append(source[at:start])
        at = token.end()
        if token["line"] is not None:
            pieces.append(blank(source[start:at])); continue
        if token["block"] is not None:
            depth = 1
            while at < len(source) and depth:
                opening, closing = source.find("/*", at), source.find("*/", at)
                if closing < 0: at = len(source); break
                if 0 <= opening < closing: depth, at = depth + 1, opening + 2
                else: depth, at = depth - 1, closing + 2
            pieces.append(blank(source[start:at])); continue
        if token["raw"] is not None:
            close = '"' + (token["hashes"] or "")
            end = source.find(close, at)
            at = len(source) if end < 0 else end + len(close)
            value = source[start:at]
            pieces.append(blank(value) if strings else value); continue
        value = source[start:at]
        pieces.append(blank(value) if strings else value)
    return "".join(pieces)


def item_end(mask: str, start: int) -> int:
    first = re.search(r"[;{]", mask[start:])
    if not first: return len(mask)
    at = start + first.start()
    if mask[at] == ";": return at + 1
    depth, at = 1, at + 1
    while at < len(mask) and depth:
        if mask[at] == "{": depth += 1
        elif mask[at] == "}": depth -= 1
        at += 1
    return at


def production(source: str) -> tuple[str, str]:
    text, code = rust_mask(source, strings=False), rust_mask(source, strings=True)
    spans = []
    for match in EXCLUDED.finditer(text):
        if code[match.start()] == "#" and not any(start <= match.start() < end for start, end in spans):
            spans.append((match.start(), item_end(code, match.end())))
    for start, end in reversed(spans):
        text = text[:start] + blank(text[start:end]) + text[end:]
        code = code[:start] + blank(code[start:end]) + code[end:]
    return text, code


def source_graph(main: Path, *, production_only: bool = False) -> set[Path]:
    """Follow file modules; cfg variants are conservatively included for ownership."""
    pending, result = [(main, main.parent)], set()
    pattern = re.compile(r'(?m)^[ \t]*(?P<attrs>(?:#\[[^\n]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*;')
    while pending:
        path, directory = pending.pop()
        path = path.resolve()
        if path in result or not path.is_file(): continue
        result.add(path)
        source = path.read_text(encoding="utf-8")
        text = production(source)[0] if production_only else rust_mask(source, strings=False)
        for match in pattern.finditer(text):
            if re.search(r"#\[cfg\(test\)\]", match["attrs"]): continue
            override = re.search(r'#\[path\s*=\s*"([^\"]+)"\]', match["attrs"])
            name = match["name"]
            child = path.parent / override[1] if override else directory / f"{name}.rs"
            if not child.is_file() and not override: child = directory / name / "mod.rs"
            pending.append((child, child.parent if child.name == "mod.rs" else child.parent / child.stem))
    return result


def dependencies(manifest: dict) -> set[str]:
    result = set()
    for section in [manifest, *manifest.get("target", {}).values()]:
        for group in ("dependencies", "build-dependencies"):
            for name, value in section.get(group, {}).items():
                result.add(value.get("package", name) if isinstance(value, dict) else name)
    return result


def engine_identities(source: str) -> list[str]:
    # The same evidence module also owns typed startup/script producer hashes.
    # Only ReviewedEngine::sha256's match arms are executable identities.
    text, code = production(source)
    signature = re.search(r"\bpub\s+const\s+fn\s+sha256\s*\(\s*self\s*\)[^{]*\{", code)
    if not signature: return []
    body = text[signature.start():item_end(code, signature.start())]
    return [match[1].lower() for match in HEX.finditer(body)]


def baseline_sources(reference: str) -> tuple[str, dict[str, str]]:
    commit = subprocess.run(["git", "rev-parse", reference], cwd=ROOT, check=True,
        capture_output=True, text=True, encoding="utf-8").stdout.strip()
    payload = subprocess.run(["git", "archive", commit, "--", "simulator/crates"],
        cwd=ROOT, check=True, capture_output=True).stdout
    result = {}
    with tarfile.open(fileobj=io.BytesIO(payload)) as archive:
        for member in archive.getmembers():
            if member.isfile() and member.name.endswith(".rs"):
                result[member.name] = archive.extractfile(member).read().decode("utf-8")
    return commit, result


def nonproduction_modules(sources: dict[str, str]) -> set[str]:
    """Exclude explicitly test/diagnostic-only file modules, including descendants.

    A source shared with a production crate root remains production. This works
    on in-memory Git sources as well as a frozen filesystem snapshot.
    """
    pattern = re.compile(r'(?m)^[ \t]*(?P<attrs>(?:#\[[^\n]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*;')
    children, excluded = {}, set()
    for name, source in sources.items():
        path = Path(name)
        directory = path.parent if path.name in {"lib.rs", "main.rs", "mod.rs"} else path.parent / path.stem
        children[name] = []
        for match in pattern.finditer(rust_mask(source, strings=False)):
            override = re.search(r'#\[path\s*=\s*"([^\"]+)"\]', match["attrs"])
            child = path.parent / override[1] if override else directory / f'{match["name"]}.rs'
            key = child.as_posix()
            if key not in sources and not override:
                key = (directory / match["name"] / "mod.rs").as_posix()
            if key not in sources: continue
            optional = EXCLUDED.search(match["attrs"]) is not None
            children[name].append((key, optional))
            if optional: excluded.add(key)
    def descendants(seeds: set[str], production_only: bool) -> set[str]:
        pending, seen = list(seeds), set()
        while pending:
            name = pending.pop()
            if name in seen: continue
            seen.add(name)
            pending.extend(child for child, optional in children.get(name, []) if not (production_only and optional))
        return seen
    roots = {name for name in sources if re.search(r"/src/(?:lib|main)\.rs$", name)}
    return descendants(excluded, False) - descendants(roots, True)


def audit_exits(sources: dict[str, str], baseline: dict[str, str]) -> list[dict]:
    # Match identical old statements globally so physical module moves do not
    # appear to add all historic unwraps. Edited statements remain candidates.
    old = Counter()
    old_excluded = nonproduction_modules(baseline)
    for name, source in baseline.items():
        if name in old_excluded: continue
        text, code = production(source)
        for line, visible in zip(code.splitlines(), text.splitlines()):
            count = len(UNSAFE_EXIT.findall(line))
            if count: old[visible.strip()] += count
    added = []
    excluded = nonproduction_modules(sources)
    for name, source in sorted(sources.items()):
        if name in excluded: continue
        text, code = production(source)
        for number, (line, visible) in enumerate(zip(code.splitlines(), text.splitlines()), 1):
            for occurrence in UNSAFE_EXIT.finditer(line):
                key = visible.strip()
                if old[key]: old[key] -= 1
                else:
                    offset = sum(len(part) + 1 for part in code.splitlines()[:number - 1]) + occurrence.start()
                    # Include multiline arguments/assignment prefixes. These
                    # lexical statement regions end at a real Rust statement
                    # or block boundary, never a delimiter inside a string.
                    start = max(code.rfind(token, 0, offset) for token in ";{}") + 1
                    ends = [at for token in ";{}" if (at := code.find(token, offset)) >= 0]
                    end = min(ends) + 1 if ends else len(code)
                    statement = text[start:end].strip()
                    added.append({"path": name, "line": number, "source": visible.strip(),
                        "statement": statement,
                        "statement_sha256": hashlib.sha256(statement.encode("utf-8")).hexdigest(),
                        "action": "review-added-or-edited-production-site"})
    return added


def registered_exits(candidates: list[dict], registrations: list[dict]) -> tuple[list[dict], list[dict], list[str]]:
    """A registration covers one reviewed path, exact source line and count.

    Neither wildcards nor a hash without its reviewable source/reason is valid.
    Multiple exits in the same statement consume multiple occurrence slots.
    """
    allowed, reasons, errors = Counter(), {}, []
    for index, row in enumerate(registrations):
        path, digest, statement = row.get("path"), row.get("statement_sha256"), row.get("statement")
        reason, occurrences = row.get("reason"), row.get("occurrences")
        valid = (isinstance(path, str) and path.startswith("simulator/crates/") and path.endswith(".rs")
            and not any(part in path for part in ("*", "..", "\\"))
            and isinstance(statement, str) and bool(statement.strip()) and statement == statement.strip()
            and isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest) is not None
            and digest == hashlib.sha256(statement.encode("utf-8")).hexdigest()
            and isinstance(reason, str) and bool(reason.strip())
            and isinstance(occurrences, int) and not isinstance(occurrences, bool) and occurrences > 0)
        key = (path, digest)
        if not valid or key in allowed:
            errors.append(f"invalid or duplicate unwrap/panic registration {index}")
            continue
        allowed[key], reasons[key] = occurrences, reason
    accepted, unregistered = [], []
    for candidate in candidates:
        key = candidate["path"], candidate["statement_sha256"]
        if allowed[key] > 0:
            allowed[key] -= 1
            accepted.append(candidate | {"reason": reasons[key]})
        else: unregistered.append(candidate)
    return accepted, unregistered, errors


def check(root: Path, baseline: str = "HEAD", *, allow_transitional: bool = False) -> dict:
    root = root.resolve()
    registry = json.loads(REGISTRY.read_text(encoding="utf-8"))
    errors, checks = [], []
    def require(name: str, condition: bool, detail) -> None:
        checks.append({"check": name, "passed": bool(condition), "detail": detail})
        if not condition: errors.append(name)
    player = root / "simulator/crates/player"
    manifest = tomllib.loads((player / "Cargo.toml").read_text(encoding="utf-8"))
    android = tomllib.loads((root / "simulator/crates/android/Cargo.toml").read_text(encoding="utf-8"))
    manifests = {tomllib.loads(path.read_text(encoding="utf-8"))["package"]["name"]:
        tomllib.loads(path.read_text(encoding="utf-8")) for path in (root / "simulator/crates").glob("*/Cargo.toml")}
    def closure(name: str) -> set[str]:
        pending, seen = [name], set()
        while pending:
            current = pending.pop()
            for dependency in dependencies(manifests.get(current, {})):
                if dependency not in seen: seen.add(dependency); pending.append(dependency)
        return seen
    android_deps, core_deps = dependencies(android), closure("cs2-player-core")
    require("android-direct-player-core", "cs2-player-core" in android_deps, sorted(android_deps))
    require("android-no-desktop-dependency", "cs2-desktop" not in closure("cs2-android"), sorted(closure("cs2-android")))
    require("player-no-window-platform-dependency", not ({"cs2-desktop", "winit"} & core_deps), sorted(core_deps))
    main = (player / manifest.get("lib", {}).get("path", "src/lib.rs")).resolve()
    owned = main.is_relative_to((player / "src").resolve())
    require("player-physical-source-ownership", owned or allow_transitional,
        {"source": str(main), "expected_parent": str(player / "src"), "transitional_override": allow_transitional and not owned})
    require("player-entrypoint-exists", main.is_file(), str(main))
    if not main.is_file(): return {"status": "failed", "checks": checks, "errors": errors}
    graph = source_graph(main)
    production_graph = source_graph(main, production_only=True)
    diagnostic_graph = graph - production_graph
    require("player-module-source-ownership", allow_transitional or all(path.is_relative_to((player / "src").resolve()) for path in graph),
        {"module_count": len(graph), "outside_player_src": [str(path) for path in sorted(graph) if not path.is_relative_to((player / "src").resolve())]})
    platform_refs = []
    for path in sorted(graph):
        code = production(path.read_text(encoding="utf-8"))[1]
        for match in re.finditer(r"\b(?:winit|cs2_desktop)\s*::", code):
            platform_refs.append({"path": path.relative_to(root).as_posix(), "line": code[:match.start()].count("\n") + 1})
    require("player-no-window-platform-imports", not platform_refs, platform_refs)
    scene = root / "simulator/crates/renderer/src/scene.rs"
    require("neutral-scene-ir-exists", scene.is_file(), str(scene))
    if scene.is_file():
        scene_code = production(scene.read_text(encoding="utf-8"))[1]
        scene_refs = [{"path": scene.relative_to(root).as_posix(), "line": scene_code[:match.start()].count("\n") + 1}
                      for match in re.finditer(r"\bcs2_(?:player_core|runtime|desktop)\s*::", scene_code)]
        require("neutral-scene-ir-no-player-runtime-imports", not scene_refs, scene_refs)
    gpu_raster = main.parent / "gpu_raster.rs"
    if gpu_raster.is_file():
        gpu_code = production(gpu_raster.read_text(encoding="utf-8"))[1]
        private_scene_refs = [{"path": gpu_raster.relative_to(root).as_posix(),
                               "line": gpu_code[:match.start()].count("\n") + 1}
                              for match in re.finditer(
                                  r"\b(?:super|crate)::(?:canvas_native::VramOverflow|native_tasks::WipeStep)\b",
                                  gpu_code)]
        require("gpu-neutral-scene-contract", not private_scene_refs, private_scene_refs)
    pose_jobs = main.parent / "emote_pose_jobs.rs"
    if pose_jobs.is_file():
        pose_code = production(pose_jobs.read_text(encoding="utf-8"))[1]
        process_quotas = [match[0] for match in re.finditer(
            r"\bstatic\s+(?:INPUT_USED|GEOMETRY_USED|DISPLAY_USED)\b", pose_code)]
        session_owned = "struct PoseQuotas" in pose_code and "quotas: PoseQuotas" in pose_code
        require("emote-pose-quotas-session-owned", not process_quotas and session_owned,
                {"process_static_counters": process_quotas, "pose_scheduler_owns_quotas": session_owned})
    cli_manifest = tomllib.loads((root / "simulator/crates/cli/Cargo.toml").read_text(encoding="utf-8"))
    cli_dependencies = {}
    for section in [cli_manifest, *cli_manifest.get("target", {}).values()]:
        for group in ("dependencies", "build-dependencies"):
            cli_dependencies.update(section.get(group, {}))
    cli_desktop = cli_dependencies.get("cs2-desktop")
    cli_core = cli_dependencies.get("cs2-player-core")
    cli_features = cli_manifest.get("features", {})
    require("cli-desktop-host-optional", isinstance(cli_desktop, dict) and cli_desktop.get("optional") is True,
            cli_desktop)
    require("cli-core-default-features-disabled", isinstance(cli_core, dict)
            and cli_core.get("default-features") is False, cli_core)
    require("cli-default-preserves-desktop-host", "desktop-host" in cli_features.get("default", [])
            and "dep:cs2-desktop" in cli_features.get("desktop-host", []), cli_features)
    services = main.parent / "host_services.rs"
    service_code = production(services.read_text(encoding="utf-8"))[1]
    host = re.search(r"\bstruct\s+LoggingHost\s*<[^>]+>\s*\{(?P<body>[^}]+)\}", service_code)
    fields = re.findall(r"\bpub(?:\([^)]*\))?\s+(\w+)\s*:\s*([^,\n]+)", host["body"]) if host else []
    expected = registry["logging_host_fields"]
    require("logging-host-seven-domain-borrows", dict(fields) == expected,
        {"actual": dict(fields), "expected": expected})
    root_source = main.read_text(encoding="utf-8")
    root_text, root_code = production(root_source)
    require("production-story-semantics-selected", "mod story_semantics;" in root_code and "story_semantics::CstStoryPosition" in root_code,
        "production state must use story_semantics::CstStoryPosition")
    require("story-trace-diagnostics-feature-gate", bool(re.search(r'#\[cfg\(feature\s*=\s*"diagnostics"\)\]\s*mod\s+story_trace\s*;', rust_mask(root_source, strings=False)))
        and not re.search(r"\bmod\s+story_trace\s*;|\bstory_trace\s*::", root_code)
        and "diagnostics" in manifest.get("features", {}) and "diagnostics" not in manifest.get("features", {}).get("default", []),
        "story_trace module/reexports require the optional diagnostics feature")
    trace_refs = []
    for path in sorted(production_graph):
        code = production(path.read_text(encoding="utf-8"))[1]
        if re.search(r"\bstory_trace\s*::", code): trace_refs.append(path.relative_to(root).as_posix())
    require("production-no-story-trace-control-reference", not trace_refs, trace_refs)
    commit, old_sources = baseline_sources(baseline)
    sources = {path.relative_to(root).as_posix(): path.read_text(encoding="utf-8")
        for path in sorted((root / "simulator/crates").glob("*/src/**/*.rs"))}
    old_hashes = {match[1].lower() for source in old_sources.values() for match in HEX.finditer(production(source)[0])}
    central = root / registry["engine_identity_table"]
    require("engine-identity-table-exists", central.is_file(), registry["engine_identity_table"])
    pe_literals = engine_identities(central.read_text(encoding="utf-8")) if central.is_file() else []
    pe_hashes = set(pe_literals)
    require("engine-identity-table-has-unique-typed-digests", bool(pe_hashes) and len(pe_hashes) == len(pe_literals),
        {"unique_executable_identities": len(pe_hashes), "typed_identity_literals": len(pe_literals),
         "scope": "ReviewedEngine::sha256; excludes startup/script/resource evidence"})
    registrations = {(row["sha256"].lower(), path) for row in registry["resource_evidence"] for path in row["paths"]
        if row.get("reason") and row.get("evidence")}
    stray_pe, unregistered = [], []
    for name, source in sources.items():
        if (root / name).resolve() in diagnostic_graph: continue
        text = production(source)[0]
        for match in HEX.finditer(text):
            digest = match[1].lower()
            row = {"path": name, "line": text[:match.start()].count("\n") + 1, "sha256": digest}
            if digest in pe_hashes and name != registry["engine_identity_table"]: stray_pe.append(row)
            if digest not in old_hashes and name not in registry["evidence_tables"] and (digest, name) not in registrations:
                unregistered.append(row)
    require("reviewed-engine-identities-centralized", not stray_pe, stray_pe)
    require("new-resource-digests-registered", not unregistered, unregistered)
    advisory = audit_exits(sources, old_sources)
    reviewed, unsafe_exits, invalid_exit_registrations = registered_exits(advisory, registry.get("unwrap_panic_exemptions", []))
    require("unwrap-panic-registration-schema", not invalid_exit_registrations, invalid_exit_registrations)
    require("new-production-unwrap-panic-registered", not unsafe_exits, unsafe_exits)
    return {"schema": "cs2-architecture-contract/v1", "status": "passed" if not errors else "failed",
        "root": str(root), "baseline_commit": commit, "transitional_source_layout_allowed": allow_transitional,
        "checker_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "registry_sha256": hashlib.sha256(REGISTRY.read_bytes()).hexdigest(),
        "checks": checks, "errors": errors, "reviewed_engine_identity_count": len(pe_hashes),
        "new_unwrap_panic_review_candidates": advisory, "new_unwrap_panic_review_candidate_count": len(advisory),
        "registered_unwrap_panic_exemptions": reviewed,
        "unregistered_unwrap_panic_candidates": unsafe_exits,
        "advisory_policy": "Added/edited production unwrap/expect/panic exits fail unless their exact statement SHA-256, path, bounded occurrence count and invariant rationale are registered. Identical historic statements survive module moves. No blanket ban or rewriting of bail/structured errors; optional test/diagnostic file modules are excluded.",
        "source_sha256": {name: hashlib.sha256(source.encode("utf-8")).hexdigest() for name, source in sources.items()},
        "limitations": ["Static source/dependency boundaries do not prove semantic equivalence, correct execution, lifetime safety, visual correctness or performance.",
            "Rust cfg/module scanning is conservative and does not replace Cargo's target/feature resolution.",
            "Resource identity registration records evidence ownership; hashes alone do not prove engine behavior.",
            "Panic review is a source-line delta, not Rust type/control-flow analysis; edited historical sites may remain candidates."]}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="also supports a frozen source snapshot")
    parser.add_argument("--baseline", default="HEAD", help="Git baseline for new-literal and unwrap/panic review")
    parser.add_argument("--allow-transitional-source-layout", action="store_true",
        help="explicit migration-only inspection; normal checks require physical player/src ownership")
    parser.add_argument("--output", type=Path, help="optional audit JSON; stdout alone creates no files")
    args = parser.parse_args()
    result = check(args.root, args.baseline, allow_transitional=args.allow_transitional_source_layout)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(json.dumps({key: value for key, value in result.items() if key != "source_sha256"}, ensure_ascii=True, indent=2))
    raise SystemExit(0 if result["status"] == "passed" else 1)


if __name__ == "__main__":
    main()
