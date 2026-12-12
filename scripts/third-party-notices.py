#!/usr/bin/env python3
"""Writes the licence notices of the crates a program is built from.

Usage: scripts/third-party-notices.py OUT MANIFEST TARGET [NAME LICENCE FILE]...

For the program that MANIFEST (a Cargo.toml) builds for TARGET (such as
x86_64-pc-windows-msvc): every crate from crates.io that it is built from,
with its licence expression, and the licence, copyright and notice files
its package holds, each text written once. Crates used only by build
scripts and tests are left out, as nothing of them is in the program.
Each NAME LICENCE FILE adds a part that is not a crate, such as a font:
its name, its licence and the file that holds the licence's text.

Writes OUT as UTF-8 text. Exits 1 if a crate has no licence expression.
"""

import hashlib
import json
import os
import re
import subprocess
import sys

# Files at a package's top level (or in a LICENSES folder) that hold its
# licence, copyright or notices.
NOTICE_FILE = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense|authors)([-._].*)?$", re.I)


def notice_files(package_dir):
    found = []
    for folder in [package_dir, os.path.join(package_dir, "LICENSES"), os.path.join(package_dir, "licenses")]:
        if not os.path.isdir(folder):
            continue
        for name in sorted(os.listdir(folder)):
            path = os.path.join(folder, name)
            if os.path.isfile(path) and (NOTICE_FILE.match(name) or folder != package_dir):
                found.append(path)
    return found


def main():
    args = sys.argv[1:]
    if len(args) < 3 or (len(args) - 3) % 3 != 0:
        sys.exit(__doc__.strip().splitlines()[2])
    out_path, manifest, target = args[0], args[1], args[2]
    extras = [args[i : i + 3] for i in range(3, len(args), 3)]
    out = subprocess.run(
        [
            "cargo", "metadata", "--format-version", "1", "--locked",
            "--filter-platform", target, "--manifest-path", manifest,
        ],
        check=True,
        stdout=subprocess.PIPE,
    ).stdout
    meta = json.loads(out)
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}

    # What the program links: normal dependencies, from the workspace's own
    # packages down.
    seen = set()
    todo = list(meta["workspace_members"])
    while todo:
        pid = todo.pop()
        if pid in seen:
            continue
        seen.add(pid)
        for dep in nodes[pid]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    crates = sorted(
        (packages[p] for p in seen if packages[p].get("source")),
        key=lambda p: (p["name"], p["version"]),
    )

    texts = {}  # hash -> (number, text)
    lines = []
    missing = []
    for p in crates:
        licence = p.get("license") or ""
        if not licence:
            missing.append("{} {}".format(p["name"], p["version"]))
        refs = []
        for path in notice_files(os.path.dirname(p["manifest_path"])):
            with open(path, "rb") as f:
                text = f.read().decode("utf-8", errors="replace").replace("\r\n", "\n").strip()
            if not text:
                continue
            h = hashlib.sha256(text.encode()).hexdigest()
            if h not in texts:
                texts[h] = (len(texts) + 1, text)
            refs.append("{} ({})".format(texts[h][0], os.path.basename(path)))
        where = p.get("repository") or p.get("homepage") or "https://crates.io/crates/" + p["name"]
        lines.append("{} {}: {}. {}".format(p["name"], p["version"], licence or "no licence expression", where))
        if refs:
            lines.append("    Texts " + ", ".join(refs))
        else:
            authors = ", ".join(p.get("authors") or []) or "its authors"
            lines.append("    The package holds no licence file: the {} licence, copyright {}.".format(licence, authors))

    out = []
    name = os.path.basename(os.path.dirname(os.path.abspath(manifest)))
    out.append("Third-party software in the program built from {}/Cargo.toml for {}".format(name, target))
    out.append("")
    out.append("It is built from the {} crates below, each under the licence shown;".format(len(crates)))
    out.append("their licence and notice texts follow the list, each text once. Where a")
    out.append("package holds no licence file, its licence's standard text is among them.")
    for extra_name, extra_licence, _ in extras:
        out.append("It also holds {} ({}): its licence is at the end.".format(extra_name, extra_licence))
    out.append("")
    out.extend(lines)
    parts = [("Text {}".format(number), text) for number, text in sorted(texts.values())]
    for extra_name, extra_licence, extra_file in extras:
        with open(extra_file, "rb") as f:
            text = f.read().decode("utf-8", errors="replace").replace("\r\n", "\n").strip()
        parts.append(("{} ({})".format(extra_name, extra_licence), text))
    for title, text in parts:
        out.extend(["", "=" * 72, title, "=" * 72, "", text])
    with open(out_path, "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(out) + "\n")
    if missing:
        sys.exit("Crates with no licence expression: " + ", ".join(missing))


if __name__ == "__main__":
    main()
