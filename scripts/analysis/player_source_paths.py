"""Resolve live player sources across the explicit desktop-to-core migration.

Historical baseline paths are deliberately not rewritten by these helpers.
Returned paths identify actual files so evidence keeps valid source locations.
"""
from __future__ import annotations

from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def player_source_dir(root: Path = ROOT) -> Path:
    moved = root / "simulator/crates/player/src"
    return moved if (moved / "lib.rs").is_file() else root / "simulator/crates/desktop/src"


def player_entry_source(root: Path = ROOT) -> Path:
    sources = player_source_dir(root)
    temporary = sources / "player_core.rs"
    return temporary if temporary.is_file() else sources / "lib.rs"


def native_dispatch_source(root: Path = ROOT) -> Path:
    sources = player_source_dir(root)
    dispatch = sources / "script_host.rs"
    return dispatch if dispatch.is_file() else player_entry_source(root)


def player_source_prefix(root: Path = ROOT) -> str:
    return player_source_dir(root).relative_to(root).as_posix()
