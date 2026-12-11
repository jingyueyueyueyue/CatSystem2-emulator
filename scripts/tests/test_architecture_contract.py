"""Exercise architecture gate regressions with disposable source-only fixtures."""
from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
import check_architecture_contract as contract


class ArchitectureContractTests(unittest.TestCase):
    def fixture(self, root: Path) -> None:
        files = {
            "player/Cargo.toml": '[package]\nname="cs2-player-core"\n[features]\ndefault=[]\ndiagnostics=[]\n[dependencies]\ncs2-runtime={path="../runtime"}\n',
            "android/Cargo.toml": '[package]\nname="cs2-android"\n[dependencies]\ncs2-player-core={path="../player"}\n',
            "cli/Cargo.toml": (
                '[package]\nname="cs2-cli"\n[features]\ndefault=["desktop-host"]\n'
                'desktop-host=["dep:cs2-desktop"]\n[dependencies]\n'
                'cs2-desktop={path="../desktop",optional=true}\n'
                'cs2-player-core={path="../player",default-features=false}\n'
            ),
            "runtime/Cargo.toml": '[package]\nname="cs2-runtime"\n',
            "renderer/src/scene.rs": "pub enum SceneCommand {}\n",
            "player/src/lib.rs": 'mod host_services;\nmod story_semantics;\n#[cfg(feature = "diagnostics")]\nmod story_trace;\nstruct Position { story: story_semantics::CstStoryPosition }\n',
            "player/src/story_semantics.rs": 'pub struct CstStoryPosition;\n',
            "player/src/story_trace.rs": '// optional probes\n',
            "runtime/src/engine_identity_quirks.rs": 'pub const fn sha256(self) -> &\'static str { match self { Self::A => "' + "a" * 64 + '", } }\n',
        }
        registry = json.loads(contract.REGISTRY.read_text(encoding="utf-8"))
        fields = "\n".join(f"    pub(super) {name}: {kind}," for name, kind in registry["logging_host_fields"].items())
        files["player/src/host_services.rs"] = "pub(super) struct LoggingHost<'a> {\n" + fields + "\n}\n"
        for name, content in files.items():
            path = root / "simulator/crates" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")

    def report(self, root: Path) -> dict:
        with patch.object(contract, "baseline_sources", return_value=("fixture-baseline", {})):
            return contract.check(root)

    def test_strict_owned_fixture_passes_without_compilation(self):
        with tempfile.TemporaryDirectory(prefix="cs2-architecture-check-") as temporary:
            root = Path(temporary)
            self.fixture(root)
            self.assertEqual(self.report(root)["status"], "passed")

    def test_dependency_alias_cannot_hide_window_platform(self):
        with tempfile.TemporaryDirectory(prefix="cs2-architecture-check-") as temporary:
            root = Path(temporary)
            self.fixture(root)
            path = root / "simulator/crates/player/Cargo.toml"
            path.write_text(path.read_text() + 'windowing={package="winit",version="0.30"}\n', encoding="utf-8")
            self.assertIn("player-no-window-platform-dependency", self.report(root)["errors"])

    def test_logging_host_cannot_regain_player_wide_borrow(self):
        with tempfile.TemporaryDirectory(prefix="cs2-architecture-check-") as temporary:
            root = Path(temporary)
            self.fixture(root)
            path = root / "simulator/crates/player/src/host_services.rs"
            path.write_text(path.read_text().replace("\n}", "\n    pub(super) player: &'a mut HeadlessPlayer,\n}"), encoding="utf-8")
            self.assertIn("logging-host-seven-domain-borrows", self.report(root)["errors"])

    def test_optional_probe_cannot_become_production_module(self):
        with tempfile.TemporaryDirectory(prefix="cs2-architecture-check-") as temporary:
            root = Path(temporary)
            self.fixture(root)
            path = root / "simulator/crates/player/src/lib.rs"
            path.write_text(path.read_text().replace('#[cfg(feature = "diagnostics")]\n', ""), encoding="utf-8")
            self.assertIn("story-trace-diagnostics-feature-gate", self.report(root)["errors"])

    def test_new_resource_digest_requires_evidence_registration(self):
        with tempfile.TemporaryDirectory(prefix="cs2-architecture-check-") as temporary:
            root = Path(temporary)
            self.fixture(root)
            path = root / "simulator/crates/player/src/story_semantics.rs"
            path.write_text(path.read_text() + 'const RESOURCE: &str = "' + "b" * 64 + '";\n', encoding="utf-8")
            self.assertIn("new-resource-digests-registered", self.report(root)["errors"])

    def test_registered_pe_cannot_reappear_as_business_literal(self):
        with tempfile.TemporaryDirectory(prefix="cs2-architecture-check-") as temporary:
            root = Path(temporary)
            self.fixture(root)
            path = root / "simulator/crates/player/src/story_semantics.rs"
            path.write_text(path.read_text() + 'const PE: &str = "' + "a" * 64 + '";\n', encoding="utf-8")
            self.assertIn("reviewed-engine-identities-centralized", self.report(root)["errors"])

    def test_masks_nested_comments_raw_strings_tests_and_diagnostics(self):
        source = ('/* outer /* nested */ .unwrap() */\n'
            'fn live() { let s = r###"/* .unwrap() */ #[cfg(test)]"###; }\n'
            '#[cfg(test)]\nmod tests { fn t() { panic!("test"); } }\n'
            '#[cfg(feature = "diagnostics")]\nmod probes { fn t() { panic!("probe"); } }\n'
            'fn later() { result.unwrap(); }\n')
        _, code = contract.production(source)
        self.assertEqual(len(code), len(source))
        self.assertEqual(code.count("\n"), source.count("\n"))
        self.assertEqual(len(contract.UNSAFE_EXIT.findall(code)), 1)
        self.assertIn("fn later", code)

    def test_engine_identity_set_excludes_startup_resource_hashes(self):
        source = 'pub const fn sha256(self) -> &\'static str { match self { Self::A => "' + "a" * 64 + '", } }\n'
        source += 'pub const STARTUP: &str = "' + "b" * 64 + '";\n'
        self.assertEqual(contract.engine_identities(source), ["a" * 64])

    def test_panic_review_preserves_moved_old_sites_and_reports_only_new_candidates(self):
        historic = {"old.rs": 'fn x() { thing.unwrap(); }\n'}
        self.assertFalse(contract.audit_exits({"moved.rs": historic["old.rs"]}, historic))
        review = contract.audit_exits({"new.rs": 'fn x() { added.unwrap(); }\n#[test]\nfn t() { panic!("test"); }'}, historic)
        self.assertEqual(len(review), 1)
        self.assertEqual(review[0]["action"], "review-added-or-edited-production-site")

    def test_test_and_diagnostic_file_modules_are_excluded_but_shared_sources_are_live(self):
        sources = {
            "simulator/crates/player/src/lib.rs": '#[cfg(test)]\n#[path = "fixtures.rs"]\nmod fixtures;\n#[cfg(feature = "diagnostics")]\nmod probe;\n',
            "simulator/crates/player/src/fixtures.rs": 'mod child;\nfn x() { thing.unwrap(); }\n',
            "simulator/crates/player/src/fixtures/child.rs": 'fn x() { panic!("test only"); }\n',
            "simulator/crates/player/src/probe.rs": 'fn x() { thing.expect("probe"); }\n',
        }
        self.assertFalse(contract.audit_exits(sources, {}))
        sources["simulator/crates/player/src/lib.rs"] += 'mod probe;\n'
        self.assertEqual(len(contract.audit_exits(sources, {})), 1)

    def test_new_exit_is_blocked_without_exact_registration(self):
        with tempfile.TemporaryDirectory(prefix="cs2-architecture-check-") as temporary:
            root = Path(temporary)
            self.fixture(root)
            path = root / "simulator/crates/player/src/story_semantics.rs"
            path.write_text(path.read_text() + 'fn live() { thing.unwrap(); }\n', encoding="utf-8")
            self.assertIn("new-production-unwrap-panic-registered", self.report(root)["errors"])

    def test_exit_registration_is_bound_to_source_path_hash_reason_and_occurrences(self):
        path = "simulator/crates/player/src/example.rs"
        source = 'fn live() { thing.expect("validated state"); }'
        candidates = contract.audit_exits({path: source}, {})
        registration = {"path": path, "statement_sha256": candidates[0]["statement_sha256"],
            "statement": candidates[0]["statement"], "reason": "presence validated immediately above", "occurrences": 1}
        accepted, remaining, errors = contract.registered_exits(candidates, [registration])
        self.assertEqual((len(accepted), remaining, errors), (1, [], []))
        edited = contract.audit_exits({path: source.replace("validated state", "different state")}, {})
        self.assertEqual(len(contract.registered_exits(edited, [registration])[1]), 1)
        self.assertEqual(len(contract.registered_exits(candidates * 2, [registration])[1]), 1)
        self.assertTrue(contract.registered_exits(candidates, [registration | {"reason": ""}])[2])
        moved = [candidates[0] | {"path": path.replace("example", "other")}]
        self.assertEqual(len(contract.registered_exits(moved, [registration])[1]), 1)

    def test_registration_hash_covers_multiline_statement_arguments(self):
        path = "simulator/crates/player/src/example.rs"
        source = 'fn live() {\n let item = map.get(\n   &validated_key\n ).unwrap();\n}\n'
        original = contract.audit_exits({path: source}, {})[0]
        edited = contract.audit_exits({path: source.replace("validated_key", "other_key")}, {})[0]
        self.assertIn("validated_key", original["statement"])
        self.assertNotEqual(original["statement_sha256"], edited["statement_sha256"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
