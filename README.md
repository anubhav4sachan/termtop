# termtop

A btop-style system monitor for **unrooted Termux**: no root, no Shizuku, no ADB bridge.
One static binary (about 725 KB), under 1 MB of RAM, under 1% of one core.

On stock Android 8+ an ordinary app cannot read `/proc/stat`, `/proc/net/*`,
`/sys/class/net`, the thermal zones or `/sys/block`. So `htop` shows no total CPU, `bpytop`
crashes, `btop` and `bottom` come up empty, and Rust's `sysinfo` reports zero CPUs.
termtop finds the channels an untrusted app *can* still reach and builds the panels from them.
Where Android gives no data it prints `n/a`; it never invents a number.

```
┌ termtop ── myphone ── 14:02 ── up 18h ── ts:up ── wifi -52dBm ── bat 87% ▼ 0.2W ┐
├ CPU ~ 12% ──────────────────────────┬ GPU Mali-G57 ───────────────────────────┤
├ MEM ────────────────────────────────┬ NET wlan0 ──────────────────────────────┤
├ PROC (own UID only) ────────────────────────────────────────────────────────────┤
```

## Install

termtop is one file. Build it on any machine and copy it over:

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release --locked --target aarch64-unknown-linux-musl   # links with rustup's rust-lld (.cargo/config.toml)
scp target/aarch64-unknown-linux-musl/release/termtop phone:bin/termtop
```

Release builds carry a SHA256 and a build-provenance attestation
(`gh attestation verify termtop-aarch64-linux-musl --repo anubhav4sachan/termtop`).
It writes no files, opens no listening sockets and has no config or telemetry.

For a short summary on every login, put this in `~/.bashrc`:

```sh
termtop --once --name myphone
```

## What Android blocks, and what termtop uses instead

| Panel | Android blocks | termtop reads | Notes |
|---|---|---|---|
| CPU per core | `/proc/stat` | `cpuidle/state*/time` | Derived, shown as `~` (see below) |
| CPU frequency | governor | `scaling_cur_freq`, `cpuinfo_max_freq` | Clusters grouped by max clock. A cluster shares one clock, so it is shown once per cluster, on its first core (`500M/2.0G`), and every core row shows its own usage |
| Load, uptime | `/proc/loadavg` | `sysinfo(2)` | Shown as a percent of the cores; the 15 that MediaTek idles at is subtracted automatically (`--load-floor` overrides) |
| Memory, swap | nothing | `/proc/meminfo` | |
| Network rx/tx | `/proc/net`, `/sys/class/net` | netlink `RTM_GETLINK` | Exact counters, same as `ip -s link` |
| Addresses | nothing | netlink `RTM_GETADDR` | `ip -o addr` fallback |
| Storage | `/proc/diskstats` | `statvfs` | Used space matches `df`; no system disk I/O |
| Processes | other users' | own-UID `/proc/<pid>` | Only your own (about 11 on a phone) |
| GPU | every sysfs node | Mali kbase ioctls on `/dev/mali0` | On by default, `--no-gpu` turns it off; see below |
| Battery | `power_supply` sysfs | `termux-battery-status` | Needs the Termux:API app. Header arrow: ▼ draining, ▲ charging, ‖ not charging, ● full; `(▲)` in brackets means a cable is in |
| Wi-Fi | nothing | `termux-wifi-connectioninfo` | RSSI, speed, band; SSID is not shown (issue #1) |
| Temperatures | thermal zones | battery only | CPU, GPU and SoC temperature are `n/a` |
| Names | no `resolv.conf` | IP literals | `--ping` takes an IP, not a host name |

## CPU percentages are approximate

Android hides `/proc/stat`, so termtop computes busy% from how long each core sat in idle
states (`1 - Δidle / Δwall`). The kernel books a sleep only when the core wakes, so this is
noisier than a real counter. Calibrated on a Mali-G57 / MT6853 phone against a duty-cycle
burner: 0.2 to 1.8 points of error on a loaded core, and 4 to 6 points mean absolute error
across all cores on an idle system (spikes up to 30 to 50 points on a sleeping core).
That is why the panel says `CPU ~`. On devices where `/proc/stat` is readable, termtop uses it
instead and `--json` reports `"method": "proc_stat"`. Process CPU% is exact.

## GPU

termtop opens `/dev/mali0` (world-writable on the tested phone), checks the driver
string, and reads hardware counters: utilisation, effective clock, shader, tiler and L2
activity, plus which of your processes hold the GPU. The only driver on the whitelist is
Mali **r32p1** (kbase interface 11.x, hardware counters v5, Mali-G57 tested). For any other
driver termtop shows the driver string and nothing else. Utilisation is measured against the
highest clock seen, since no readable clock exists, so it is marked `~`.
With `--no-gpu` only the static GPU line (name, cores, L2) shows. The effective clock is shown against
the highest clock seen (a calibrated 940 MHz to start with), because the real maximum is not readable.

## Usage

```
termtop [options]
  --interval D         screen refresh (default 2s, minimum 100ms)
  --sensor-interval D  battery poll; wifi and addresses poll at 2x and 3x (default 30s, minimum 5s)
  --svc name:port,...  services to probe on loopback (default sshd:8022; empty list turns them off)
  --ping IP:PORT       probe latency to an IP literal (off by default)
  --no-cmdline         never read process command lines
  --no-gpu             do not read the live Mali GPU counters (they are on by default)
  --all-ifaces         also list interfaces that never carried traffic
  --name NAME          name shown in the header and --once (default: the host name, or the device
                       model when Android only reports `localhost`)
  --disk PATH          filesystem for the storage line (default /data, falls back to /)
  --load-floor N       subtract N from the load averages (default: 15 on MediaTek, else 0)
  --once               print a 5-line summary and exit
  --json               print one snapshot as JSON and exit
  --wifi-details       with --json: add SSID and BSSID if Android returns them
  -V, --version        print the version
  -h, --help           this text
```

Keys: `q` quit, `space` pause, `c` `m` `p` `i` sort by CPU, memory, PID, I/O, `/` filter,
`t` tree, `↑` `↓` select, `k` / `K` SIGTERM / SIGKILL (asks first), `n` next interface.

`--json` prints `null` for anything unavailable, never `0`, and leaves out command lines,
SSID and BSSID unless you pass `--wifi-details`.

## Cost

Measured on a Motorola Edge 20 Fusion (MT6853, Android 12), CPU including child processes
over 60 s: the bash script termtop replaced used about 70% of one core and 4.5 MB; termtop
with the default 2 s refresh and 30 s sensor interval uses 0.85% and 0.90 MB. At
`--interval 1s --sensor-interval 10s` it costs 1.7%.

## Security

See [SECURITY.md](SECURITY.md). Terminal output is stripped of control characters, `k`
refuses PID 1 and itself, makes you type the name of its ancestors, any `sshd*` and the Termux app, and every read is
bounded. The cursor stays on the top row until you move it.

## Roadmap

Wi-Fi SSID display needs the location permission and is tracked in
[issue #1](https://github.com/anubhav4sachan/termtop/issues/1). Not planned: root or Shizuku modes,
mouse, themes, config files.

## License

MIT, see [LICENSE](LICENSE). Design and measurements:
[docs/superpowers/specs/2026-12-06-termtop-design.md](docs/superpowers/specs/2026-12-06-termtop-design.md).
