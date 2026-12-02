"""Package CatSystem2 UPDATE archives and a UIF glyph font as a player patch."""

import argparse
from collections import Counter
from hashlib import sha256
from io import BytesIO
import json
from pathlib import Path
import re
from struct import Struct

from fontTools.ttLib import TTFont

from build_hatsumira_font import read_mapping
from restore_kanmi_localization import kif, replace_file


UPDATE_NAME = re.compile(r"update([0-9]{2})\.int", re.IGNORECASE)
ENTRY = Struct("<64sII")


def read_plain_update(path: Path) -> dict[str, bytes]:
    data = path.read_bytes()
    count = int.from_bytes(data[4:8], "little")
    end = 8 + count * ENTRY.size
    if len(data) < 8 or data[:4] != b"KIF\0" or end > len(data):
        raise ValueError(f"{path.name}: invalid KIF directory")
    files = {}
    for raw, offset, length in ENTRY.iter_unpack(data[8:end]):
        name, separator, _ = raw.partition(b"\0")
        name = name.decode("ascii").lower()
        if (not separator or not re.fullmatch(r"[\w.-]+", name, re.ASCII)
                or name in (".", "..", "__key__.dat") or name in files
                or offset < end or offset + length > len(data)):
            raise ValueError(f"{path.name}: invalid or unsupported entry {name!r}")
        files[name] = data[offset:offset + length]
    return files


def mapped_font(path: Path, config: Path) -> tuple[bytes, str, int]:
    mapping = read_mapping(config)
    with TTFont(path, recalcTimestamp=False) as font:
        name = font["name"].getBestFamilyName()
        if not name or len(name.encode("utf-16le")) > 126:
            raise ValueError(f"{path.name}: invalid font family")
        cmap = font.getBestCmap()
        missing = set(mapping.values()) - cmap.keys()
        if missing:
            raise ValueError(f"{path.name}: missing {len(missing)} target glyphs")
        glyphs = {source: cmap[target] for source, target in mapping.items()}
        for table in font["cmap"].tables:
            if table.isUnicode() and table.format in (4, 12):
                table.cmap.update(glyphs)
        if any(font.getBestCmap().get(source) != glyph for source, glyph in glyphs.items()):
            raise ValueError(f"{path.name}: unsupported Unicode cmap format")
        if "DSIG" in font:
            del font["DSIG"]
        output = BytesIO()
        font.save(output)
        return output.getvalue(), name, len(mapping)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="directory with UPDATE*.int and uif_config.json")
    parser.add_argument("font", help="UIF replacement font filename in the source directory")
    parser.add_argument("output", type=Path)
    parser.add_argument("--archive", default="translation.int", help="player patch archive filename")
    args = parser.parse_args()
    try:
        if not re.fullmatch(r"[\w.-]+\.int", args.archive, re.ASCII | re.IGNORECASE) \
                or UPDATE_NAME.fullmatch(args.archive):
            raise ValueError("choose a local, non-numbered patch archive filename")
        if not re.fullmatch(r"[\w.-]+\.ttf", args.font, re.ASCII | re.IGNORECASE):
            raise ValueError("choose a local TrueType font filename")
        updates = sorted(
            (int(match[1]), path) for path in args.source.iterdir()
            if path.is_file() and (match := UPDATE_NAME.fullmatch(path.name))
        )
        if not updates or len({number for number, _ in updates}) != len(updates):
            raise ValueError("expected one or more uniquely numbered UPDATE archives")
        files = {}
        for _, path in updates:
            files.update(read_plain_update(path))
        font, family, glyphs = mapped_font(args.source / args.font, args.source / "uif_config.json")
        font_name = args.font.lower()
        if font_name in files:
            raise ValueError(f"{args.font}: duplicates an UPDATE archive entry")
        files[font_name] = font
        archive = kif(files)
        manifest = {
            "patches": [{"archive": args.archive, "scene_encoding": "cp932", "font_family": family}],
        }
        args.output.mkdir(parents=True, exist_ok=True)
        replace_file(args.output / args.archive, archive)
        replace_file(args.output / "cs2-localization.json", (json.dumps(manifest, indent=2) + "\n").encode())
    except (OSError, ValueError, KeyError) as error:
        parser.exit(1, f"{error}\n")

    types = Counter(Path(name).suffix for name in files)
    print(", ".join(f"{count} {suffix}" for suffix, count in sorted(types.items())))
    print(f"{glyphs} glyph mappings, {args.archive} SHA-256 {sha256(archive).hexdigest()}")


if __name__ == "__main__":
    main()
