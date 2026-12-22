#!/usr/bin/env python3
"""The pass/fail gates beside TEM.

  gates.py ratchet [--update]            lint and duplication counts may fall, never rise
  gates.py changed --base REF            coverage and duplication of the lines REF..HEAD changed
"""

import argparse
import json
import os
import re
import subprocess
import sys

import rustsrc
import tem

ROOT = tem.ROOT
BASELINE = os.path.join(ROOT, "quality/ratchet.json")
LINTS = ("too_many_lines", "cognitive_complexity", "unwrap_used", "expect_used",
         "undocumented_unsafe_blocks")
NEVER_ALLOWED = ("undocumented_unsafe_blocks",)
UNSAFE_FILES = ("src/sys.rs", "src/netlink_sys.rs", "src/gpu/raw.rs")  # as SECURITY.md lists
WINDOW = 8
CHANGED_COVERAGE_FLOOR = 80.0
CHANGED_DUPLICATION_CEILING = 3.0


def duplicated_lines(sources):
    """`{path: line numbers}` inside any run of WINDOW code lines that appears more than once."""
    seen = {}
    for path, text in sources.items():
        skip = rustsrc.test_lines(text)
        lines = zip(text.split("\n"), rustsrc.mask(text).split("\n"))
        code = [(n, line.strip()) for n, (line, masked) in enumerate(lines, 1)
                if n not in skip and re.search(r"\w", masked)
                and not line.strip().startswith(("#", "use "))]
        for i in range(len(code) - WINDOW + 1):
            block = code[i:i + WINDOW]
            seen.setdefault(tuple(t for _, t in block), []).append((path, [n for n, _ in block]))
    out = {}
    for places in seen.values():
        if len(places) > 1:
            for path, numbers in places:
                out.setdefault(path, set()).update(numbers)
    return out


def unsafe_outside(sources):
    """Files that lift the crate's `unsafe_code = "deny"` and are not meant to."""
    return [p for p, text in sorted(sources.items())
            if "allow(unsafe_code)" in text and p not in UNSAFE_FILES]


def changed_lines(diff):
    """`{path: new line numbers}` from `git diff -U0`."""
    out, path = {}, None
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else None
        elif path and (m := re.match(r"@@ -\S+ \+(\d+)(?:,(\d+))? @@", line)):
            start, length = int(m[1]), int(m[2] or 1)
            out.setdefault(path, set()).update(range(start, start + length))
    return out


def ratchet_violations(counts, baseline):
    return [f"{name}: {n}, was {baseline.get(name, 0)}"
            for name, n in sorted(counts.items()) if n > baseline.get(name, 0)]


def lint_counts():
    flags = [x for lint in LINTS for x in ("-W", f"clippy::{lint}")]
    out = subprocess.run(
        ["cargo", "clippy", "--locked", "--bins", "--message-format=json",
         "--target-dir", "target/gates", "--", *flags],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout
    found = {lint: set() for lint in LINTS}
    for line in out.splitlines():
        message = json.loads(line).get("message") or {}
        name = ((message.get("code") or {}).get("code") or "").removeprefix("clippy::")
        if name in found:
            span = message["spans"][0]
            found[name].add((span["file_name"], span["line_start"], span["column_start"]))
            if name in NEVER_ALLOWED:
                print(f"{name}: {span['file_name']}:{span['line_start']}")
    return {lint: len(places) for lint, places in found.items()}


def ratchet(update):
    sources = rustsrc.production_sources(ROOT)
    why = [f"unsafe code allowed in {p}" for p in unsafe_outside(sources)]
    counts = lint_counts()
    counts["duplicated_lines"] = sum(map(len, duplicated_lines(sources).values()))
    for name, n in sorted(counts.items()):
        print(f"{name:28}{n}")
    if update:
        with open(BASELINE, "w", encoding="utf-8") as f:
            json.dump({k: 0 if k in NEVER_ALLOWED else v for k, v in counts.items()}, f, indent=2, sort_keys=True)
            f.write("\n")
        return why
    with open(BASELINE, encoding="utf-8") as f:
        return why + ratchet_violations(counts, json.load(f))


def changed(base, lcov_path):
    diff = subprocess.run(["git", "diff", "-U0", f"{base}...HEAD", "--", "src"],
                          cwd=ROOT, check=True, capture_output=True, text=True).stdout
    sources = rustsrc.production_sources(ROOT)
    with open(lcov_path, encoding="utf-8") as f:
        lcov = tem.parse_lcov(f.read(), ROOT)
    dup = duplicated_lines(sources)
    covered = runnable = copied = written = 0
    for path, numbers in changed_lines(diff).items():
        if path not in sources:
            continue
        numbers -= rustsrc.test_lines(sources[path])
        written += len(numbers)
        copied += len(numbers & dup.get(path, set()))
        for n in numbers & lcov.get(path, {}).keys():
            runnable += 1
            covered += lcov[path][n] > 0
    why = []
    if runnable:
        pct = 100.0 * covered / runnable
        print(f"changed lines covered  {pct:.1f}% ({covered}/{runnable})")
        if pct < CHANGED_COVERAGE_FLOOR:
            why.append(f"changed-line coverage {pct:.1f}% is below {CHANGED_COVERAGE_FLOOR:.0f}%")
    if written:
        pct = 100.0 * copied / written
        print(f"changed lines duplicated  {pct:.1f}% ({copied}/{written})")
        if pct > CHANGED_DUPLICATION_CEILING:
            why.append(f"{pct:.1f}% of changed lines are duplicated, above {CHANGED_DUPLICATION_CEILING:.0f}%")
    if not written:
        print("no production lines changed")
    return why


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="gate", required=True)
    sub.add_parser("ratchet").add_argument("--update", action="store_true")
    c = sub.add_parser("changed")
    c.add_argument("--base", required=True)
    c.add_argument("--lcov", default=os.path.join(ROOT, "target/tem/lcov.info"))
    args = ap.parse_args()
    why = ratchet(args.update) if args.gate == "ratchet" else changed(args.base, args.lcov)
    for reason in why:
        print(f"FAIL: {reason}")
    sys.exit(1 if why else 0)


if __name__ == "__main__":
    main()
