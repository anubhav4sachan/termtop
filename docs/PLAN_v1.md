# termtop v1: plan (Rust, rev 3)

> **Superseded in part** by `docs/superpowers/specs/2026-12-06-termtop-design.md` and the implementation plan `docs/superpowers/plans/2026-12-06-termtop-v1.md`. Where they differ, those win. Known differences from this file:
> - No Shizuku/privileged mode at all; v1 uses cpuidle CPU%, netlink network counters and Mali counters.
> - `unsafe` is allowed in `src/sys.rs`, `src/netlink_sys.rs` **and** `src/gpu/raw.rs` (not only `sys.rs`); the module layout in the plan is finer-grained than "Layout" below.
> - Wi-Fi SSID display is deferred (issue #1); `--wifi-details` stays but only adds SSID/BSSID to `--json` when the OS already returns them.
> - New flags/keys: `--gpu`, `--all-ifaces`, `n` (cycle interface), sort keys `c`/`m`/`p` (PID)/`i` (I/O); new JSON fields `cpu.method`, `gpu`, `net.ifaces[]`.
> - Step order: three verification spikes (CPU, netlink, GPU) come before any UI work.
> - GPU sampling runs on its own thread; a separate thread, not the sensors thread, avoids stalls behind `termux-*` forks.

## Context
`status-tui` on motonas (headless Moto Edge 20 Fusion, unrooted Termux, user `u0_a1`) is a slow bash script. We are replacing it with a published Rust binary, `termtop`: tiny, fast, almost no memory, with btop-style features within what `u0_a1` can read.

The first design used Go. It was dropped in favour of Rust for a smaller binary (about 0.3-0.8 MB vs 1.5-3 MB), lower idle RSS (about 1-2 MB vs 4-8 MB), no GC or runtime threads, and RAII/panic-hook terminal restore. The Go draft was deleted; its review findings are kept below as design rules. **Step 0 spike result (measured on motonas as `u0_a1`, same workload in both languages: meminfo, cpufreq, `/proc/*/stat`, `sysinfo`, `statvfs`, one background thread):**

| | Rust (static musl, `libc` only) | Go (static `android/arm64`) |
|---|---|---|
| Binary | 397 KB | 1.9 MB |
| Idle RSS | 356 kB | 4.9-5.5 MB |
| Threads | 2 | 5 |
| Start (50 runs avg) | 12 ms | 34 ms |

Rust runs fine on the phone as a static musl binary (no NDK). Real RSS will grow once the TUI's frame buffers and history exist; the baseline is what matters here. Decision confirmed: Rust.

## Decisions made
- Language: Rust (std + one dependency, `libc`). `std` has no termios, `ioctl`, `statfs`, `sysinfo` or `kill`, so a fully zero-dependency Rust build is not possible; `libc` is the most-audited crate in the ecosystem. All `unsafe` lives in one file, `src/sys.rs`; everything else is `#![deny(unsafe_code)]`.
- No `serde`, no argument-parser crate, no TUI crate: hand-written flag parsing, a small flat-JSON scanner for `termux-*` output, a hand-written JSON writer, raw ANSI rendering.
- `h` key dropped. Shizuku/`rish` bridge deferred to v2.
- v1 groups: history graphs and boxed layout, network panel (no root), process tools, battery ETA and `--json`.
- Default services: `sshd:8022` and `ntfy:8095` only. MIT license, binary and crate name `termtop` (check availability on crates.io before publishing).

## Probed constraints on motonas (`u0_a1`)
| Blocked | Works |
|---|---|
| `/proc/net/*`, `/sys/class/net`, `/proc/{stat,loadavg,uptime,diskstats}`, `/sys/class/thermal`, `/sys/block`, cpufreq `scaling_governor`, `/etc/resolv.conf` (absent; Termux's copy is `$PREFIX/etc/resolv.conf`, which static musl ignores) | `/proc/meminfo`, cpufreq `scaling_cur_freq` and `cpuinfo_max_freq`, `sysinfo(2)`, `statvfs`, own-UID `/proc/<pid>/stat`, `ip -o addr`, `termux-battery-status` (JSON has `voltage`, `current`, `current_average`, `charge_counter`, `percentage`, `status`, `temperature`), `termux-wifi-connectioninfo`, TCP connect |

No live rx/tx throughput, per-connection view or disk I/O in v1; those arrive with the v2 Shizuku bridge.

## Architecture
- **Single-threaded UI loop** on `poll(2)` over stdin and a self-pipe (signal handlers write one byte), with a timeout to the next tick. No async runtime.
- **Two background threads**, small stacks (64 KiB): a *sensors* thread (battery, Wi-Fi, `ip addr`, on the schedule below) and a *probes* thread (loopback services and `--ping`). Results are published through a `Mutex<Option<T>>` per sensor; the UI loop only reads cached values. The sensors thread waits on a `Condvar` with a timeout (not `thread::sleep`), so resume-from-pause and quit wake it immediately instead of after 20-30 s.
- Child processes (`termux-*`, `ip`) use `Command` with a hard timeout: `spawn`, poll `try_wait` every 20 ms, `kill` after 8 s, stdout read through `Read::take(64 KiB)`. stderr goes to `/dev/null`.
- A frame is built into one reused `Vec<u8>` and written once with `write_all`.
- `sys.rs` (the only `unsafe`): `tcgetattr`/`tcsetattr` raw mode, `TIOCGWINSZ`, `sysinfo`, `statvfs`, `kill`, `sigaction` + self-pipe for `SIGWINCH`/`SIGTERM`/`SIGHUP`/`SIGINT`, `localtime_r`. Each wrapper is safe, tiny and unit-tested where possible.

## Design rules carried over from the Go draft review
1. All size arithmetic uses `saturating_sub` / `checked_*` (usize underflow wraps in release builds): terminal width, memory used (`total - avail`), swap, row budgets.
2. Truncation clamps the width to 0 and never receives a negative or wrapped value; padding and truncation are **ANSI-aware** (measure plain text before colorizing).
3. Never sort the snapshot in place; the view sorts an index vector (stable cursor, tree view).
4. The process table gets a minimum number of rows from the layout budget, not a forced "3 rows".
5. Every file or command read is bounded (64 KiB; cmdline 4 KiB); read buffers and maps are reused between ticks.
6. `parse_svcs` validates port 1..65535. `--disk` (default `/data`) falls back to `/` if `statvfs` fails.
7. CPU clusters are derived by grouping cores by distinct `cpuinfo_max_freq` (A55 and A76 here, one group elsewhere); nothing hard-coded.
8. Clock time uses `localtime_r`. Risk: a static musl binary may not find Android's time zone and fall back to UTC; if so, read the UTC offset once at startup from `date +%z`.

## Features (v1)

### 1. History graphs + boxed layout (`graph.rs`, `view.rs`)
- Ring buffer per series (about 120 samples; a few KB): per-cluster avg clock, memory %, swap %, battery %, battery power, load, latency, Wi-Fi RSSI.
- Braille graph renderer (2×4 dots per cell) plus a one-line block sparkline for tight spaces.
- Rounded titled boxes. Green/yellow/red coloring, 256-color default, `NO_COLOR` honored.
- **Layout budget uses width and height.**
  - Width: at 100 columns or more, two columns; 60-99, stacked; below 60, compact.
  - Height: the process table always gets at least 5 rows. As rows shrink, drop in order: graphs, then network box, then storage/swap detail, then collapse boxes to one-line rows. An 80×24 terminal must still show header, cores, memory, power and at least 5 processes.
  - Re-layout on SIGWINCH.
- Header bar: host, clock, uptime, Tailscale/Wi-Fi/battery summary.

### 2. Network panel, unprivileged (`net.rs`)
- **Interfaces:** parse `ip -o addr` only (std cannot list interface names). Refresh every 30 s.
- **Tailscale up** means an address in 100.64.0.0/10 **on an interface named `tun*` or `tailscale*`** (any prefix length; motonas shows `tun0 100.x.y.z/32`, other VPN setups differ). A bare CGNAT address (e.g. `rmnet_data*` on cellular) is not Tailscale.
- **Wi-Fi** (RSSI, link speed, band) from `termux-wifi-connectioninfo` every 20 s. Stdout only; stderr (`Unsupported argument type`) is discarded. Hidden SSID shown as-is.
- **Latency** (`--ping ip:port`, off by default). IP literals only: a static musl build resolves names through `/etc/resolv.conf`, which does not exist on Android. Connect timeout 2 s, probed every 5 s. A refused connection is shown as "refused", not as a low RTT.
- **SSH sessions:** count of visible `sshd-session` processes.
- Loopback service probe (`sshd`, `ntfy` by default, more with `--svc`) moves into this box.

### 3. Process tools (`input.rs`, `sample.rs`, `view.rs`)
- Key parser state machine for arrow-key escape sequences; standalone ESC handled with a short timeout.
- Keys: up/down, `c`/`m` sort, `/` filter (plain substring, capped length), `t` tree, space pause, `k` SIGTERM, `K` SIGKILL, `q` quit.
- **Cursor tracks the selected PID**, not the row index. If the PID disappears, the cursor moves to a neighbor.
- **Pause freezes sampling only.** Input, filter typing, cursor, sort switches, kill prompts and resizes keep redrawing. On resume, reset the previous-ticks map and timestamp so CPU% is not averaged over the pause, and poll every sensor immediately.
- **Tree:** `ppid` values not in the visible set (root/system parents are unreadable under `u0_a1`) become tree roots; a visited set guards against cycles.
- Detail line for the selected process: cmdline, threads, RSS, age. Cmdline is NUL-separated: convert `\0` to spaces **before** `clean()`.

### 4. Battery ETA + `--json` (`sample.rs`, `json.rs`, `main.rs`)
- Parse `voltage` (mV), `current`, `current_average`, `charge_counter` (µAh), `percentage`, `status`, `temperature` with the flat-JSON scanner (values are simple numbers or strings).
- Units: `current` and `current_average` are µA (motonas idle: about -54300 µA). **Power in W = voltage_mV × |current_µA| / 1e9.** Direction comes from `status` (`DISCHARGING`/`CHARGING`/`FULL`/`NOT_CHARGING`), not the sign of `current`. No power or ETA for `FULL`/`NOT_CHARGING`.
- **Sentinels and bounds.** Android reports `i32::MIN` for unsupported fuel-gauge values and `0` for no data. Treat `current_average` as invalid if it is 0, equals `i32::MIN`, or |x| > 1e7 µA; fall back to `current`, and if that is invalid too, show no ETA. Never call `abs` on a raw `i32::MIN` (use `unsigned_abs`). Also treat `charge_counter` ≤ 0 or `i32::MIN` as missing: show no ETA instead of "0m".
- Time left (discharging) = `charge_counter` / smoothed |current|. Time to full (charging) = (capacity − `charge_counter`) / current, with capacity estimated as `charge_counter / (percentage/100)` **only when `percentage` is 5..99**; otherwise no time-to-full. Label charging time "~". Cap display at ">48h".
- **EMA reset** whenever `status` changes and after a pause with skipped sensor polls.
- **`--json`:** one snapshot with `time`, `host`, `uptime_s`, `load[3]`, `cpu_freq_khz[]` (cur/max), `mem` and `swap` (kB), `disk` (bytes), `battery` (percentage, status, temp_c, voltage_mv, current_ua, watts, eta_s), `net` (addresses, tailscale_up, wifi rssi/link/band, ping_ms, ssh_sessions), `services[]`, `procs[]` (pid, comm, state, cpu, mem, rss_kb, threads). CPU% needs two samples: sample, wait about 300 ms, sample again, then print; top processes come from the second sample. Run the battery and Wi-Fi polls in parallel with that window so `--json` takes about 1 s. Never print a single-sample 0.0% as a real value. **Unavailable values are JSON `null`, never `0`:** `battery`, `battery.watts`, `battery.eta_s`, `net.wifi`, `net.ping_ms` (with a separate `ping_state`: `ok`/`refused`/`timeout`/`off`). `eta_s` is the real estimate or `null`; the ">48h" cap is a display rule for the TUI only.
- `--once` prints the bash-compatible 5-line summary (no Wi-Fi line).

## Flags
`--once`, `--json`, `--interval` (UI refresh, default 1 s, minimum 100 ms; accepts `500ms` or `2s`; zero, negative or unparsable values are rejected or clamped up, never a busy loop), `--sensor-interval` (battery poll, default 10 s, minimum 5 s; Wi-Fi polls at 2× and `ip addr` at 3× that value; `--ping` probes every 5 s; smaller values are clamped up), `--name`, `--svc name:port,...`, `--ping ip:port`, `--disk path`, `--load-floor` (pass 15 for MediaTek), `--no-cmdline`, `--wifi-details` (`--json` only), `--version`, `--help`.

## Security (v1)
Already true by design: one dependency (`libc`), writes no files, opens no listening sockets, no config, no telemetry or update check, no shell (`Command` with fixed args only), loopback probes unless `--ping`.

1. **Terminal-injection guard (`clean`).** One function applied at the single render boundary, to `--once` text and to strings before JSON encoding.
   - Iterate `char`s and drop C0 controls (including ESC and BEL), DEL, U+0080-U+009F (which includes the C1 string terminator); replace invalid UTF-8 with U+FFFD (`String::from_utf8_lossy`). **No escape-sequence parsing is needed:** without ESC/BEL/ST a leftover `[31m` or OSC payload is inert text, and an unterminated sequence cannot swallow the rest of the string. Never strip C1 at the byte level (it would corrupt `°`, emoji and non-ASCII SSIDs).
   - Covers `comm`, cmdline, SSID, service names, hostname, interface names, battery status.
   - The hand-written JSON writer escapes `"`, `\`, U+0000-U+001F, DEL and U+0080-U+009F.
2. **Safe kill.**
   - `k` opens a y/N prompt for SIGTERM; `K` opens a separate y/N prompt for SIGKILL. Any other key cancels.
   - Refuse PID 1 and our own PID outright.
   - Protect our ancestors **and** every process whose `comm` starts with `sshd` (covers `sshd` and OpenSSH 9.8+ `sshd-session`, observed on motonas). The ancestor walk alone misses sessions under tmux/screen, whose parent is PID 1. Protected processes need a type-the-name confirm. The ancestor walk reads `/proc/<pid>/stat` directly, not the (possibly filtered or paused) snapshot.
   - Re-read the stat start time (field 22) just before `kill(2)` to avoid PID reuse.
3. **Secrets.** Cmdline only in the detail view, never in the table or `--json`; `--no-cmdline` disables it.
4. **Privacy.** `--json` omits BSSID, MAC and SSID unless `--wifi-details`. `--once` has no Wi-Fi line.
5. **Bounded input.** 64 KiB limit on command output and /proc reads, cmdline 4 KiB, process count capped, filter length capped.
6. **Crash safety.** A panic hook calls `restore_terminal()` (termios, cursor, alt-screen) exactly once (`AtomicBool` guard), then prints the message and exits with code 2. `restore_terminal()` is a **no-op unless raw mode was actually entered** (a `RAW_ENTERED` flag), so `--once` and `--json` never write escape codes to stdout, even on a panic: they print the message to stderr and exit 2. The hook runs on whichever thread panicked, so it covers the sensor and probe threads. A global `Mutex` around stdout writes and the restore prevents interleaved output. A `TerminalGuard` `Drop` covers normal exit and `?` early returns. Release profile uses `panic = "abort"`; the hook, not unwinding, does the restore.
7. **Network probes.** `--ping` validated as an IP:port, off by default.
8. **Release hygiene.** GitHub Actions pinned by SHA, `permissions: contents: read` (write only on the release job), `Cargo.lock` committed, `--locked` builds, `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, `cargo audit` and `cargo deny` (only `libc` allowed), SHA256 checksums, build provenance attestation, `SECURITY.md`. README and screenshots use placeholder IPs, SSID and hostname.
9. **v2 Shizuku rule.** `rish` runs as shell UID 2000: fixed read-only command strings only, never interpolating input; output parsed with the same bounded readers and `clean()`.

## Efficiency
- The 1 s tick only reads small files and never forks. Process sampling reuses its buffers and maps.
- **Background polling is the real CPU cost.** Measured on motonas: one `termux-battery-status` call is about 0.05 s CPU and about 0.9 s wall; `termux-wifi-connectioninfo` is about 0.08 s CPU. Polling both every 5 s would use about 2-3% of one core. Defaults: battery every 10 s, Wi-Fi every 20 s, `ip addr` every 30 s, `--ping` every 5 s, derived from `--sensor-interval` (minimum 5 s). Skip polls while paused and poll immediately on resume.
- Release profile: `opt-level = "s"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = true`.
- Targets: binary < 1 MB, RSS < 4 MB, idle CPU < 1% of one core **including child processes**. Measure on the device and adjust intervals if it does not hold.

## Out of scope for v1 (v2)
Shizuku/`rish` bridge (live rx/tx throughput, real per-core CPU%, disk I/O, thermals, all processes), NAS folder-size panel, mouse support, themes, `h` key, hostname resolution for `--ping` (needs a bionic `aarch64-linux-android` build or a custom resolver).

## Layout
`Cargo.toml`, `Cargo.lock`, `src/main.rs` (flags, event loop, panic hook), `src/sys.rs` (all `unsafe`), `src/sample.rs`, `src/net.rs`, `src/graph.rs`, `src/input.rs`, `src/view.rs` (layout, `clean`, `--once` output), `src/json.rs` (writer and flat scanner), unit tests inline under `#[cfg(test)]`, `docs/`, `.github/workflows/`, `LICENSE`, `README.md`, `SECURITY.md`, `.gitignore` (`target/`).

## Build target
`aarch64-unknown-linux-musl`, static (`-C target-feature=+crt-static`), linked with Rust's bundled `rust-lld`, so no Android NDK is required. This machine is aarch64 Linux, so builds also run natively here. The user's Windows workstation is not a build host: build on Linux/WSL or in CI and `scp` the binary. The `aarch64-linux-android` target is only needed if bionic features (hostname DNS, Android time zone) turn out to matter.

## Steps (each needs user OK)
0. **Spike: DONE** (see Context for results). Rust 1.100.1 is installed user-level in `~/.cargo`; Go 1.27.4 stays installed in `/usr/local/go`. The spike code lives only in the scratchpad, and `~/spike` on motonas was removed.
1. `cargo init`; set up `Cargo.toml`, release profile, lints, `.gitignore`.
2. Implement in this order: `sys.rs` and collectors (`--once`), graph and layout, net, input and process tools, battery ETA and `--json`, security helpers (`clean`, panic hook, kill guards) alongside the code they protect.
3. Cross-build the release binary. Deploy to `~/bin/termtop` only; leave `status-tui` and `.bashrc` untouched.
4. Measure RSS, CPU (including children) and size on motonas versus the bash TUI.
5. If approved, switch `.bashrc` to `termtop --once --load-floor 15 --name motonas`.
6. Publish prep: README with Termux limits, MIT LICENSE, release workflow, semver tag, crates.io name check.
7. This file is the single source of truth: update it before changing scope.

## Verification
- **Unit tests:** `/proc/<pid>/stat` parser with tricky `comm`; meminfo; uptime wording; underflow/saturation cases; truncation with zero width; braille graph and ring-buffer wrap; process tree with missing parents and a cycle; filter; key-sequence parser; PID-cursor stability across re-sort; ETA math (discharge, charge, FULL, zero and `i32::MIN` current, 0% and 100% capacity guard, EMA reset on status change, cap) and watts units (4108 mV × 54300 µA ≈ 0.22 W); Tailscale detection (`tun0` with /32 and with /10 yes, `rmnet_data0` 100.64.x no); flat-JSON scanner on the real `termux-battery-status` output; `--json` has no cmdline/SSID/BSSID/MAC by default and non-zero CPU% from two samples; render fits at 40, 60, 80, 120 columns and 24 rows.
- **Security tests:** `clean()` drops ESC, BEL, C0, DEL and C1 characters (including an unterminated `\x1b[` or `\x1b]` that must not eat the rest of the string) but keeps `°`, emoji and non-ASCII text; JSON writer escapes DEL and C1; kill guard refuses PID 1 and self, requires type-the-name for ancestors and any `sshd*`, and rejects a recycled PID; oversized command output is truncated; a forced panic on the main thread and on a sensor thread both restore the terminal exactly once and exit 2.
- **On device:** real SSH PTY; clean exit via `q`, Ctrl-C, SIGTERM and dropped SSH; resize; Shizuku off (the only v1 mode) shows no errors; `--once` and `--json` agree with `termux-battery-status`, `df` and `uptime`; clock shows local time; measured CPU/RSS meet the targets.
