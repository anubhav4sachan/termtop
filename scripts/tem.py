#!/usr/bin/env python3
"""TEM (Test Effectiveness Metric), 0-100: 0.5 mutation + 0.3 functional + 0.2 line coverage.

docs/QUALITY_GATES.md says what each term means. Exit status 1 if the gate fails.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tomllib

import mutate
import rustsrc

ROOT = mutate.ROOT
WEIGHTS = {"mutation": 0.5, "functional": 0.3, "line": 0.2}
FLOORS = {"mutation": 70.0, "functional": 90.0, "safety features": 100.0, "line": 80.0}
PASS_AT = 80.0


def parse_lcov(text, root):
    files, current = {}, None
    for line in text.splitlines():
        if line.startswith("SF:"):
            current = files.setdefault(os.path.relpath(line[3:], root), {})
        elif line.startswith("DA:") and current is not None:
            number, hits = line[3:].split(",")[:2]
            current[int(number)] = int(hits)
    return files


def line_coverage(lcov, sources):
    """(covered, total) over production lines only; inline tests would flatter the figure."""
    covered = total = 0
    for path, text in sources.items():
        skip = rustsrc.test_lines(text)
        for number, hits in lcov.get(path, {}).items():
            if number not in skip:
                total += 1
                covered += hits > 0
    return covered, total


def parse_tests(output):
    passed, failed = set(), set()
    for name, result in re.findall(r"^test (\S+)(?: - should panic)? \.\.\. (ok|FAILED)", output, re.M):
        (passed if result == "ok" else failed).add(name)
    return passed, failed


def functional(features, passed):
    """(% of features covered, % of safety features covered, [(id, what is missing)])."""
    missing = []
    for f in features:
        absent = [t for t in f["tests"] if t not in passed]
        if not f["tests"]:
            missing.append((f["id"], "no test"))
        elif absent:
            missing.append((f["id"], "not passing: " + ", ".join(absent)))
    bad = {m[0] for m in missing}
    pct = lambda group: 100.0 * sum(f["id"] not in bad for f in group) / len(group) if group else 100.0
    return pct(features), pct([f for f in features if f.get("safety")]), missing


def mutation_score(rows, equivalents):
    """(score, caught, observable, surviving keys)."""
    caught = sum(r["result"] == "killed" for r in rows)
    survivors = [r["key"] for r in rows if r["result"] == "survived" and r["key"] not in equivalents]
    observable = caught + len(survivors)
    return (100.0 * caught / observable if observable else 0.0), caught, observable, survivors


def verdict(mutation, functional_pct, safety, line, failed):
    values = {"mutation": mutation, "functional": functional_pct,
              "safety features": safety, "line": line}
    why = [f"{name} {value:.1f} is below its floor {FLOORS[name]:.0f}"
           for name, value in values.items() if value is not None and value < FLOORS[name]]
    score = None
    if mutation is not None:
        score = sum(weight * values[name] for name, weight in WEIGHTS.items())
        if score < PASS_AT and not why:
            why.append(f"TEM {score:.1f} is below {PASS_AT:.0f}")
    if failed:
        why.append(f"{len(failed)} failing tests: {', '.join(sorted(failed)[:5])}")
    return score, not why, why


def load_equivalents(path):
    """`{key: reason}` from lines of `file, a->b, line of code, occurrence, reason` (tabs)."""
    out = {}
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line.strip() and not line.startswith("#"):
                *key, reason = line.rstrip("\n").split("\t")
                out["\t".join(key)] = reason
    return out


def load_mutation(paths):
    """The rows of a complete run over the current tree, or the reason there is none."""
    tree, rows = mutate.tree_hash(ROOT), {}
    for path in paths:
        if not os.path.exists(path):
            return None, f"no mutation run ({os.path.relpath(path, ROOT)}): run scripts/mutate.py"
        with open(path, encoding="utf-8") as f:
            lines = [json.loads(line) for line in f if line.strip()]
        if not lines or lines[0].get("tree") != tree:
            return None, "the mutation run is of older code or tests: run scripts/mutate.py again"
        rows.update({r["key"]: r for r in lines[1:]})
    left = sum(s["key"] not in rows for s in mutate.all_sites(ROOT))
    if left:
        return None, f"the mutation run is incomplete: {left} mutants not tried yet"
    return list(rows.values()), None


def run_tests(out_dir):
    """Runs the tests once under llvm-cov, for both the test results and the lines."""
    lcov, log = os.path.join(out_dir, "lcov.info"), os.path.join(out_dir, "tests.log")
    os.makedirs(out_dir, exist_ok=True)
    if os.path.exists(lcov):
        os.remove(lcov)
    with open(log, "w", encoding="utf-8") as f:
        status = subprocess.run(
            ["cargo", "llvm-cov", "--locked", "--no-fail-fast", "--lcov", "--output-path", lcov],
            cwd=ROOT, stdout=f, stderr=subprocess.STDOUT,
        ).returncode
    if not os.path.exists(lcov):
        sys.exit(f"cargo llvm-cov failed ({status}); see {log}")
    return lcov, log, status


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mutation", nargs="+", default=[os.path.join(ROOT, "target/tem/mutation.jsonl")])
    ap.add_argument("--no-mutation", action="store_true",
                    help="gate line and functional coverage only, and print no score")
    args = ap.parse_args()

    lcov_path, log_path, status = run_tests(os.path.join(ROOT, "target/tem"))
    with open(lcov_path, encoding="utf-8") as f:
        covered, total = line_coverage(parse_lcov(f.read(), ROOT), rustsrc.production_sources(ROOT))
    with open(log_path, encoding="utf-8", errors="replace") as f:
        passed, failed = parse_tests(f.read())
    if status and not failed:
        failed = {f"cargo llvm-cov exited {status}"}
    with open(os.path.join(ROOT, "quality/features.toml"), "rb") as f:
        features = tomllib.load(f)["feature"]
    functional_pct, safety, missing = functional(features, passed)
    line = 100.0 * covered / total if total else 0.0

    mutation = None
    notes = []
    if not args.no_mutation:
        rows, reason = load_mutation(args.mutation)
        if rows is None:
            notes.append(reason)
        else:
            equivalents = load_equivalents(os.path.join(ROOT, "quality/equivalent.tsv"))
            mutation, caught, observable, survivors = mutation_score(rows, equivalents)
            notes += [f"survived: {k.rsplit(chr(9), 1)[0].replace(chr(9), '  ')}" for k in survivors]

    score, ok, why = verdict(mutation, functional_pct, safety, line, failed)
    if not args.no_mutation and mutation is None:
        ok, why = False, why + ["no TEM without a mutation run"]
    for note in notes + [f"feature {i}: {what}" for i, what in missing]:
        print(note)
    print()
    if mutation is not None:
        print(f"mutation score       {mutation:5.1f}   {caught}/{observable} observable mutants caught")
    print(f"functional coverage  {functional_pct:5.1f}   {len(features) - len(missing)}/{len(features)} features")
    print(f"  safety features    {safety:5.1f}")
    print(f"line coverage        {line:5.1f}   {covered}/{total} production lines")
    print(f"tests                {len(passed)} passed, {len(failed)} failed")
    if score is not None:
        print(f"\nTEM                  {score:5.1f}")
    for reason in why:
        print(f"FAIL: {reason}")
    print("PASS" if ok else "GATE FAILED")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
