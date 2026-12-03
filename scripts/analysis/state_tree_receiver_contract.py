"""Read-only RTTI and state-tree receiver evidence; never runs a game binary."""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import struct

from recovery_A_20261116 import Image, ROOT, classify_tables, registrations, instruction_row


def primary_vtables(image: Image, type_name: bytes) -> list[dict]:
    data = [section for section in image.sections if not section["executable"]]
    descriptors = []
    for section in data:
        at = section["data"].find(type_name)
        if at >= 8:
            descriptors.append(image.base + section["rva"] + at - 8)
    result = []
    for descriptor in descriptors:
        for section in data:
            for at in range(12, len(section["data"]) - 4, 4):
                if section["data"][at:at + 4] != struct.pack("<I", descriptor):
                    continue
                if section["data"][at - 12:at] != bytes(12):
                    continue
                locator = image.base + section["rva"] + at - 12
                for candidate in data:
                    for field in range(0, len(candidate["data"]) - 4, 4):
                        if candidate["data"][field:field + 4] != struct.pack("<I", locator):
                            continue
                        start = candidate["rva"] + field + 4
                        methods = [image.u32(start + index * 4) for index in range(8)]
                        methods = [value - image.base if value else None for value in methods]
                        result.append({"vtable_rva": start, "methods": methods})
    return result


def linear(image: Image, rva: int, count: int = 180) -> list[dict]:
    result = []
    for instruction in image.md.disasm(image.get(rva, count * 15), image.base + rva, count=count):
        result.append(instruction_row(instruction, image.base))
        if instruction.mnemonic.startswith("ret"):
            break
    return result


def slider_contract(image: Image, views: list[dict]) -> dict:
    """Follow actual task factory42 and the CtrlSlider default output path."""
    slider = next(view for view in views if view["type"] == ".?AVkcTaskCtrlSlider@@")
    top = next(view for view in views if view["type"] == ".?AVkcTaskTop@@")
    route_rva = top["methods"][5]
    route = image.get(route_rva, 96)
    factory_call = next(ins for ins in image.md.disasm(route, image.base + route_rva)
                        if ins.mnemonic == "call" and ins.bytes[0] == 0xE8)
    factory_rva = factory_call.operands[0].imm - image.base
    factory = image.get(factory_rva, 256)
    switches = [at for at in range(len(factory) - 16)
                if factory[at] == 0x83 and factory[at + 1] in (0xFD, 0xF8)
                and 43 <= factory[at + 2] <= 127 and factory[at + 3:at + 5] == b"\x0f\x87"
                and factory[at + 9:at + 12] in (b"\xff\x24\xad", b"\xff\x24\x85")]
    assert len(switches) == 1, switches
    table_rva = struct.unpack_from("<I", factory, switches[0] + 12)[0] - image.base
    leaf_rva = image.u32(table_rva + 42 * 4) - image.base
    leaf = image.get(leaf_rva, 128)
    constructors = []
    vtable_va = image.base + slider["vtable_rva"]
    for at in range(len(leaf) - 9):
        if leaf[at] != 0xE8 or leaf[at + 5:at + 7] != b"\x8b\xf0" or leaf[at + 7] not in (0xE9, 0xEB):
            continue
        constructor_rva = leaf_rva + at + 5 + struct.unpack_from("<i", leaf, at + 1)[0]
        constructor = image.get(constructor_rva, 512)
        if any(constructor[offset] == 0xC7 and constructor[offset + 1] in (0, 3, 6, 7)
               and struct.unpack_from("<I", constructor, offset + 2)[0] == vtable_va
               for offset in range(len(constructor) - 6)):
            constructors.append(constructor_rva)
    assert len(constructors) == 1, constructors
    receiver_rva = slider["methods"][7]
    receiver = image.get(receiver_rva, 32)
    bias = int(receiver[0] == 0x51)
    prefix = b"\x8b\x44\x24\x08\x53\x8b\xd9\x56\x57\x3d" if not bias else b"\x51\x8b\x44\x24\x0c\x53\x8b\xd9\x56\x57\x3d"
    assert receiver.startswith(prefix) and receiver[14 + bias:16 + bias] == b"\x0f\x8f"
    upper_rva = receiver_rva + 20 + bias + struct.unpack_from("<i", receiver, 16 + bias)[0]
    upper = image.get(upper_rva, 24)
    assert upper[0] == 5 and upper[5:10] == b"\x83\xf8\x07\x0f\x87" and upper[14:17] == b"\xff\x24\x85"
    first = -struct.unpack_from("<i", upper, 1)[0]
    assert first == struct.unpack_from("<I", receiver, 10 + bias)[0] + 1
    default_rva = upper_rva + 14 + struct.unpack_from("<i", upper, 10)[0]
    expected = b"\x5f\x5e\xb8\x01\0\0\0\x5b" + (b"\x59" if bias else b"") + b"\xc2\x18\0"
    assert image.get(default_rva, len(expected)) == expected
    return {"factory_rva": factory_rva, "kind": 42, "factory_leaf_rva": leaf_rva,
            "constructor_rva": constructors[0], "class": "kcTaskCtrlSlider",
            "vtable_rva": slider["vtable_rva"], "receiver_rva": receiver_rva,
            "upper_command_range": [first, first + 7], "default_rva": default_rva,
            "default_bytes": expected.hex(), "default_return": 1,
            "output_written": False, "tree_pointer_produced": False,
            "model_class_present": any("kcTask3DView" in view["type"] for view in views),
            "compatibility_contract": "Tolerant returns explicit failure=0; Strict rejects; neither writes CSS nor creates an empty tree"}


