#!/usr/bin/env python3
"""Generate SymbolPad's authoritative ``symbols.toml`` catalog.

Combines:
1. The 15 structured commercial-IME curated categories in ``curated_catalog.py``
   (strictly deduplicated per category, grouped via ``group * 10000 + n``).
2. The 9 Unicode Emoji groups from the unpublished corpus ``emoji.toml`` +
   ``emoji-map.txt`` (excluding non-emoji currency/slim-arrow sections and
   standalone skin-tone / hair component swatches).
"""

from __future__ import annotations

import json
import os
import sys
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from curated_catalog import GROUP_STRIDE, build_curated_specs  # noqa: E402

def _emoji_dir() -> Path:
    """Locate the unpublished emoji raw corpus.

    Order: $AURITYPE_CORPUS_SRC/emoji, sibling auritype-corpus/emoji
    (workspace level, HERE.parents[2]), then legacy in-repo data/emoji/.
    """
    candidates: list[Path] = []
    override = os.environ.get("AURITYPE_CORPUS_SRC", "").strip()
    if override:
        candidates.append(Path(override) / "emoji")
    candidates.append(HERE.parents[2] / "auritype-corpus" / "emoji")
    candidates.append(HERE.parents[1] / "data" / "emoji")
    candidates.append(HERE.parents[2] / "data" / "emoji")
    for cand in candidates:
        if (cand / "emoji.toml").is_file():
            return cand
    raise SystemExit(
        "emoji raw corpus not found (looked in: "
        + ", ".join(str(c) for c in candidates)
        + "); set AURITYPE_CORPUS_SRC=<auritype-corpus dir>"
    )


EMOJI_DIR = _emoji_dir()
EMOJI_TOML = EMOJI_DIR / "emoji.toml"
EMOJI_MAP = EMOJI_DIR / "emoji-map.txt"
SYMBOLS_YAML_CANDIDATES = (
    EMOJI_DIR / "symbols.yaml",
    HERE.parents[1] / "symbols.yaml",
)
SYMBOLS_TOML = HERE / "examples" / "symbols.toml"

JOINERS = {0x200D, 0xFE0F, 0xFE0E, 0x20E3}
# Standalone Emoji Component codepoints (skin tones + hair components) are ZWJ
# modifiers, not standalone insertable emojis in a commercial IME panel.
STANDALONE_COMPONENTS = set(range(0x1F3FB, 0x1F400)) | set(range(0x1F9B0, 0x1F9B4))

# Must match EMOJI_GROUPS in bridge/src/auri/panel/symbol_catalog.py.
GROUP_SMILEYS = 1
GROUP_PEOPLE = 2
GROUP_ANIMALS = 3
GROUP_FOOD = 4
GROUP_TRAVEL = 5
GROUP_ACTIVITIES = 6
GROUP_OBJECTS = 7
GROUP_SYMBOLS = 8
GROUP_FLAGS = 9
GROUP_SKIP = 0

HEADER_GROUPS: tuple[tuple[str, int], ...] = (
    ("金钱符号", GROUP_SKIP),
    ("细长箭头", GROUP_SKIP),
    ("Component", GROUP_SKIP),
    ("Smileys", GROUP_SMILEYS),
    ("People", GROUP_PEOPLE),
    ("Animals", GROUP_ANIMALS),
    ("Food", GROUP_FOOD),
    ("Travel", GROUP_TRAVEL),
    ("Activities", GROUP_ACTIVITIES),
    ("arts", GROUP_ACTIVITIES),
    ("Objects", GROUP_OBJECTS),
    ("light", GROUP_OBJECTS),
    ("Symbols", GROUP_SYMBOLS),
    ("Flags", GROUP_FLAGS),
)


def _header_group(title: str) -> int:
    for prefix, group in HEADER_GROUPS:
        if title.startswith(prefix):
            return group
    raise SystemExit(f"emoji-map.txt: unknown section {title!r}")


def load_groups() -> dict[str, int]:
    groups: dict[str, int] = {}
    current: int | None = None
    for line in EMOJI_MAP.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if stripped.startswith("###"):
            current = _header_group(stripped.lstrip("#").strip())
            continue
        if not stripped or stripped.startswith("#") or current is None:
            continue
        groups.setdefault(stripped.split()[0], current)
    return groups


