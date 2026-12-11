"""Generate or verify Android's C host phases and shared structure contract."""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import json
import hashlib

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "simulator/crates/player/src/portable_host.rs"
if not SOURCE.is_file():
    SOURCE = ROOT / "simulator/crates/desktop/src/portable_host.rs"
HEADER = ROOT / "simulator/android/app/src/main/cpp/cs2_host_abi.h"
FFI_SOURCE = ROOT / "simulator/crates/android/src/lib.rs"
FFI_HEADER = HEADER.with_name("cs2_android_ffi.h")
WIRE_RUST = ROOT / "simulator/crates/android/src/wire_schema.rs"
WIRE_SCHEMA = ROOT / "simulator/android/host_wire_schema.json"
WIRE_JAVA = ROOT / "simulator/android/app/src/main/java/org/catsystem2/player/HostWire.java"


def fnv(data: bytes) -> int:
    value = 0xCBF29CE484222325
    for byte in data:
        value = ((value ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return value


def ffi_contract(source: str, wire: bytes) -> str:
    scalar = {"u8": "uint8_t", "u16": "uint16_t", "u32": "uint32_t", "u64": "uint64_t",
              "i32": "int32_t", "i64": "int64_t", "usize": "size_t", "c_char": "char",
              "std::ffi::c_void": "void", "HostFrameTiming": "HostFrameTiming", "()": "void"}

    def c_type(rust: str) -> str:
        rust = rust.strip()
        if rust.startswith("*const "):
            return c_type(rust[7:]) + " const *"
        if rust.startswith("*mut "):
            return c_type(rust[5:]) + " *"
        if rust not in scalar:
            raise ValueError(f"unsupported Android FFI type: {rust}")
        return scalar[rust]

    declarations = list(re.finditer(r'pub (?:unsafe )?extern "C" fn (cs2_android_\w+)\(([^)]*)\)\s*(?:->\s*([^\{]+))?\{', source))
    if not declarations or len({d[1] for d in declarations}) != len(declarations):
        raise ValueError("missing or duplicate Android FFI exports")
    signature = fnv(b"".join(re.sub(r"\s+", "", d[0][:-1]).encode("ascii") + b";" for d in declarations))
    output = ["// Generated from Android Rust exports; do not edit.", "#ifndef CS2_ANDROID_FFI_H",
              "#define CS2_ANDROID_FFI_H", '#include "cs2_host_abi.h"',
              f"#define CS2_ANDROID_EXPORTS_SIGNATURE UINT64_C(0x{signature:016x})",
              f"#define CS2_ANDROID_WIRE_SIGNATURE UINT64_C(0x{fnv(wire):016x})"]
    for declaration in declarations:
        arguments = []
        for field in declaration[2].split(","):
            if field.strip():
                name, ty = field.strip().split(":", 1)
                arguments.append(f"{c_type(ty)} {name}")
        output.append(f"extern {c_type(declaration[3] or '()')} {declaration[1]}({', '.join(arguments) or 'void'});")
    output += ["static inline uint64_t cs2_android_expected_abi(void) {",
               "    uint64_t base = CS2_HOST_ABI_SIGNATURE ^ CS2_ANDROID_EXPORTS_SIGNATURE;",
               "    return ((base << 17) | (base >> 47)) ^ CS2_ANDROID_WIRE_SIGNATURE;", "}", "#endif", ""]
    return "\n".join(output)


def wire_java(schema: dict, signature: int) -> str:
    from android_wire_contract import java_source
    return java_source(schema, signature)


def validate_tree(root: Path, *, write: bool = False) -> None:
    """Validate the frozen build's Rust/C/Java sources before allocating caches."""
    schema_path = root / WIRE_SCHEMA.relative_to(ROOT)
    schema = json.loads(schema_path.read_text(encoding="utf-8"))
    from android_wire_contract import rust_source, validate_schema
    validate_schema(schema)
    bindings = ["simulator/crates/android/src/lib.rs",
                "simulator/crates/player/src/settings_menu_native.rs",
                "simulator/crates/player/src/tweet_host.rs",
                "simulator/android/app/src/main/java/org/catsystem2/player/PlayerEngineActivity.java",
                "simulator/android/app/src/main/java/org/catsystem2/player/AndroidTweetHost.java",
                "simulator/android/app/src/main/kotlin/org/catsystem2/player/PlayerActivity.kt"]
    bindings = [name if (root / name).is_file() else name.replace("crates/player/src/", "crates/desktop/src/")
                for name in bindings]
    sources = {name: hashlib.sha256((root / name).read_bytes()).hexdigest() for name in bindings}
    if write:
        schema["source_bindings"] = sources
        schema_path.write_text(json.dumps(schema, indent=2, ensure_ascii=True) + "\n", encoding="ascii", newline="\n")
    elif schema.get("source_bindings") != sources:
        raise ValueError("Android wire source/schema bindings are stale; run generate_android_host_contract.py --write")
    wire = schema_path.read_bytes()
    host = root / "simulator/crates/player/src/portable_host.rs"
    if not host.is_file():
        host = root / "simulator/crates/desktop/src/portable_host.rs"
    outputs = {
        root / WIRE_RUST.relative_to(ROOT): rust_source(schema),
        root / HEADER.relative_to(ROOT): contract(host.read_text(encoding="utf-8")),
        root / FFI_HEADER.relative_to(ROOT): ffi_contract((root / FFI_SOURCE.relative_to(ROOT)).read_text(encoding="utf-8"), wire),
        root / WIRE_JAVA.relative_to(ROOT): wire_java(schema, fnv(wire)),
    }
    for path, expected in outputs.items():
        if write:
            path.write_text(expected, encoding="ascii", newline="\n")
        elif not path.is_file() or path.read_text(encoding="ascii") != expected:
            raise ValueError(f"Android generated contract is stale: {path.name}")


def shared_structures(source: str) -> list[tuple[str, list[tuple[str, str, str, str]]]]:
    found = re.search(r"host_abi_structs!\s*\{(.*?)^\}", source, re.MULTILINE | re.DOTALL)
    if found is None:
        raise ValueError("Rust host shared structure declaration is missing")
    scalar_types = {
        "u8": "uint8_t", "u16": "uint16_t", "u32": "uint32_t", "u64": "uint64_t",
        "i8": "int8_t", "i16": "int16_t", "i32": "int32_t", "i64": "int64_t",
        "usize": "size_t", "isize": "ptrdiff_t", "f32": "float", "f64": "double",
    }
    structures = []
    body = found[1]
    while body.strip():
        declaration = re.match(r"\s*pub struct ([A-Za-z][A-Za-z0-9]*)\s*\{([^}]+)\}", body)
        if declaration is None or declaration[1] in scalar_types:
            raise ValueError("invalid or repeated Rust host shared structure")
        name = declaration[1]
        fields = []
        for field in declaration[2].split(","):
            if not field.strip():
                continue
            parsed = re.fullmatch(r"\s*pub ([A-Za-z][A-Za-z0-9_]*):\s*(.*?)\s*", field)
            if parsed is None or any(existing[0] == parsed[1] for existing in fields):
                raise ValueError(f"invalid or repeated field in {name}")
            field_name, rust_type = parsed[1], re.sub(r"\s+", "", parsed[2])
            array = re.fullmatch(r"\[([A-Za-z][A-Za-z0-9]*);(HOST_FRAME_TIMING_PHASES|[1-9][0-9]*)\]", rust_type)
            scalar = array[1] if array else rust_type
            if scalar not in scalar_types:
                raise ValueError(f"unsupported host ABI field type: {rust_type}")
            c_type = scalar_types[scalar]
            suffix = ""
            if array:
                count = "CS2_HOST_TIMING_PHASES" if array[2] == "HOST_FRAME_TIMING_PHASES" else array[2]
                suffix = f"[{count}]"
            fields.append((field_name, rust_type, f"{c_type} {field_name}{suffix}", c_type + suffix))
        if not fields:
            raise ValueError(f"empty host shared structure: {name}")
        structures.append((name, fields))
        scalar_types[name] = name
        body = body[declaration.end():]
    if not structures:
        raise ValueError("Rust host shared structures are empty")
    return structures


def contract(source: str) -> str:
    found = re.search(r"host_phases!\s*\{([^}]+)\}", source)
    if found is None:
        raise ValueError("Rust host phase declaration is missing")
    names = [name.strip() for name in found[1].split(",") if name.strip()]
    if not names or len(set(names)) != len(names) or any(
        re.fullmatch(r"[A-Za-z][A-Za-z0-9]*", name) is None for name in names
    ):
        raise ValueError("invalid or repeated Rust host phase")
    signature = 0xCBF29CE484222325
    for name in names:
        for byte in (name + ";").encode("ascii"):
            signature = ((signature ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    output = [
        "// Generated by scripts/build/generate_android_host_contract.py --write.",
        "// Source: portable_host.rs host_phases! and host_abi_structs!.",
        "#ifndef CS2_HOST_ABI_H", "#define CS2_HOST_ABI_H", "#include <stdint.h>", "#include <stddef.h>",
        f"#define CS2_HOST_PHASE_SIGNATURE UINT64_C(0x{signature:016x})", "enum {",
    ]
    for index, name in enumerate(names):
        label = re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "_", name).upper()
        output.append(f"    CS2_HOST_PHASE_{label} = {index},")
    output += [f"    CS2_HOST_TIMING_PHASES = {len(names)}", "};", ""]
    structures = shared_structures(source)
    for name, fields in structures:
        output.append("typedef struct {")
        output.extend(f"    {declaration};" for _, _, declaration, _ in fields)
        output += [f"}} {name};", ""]
    output += [
        "static inline uint64_t cs2_host_abi_text(uint64_t hash, const char *text) {",
        "    for (; *text; text++) hash = (hash ^ (uint8_t)*text) * UINT64_C(0x100000001b3);",
        "    return (hash ^ (uint8_t)';') * UINT64_C(0x100000001b3);", "}", "",
        "static inline uint64_t cs2_host_abi_word(uint64_t hash, size_t value) {",
        "    const uint64_t word = (uint64_t)value;",
        "    for (unsigned byte = 0; byte < 8; byte++)",
        "        hash = (hash ^ ((word >> (byte * 8)) & UINT64_C(255))) * UINT64_C(0x100000001b3);",
        "    return hash;", "}", "",
        "// Hash actual target layouts, including every field; never use host-Python sizes.",
        "static inline uint64_t cs2_host_abi_signature(void) {",
        "    uint64_t hash = CS2_HOST_PHASE_SIGNATURE;",
    ]
    for name, fields in structures:
        output += [
            f'    hash = cs2_host_abi_text(hash, "{name}");',
            f"    hash = cs2_host_abi_word(hash, sizeof({name}));",
            f"    hash = cs2_host_abi_word(hash, _Alignof({name}));",
        ]
        for field_name, rust_type, _, c_type in fields:
            output += [
                f'    hash = cs2_host_abi_text(hash, "{field_name}");',
                f'    hash = cs2_host_abi_text(hash, "{rust_type}");',
                f"    hash = cs2_host_abi_word(hash, offsetof({name}, {field_name}));",
                f"    hash = cs2_host_abi_word(hash, sizeof((({name} *)0)->{field_name}));",
                f"    hash = cs2_host_abi_word(hash, _Alignof({c_type}));",
            ]
    output += ["    return hash;", "}", "#define CS2_HOST_ABI_SIGNATURE (cs2_host_abi_signature())", "#endif", ""]
    return "\n".join(output)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="Update the checked-in C header")
    parser.add_argument("--check", action="store_true", help="Verify the header (default)")
    args = parser.parse_args()
    if args.write and args.check:
        parser.error("choose --write or --check")
    validate_tree(ROOT, write=args.write)
    print(f"Android host ABI contract {'generated' if args.write else 'verified'}")


if __name__ == "__main__":
    main()
