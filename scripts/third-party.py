#!/usr/bin/env python3
"""Prints the licences of everything that is compiled into Lowline.

Reads `cargo metadata` from stdin. Fails if a licence is not known to be permissive or a crate comes
without its text, so that a new dependency cannot slip into a release unnoticed.
"""

import json
import pathlib
import re
import sys

PERMISSIVE = {
    "0BSD", "Apache-2.0", "BSD-1-Clause", "BSD-2-Clause", "BSD-3-Clause", "ISC", "MIT", "MPL-2.0",
    "Unicode-3.0", "Unlicense", "Zlib",
}
NAMES = ("licen", "unlicen", "copying", "notice")
# The packages of this project contain no licence text; it is in their repository.
OBJC2 = pathlib.Path(__file__).parent / "licenses" / "objc2-MIT.txt"
OBJC2_REPOSITORY = "https://github.com/madsmtm/objc2"


def texts(package):
    folder = pathlib.Path(package["manifest_path"]).parent
    files = sorted(f for f in folder.iterdir() if f.is_file() and f.name.lower().startswith(NAMES))
    if not files and package["repository"] == OBJC2_REPOSITORY:
        files = [OBJC2]
    return [f.read_text(encoding="utf-8", errors="replace").strip() for f in files]


def main():
    packages = json.load(sys.stdin)["packages"]
    problems = []
    print("Lowline contains the following software. Each part keeps its own licence.")
    for package in sorted(packages, key=lambda p: p["name"]):
        if package["source"] is None:
            continue  # Lowline itself
        name = f'{package["name"]} {package["version"]}'
        expression = package["license"] or ""
        licences = set(re.findall(r"[\w.+-]+", expression)) - {"OR", "AND", "WITH"}
        if not licences or not licences <= PERMISSIVE:
            problems.append(f"{name}: licence \"{expression}\" is not known to be permissive")
        found = texts(package)
        if not found:
            problems.append(f"{name}: no licence text")
        print(f'\n{"=" * 80}\n{name} ({expression})\n{package["repository"] or ""}\n')
        print("\n\n".join(found))
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


sys.exit(main())
