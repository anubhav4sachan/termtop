// Stub until Task 11 wires the modules together; sys.rs is not called yet.
#![allow(dead_code)]

mod app;
mod cli;
mod controls;
mod gpu;
mod graph;
mod input;
mod json;
mod kill;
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
    let cfg = cli::parse_args(&args).unwrap_or_else(|e| {
        eprintln!("termtop: {e}");
        std::process::exit(1);
    });
    if cfg.help {
        let _ = out::write_all(&mut std::io::stdout(), cli::USAGE.as_bytes());
        return;
    }
    // Hidden test hooks (not in --help): the pty/exit-code tests in tests/panic_restore.rs.
    if cfg.selftest != cli::Selftest::None {
        let _raw = (!cfg.json).then(|| {
            let raw = sys::RawMode::enter().expect("selftest needs a tty on stdin");
            let _ = out::write_all(&mut std::io::stdout(), b"\x1b[?1049h\x1b[?25l");
            raw
        });
        if cfg.selftest == cli::Selftest::PanicThread {
            let _ = std::thread::spawn(|| panic!("selftest panic")).join();
        }
        panic!("selftest panic");
    }
    if cfg.json {
        eprintln!("termtop: --json arrives with the snapshot task");
        std::process::exit(1);
    }
    std::process::exit(app::run(&cfg));
}
