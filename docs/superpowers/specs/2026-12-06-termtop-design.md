# termtop: design (v1)

Status: **draft for approval**. Supersedes `docs/PLAN_v1.md` (rev 3), whose Shizuku-deferral, "no throughput" and "no per-core CPU%" statements are now wrong. Rev 3's feature, security and layout detail still stands wherever this document does not say otherwise; the builder should treat both files together until the plan step folds rev 3 in.

## 1. Intent and why

The user runs a broken-screen Motorola Edge 20 Fusion ("motonas") as an always-on home server: unrooted Termux, user `u0_a1`, reached only over `ssh motonas` (Tailscale). They need to see, in one SSH command, what the phone is doing: CPU, GPU, memory, network, storage, battery, processes. Today a slow bash script (`~/bin/status-tui`) does a fraction of this.

The same problem exists for every Termux user: on stock Android 8+ an unprivileged app cannot read `/proc/stat`, `/proc/net/*`, `/sys/class/net`, thermal zones or `/sys/block`, so `htop` shows no total CPU, `bpytop` crashes, `btop`/`bottom` come up blank or empty, and Rust `sysinfo` returns zero CPUs. The user's words: this is "the real problem", and the repo should be useful to as many Termux users as possible.

**termtop = a btop-class TUI that works on unrooted Termux with no Shizuku, no ADB-shell bridge, no root.** It finds the telemetry channels an untrusted app *can* still reach and builds btop's panels from them, and it says plainly what Android does not allow.

Success: on motonas, `termtop` gives a btop-like screen (per-core CPU with history, GPU, memory, network throughput, battery power/ETA, process list) using <1% of one core and a few MB of RAM, installs by copying one static binary, and a Termux user with a different phone gets the same panels or a clearly labelled "unavailable".

## 2. Goals, non-goals, anti-goals

**Goals**
- Most btop panels, from unprivileged sources only: CPU (per-core, history, frequency), GPU (Mali counters), memory/swap, network (per-interface rx/tx), storage, battery/power, processes (own UID), plus `--once` and `--json`.
- Lowest possible CPU/RAM; the tool must not be the thing that loads the phone.
- Publishable: MIT, reproducible static build, CI, `SECURITY.md`, README stating Termux limits honestly.
- Works across Termux devices; device-specific paths are discovered, not hard-coded.

**Non-goals**
- Anything needing root, Shizuku, `rish`, or ADB-shell privileges. No optional "privileged mode" in v1.
- Beating btop/bottom on desktop Linux. (Where `/proc/stat` etc. are readable, termtop may use them as a better source; that is a bonus, not a goal.)
- Seeing other users' processes, system-wide disk I/O, SoC/GPU temperature, GPU power or VRAM: Android blocks these for untrusted apps. Show "n/a", never invent.
- Mouse support, themes, config files, plugins, hostname resolution for `--ping`.

**Anti-goals (a failure even if it "works")**
- Showing a number that is a guess without saying so (CPU% from idle counters is approximate; it is labelled `~` and the method is documented).
- Anything that can hang the GPU, reboot the phone, leave the terminal broken, or let process names inject escape codes.
- Leaving files or packages on the phone; `termtop` writes nothing to disk.

## 3. Constraints (measured on motonas as `u0_a1`, kernel 4.14.186, SELinux `untrusted_app_27`)

