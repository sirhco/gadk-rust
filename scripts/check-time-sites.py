#!/usr/bin/env python3
# Copyright 2026 Chris Olson — Apache-2.0 (see LICENSE)
"""Every non-test line that formats or parses a time is listed in scripts/time-sites.tsv.

Columns: file, the source line (trimmed), a data file or `exempt: <reason>`. Prints the
lines that are missing from the list and the listed data files that do not exist.
"""
import collections
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CALL = re.compile(
    r"to_rfc3339|parse_from_(rfc3339|rfc2822|str)\b|\.format\(|go_format_rfc3339_nano|"
    r"go_parse_rfc3339|from_timestamp(_micros|_millis)?\b"
)
NOT_A_CALL = re.compile(r"^(//|use |pub use |pub fn |fn |GoDuration, )")
SKIP = re.compile(r"parity_tests|/tests/|/testutil|_tests\.rs$|/tests\.rs$")
TEST_MODULE = re.compile(r"^#\[cfg\(test\)\]\n(?:#\[.*\]\n)*(?:pub(?:\(crate\))? )?mod \w+ \{", re.M)


def calls():
    for path in sorted(ROOT.glob("crates/*/src/**/*.rs")):
        rel = str(path.relative_to(ROOT))
        if SKIP.search(rel):
            continue
        for line in TEST_MODULE.split(path.read_text())[0].splitlines():
            line = line.strip()
            if CALL.search(line) and not NOT_A_CALL.match(line):
                yield rel, line


def main():
    rows = [l.split("\t") for l in (ROOT / "scripts/time-sites.tsv").read_text().splitlines()]
    missing = collections.Counter(calls()) - collections.Counter((r[0], r[1]) for r in rows)
    for (path, line), n in sorted(missing.items()):
        print("\n".join([f"{path}\t{line}"] * n))
    no_file = [r[2] for r in rows if not r[2].startswith("exempt: ") and not (ROOT / r[2]).is_file()]
    print("\n".join(f"no data file {f}" for f in no_file), end="\n" if no_file else "")
    if not missing and not no_file:
        print("every time site is recorded or exempt")
    return 1 if missing or no_file else 0


if __name__ == "__main__":
    sys.exit(main())