def _usable(surface: str) -> bool:
    if not surface or len(surface.encode("utf-8")) > 256:
        return False
    if "\n" in surface or "\r" in surface or "\0" in surface:
        return False
    # Reject Private Use Area codepoints that render as tofu boxes.
    for ch in surface:
        cp = ord(ch)
        if (0xE000 <= cp <= 0xF8FF) or (0xF0000 <= cp <= 0x10FFFF):
            return False
    return True


def _is_standalone_component(surface: str) -> bool:
    cps = [ord(c) for c in surface if ord(c) != 0xFE0F]
    return len(cps) == 1 and cps[0] in STANDALONE_COMPONENTS


def _is_plain_text_dingbat(surface: str) -> bool:
    """Reject plain non-VS16 ASCII/Latin/Arrow text marks from Emoji tab."""
    if any(ord(c) in (0xFE0F, 0x200D, 0x20E3) for c in surface):
        return False
    if any(ord(c) >= 0x1F000 for c in surface):
        return False
    cps = [ord(c) for c in surface]
    if all(cp < 0x2300 for cp in cps):
        return True
    return False


def collect_emoji() -> list[tuple[int, str]]:
    """Return (group, surface) emoji rows in Unicode group order."""
    catalog = tomllib.loads(EMOJI_TOML.read_text(encoding="utf-8"))
    group_of = load_groups()
    seen: set[str] = set()
    emoji: list[tuple[int, str]] = []

    for row in catalog["emoji"]:
        surface = row["emoji"]
        if (
            surface in seen
            or not _usable(surface)
            or _is_standalone_component(surface)
            or _is_plain_text_dingbat(surface)
        ):
            continue
        group = group_of.get(surface, GROUP_SYMBOLS)
        if group == GROUP_SKIP:
            continue
        seen.add(surface)
        emoji.append((group, surface))

    emoji.sort(key=lambda item: item[0])
    return emoji


def _quote(value: str) -> str:
    return json.dumps(value, ensure_ascii=False)


def _row(lines: list[str], key: str, category: str, surface: str, order: int) -> None:
    lines.append("[[symbol]]")
    lines.append(f"key = {_quote(key)}")
    lines.append(f"category = {_quote(category)}")
    lines.append(f"surface = {_quote(surface)}")
    lines.append(f"sort_order = {order}")
    lines.append("")


def main() -> None:
    specs = build_curated_specs()
    lines = [
        "# SymbolPad authoritative catalog (16 commercial-IME categories).",
        "# Generated by tools/symbol-pack/import_emoji.py from curated_catalog.py",
        "# and the unpublished auritype-corpus emoji/{emoji.toml,emoji-map.txt}. Edit those sources and rerun.",
        "# sort_order = group * 10000 + n (see docs/specs/formats/symbol-catalog.md).",
        "",
    ]

    curated_total = 0
    for cat_slug, cat_title, groups in specs:
        lines.append(f"# === {cat_title} ===")
        lines.append("")
        seen_in_cat: set[str] = set()
        cat_seq = 0
        for gid, gname, surfaces in groups:
            lines.append(f"# --- {gid}: {gname} ---")
            n_in_group = 0
            for surface in surfaces:
                if surface in seen_in_cat:
                    continue
                if not _usable(surface):
                    raise SystemExit(f"unusable surface {surface!r} in {cat_slug}/{gname}")
                seen_in_cat.add(surface)
                cat_seq += 1
                n_in_group += 1
                curated_total += 1
                order = gid * GROUP_STRIDE + n_in_group
                _row(lines, f"{cat_slug}_{cat_seq:03d}", cat_slug, surface, order)

    emoji = collect_emoji()
    lines.append("# === Emoji / 表情 ===")
    lines.append("")
    group_counts: dict[int, int] = {}
    for index, (group, surface) in enumerate(emoji, start=1):
        n_in_group = group_counts.get(group, 0) + 1
        group_counts[group] = n_in_group
        _row(
            lines,
            f"emoji_{index:04d}",
            "emoji",
            surface,
            group * GROUP_STRIDE + n_in_group,
        )

    SYMBOLS_TOML.write_text("\n".join(lines), encoding="utf-8")
    print(
        f"wrote {curated_total} curated (15 categories) + {len(emoji)} emoji "
        f"= {curated_total + len(emoji)} total entries to {SYMBOLS_TOML}"
    )


if __name__ == "__main__":
    main()