| Need | Blocked | Reachable channel |
|---|---|---|
| Per-core CPU% | `/proc/stat`, `schedstat`, `vmstat`, `pressure` | `/sys/devices/system/cpu/cpuN/cpuidle/state*/time` (µs idle per state): busy% = 1 − Δ(Σ idle time)/Δwall |
| Per-core instantaneous load (MediaTek kernels only) | most other `rq-stats/*` files | `/sys/devices/system/cpu/rq-stats/cpu_normalized_load`: `cpu(N): load(rel/abs) = R/A`; `R` is load relative to the current clock (0-100). Used only to resolve ambiguous cpuidle ticks |
| CPU frequency | `scaling_governor` | `scaling_cur_freq`, `cpuinfo_max_freq`, `cpufreq/stats/time_in_state` (→ frequency histogram), `cpu_capacity` (big/little) |
| Load, uptime, procs, RAM | `/proc/loadavg`, `/proc/uptime` | `sysinfo(2)`, `/proc/meminfo` |
| Network rx/tx | `/proc/net/*`, `/sys/class/net` | netlink `RTM_GETLINK` (`IFLA_STATS64`); `ip -s link` already works on the phone, so the socket is permitted |
| Interface addresses | — | `ip -o addr` (or `RTM_GETADDR`) |
| Storage | `/proc/diskstats`, `/sys/block`, fs sysfs | `statvfs`; per-own-process I/O from `/proc/<pid>/io` |
| Processes | other UIDs (only ~11 own processes visible) | own-UID `/proc/<pid>/{stat,io,cmdline,status}` |
| GPU | every GPU sysfs/procfs node, `dumpsys` | `/dev/mali0` is `rw-rw-rw- u:object_r:gpu_device` → Mali kbase ioctls (see §5.4) |
| Battery | `power_supply` sysfs | `termux-battery-status` JSON (voltage mV, current µA, charge µAh, %, status, temp) |
| Wi-Fi | — | `termux-wifi-connectioninfo` (SSID `<unknown ssid>` unless location permission granted) |
| Temperatures | thermal zones, hwmon | battery temp only |
| Name resolution | `/etc/resolv.conf` absent (static musl cannot resolve) | IP literals only |

Other facts: `termux-*` calls cost ~0.05-0.08 s CPU and ~0.9 s wall each, so they run on a slow background schedule. Rust spike on the device: 397 KB static musl binary, 356 kB RSS, 2 threads, 12 ms start (Go: 1.9 MB, ~5 MB, 5 threads, 34 ms).

## 4. Approaches considered

1. **Shizuku/`rish` bridge for privileged data** (real `/proc/stat`, net, thermals). Most complete data, but the user rejected it outright, and it excludes most Termux users. *Rejected.*
2. **Parse `top`/`ps`/`ip`/`dumpsys` output.** Needs no unsafe code, but forks per tick (CPU cost), `top` is itself restricted, and `dumpsys` needs the DUMP permission. *Rejected as the main path;* `ip -s link` stays only as a fallback if netlink fails.
3. **Unprivileged native readers in Rust: sysfs/procfs files + netlink + Mali ioctls (chosen).** One static binary, no forks on the 1 s tick, covers every panel above. Cost: some numbers are derived (CPU% from idle residency), the GPU path is driver-specific, and the unsafe surface is real.
4. **Go, Python, or C++.** Go and Python were measured/considered: Go costs 5× the binary and RAM; Python needs a runtime on the phone. *Rejected (Rust 397 KB/356 kB vs Go 1.9 MB/5 MB measured).*

**Decision (user-approved in conversation):** approach 3, Rust, std + `libc` only, `aarch64-unknown-linux-musl`, MIT.

## 5. Design

