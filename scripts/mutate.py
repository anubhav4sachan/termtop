#!/usr/bin/env python3
"""Changes one operator or boolean at a time and checks that `cargo test` notices.

Results go to a JSONL file as they come, so a stopped run resumes where it was.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys

import rustsrc

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OPERATORS = {
    " == ": " != ", " != ": " == ", " < ": " <= ", " <= ": " < ", " > ": " >= ",
    " >= ": " > ", " && ": " || ", " || ": " && ", " + ": " - ", " - ": " + ",
    " * ": " / ", "true": "false", "false": "true",
}
# A mutated guard here would make a test signal real processes (kill(0), kill(-1)).
NEVER_MUTATE = {"src/sys.rs": ("pub fn kill(", "pub fn kill_group(")}
TIMEOUT_S = 180


def sites(path, text):
    lines, masked = text.split("\n"), rustsrc.mask(text).split("\n")
    skip = rustsrc.test_lines(text)
    for i, line in enumerate(lines):
        if line.startswith(NEVER_MUTATE.get(path, ("\0",))):
            skip.update(range(i + 1, rustsrc.item_end(masked, i) + 2))
    found, seen = [], {}
    for number, (line, code) in enumerate(zip(lines, masked), 1):
        head = code.strip()
        if number in skip or head.startswith(("#", "use ", "const ", "static ")) or "assert" in head:
            continue
        for old, new in OPERATORS.items():
            pattern = rf"\b{old}\b" if old.isalpha() else re.escape(old)
            for m in re.finditer(pattern, code):
                base = f"{path}\t{old.strip()}->{new.strip()}\t{line.strip()}"
                seen[base] = seen.get(base, 0) + 1
                found.append({
                    "path": path, "line": number, "col": m.start(), "old": old, "new": new,
                    "key": f"{base}\t{seen[base]}",
                })
    return sorted(found, key=lambda s: (s["line"], s["col"]))


def apply(text, site):
    lines = text.split("\n")
    i, col = site["line"] - 1, site["col"]
    lines[i] = lines[i][:col] + site["new"] + lines[i][col + len(site["old"]):]
    return "\n".join(lines)


def all_sites(root):
    return [s for p, t in rustsrc.production_sources(root).items() for s in sites(p, t)]


def project_files(root):
    out = subprocess.run(
        ["git", "ls-files", "-z", "-c", "-o", "--exclude-standard"],
        cwd=root, check=True, capture_output=True, text=True,
    ).stdout
    return [p for p in out.split("\0") if p and os.path.isfile(os.path.join(root, p))]


def tree_hash(root):
    """Identifies what a run measured: the code and the tests."""
    h = hashlib.sha256()
    for path in sorted(project_files(root)):
        if path.startswith(("src/", "tests/", ".cargo/")) or path in ("Cargo.toml", "Cargo.lock"):
            h.update(path.encode() + b"\0")
            with open(os.path.join(root, path), "rb") as f:
                h.update(f.read())
    return h.hexdigest()


def cargo_test(work):
    """`killed`, `survived` or `unviable`. Its own session: a stray group signal stays in it."""
    env = dict(os.environ, CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0",
               CARGO_TARGET_DIR=os.path.join(work, "target"))
    child = subprocess.Popen(
        ["cargo", "test", "--locked", "-q"], cwd=work, env=env, start_new_session=True,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, errors="replace",
    )
    try:
        out, _ = child.communicate(timeout=TIMEOUT_S)
    except subprocess.TimeoutExpired:
        os.killpg(child.pid, signal.SIGKILL)
        child.communicate()
        return "killed", "timed out"
    if child.returncode == 0:
        return "survived", out
    return ("unviable" if "could not compile" in out else "killed"), out


def recorded(out_path, tree):
    """Keys already measured for this exact tree; an older file is started again."""
    try:
        with open(out_path, encoding="utf-8") as f:
            rows = [json.loads(line) for line in f if line.strip()]
    except FileNotFoundError:
        return None
    if not rows or rows[0].get("tree") != tree:
        return None
    return {r["key"] for r in rows[1:]}


def options(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", type=os.path.abspath,
                    default=os.path.join(ROOT, "target/tem/mutation.jsonl"))
    ap.add_argument("--shard", default="1/1", help="i/n: every n-th mutant, starting at the i-th")
    return ap.parse_args(argv)


def main():
    args = options()
    index, count = (int(x) for x in args.shard.split("/"))

    tree = tree_hash(ROOT)
    work = os.path.join(ROOT, "target/mutants/work")
    for path in project_files(ROOT):
        dest = os.path.join(work, path)
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        shutil.copyfile(os.path.join(ROOT, path), dest)
    result, out = cargo_test(work)
    if result != "survived":
        sys.exit(f"the tests fail before any change:\n{out[-4000:]}")

    todo = all_sites(work)[index - 1::count]
    done = recorded(args.out, tree)
    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    with open(args.out, "a" if done is not None else "w", encoding="utf-8") as log:
        if done is None:
            done = set()
            log.write(json.dumps({"tree": tree}) + "\n")
        for n, site in enumerate(todo, 1):
            if site["key"] in done:
                continue
            path = os.path.join(work, site["path"])
            with open(path, encoding="utf-8") as f:
                original = f.read()
            try:
                with open(path, "w", encoding="utf-8") as f:
                    f.write(apply(original, site))
                result, _ = cargo_test(work)
            finally:
                with open(path, "w", encoding="utf-8") as f:
                    f.write(original)
            log.write(json.dumps({"key": site["key"], "line": site["line"], "result": result}) + "\n")
            log.flush()
            print(f"[{n}/{len(todo)}] {result:8} {site['path']}:{site['line']} "
                  f"{site['old'].strip()} -> {site['new'].strip()}", flush=True)


if __name__ == "__main__":
    main()
