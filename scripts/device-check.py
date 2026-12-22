#!/usr/bin/env python3
"""Release gate on a real phone, over ssh: every test passes there and the cost budgets hold.

  device-check.py HOST

Works in $PREFIX/tmp/tt-test on the phone and removes it; nothing is installed.
"""

import json
import os
import pty
import select
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGET = "aarch64-unknown-linux-musl"
REMOTE = "/data/data/com.termux/files/usr/tmp/tt-test"
# README.md promises: under 1 MB of binary and RAM, under 1% of one core
MAX_BINARY = 1 << 20
MAX_RSS_KB = 1024
MAX_CPU_PCT = 1.0
MEASURE_S = 60
USER_HZ = 100  # /proc/<pid>/stat ticks on arm64; Termux has no getconf to ask


def run(*cmd, **kw):
    return subprocess.run(cmd, cwd=ROOT, check=True, capture_output=True, text=True, **kw).stdout


def ssh(host, command, check=True):
    return subprocess.run(["ssh", host, command], check=check, capture_output=True, text=True)


def test_binaries():
    out = run("cargo", "test", "--release", "--locked", "--target", TARGET, "--no-run",
              "--message-format=json")
    return [m["executable"] for line in out.splitlines()
            if (m := json.loads(line)).get("executable") and m["profile"]["test"]]


def cost(host):
    """(peak RSS kB, CPU % of one core) of the TUI at its default settings, children included."""
    pid, fd = pty.fork()
    if pid == 0:
        os.execvp("ssh", ["ssh", "-tt", host, f"{REMOTE}/termtop"])

    def drain(seconds):
        end = time.time() + seconds
        while time.time() < end:
            if select.select([fd], [], [], 0.2)[0]:
                try:
                    os.read(fd, 65536)
                except OSError:
                    return

    def sample():
        out = ssh(host, f"p=$(pgrep -f '^{REMOTE}/termtop$'); cat /proc/$p/stat; "
                        "grep VmRSS /proc/$p/status").stdout
        lines = out.splitlines()
        fields = lines[0].rsplit(")", 1)[1].split()
        ticks = sum(int(x) for x in fields[11:15])  # utime, stime, cutime, cstime
        return ticks, int(lines[1].split()[1]), time.time()

    drain(10)
    t0, rss0, at0 = sample()
    drain(MEASURE_S)
    t1, rss1, at1 = sample()
    os.write(fd, b"q")
    drain(2)
    os.waitpid(pid, 0)
    return max(rss0, rss1), 100.0 * (t1 - t0) / USER_HZ / (at1 - at0)


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    host, why = sys.argv[1], []
    run("cargo", "build", "--release", "--locked", "--target", TARGET)
    binary = os.path.join(ROOT, "target", TARGET, "release/termtop")
    size = os.path.getsize(binary)
    tests = test_binaries()
    ssh(host, f"rm -rf {REMOTE} && mkdir -p {REMOTE}/tests")
    try:
        run("scp", "-q", binary, *tests, f"{host}:{REMOTE}/")
        run("scp", "-qr", "tests/fixtures", f"{host}:{REMOTE}/tests/")
        env = f"TERMTOP_TEST_ROOT={REMOTE} TERMTOP_TEST_BIN={REMOTE}/termtop"
        for test in tests:
            name = os.path.basename(test)
            r = ssh(host, f"cd {REMOTE} && {env} ./{name}", check=False)
            summary = [x for x in r.stdout.splitlines() if x.startswith("test result")]
            print(f"{name.rsplit('-', 1)[0]:16}{summary[-1] if summary else r.stderr[-200:]}")
            if r.returncode:
                why.append(f"tests fail on the device: {name}")
        rss, cpu = cost(host)
    finally:
        ssh(host, f"rm -rf {REMOTE}", check=False)
    for label, value, limit, unit in [("binary", size, MAX_BINARY, "B"), ("RSS", rss, MAX_RSS_KB, "kB"),
                                      ("CPU", round(cpu, 2), MAX_CPU_PCT, "% of one core")]:
        print(f"{label:16}{value} {unit} (budget {limit})")
        if value > limit:
            why.append(f"{label} {value} {unit} is over the budget {limit}")
    for reason in why:
        print(f"FAIL: {reason}")
    print("GATE FAILED" if why else "PASS")
    sys.exit(1 if why else 0)


if __name__ == "__main__":
    main()
