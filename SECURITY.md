# Security policy

## Reporting a vulnerability

Please report it privately through GitHub:
<https://github.com/anubhav4sachan/termtop/security/advisories/new>
Do not open a public issue for a vulnerability. Expect an acknowledgement within a week.
Only the latest release is supported.

## What termtop does and does not do

- Runs as the invoking user. No root, no Shizuku, no `su`, no privilege change.
- Writes no files, opens no listening sockets, has no config file, no telemetry and no update check.
- Runs only fixed commands without a shell (`termux-battery-status`, `termux-wifi-connectioninfo`, `ip`,
  `date` once at start-up when the time zone cannot be read directly, and `getprop ro.product.model` once
  when the host name is only `localhost`).
  Their output is capped at 64 KiB and a command is killed after its timeout (5 s for the sensors).
- Probes loopback services, plus one IP literal if you pass `--ping`.
- Reads only files you can already read. Every read is bounded.
- Cleans every string that comes from outside (process names, command lines, interface names,
  SSIDs) of control characters before it reaches the terminal, so a hostile process name cannot
  inject escape sequences.
- `k` / `K` ask for confirmation, refuse PID 1 and termtop itself, require typing the name for
  its ancestors, any `sshd*` and the Termux
  app (`com.termux`), and re-check the process start time before sending the signal.
- `--json` leaves out command lines, SSID and BSSID unless `--wifi-details` is given.
- A panic or fatal signal restores the terminal; a panic exits with code 2.

## The unsafe surface

The crate sets `unsafe_code = "deny"`. Exactly three files opt back in, and there is no other
`unsafe` anywhere:

| File | Why |
|---|---|
| `src/sys.rs` | termios, `ioctl` for window size, `sysinfo`, `statvfs`, `kill`, `sigaction`, `localtime_r` |
| `src/netlink_sys.rs` | the netlink socket (`RTM_GETLINK`, `RTM_GETADDR`) |
| `src/gpu/raw.rs` | Mali kbase ioctls, `mmap`, `munmap`, `poll` on `/dev/mali0` (live counters unless `--no-gpu`; the static GPU line always) |

Netlink replies are treated as untrusted: lengths, attribute sizes and alignment are checked
before any slice is taken, and the total size is capped. The GPU path is gated by a driver
whitelist (Mali r32p1 only), issues only version, flags, properties and counter-reader ioctls, and any
unexpected error disables the GPU panel for the session.

## Supply chain

One dependency, `libc`. CI runs `cargo audit` and `cargo deny` (which fails on any other crate),
builds with `--locked`, and pins every GitHub Action by commit SHA. Releases are built in CI from a
tag, with a SHA256 and a build-provenance attestation.
