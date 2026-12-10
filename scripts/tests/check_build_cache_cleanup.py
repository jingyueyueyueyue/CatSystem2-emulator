"""Check disposable build cleanup and CLI routing without compiling or installing."""
from __future__ import annotations

import ast
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "scripts/build"))
import android_workspace as android
import cs2_workspace as windows


class Attempt:
    def __init__(self, output: Path):
        self.output = output
        output.mkdir()
        self.record = {}

    def write(self):
        (self.output / "build.json").write_text(json.dumps(self.record), encoding="utf-8")

    def fail(self, error):
        self.record.update(status="failed", error=str(error))
        self.write()


class BuildCacheChecks(unittest.TestCase):
    def test_success_keeps_archive_and_existing_cache(self):
        with tempfile.TemporaryDirectory(prefix="cs2-cache-check-") as directory:
            root = Path(directory)
            cache = root / "cache"
            existing = cache / "target" / "keep.txt"
            existing.parent.mkdir(parents=True)
            existing.write_bytes(b"existing cache")
            attempt = Attempt(root / "archive")
            with android.cargo_target_directory(cache, attempt, True) as target:
                self.assertTrue(str(target.resolve()).isascii())
                self.assertNotEqual(target, existing.parent)
                built = target / "player.exe"
                built.write_bytes(b"compiled artifact")
                android.archive_file(built, attempt.output / built.name)
            self.assertFalse(target.exists())
            self.assertEqual(existing.read_bytes(), b"existing cache")
            self.assertEqual((attempt.output / "player.exe").read_bytes(), b"compiled artifact")
            self.assertEqual(attempt.record["build_cache"]["cleanup_status"], "removed")
            self.assertGreater(attempt.record["build_cache"]["removed_target_logical_bytes"], 0)

    def test_failure_removes_only_this_attempt(self):
        with tempfile.TemporaryDirectory(prefix="cs2-cache-check-") as directory:
            root = Path(directory)
            cache = root / "cache"
            cache.mkdir()
            attempt = Attempt(root / "archive")
            with self.assertRaisesRegex(RuntimeError, "synthetic compile failure"):
                with android.cargo_target_directory(cache, attempt, True) as target:
                    (target / "partial.rlib").write_bytes(b"partial")
                    raise RuntimeError("synthetic compile failure")
            self.assertFalse(target.exists())
            self.assertEqual(attempt.record["build_cache"]["cleanup_status"], "removed")

    def test_cleanup_refuses_wrong_parent_or_marker(self):
        with tempfile.TemporaryDirectory(prefix="cs2-cache-check-") as directory:
            root = Path(directory)
            cache = root / "cache"
            cache.mkdir()
            owned = cache / "owned"
            owned.mkdir()
            marker = {"owner": "this attempt"}
            (owned / "marker.json").write_text(json.dumps(marker), encoding="utf-8")
            with self.assertRaises(RuntimeError):
                android.discard_build_directory(owned, root, "marker.json", marker)
            with self.assertRaises(RuntimeError):
                android.discard_build_directory(owned, cache, "marker.json", {"owner": "other"})
            self.assertTrue(owned.exists())

    def test_android_wrapper_cleans_staging_on_success_and_failure(self):
        for fail in [False, True]:
            with self.subTest(fail=fail), tempfile.TemporaryDirectory(prefix="cs2-cache-check-") as directory:
                root = Path(directory)
                cache = root / "cache"
                cache.mkdir()
                attempt = Attempt(root / "archive")

                def build_apk(sdk, output, current_attempt, **options):
                    self.assertTrue(options["no_build_cache"])
                    (options["target"] / "partial.rlib").write_bytes(b"intermediate")
                    staging = cache / "attempts" / output.name
                    staging.mkdir(parents=True)
                    android.staging_marker(staging, output, True)
                    (staging / "gradle.tmp").write_bytes(b"gradle intermediate")
                    if fail:
                        raise RuntimeError("synthetic Android failure")
                    archived = output / "player.apk"
                    archived.write_bytes(b"APK")
                    return archived

                with patch.object(android, "build_cache_directory", return_value=cache), \
                     patch.object(android, "new_build_directory", return_value=attempt.output), \
                     patch.object(android, "BuildAttempt", return_value=attempt), \
                     patch.object(android, "build_apk", side_effect=build_apk):
                    if fail:
                        with self.assertRaisesRegex(RuntimeError, "synthetic Android failure"):
                            android.build(root / "sdk", True, no_build_cache=True)
                    else:
                        self.assertEqual(android.build(root / "sdk", True, no_build_cache=True).read_bytes(), b"APK")
                self.assertFalse((cache / "attempts" / attempt.output.name).exists())
                self.assertFalse(list(cache.glob("cargo-once-*")))
                self.assertEqual(attempt.record["build_cache"]["staging_cleanup_status"], "removed")

    def test_both_cli_build_routes_forward_flag(self):
        with patch.object(sys, "argv", ["cs2_workspace.py", "build", "--integration", "--no-build-cache"]), \
             patch.object(windows, "toolchain", return_value=({}, {})), \
             patch.object(windows, "build") as build:
            windows.main()
            self.assertIs(build.call_args.kwargs["no_build_cache"], True)
        with tempfile.TemporaryDirectory(prefix="cs2-cache-check-") as directory:
            root = Path(directory)
            with patch.object(sys, "argv", ["android_workspace.py", "build", "--integration",
                                            "--profile", "release", "--no-build-cache"]), \
                 patch.object(android, "ROOT", root), \
                 patch.object(android, "build", return_value=root / "player.apk") as build, \
                 contextlib.redirect_stdout(io.StringIO()):
                android.main()
                self.assertIs(build.call_args.kwargs["no_build_cache"], True)
                self.assertEqual(build.call_args.kwargs["profile"], "release")

    def test_flag_requires_build_and_sources_parse_without_bytecode(self):
        for module, phase in [(windows, "snapshot"), (android, "install")]:
            with patch.object(sys, "argv", [str(module.__file__), phase, "--no-build-cache"]), \
                 contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as result:
                module.main()
            self.assertEqual(result.exception.code, 2)
            ast.parse(Path(module.__file__).read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