def analyze(path: Path) -> dict:
    image = Image(path, hashlib.sha256(path.read_bytes()).hexdigest())
    _, registered = registrations(image)
    tables = [table for table in classify_tables(image, registered) if table["table_hint"] == "ordinary"]
    wrappers = []
    for table in tables:
        for index in [66, 543, 576, 688, 689]:
            if index < len(table["slots"]):
                rva = table["slots"][index]["entry_rva"]
                wrappers.append({"slot": index, "entry_rva": rva, "instructions": linear(image, rva)})
    views = []
    for type_name in sorted(set(re.findall(rb"\.\?AVkcTask[^\0]{1,80}\0", image.data))):
        if b"JavaScriptObj" in type_name or b"ParticlePlugin" in type_name:
            continue
        for view in primary_vtables(image, type_name):
            view["type"] = type_name[:-1].decode("ascii")
            views.append(view)
    for view in views:
        view["receivers"] = [
            {"vtable_slot": index, "rva": rva, "instructions": linear(image, rva, 240)}
            for index in [6, 7] if (rva := view["methods"][index]) is not None and image.code(rva)
        ]
    return {"path": path.relative_to(ROOT).as_posix(), "sha256": image.digest,
            "image_base": image.base, "original_code_executed": False,
            "wrappers": wrappers, "views": views, "kind42_contract": slider_contract(image, views)}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, action="append")
    parser.add_argument("--existing-report", type=Path,
                        help="Reuse RTTI inventory and revalidate the bounded factory/receiver chain")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.existing_report:
        rows = json.loads(args.existing_report.read_text(encoding="utf-8"))["binaries"]
        for row in rows:
            image = Image(ROOT / row["path"], row["sha256"])
            row["kind42_contract"] = slider_contract(image, row["views"])
    else:
        if not args.binary:
            parser.error("--binary or --existing-report is required")
        rows = [analyze(path.resolve()) for path in args.binary]
    args.output.write_text(json.dumps({"schema": 1, "binaries": rows}, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"output": str(args.output), "binaries": len(rows),
                      "views": [len(row["views"]) for row in rows]}))


if __name__ == "__main__":
    main()
