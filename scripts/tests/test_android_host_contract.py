"""Check Android ABI generation and execute the generated Java wire decoder.

Uses small disposable fixtures and removes all Java class files on completion.
It does not build the player, invoke Gradle/Cargo, or create a build cache.
"""
from __future__ import annotations

import copy
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
BUILD = ROOT / "scripts/build"
sys.path.insert(0, str(BUILD))
sys.dont_write_bytecode = True
import android_wire_contract as wire
import generate_android_host_contract as contract


def signature(header: str, name: str) -> str:
    match = re.search(rf"#define {name} UINT64_C\(0x([0-9a-f]+)\)", header)
    if match is None:
        raise AssertionError(f"missing generated signature {name}")
    return match[1]


class AndroidHostContractTests(unittest.TestCase):
    def setUp(self) -> None:
        self.schema = json.loads(contract.WIRE_SCHEMA.read_text(encoding="utf-8"))

    def test_every_declared_wire_shape_rejects_mutation(self) -> None:
        wire.validate_schema(self.schema)
        self.assertEqual(self.schema["image_import"], [
            "kind:enum32(8,9)", "request:u64", "display_name:bytes32-if-kind-9",
        ])
        self.assertEqual(self.schema["image_import_result"], [
            "request:u64", "action:enum32(0,1,2,3,4,5)",
            "fd:borrowed-readonly-i32-if-action-1", "display_name:utf8-max1024-if-action-1",
        ])
        checked = set()
        for name, value in self.schema.items():
            if not isinstance(value, list):
                continue
            for index in range(len(value)):
                altered = copy.deepcopy(self.schema)
                altered[name][index] += "-mutated"
                with self.subTest(field=name, index=index), self.assertRaises(ValueError):
                    wire.validate_schema(altered)
            checked.add(name)
        self.assertEqual(len(checked), 17)
        self.assertTrue({"image_import", "image_import_result"} <= checked)
        altered = copy.deepcopy(self.schema)
        altered["unknown_layout"] = ["word:u32"]
        with self.assertRaises(ValueError):
            wire.validate_schema(altered)
        for limit in ("max_payload_bytes", "max_views", "max_message_rows", "max_scene_rows"):
            for value in (True, 0, -1, 0x80000000):
                altered = copy.deepcopy(self.schema)
                altered[limit] = value
                with self.subTest(limit=limit, value=value), self.assertRaises(ValueError):
                    wire.validate_schema(altered)

    def test_ffi_signatures_track_width_order_and_nested_pointer_qualifiers(self) -> None:
        base = 'pub unsafe extern "C" fn cs2_android_test(a:u32,b:i32)->i32 {'
        expected = signature(contract.ffi_contract(base, b"wire"), "CS2_ANDROID_EXPORTS_SIGNATURE")
        spaced = 'pub unsafe extern "C" fn cs2_android_test(a: u32,\n b: i32) -> i32 {'
        self.assertEqual(expected, signature(contract.ffi_contract(spaced, b"wire"), "CS2_ANDROID_EXPORTS_SIGNATURE"))
        for changed in (base.replace("a:u32", "a:i32"), base.replace("a:u32,b:i32", "b:i32,a:u32"),
                        base.replace("->i32", "->u32")):
            self.assertNotEqual(expected, signature(contract.ffi_contract(changed, b"wire"), "CS2_ANDROID_EXPORTS_SIGNATURE"))
        pointers = contract.ffi_contract(
            'pub unsafe extern "C" fn cs2_android_pointers(a:*mut *const u8,b:*const *mut u8)->i32 {', b"wire")
        self.assertIn("uint8_t const * * a", pointers)
        self.assertIn("uint8_t * const * b", pointers)

    def test_frozen_sources_generated_headers_and_codecs_reject_mutation(self) -> None:
        host = "host_phases! { Compose, Input }\nhost_abi_structs! {\n" \
               "pub struct HostFrameTiming { pub frame:u64, pub phase_ns:[u64;HOST_FRAME_TIMING_PHASES], }\n}\n"
        ffi = 'pub extern "C" fn cs2_android_test(value:u32)->i32 { 0 }\n'
        with tempfile.TemporaryDirectory(prefix="cs2-host-contract-") as temporary:
            root = Path(temporary)
            fixtures = {
                contract.SOURCE.relative_to(ROOT): host,
                contract.FFI_SOURCE.relative_to(ROOT): ffi,
                Path("simulator/crates/desktop/src/settings_menu_native.rs"): "settings codec\n",
                Path("simulator/crates/desktop/src/tweet_host.rs"): "tweet codec\n",
                Path("simulator/android/app/src/main/java/org/catsystem2/player/PlayerEngineActivity.java"): "activity codec\n",
                Path("simulator/android/app/src/main/java/org/catsystem2/player/AndroidTweetHost.java"): "tweet decoder\n",
                Path("simulator/android/app/src/main/kotlin/org/catsystem2/player/PlayerActivity.kt"): "signature check\n",
                contract.WIRE_SCHEMA.relative_to(ROOT): json.dumps(self.schema),
            }
            for path, text in fixtures.items():
                destination = root / path
                destination.parent.mkdir(parents=True, exist_ok=True)
                destination.write_text(text, encoding="utf-8")
            for output in (contract.HEADER, contract.FFI_HEADER, contract.WIRE_JAVA, contract.WIRE_RUST):
                (root / output.relative_to(ROOT)).parent.mkdir(parents=True, exist_ok=True)
            contract.validate_tree(root, write=True)
            contract.validate_tree(root)
            for path in (contract.FFI_SOURCE, contract.WIRE_JAVA, contract.FFI_HEADER):
                destination = root / path.relative_to(ROOT)
                original = destination.read_text(encoding="utf-8")
                destination.write_text(original + "\n// stale mutation\n", encoding="utf-8")
                with self.subTest(path=path.name), self.assertRaises(ValueError):
                    contract.validate_tree(root)
                destination.write_text(original, encoding="utf-8")
            contract.validate_tree(root)

    def test_current_c_header_pointer_types_compile_without_artifacts(self) -> None:
        compiler = Path("C:/msys64/mingw64/bin/gcc.exe")
        if not compiler.is_file():
            self.skipTest("host C compiler unavailable")
        source = r'''
typedef int32_t (*BorrowBytes)(uint64_t, const uint8_t **, size_t *);
typedef int32_t (*BorrowWords)(uint64_t, const uint16_t **, size_t *);
typedef int32_t (*TextEntryResult)(uint64_t, uint64_t, int32_t, const uint8_t *, size_t);
typedef int32_t (*ImageImportResult)(uint64_t, uint64_t, int32_t, int32_t, const uint8_t *, size_t);
_Static_assert(_Generic(&cs2_android_message_lists, BorrowBytes:1, default:0), "bytes qualifier mismatch");
_Static_assert(_Generic(&cs2_android_cursor_image, BorrowBytes:1, default:0), "cursor qualifier mismatch");
_Static_assert(_Generic(&cs2_android_take_clipboard_wide, BorrowWords:1, default:0), "words qualifier mismatch");
_Static_assert(_Generic(&cs2_android_text_entry_result, TextEntryResult:1, default:0), "text qualifier mismatch");
_Static_assert(_Generic(&cs2_android_image_import_result, ImageImportResult:1, default:0), "image import ABI mismatch");
'''
        source = contract.HEADER.read_text(encoding="ascii") + "\n" + contract.FFI_HEADER.read_text(
            encoding="ascii").replace('#include "cs2_host_abi.h"', "") + source
        environment = dict(os.environ)
        environment["PATH"] = str(compiler.parent) + os.pathsep + environment.get("PATH", "")
        subprocess.run([str(compiler), "-std=c11", "-Werror", "-fsyntax-only", "-x", "c",
                        "-"], input=source, text=True, check=True,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=environment)

    def test_generated_java_decoder_executes_valid_and_malformed_packets(self) -> None:
        javac, java = shutil.which("javac"), shutil.which("java")
        if not javac or not java:
            self.skipTest("Java 17 compiler/runtime unavailable")
        source = r'''
package org.catsystem2.player;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

public final class HostWireContractTest {
    static int checks;
    static void check(boolean value) { checks++; if (!value) throw new AssertionError("check " + checks); }
    static byte[] words(int... values) {
        ByteBuffer data = ByteBuffer.allocate(values.length * 4).order(ByteOrder.LITTLE_ENDIAN);
        for (int value : values) data.putInt(value); return data.array();
    }
    static byte[] join(byte[]... parts) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        for (byte[] part : parts) out.write(part, 0, part.length); return out.toByteArray();
    }
    static byte[] text(String value) {
        byte[] bytes = value.getBytes(StandardCharsets.UTF_8); return join(words(bytes.length), bytes);
    }
    static byte[] row() { return join(words(-1), text("\u65e5\u672c\u8a9e"), text("A\u0000\u4e2d\ud83d\ude00")); }
    static void reject(byte[] bytes, boolean scenes) {
        try { HostWire.inspectors(bytes, scenes); throw new AssertionError("accepted malformed packet"); }
        catch (IOException expected) { checks++; }
    }
    static byte[] changed(byte[] bytes, int offset, int value) {
        byte[] copy = bytes.clone(); ByteBuffer.wrap(copy).order(ByteOrder.LITTLE_ENDIAN).putInt(offset, value); return copy;
    }
    public static void main(String[] args) throws Exception {
        byte[] message = join(words(1, 0x80000000, 1, 1), row());
        var view = HostWire.inspectors(message, false).get(0);
        check(view.task == 0x80000000 && view.kind == 47 && view.visible);
        check(view.rows.get(0).input == -1 && view.rows.get(0).name.equals("\u65e5\u672c\u8a9e"));
        check(view.rows.get(0).text.equals("A\u0000\u4e2d\ud83d\ude00"));
        byte[] scene = join(words(2, 17, 32, 0, 1), row(), words(23, 33, 1, 0));
        var scenes = HostWire.inspectors(scene, true);
        check(scenes.size() == 2 && !scenes.get(0).visible && scenes.get(1).kind == 33);
        check(HostWire.inspectors(words(0), false).isEmpty());
        for (byte[] sample : new byte[][]{message, scene}) {
            boolean isScene = sample == scene;
            for (int length = 0; length < sample.length; length++) reject(Arrays.copyOf(sample, length), isScene);
            reject(join(sample, new byte[]{0}), isScene);
        }
        for (int invalid : new int[]{-1, 2, 0x80000000}) {
            reject(changed(message, 8, invalid), false);
            reject(changed(scene, 12, invalid), true);
            try { HostWire.bool(ByteBuffer.wrap(words(invalid)).order(ByteOrder.LITTLE_ENDIAN));
                throw new AssertionError("accepted invalid Boolean"); }
            catch (IOException expected) { checks++; }
        }
        for (int invalid : new int[]{-1, 4097, Integer.MAX_VALUE}) reject(words(invalid), false);
        reject(changed(message, 12, 1000001), false);
        reject(changed(scene, 16, 3000001), true);
        reject(changed(scene, 8, 99), true);
        for (byte[] invalid : new byte[][]{{(byte)0xc0,(byte)0xaf}, {(byte)0xed,(byte)0xa0,(byte)0x80},
             {(byte)0xf4,(byte)0x90,(byte)0x80,(byte)0x80}, {(byte)0xe2,(byte)0x82}}) {
            reject(join(words(1, 1, 1, 1, 1, invalid.length), invalid, text("")), false);
        }
        reject(join(words(1, 1, 1, 1, 1, Integer.MAX_VALUE), text("")), false);
        reject(new byte[HostWire.MAX_BYTES + 1], false);
        System.out.println("JAVA_HOST_WIRE_ASSERTIONS=" + checks);
    }
}
'''
        with tempfile.TemporaryDirectory(prefix="cs2-java-wire-") as temporary:
            root = Path(temporary)
            generated = root / "HostWire.java"
            generated.write_text(wire.java_source(self.schema, 0), encoding="ascii")
            harness = root / "HostWireContractTest.java"
            harness.write_text(source, encoding="ascii")
            subprocess.run([javac, "-encoding", "UTF-8", "-d", str(root), str(generated), str(harness)],
                           check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            run = subprocess.run([java, "-Xmx192m", "-cp", str(root), "org.catsystem2.player.HostWireContractTest"],
                                 check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            print(run.stdout.strip())
            self.assertRegex(run.stdout, r"JAVA_HOST_WIRE_ASSERTIONS=\d+")


if __name__ == "__main__":
    unittest.main(verbosity=2)
