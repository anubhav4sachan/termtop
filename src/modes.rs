//! The non-interactive modes: `--once`, `--json`, `--version`, `--help`. Output goes through
//! `out::write_all`, so a reader that went away (`| head`) is a quiet exit 0, never a panic.

use crate::cli::{Config, USAGE};
use crate::out::{self, WriteError};
use crate::snapshot::{take_once, take_snapshot, to_json, Deps};
use crate::view::once::once_text;

fn emit(text: &str) -> i32 {
    match out::write_all(&mut std::io::stdout(), text.as_bytes()) {
        Ok(()) | Err(WriteError::Closed) => 0,
        Err(WriteError::Io(e)) => {
            eprintln!("termtop: write: {e}");
            1
        }
    }
}

pub fn help() -> i32 {
    emit(USAGE)
}

pub fn version() -> i32 {
    emit(&format!("termtop {}\n", env!("CARGO_PKG_VERSION")))
}

/// The five-line summary, from the fast path (no CPU window, no Wi-Fi, no netlink, no GPU).
pub fn once(cfg: &Config) -> i32 {
    let deps = Deps::real(cfg);
    emit(&once_text(&take_once(cfg, || (deps.battery)())))
}

/// One JSON line.
pub fn json(cfg: &Config) -> i32 {
    emit(&format!("{}\n", to_json(&take_snapshot(cfg))))
}
