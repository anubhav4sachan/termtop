# Document Review: `PLAN_v1.md`, `2026-12-06-termtop-design.md`, & `2026-12-06-termtop-v1.md`

Review of the current planning and specification documents:
- `docs/PLAN_v1.md` (Rust, rev 3)
- `docs/superpowers/specs/2026-12-06-termtop-design.md` (Design v1)
- `docs/superpowers/plans/2026-12-06-termtop-v1.md` (Implementation Plan)

---

## 1. Status of Prior Review Findings

All findings from all prior review rounds are now resolved:
- **Task 1 (`RAW_ENTERED` race):** `RawMode::enter_fd` does not touch global `RAW_ENTERED`.
- **Task 2 (`cpu0/online`):** Missing `online` file is treated as online (`true`); `"0"` is offline; missing `cpuidle/` yields `busy_pct = None`.
- **Task 3 (`RTM_GETADDR` & `parse_addrs`):** `DumpKind::Addrs` sends an 8-byte `ifaddrmsg` (`ifa_family = AF_UNSPEC`), and `parse_addrs(buf, names)` resolves interface names from `LinkStats.index`.
- **Task 6 (`gpu/`):** `RawGpu: Send`, opaque `MappedBuf` + bounds-checked `read_mapped` keep all pointers/`unsafe` inside `src/gpu/raw.rs` (`gpu_and_rawgpu_are_send`, `read_mapped_out_of_range_is_err_not_ub`); handshake order (`HWCNT_READER_SETUP` → `GET_HWVER == 5`), `RawGpu::open`, `Unsupported` skipping `GET_GPUPROPS`, and baseline reset on re-show are aligned. *(Implementation detail: keep `MappedBuf` non-`Copy`/non-`Clone` so `munmap` consumes ownership and prevents use-after-unmap.)*
- **Task 8 (`out.rs`, `panic.rs`, `text.rs`):** `out::write_all` handles `BrokenPipe`/`EIO`/`ECONNRESET`, `with_stdout_try_lock` avoids panic-hook deadlocks, and `trunc()` is SGR-aware.
- **Task 11 (`kill_check`):** Takes `proc_root: &Path` to walk `/proc/<pid>/stat` directly.
- **Task 12 (`take_once`, `take_snapshot`, `cli`, timezone):** Fast `--once` path avoids the 300 ms CPU window and unused forks; `--json` runs netlink/probes/GPU in parallel; `--selftest-panic` is accepted; `date +%z` is gated cleanly.

---

## 2. Remaining Findings

None.

---

## 3. Verdict

`docs/PLAN_v1.md`, `docs/superpowers/specs/2026-12-06-termtop-design.md`, and `docs/superpowers/plans/2026-12-06-termtop-v1.md` are internally consistent, aligned on module boundaries and safety invariants, and ready for execution starting with Task 1.
