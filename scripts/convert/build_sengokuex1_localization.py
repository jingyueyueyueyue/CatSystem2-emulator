"""Build the Sengoku Koihime EX1 Gemini patch for CatSystem2 Player."""

import argparse
from io import BytesIO
import json
from pathlib import Path
from struct import error as StructError
from struct import iter_unpack, unpack_from
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZipFile
import zlib

from fontTools.ttLib import TTFont

from build_hatsumira_font import FONT_PROFILES, build_font
from build_uif_update_localization import read_plain_update
from restore_kanmi_localization import kif, replace_file


PROFILE = "sengokuex1"
ARCHIVE = "sengokuex1_cn.int"
BASE_UPDATE = "update01.int"
MANIFEST = "cs2-localization.json"
FONT = "SengokuKoihimeEX1SimplifiedChinese.otf"
README = "\u4f7f\u7528\u8bf4\u660e.md"


def scene_characters(scenes: dict[str, bytes]) -> dict[int, set[int]]:
    characters: dict[int, set[int]] = {0x20: set(), 0x21: set()}
    for name, scene in scenes.items():
        if not name.endswith(".cst") or not scene.startswith(b"CatScene"):
            raise ValueError(f"{name}: expected a CatScene file")
        compressed_size, expanded_size = unpack_from("<2I", scene, 8)
        body = zlib.decompress(scene[16:])
        if compressed_size != len(scene) - 16 or expanded_size != len(body):
            raise ValueError(f"{name}: CatScene length mismatch")
        _, _, offsets, strings = unpack_from("<4I", body)
        if not offsets <= strings <= len(body) - 16:
            raise ValueError(f"{name}: invalid CatScene tables")
        for (relative,) in iter_unpack("<I", body[16 + offsets:16 + strings]):
            start = 16 + strings + relative
            end = body.index(b"\0", start + 2)
            if body[start] != 1:
                raise ValueError(f"{name}: invalid CatScene record")
            kind = body[start + 1]
            if kind in characters:
                characters[kind].update(map(ord, body[start + 2:end].decode("cp932")))
    return characters


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="Gemini patch directory")
    parser.add_argument("base_font", type=Path, help="Noto Sans CJK collection or SC OTF")
    parser.add_argument("output", type=Path, help="output directory containing the installation notes")
    parser.add_argument("--font-number", type=int, default=-1, help="SC face index for a TTC")
    parser.add_argument("--license", type=Path, required=True, help="OFL for the source font")
    parser.add_argument("--zip", type=Path, required=True, help="shareable ZIP output path")
    args = parser.parse_args()
    try:
        scenes = read_plain_update(args.source / "update04.int")
        if len(scenes) != 217:
            raise ValueError(f"expected 217 EX1 scenes, got {len(scenes)}")
        characters = scene_characters(scenes)
        stock_update = (args.source / BASE_UPDATE).read_bytes()
        if not stock_update.startswith(b"KIF\0\x06\0\0\0__key__.dat\0"):
            raise ValueError(f"{BASE_UPDATE}: expected the EX1 v1.1 KIF archive")

        with TemporaryDirectory(prefix="cs2-sengokuex1-") as temporary:
            font_path = Path(temporary) / FONT
            build_font(args.source / "uif_config.json", args.base_font, args.font_number, font_path, PROFILE)
            family = FONT_PROFILES[PROFILE][0]
            with TTFont(font_path) as font:
                cmap = font.getBestCmap()
                for kind, used in characters.items():
                    missing = {char for char in used if char >= 32} - cmap.keys()
                    if missing:
                        codes = ", ".join(f"U+{char:04X}" for char in sorted(missing))
                        raise ValueError(f"CatScene text type {kind:#04x} has missing glyphs: {codes}")
            archive = kif(scenes | {FONT: font_path.read_bytes(), "Font-OFL.txt": args.license.read_bytes()})

        manifest = {"patches": [{"archive": ARCHIVE, "scene_encoding": "cp932", "font_family": family}]}
        files = {
            ARCHIVE: archive,
            BASE_UPDATE: stock_update,
            MANIFEST: (json.dumps(manifest, indent=2) + "\n").encode("utf-8"),
        }
        notes = (args.output / README).read_bytes()
        zip_data = BytesIO()
        with ZipFile(zip_data, "w", compression=ZIP_DEFLATED, compresslevel=9) as bundle:
            for name, data in (files | {README: notes}).items():
                bundle.writestr(name, data)
        for name, data in files.items():
            replace_file(args.output / name, data)
        replace_file(args.zip, zip_data.getvalue())
    except (OSError, ValueError, KeyError, StructError, zlib.error) as error:
        parser.exit(1, f"{error}\n")

    print(f"{len(scenes)} scenes, {len(characters[0x20])} dialogue characters, "
          f"{len(characters[0x21])} speaker-name characters")


if __name__ == "__main__":
    main()
