#!/usr/bin/env python3
"""Checks that every crate in a Cargo lock file is under an open source licence.

Usage: scripts/check-licences.py app/Cargo.toml

Reads `cargo metadata` for the manifest (every crate in its lock file, for
every system, tests' crates too) and checks each crate's licence expression
against a list of OSI-approved licences. An expression passes when one of its
OR choices is made only of listed licences. A crate with no licence
expression fails. Exits 1 and names the crates that fail.
"""

import json
import re
import subprocess
import sys

# OSI-approved licences that permit what nasdisk does (MIT OR Apache-2.0
# code, binaries handed out without their source).
ALLOWED = {
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "ISC",
    "MIT",
    "MPL-2.0",
    "Unicode-3.0",
    "Unlicense",
    "Zlib",
}
EXCEPTIONS = {"LLVM-exception"}


class Expression:
    """An SPDX licence expression: OR, AND, WITH and brackets."""

    def __init__(self, text):
        # Old crates write "MIT/Apache-2.0" for "MIT OR Apache-2.0".
        self.tokens = re.findall(r"\(|\)|[A-Za-z0-9.+-]+", text.replace("/", " OR "))
        self.at = 0

    def allowed(self):
        ok = self.any_of()
        if self.at != len(self.tokens):
            raise ValueError("unexpected " + self.tokens[self.at])
        return ok

    def peek(self):
        return self.tokens[self.at] if self.at < len(self.tokens) else None

    def take(self):
        t = self.peek()
        if t is None:
            raise ValueError("the expression ends too soon")
        self.at += 1
        return t

    def any_of(self):
        ok = self.all_of()
        while self.peek() == "OR":
            self.take()
            ok = self.all_of() or ok
        return ok

    def all_of(self):
        ok = self.one()
        while self.peek() == "AND":
            self.take()
            ok = self.one() and ok
        return ok

    def one(self):
        t = self.take()
        if t == "(":
            ok = self.any_of()
            if self.take() != ")":
                raise ValueError("a bracket is not closed")
        else:
            ok = t in ALLOWED
        if self.peek() == "WITH":
            self.take()
            ok = self.take() in EXCEPTIONS and ok
        return ok


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__.strip().splitlines()[2])
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--manifest-path", sys.argv[1]],
        check=True,
        stdout=subprocess.PIPE,
    ).stdout
    packages = json.loads(out)["packages"]
    failed = []
    for p in packages:
        name = "{} {}".format(p["name"], p["version"])
        licence = p.get("license")
        if not licence:
            failed.append("{}: no licence expression".format(name))
            continue
        try:
            if not Expression(licence).allowed():
                failed.append("{}: {}".format(name, licence))
        except ValueError as e:
            failed.append("{}: cannot read {!r}: {}".format(name, licence, e))
    if failed:
        print("Crates not under a listed open source licence:")
        for f in failed:
            print("  " + f)
        sys.exit(1)
    print("{} crates, each under an open source licence.".format(len(packages)))


if __name__ == "__main__":
    main()
