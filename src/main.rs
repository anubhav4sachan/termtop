// Stub until Task 11 wires the modules together; sys.rs is not called yet.
#![allow(dead_code)]

mod gpu;
mod graph;
mod json;
mod net;
mod netlink_sys;
mod out;
mod panic;
mod sample;
mod sys;
mod view;

fn main() {
    panic::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    // Hidden test hooks (not in --help): the pty/exit-code tests in tests/panic_restore.rs.
    if has("--selftest-panic") || has("--selftest-panic-thread") {
        let _raw = (!has("--json")).then(|| {
            let raw = sys::RawMode::enter().expect("selftest needs a tty on stdin");
            let _ = out::write_all(&mut std::io::stdout(), b"\x1b[?1049h\x1b[?25l");
            raw
        });
        if has("--selftest-panic-thread") {
            let _ = std::thread::spawn(|| panic!("selftest panic")).join();
        }
        panic!("selftest panic");
    }
}