### 5.1 Architecture (unchanged from rev 3 unless noted)
- Single-threaded UI loop on `poll(2)` over stdin and a self-pipe (SIGWINCH/SIGTERM/SIGHUP/SIGINT); no async runtime.
- Small-stack threads: *sensors* (battery, Wi-Fi, `termux-*` forks), *probes* (loopback services, `--ping`) and, only while GPU counters are on (the default; `--no-gpu` turns them off) and the GPU box is visible, a dedicated *gpu* thread. The GPU thread is separate so a 1-2 s `termux-*` fork (or an 8 s hung one) can never stall the 1 s GPU cadence. Results are published through `Mutex<Option<T>>` and woken by `Condvar` timeouts; the tick thread only reads cached values and cheap files.
- `Command` helper: hard timeout (8 s), stdout bounded to 64 KiB, stderr to null.
- One reused buffer per frame, one `write_all`.
- All `unsafe` in `src/sys.rs` (termios, ioctl, `sysinfo`, `statvfs`, `kill`, `sigaction`, `localtime_r`) and `src/netlink_sys.rs` (**netlink socket**, split out to keep each unsafe file small) and `src/gpu/raw.rs` (**Mali ioctls, `mmap`, `munmap`, `poll`**, behind a mockable trait); every other module is `#![deny(unsafe_code)]`. `gpu/raw.rs` is the only GPU `unsafe`; the rest of `gpu/` (handshake, props, sampler) is safe code tested against a mock, so the risky surface is reviewable in one place.
- Modules (exact file split and responsibilities in the implementation plan's File Structure): `main`, `cli`, `app`, `panic`, `out`, `snapshot`, `sys`, `gpu/`, `sample/` (cpu, mem, battery, proc), `net/` (netlink, rates, cmd, wifi, probes, sensors), `view/` (text, layout, panels, once), `graph`, `input`, `json`.

### 5.2 CPU panel (new method)
- Per core: `busy% = 100 × (1 − Δidle_µs / Δwall_µs)` where `idle_µs` = sum of `cpuidle/state*/time`. Total = mean over online cores weighted equally; also shown per cluster (cores grouped by distinct `cpuinfo_max_freq`; motonas = 6 little + 2 big, `cpu_capacity` 366/1024).
- **Known weakness:** the kernel updates idle time only when a core *exits* an idle state, so a core in one long deep sleep reports no idle time for that interval (looks 100% busy). The sharper form of the problem: a core that is 100% busy (never enters idle) and a core that sleeps the whole interval (never exits idle) both show Δtime = 0 and Δusage = 0, so "carry the previous value" would leave a core stuck at its old reading (80% busy → deep sleep keeps showing 80%; idle → pinned keeps showing 0%). Policy: when `rq-stats/cpu_normalized_load` is readable (MediaTek), an ambiguous interval takes that file's `rel` value for the core (100 for a pinned core, 0 for a sleeping one). Otherwise it carries the previous value for at most 2 consecutive ticks and then reports the core as unknown (`None`, shown `?`). `scaling_cur_freq` was evaluated as a tie-breaker and rejected: cluster clocks are shared, so a sleeping core in a busy cluster would read as busy (§11). The calibration spike (§7, task 1) must explicitly test idle→100%-burn and 100%-busy→sleep transitions and record how many ticks each takes to resolve; clamp to 0-100 and smooth with a short EMA. Values are labelled approximate in the UI and `--json` (`cpu.method: "cpuidle"`).
- Frequency: current clock bars, plus a "time-in-state" histogram from `cpufreq/stats/time_in_state` (delta since start), the closest unprivileged analogue to btop's frequency view.
- If `/proc/stat` *is* readable (other devices, desktop Linux), use it instead and set `method: "proc_stat"`.
- Load: `sysinfo(2)`. MediaTek kernels (the `rq-stats` directory) idle at a load of about 15, a vendor artifact, so that is subtracted by default (`--load-floor` overrides, 0 turns it off). The panel shows `(load - floor) / cores` as a percent, clamped to 0-100; `--once` and `--json` keep the load averages, floor applied.

### 5.3 Network panel (new method)
- Per-interface rx/tx bytes/packets/errors/drops from netlink `RTM_GETLINK` (`IFLA_STATS64`), no fork. A dump with ~25 interfaces spans several `NLM_F_MULTI` datagrams, so the reader loops `recv` until `NLMSG_DONE` with `SO_RCVTIMEO` (1 s) and a total message/byte cap. Addresses come from `RTM_GETADDR` on the same socket every 30 s instead of forking `ip -o addr`; `ip -o addr` stays only as the fallback when netlink is refused. Rates = Δbytes/Δwall with counter-wrap and interface-reset guards.
- Interfaces on motonas: `wlan0`, `tun0` (Tailscale), `ccmni0-20` (cellular, mostly idle; hide interfaces with zero traffic by default, `--all-ifaces` shows them), `lo`, `dummy0`.
- Panel: selected interface (cycle with `n`), rx/tx rate, rx/tx graphs, totals since start and since boot (kernel counters), addresses, Tailscale state (CGNAT address on a `tun*`/`tailscale*` interface), Wi-Fi RSSI/speed/band, SSH session count, optional `--ping` latency, loopback service probes (sshd:8022 by default; more with `--svc`).
- Fallback if netlink is refused on another device: `ip -s link` every 3 s and `ip -o addr` every 30 s (forks; flagged in the UI), then "n/a".

### 5.4 GPU panel (new; counters on by default, `--no-gpu` to turn off)
Spike results on motonas (all as `u0_a1`, GPU idle): `open("/dev/mali0", O_RDWR)` works; `VERSION_CHECK` → kernel interface 11.31; `GET_DDK_VERSION` → `K:r32p1-00bet4(GPL)`; `GET_GPUPROPS` → 723-byte key/value stream (product id `0x9093` = Mali-G57, L2 and tiler config, shader-core mask, thread limits); `HWCNT_READER_SETUP` → reader fd (hwver 5, 5120-byte dumps = 20 blocks × 64 words); `mmap` + `DUMP` + `GET_BUFFER` + `PUT_BUFFER` return a sample per call, timestamps ~1.0 s apart, non-zero counters seen in the job-manager, tiler, L2 and shader blocks. No hang or log noise observed.

Design:
- **Static block:** GPU name from product id, shader core count, L2 size/slices, driver string. Available whenever the node opens *and the driver is whitelisted*, even without `--gpu` counters; for other drivers only the driver string is shown.
- **Live block (default; off with `--no-gpu`):** request a dump each tick *only while the GPU box is visible*; derive utilization % (active cycles / elapsed cycles at the effective clock), effective GPU clock (active cycles / wall), shader/tiler/L2 activity, history graph.
- **Safety rules:** handshake first and refuse to run counters unless the driver string is on a whitelist (v1: `r32p1`), the `VERSION_CHECK` interface is 11.x (observed 11.31) and, once `HWCNT_READER_SETUP` has returned the reader fd, `GET_HWVER` on it equals 5 (otherwise close it at once; `GET_HWVER` is a reader-fd ioctl so it cannot come before setup); an unsupported driver gets only the `VERSION_CHECK`/`SET_FLAGS`/`GET_DDK_VERSION` handshake and the UI shows its driver string, never props or counters; on re-showing the panel the previous-sample baseline is discarded so the first sample after a hide shows no value;  never write to any ioctl beyond version/flags/props/hwcnt reader setup/dump/get/put; hold the reader only while visible and tear it down in order `munmap` → close reader fd → close `/dev/mali0` on hide/exit (under `panic = "abort"` `Drop` does not run, so the kernel releases the fds and mapping when the process dies); if any ioctl returns an unexpected errno, disable the GPU panel for the session and show "GPU: counters unavailable (errno N)"; `poll(POLLIN)` with a short timeout before every `GET_BUFFER` so a quiet driver cannot block; sampling runs on the dedicated *gpu* thread (§5.1), never on the UI or sensors threads.
- **Counter words (resolved by the Task 6 calibration, §11):** block 0 (job manager) word 6 is `GPU_ACTIVE`, a per-interval cycle count. Effective clock = `GPU_ACTIVE` / interval; utilization = that rate against the highest rate seen (seeded to 940 MHz for the Mali-G57), because no cycle counter or readable clock exists. The first dump after (re)starting the reader has no interval and shows no number.
- **GPU processes:** list own-UID processes that hold `/dev/mali0` by `readlink` on `/proc/<pid>/fd/*` only (not `maps`, which can be very large), refreshed every few seconds, not every tick. Verified on motonas: during the calibration both the probe and the OpenCL benchmark were listed.
- **Not available, say so:** GPU temperature, power, VRAM/system GPU memory, other users' GPU clients.

### 5.5 Memory, storage, battery
- Memory/swap/zram from `/proc/meminfo` (saturating arithmetic). Storage via `statvfs` on `--disk` (default `/data`, fall back to `/`). System disk I/O is shown as "n/a"; per-process read/write bytes come from own-UID `/proc/<pid>/io`.
- Battery: rev 3 rules unchanged (units, sentinels, `i32::MIN`, EMA reset, ETA bounds, `status` decides direction). The header shows the direction as an arrow after the percent (▼ draining, ▲ charging, ‖ not charging, ● full; coloured red/yellow under 15/30% when draining, green when charging), in brackets such as `(▲)` when `plugged` says a cable is in (a weak charger can leave `status` at DISCHARGING), then watts and the time to empty/full (`~` while charging); time then watts are the first battery pieces dropped when the header is narrow. Poll every 30 s by default (`--sensor-interval`, minimum 5 s) on the sensors thread.

### 5.6 Processes
- Own-UID only (~11 on motonas), stated in the panel footer. The I/O column is `read_bytes`/`write_bytes` from `/proc/<pid>/io` (storage I/O, not `rchar`/`wchar`); verified readable for all 11 own processes on motonas; an `EACCES` shows `n/a`, never `0 B/s`. Columns: PID, name, state, CPU%, mem, RSS, threads, I/O rate. Sorting `c` (CPU), `m` (memory), `p` (PID), `i` (I/O), filter `/`, tree `t`, pause `space`, `k`/`K` safe kill. Rev 3 rules for PID-tracking cursor, pause semantics, tree roots and cmdline detail stand.
- Process CPU% from `utime+stime` deltas over wall time (exact, unlike the system CPU%).

### 5.7 Layout (btop-like)
```
┌ termtop ── motonas ── 14:02 ── up 18h ── ts:up ── wifi -52dBm ── bat 87% 0.2W ┐
├ CPU ~ 12% ─────────────────────────────┬ GPU Mali-G57 MC3 ──────────────────────┤
│ c0 ██▍      9%  1.2G  ⣀⣀⣤⣶              │ util  ▇▇▁▁▁▁  4%   400MHz (eff)        │
│ ...c7 ██████ 41% 2.0G                   │ tiler 1%  L2 2%                         │
│ little: 1.2G  big: 2.0G  load 0.4       │ r32p1, 3 cores, 512K L2                 │
├ MEM ───────────────────────────────────┬ NET wlan0 ───────────────────────────┤
│ used 3.1G/5.6G  swap 0.1/2.0G           │ ▼ 1.2 MB/s ⣀⣤⣶  ▲ 80 KB/s ⣀⣀⣤         │
│ /data 41G/108G                          │ tun0 100.x.x.x  ssh sessions 2         │
├ PROC (own UID) ────────────────────────────────────────────────────────────────┤
│ PID   NAME          CPU%  MEM   RSS  THR  IO                                    │
└─────────────────────────────────────────────────────────────────────────────────┘
```
Width ≥100: two columns; 60-99: stacked; <60: compact. Height: process table keeps ≥5 rows; drop graphs → net box → storage detail → collapse boxes. 80×24 must still show header, cores, memory, power and 5 processes. 256-color, `NO_COLOR` honored, ANSI-aware width math, re-layout on SIGWINCH.

### 5.8 Output modes and flags
`--once` (bash-compatible 5-line summary; meant to run from `.bashrc` on every SSH login, so it takes a fast path: battery, `sysinfo`, meminfo and `statvfs` only, with no 300 ms CPU window, Wi-Fi command, netlink, probes or GPU), `--json` (snapshot; two CPU samples ~300 ms apart; `null` for anything unavailable, never `0`; adds `cpu.method`, `gpu`, `net.ifaces[]`), plus `--interval` (min 100 ms), `--sensor-interval` (min 5 s), `--name`, `--svc`, `--ping`, `--disk`, `--load-floor`, `--no-cmdline`, `--wifi-details` (JSON only: adds SSID/BSSID **if the OS returns them**; never prompts for or grants a permission), `--gpu`, `--all-ifaces`, `--version`, `--help`.

### 5.9 Security
Rev 3's nine items stand (terminal-injection `clean()`, safe kill with ancestor/`sshd*` protection and start-time recheck, no cmdline in table/JSON, privacy of BSSID/SSID, bounded reads, panic-hook terminal restore with `RAW_ENTERED` guard, IP-literal `--ping`, release hygiene, hardened command strings). Changes:
- The Shizuku rule (item 9) is deleted; there is no privileged mode.
- New: the **unsafe-surface rule**. `unsafe` only in `sys.rs`, `netlink_sys.rs` and `gpu/raw.rs`; every ioctl number and struct size has a unit test (size and `_IOC` encoding) and a comment citing the kbase header version; `gpu/` is gated by the driver whitelist and `--gpu`.
- New: netlink input is untrusted-length data: validate `nlmsg_len`, attribute lengths and alignment before slicing; cap total message size.
- `clean()` also covers interface names from the kernel.

### 5.10 Efficiency
Tick reads only small files plus one netlink `recv` and (unless `--no-gpu`) one counter dump; no forks. `termux-*` and `ip` run on the slow schedule (battery 30 s, Wi-Fi 60 s, addresses 90 s, ping 5 s; all scale with `--sensor-interval`). The screen refreshes every 2 s by default (`--interval`). Release profile `opt-level="s"`, LTO fat, codegen-units 1, `panic="abort"`, strip. Targets: binary < 1 MB, RSS < 4 MB, idle CPU < 1% of one core including children. Measured on-device before release; intervals adjusted if missed.

**Measured on motonas (Task 13).** CPU is `utime+stime+cutime+cstime` of the process over a 60 s window, as a share of one core; `status-tui` is the bash script it replaces.

| | binary | VmRSS / VmHWM | CPU, one core |
|---|---|---|---|
| `status-tui` (bash) | n/a | 4.5 MB | about 70% |
| termtop, first build, 1 s / 10 s | 725 KB | 0.9 MB | 3.1% |
| termtop after the sampling fixes, 1 s / 10 s | 725 KB | 0.9 MB | 1.7% (1.2% main thread, 0.5% children) |
| **termtop, shipped defaults 2 s / 30 s** | **725 KB** | **0.90 / 0.98 MB** | **0.85% (0.67% main thread, 0.18% children)** |

Why the first build missed: one sampling tick cost about 22 ms of CPU because it runs once a second on a core that has gone back to sleep (the same code in a tight loop takes 3 ms). Cold costs on this phone: 88 sysfs files 7 ms through open+read+close against 1 ms with `pread` on kept handles; listing `/proc` 6 ms (the kernel walks every process on the system for the 11 that are ours); the netlink link dump 2.5 ms; drawing a frame 2 ms. The fixes: one `read` per small file, sysfs/procfs files kept open and read with `pread`, cpuidle states listed once, `cpufreq/stats/time_in_state` no longer read (no panel shows the frequency histogram yet), the process list rescanned every 3 s with a pid that stops answering dropping out at once. The `--interval 1s --sensor-interval 10s` pair still costs 1.7%, so the defaults were raised to the 0.85% pair (btop's own default refresh is 2 s); both stay flags.

Functional pass over a real SSH pty: `q` exits 0, Ctrl-C 130, `kill -TERM` 143, a dropped session leaves no process, resize redraws at the new size, and the terminal is restored every time. `--once` matches `uptime`, `df` and `termux-battery-status`; `--json` matches `df` and `termux-battery-status`; `--gpu` returns live Mali counters.

### 5.11 Build and release
`aarch64-unknown-linux-musl`, static, `rust-lld`, `Cargo.lock` committed, `--locked`. CI: fmt, clippy `-D warnings`, test, `cargo audit`, `cargo deny` (only `libc`), pinned actions, checksums, provenance, `SECURITY.md`. README states what Android blocks. Crate-name availability checked before publishing.

## 6. Deliberate calls made by me (not the user's; flag if wrong)
- Idle-hide of cellular `ccmni*` interfaces by default; `n` cycles the selected interface.
- ~~GPU counters are opt-in~~ Changed 2026-12-07 at the user's request: counters are on by default (`--no-gpu` turns them off). The driver whitelist still protects other devices: an unknown driver gets only its name.
- `--json` is a snapshot, not a stream.
- Per-process I/O column uses `/proc/<pid>/io` read/write bytes, not block-level I/O.
- Whitelist-only GPU driver strategy: unknown drivers get static info or nothing, never counters.

## 7. Plan-ordering requirement (first tasks, before any UI work)
Three verification spikes decide design details; the implementation plan must put them first and have each end in a go/no-go result recorded in this document:
1. **CPU calibration:** duty-cycle burners (0/25/50/75/100%) pinned with `taskset`; compare cpuidle-derived busy% to the known load; tune ambiguity handling and smoothing; if error stays > ~10 points, change the label from `~` to "estimate" and widen smoothing.
2. **GPU calibration:** identify `GPU_ACTIVE` and cycle words under real GPU load (needs a GPU workload on the phone, see open questions); confirm utilization tracks load.
3. **Netlink from Rust:** `RTM_GETLINK` dump with `IFLA_STATS64` as `u0_a1`; confirm counters match `ip -s link`; confirm wrap handling.

Spike binaries are throwaway; each deployed file is removed from the phone afterwards and the baseline in the cleanup memory (95 packages, `$HOME` listing) re-verified.

## 8. Verification
- Unit tests: rev 3 list, plus cpuidle delta/ambiguity logic, netlink message parser (including truncated/oversized/hostile buffers), ioctl number/size encoding, hwcnt block parsing, rate math with counter wrap.
- Security tests: rev 3 list, plus GPU whitelist refusal, ioctl errno path disables the panel, reader closed on exit and on panic.
- On device: real SSH PTY, clean exit on `q`/Ctrl-C/SIGTERM/dropped SSH, resize, `--once`/`--json` vs `termux-battery-status`, `df`, `uptime`, `ip -s link`; CPU, RSS and binary size meet targets; phone matches the cleanup baseline afterwards.

## 9. Left to the builder
Exact bar/graph glyph choices and colors, key bindings beyond those listed, internal buffer sizes, ring-buffer lengths, the smoothing constants once calibrated, and the file-level split inside each module.

## 10. Decisions from the user (2026-12-06)
1. **GPU calibration workload: approved.** The user allows a GPU workload (their llama-server with Vulkan/OpenCL, or another test app) on motonas for about a minute during calibration. It must be stopped and removed afterwards, and the phone re-checked against the cleanup baseline.
2. **Wi-Fi SSID: deferred to the next release.** v1 shows RSSI, speed and band only, and a hint when the SSID is `<unknown ssid>`. No permission is granted on the phone. Tracked as feature request https://github.com/anubhav4sachan/termtop/issues/1.
3. **CPU% accuracy fallback: publish as "estimate".** If cpuidle-derived CPU% is off by more than ~10 points after calibration, ship it labelled "estimate" with the method documented, not hidden.

## 11. Spike results (2026-12-06, motonas, Task 2)

**CPU calibration.** The shipped sampler (`sample::cpu`, cpuidle + `rq-stats` tie-break, `CPU_EMA = 0.5`, 1 s tick) was run on the phone against a duty-cycle burner pinned with `taskset` to little core 2 (100 ms period), sampler pinned to core 7. Mean busy% of core 2 over ticks 3-12:

| Burner duty | Measured mean | Unknown ticks |
|---|---|---|
| 0% | 1.8 | 0 |
| 25% | 25.1 | 0 |
| 50% | 49.4 | 0 |
| 75% | 73.8 | 0 |
| 100% | 100 | 0 |

- **Target core error: 0.2-1.8 points.** Idle cores that sleep for long stretches are noisier because the kernel adds a sleep's residency only when the core wakes: with the system idle, non-target cores read a mean of 4-11% against a true ~2-3% (isolated spikes up to 30-50%). Mean absolute error over all cores and scenarios was 4-6 points (offline replay of 4 traces, 592 ticks), under the 10-point bar, so the UI keeps the `~` label; "estimate" wording is not needed (user decision 3).
- **Ambiguity (the review's concern is real).** At 100% burn `Δtime = Δusage = 0`, identical to a core in one long sleep. With the carry-2-then-unknown policy alone, a pinned core showed unknown for the whole burn (5% of all ticks unknown across scenarios). `scaling_cur_freq` does not disambiguate (cluster-wide clock; offline replay got worse, MAE 8.8-10.5 in the transition trace versus 5.4). The MediaTek `rq-stats/cpu_normalized_load` file does: pinned core reads 100, sleeping core 0, so unknown ticks drop to 0%. Other devices without that file keep the carry-then-unknown policy.
- **Transitions.** Idle to 100% burn: the first tick already reads the new load via the tie-break (unknown with carry-only). 100% burn to idle: 100, 98, 50, 25, 13, 7, 4 over the following seconds with EMA 0.5 (about 3 ticks to resolve). EMA 0.3 was slower (35% after 3 ticks) for a ~0.5 point accuracy gain, so 0.5 stays.
- **Not adopted:** windowed averaging over N ticks (N=3-5) lowers noise by about 1 point but delays response by N seconds; `rel`-only readings (instantaneous) alias with duty cycles (MAE 15-40 on duty-cycled loads).
- **Per-core data cost:** one read of `cpu_normalized_load` plus 2-3 small files per core per tick; no forks.

**Netlink (Task 3).** `RTM_GETLINK` and `RTM_GETADDR` dumps are permitted for `u0_a1` on Android 12 / kernel 4.14 (no fallback to `ip` needed here). The link dump is 4 datagrams (about 43 KB, 34 interfaces), the address dump 3.
- Counters from `IFLA_STATS64` equal `ip -s link` byte-for-byte on all 34 interfaces (snapshots taken before and after the `ip` call; `ip`'s values lay between them, and nothing moved in that second).
- The 10 addresses (IPv4 and IPv6, including `tun0`'s `/32` point-to-point address) equal `ip -o addr`. On point-to-point links `IFA_LOCAL` is our address and `IFA_ADDRESS` the peer, so the parser prefers `IFA_LOCAL`.
- Rates under load: a 60 MB pull over SSH (23.3 s, about 2.6 MB/s sustained) showed `tun0` tx at 2.4-3.2 MB/s while active, and 0 to a few KB/s when idle; the first sample is `None`.
- Test fixtures (`tests/fixtures/rtm_getlink.bin`, `rtm_getaddr.bin`) are real captures, with every MAC and IP address rewritten to documentation values (`100.64.0.7`, `192.168.1.10`, `2001:db8::`, locally administered MACs).

**GPU calibration (Task 6).** Workload: `clpeak` (OpenCL) on the Mali-G57 MC3 (r32p1), 100 s trace sampled once a second through the shipped `gpu` module: 15 s idle, about 45 s of load, idle again. The user's llama-server could not be used: llama.cpp's Vulkan backend requires Vulkan 1.2 and this driver offers 1.1, so it falls back to the CPU (its OpenCL backend targets Adreno only).
- **`GPU_ACTIVE` = block 0, word 6.** Zero at idle (the GPU is power-gated, so every counter reads 0), 87 M in the second the GPU powered up late, 914-964 M when saturated. Across 43 busy seconds the rate (`word 6` / interval) had median 938 MHz, 90th percentile 941.5, maximum 943.1; partial seconds scale sensibly (a kernel pause read 76%). Words 18 and 21 of block 0 and words 22/26/27 of the shader blocks track it within 1%; `IRQ_ACTIVE` (word 7) is 0.08% of it.
- **Word 0 of every block is a free-running 13 MHz timer** that only runs while the GPU is powered (0 at idle, restarts at a power cycle). It is not a cycle count and is not used.
- **No clock source.** `/sys/class/devfreq`, `/proc/gpufreq/*` and the kbase sysfs nodes are all permission-denied for `u0_a1`, and the DDK's own max-frequency property reads a bogus 5 MHz (as does `clinfo`). So `eff_mhz` = active cycles per second, and `util_pct` = `eff_mhz` / highest value seen, seeded with 940 MHz for product `0x9093`. Cost of this choice: on another GPU the first busy second reads 100% until a higher rate is seen, and a GPU whose real maximum is below its seed never reads 100%. The UI labels it `~`.
- **GPU clients.** `/proc/<pid>/fd` showed the probe and `clpeak` while they ran; own-UID only, as designed.
- **Phone state.** The calibration installed `clpeak`, `clinfo` and OpenCL packages (plus the abandoned llama.cpp Vulkan attempt); all were purged and the package list diffed identical to the baseline (95 packages, same versions) before this was written. Real dumps used by the tests: `tests/fixtures/gpu_dumps.txt`.

## 12. Changes after the first on-device run (2026-12-07, user requests)
- GPU live counters are on by default; `--no-gpu` turns them off, `--gpu` is still accepted.
- Load is shown as a percent of capacity, with the MediaTek idle floor of 15 applied automatically.
- A cluster shares one clock (checked on the phone: `related_cpus` 0-5 and 6-7, one `mt-cpufreq` domain each), so the current and maximum clock (`1.2G/2.0G`, current only when the box is narrow) are shown once per cluster, on its first online core; the other cores keep the same blank space and show only their own usage; the GPU shows its effective clock against the peak it has reached (`400/940MHz`).
- The net box opens on the first real interface, loopback last; the footer drops key hints whole instead of cutting one mid-word.
