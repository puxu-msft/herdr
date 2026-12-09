#!/usr/bin/env python3
"""Select the fork CI and release matrices from `matrix.json`.

`checks` lists the lint and test jobs. `platforms` lists the release binaries:
`builds` selects all of them and `installs` those whose published installer is
checked on a native runner. An entry with `opt_in` is selected only when a
workflow enables that switch; macOS is opt-in because hosted macOS runners are
often unavailable to this repository.
"""

from __future__ import annotations

import argparse
import json
from collections.abc import Iterable
from pathlib import Path

MATRIX_FILE = Path(__file__).with_name("matrix.json")
KINDS = ("checks", "builds", "installs")


def parse_opt_in(value: str) -> set[str]:
    return {name for name in (part.strip() for part in value.split(",")) if name}


def select(kind: str, opt_in: Iterable[str] = (), path: Path = MATRIX_FILE) -> list[dict]:
    """Return the matrix entries of `kind`, keeping opt-in entries only when their switch is enabled."""
    data = json.loads(path.read_text(encoding="utf-8"))
    enabled = set(opt_in)
    known = {entry["opt_in"] for entries in data.values() for entry in entries if "opt_in" in entry}
    if unknown := enabled - known:
        raise SystemExit(f"unknown opt-in switch {sorted(unknown)}; known switches: {sorted(known)}")
    if kind not in KINDS:
        raise SystemExit(f"unknown matrix {kind!r}; expected one of {KINDS}")
    entries = data["checks"] if kind == "checks" else data["platforms"]
    return [
        entry
        for entry in entries
        if entry.get("opt_in", "") in {"", *enabled} and (kind != "installs" or entry["install"])
    ]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("kind", choices=KINDS)
    parser.add_argument("--opt-in", default="", help="comma-separated switches to enable, such as macos")
    args = parser.parse_args()
    print(json.dumps(select(args.kind, parse_opt_in(args.opt_in)), separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
