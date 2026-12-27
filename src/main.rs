mod app;
mod cli;
mod collect;
mod controls;
#[cfg(test)]
mod fuzz;
mod gpu;
mod graph;
mod input;
mod json;
mod kill;
mod modes;
mod net;
mod netlink_sys;
mod out;
mod panic;
mod sample;
mod snapshot;
mod sys;
#[cfg(test)]
mod testutil;
mod view;

fn main() {
    panic::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = cli::parse_args(&args).unwrap_or_else(|e| {
        eprintln!("termtop: {e}");
        std::process::exit(1);
    });
    if cfg.help {
        std::process::exit(modes::help());
    }
    if cfg.version {
        std::process::exit(modes::version());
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
    let code = match (cfg.once, cfg.json) {
        (true, _) => modes::once(&cfg),
        (_, true) => modes::json(&cfg),
        _ => app::run(&cfg),
    };
    std::process::exit(code);
}
