"""Which lines of the Rust sources are production code."""

import glob
import os
import re

# raw string, string, char literal or comment; the first to start wins
_NOISE = re.compile(
    r'''r(\#*)"(?s:.*?)"\1|"(?s:\\.|[^"\\])*"|'(?:\\[^'\n]+|[^'\\\n])'|//[^\n]*|/\*(?s:.*?)\*/''')
_TEST_ONLY_FILES = ("tests.rs", "testutil.rs", "fuzz.rs", "gpu/mock.rs")


def mask(text):
    """`text` with strings, chars and comments blanked out; lines and columns stay put."""
    return _NOISE.sub(lambda m: re.sub(r"[^\n]", " ", m.group()), text)


def item_end(code_lines, start):
    """Index of the last line of the item that begins at `code_lines[start]` (masked)."""
    depth, opened = 0, False
    for i in range(start, len(code_lines)):
        code = code_lines[i]
        depth += code.count("{") - code.count("}")
        opened = opened or "{" in code
        if depth <= 0 and (opened or code.rstrip().endswith(";")):
            return i
    return len(code_lines) - 1


def test_lines(text):
    """1-based numbers of the lines that only exist in test builds."""
    lines = mask(text).split("\n")
    marked, i = set(), 0
    while i < len(lines):
        if lines[i].strip().startswith("#[cfg(test)]"):
            end = item_end(lines, i + 1)
            marked.update(range(i + 1, end + 2))
            i = end + 1
        else:
            i += 1
    return marked


def production_sources(root):
    """`{relative path: text}` of every source file that ships."""
    out = {}
    for path in sorted(glob.glob("src/**/*.rs", root_dir=root, recursive=True)):
        if path.endswith(_TEST_ONLY_FILES):
            continue
        with open(os.path.join(root, path), encoding="utf-8") as f:
            out[path] = f.read()
    return out
