//! Panic hook: restore the terminal, report on stderr, exit 2.
//!
//! Under `panic = "abort"` unwinding never happens, so the hook itself must leave the
//! terminal usable. It runs on whichever thread panicked.

use std::io::Write;

pub fn install() {
    std::panic::set_hook(Box::new(|info| {
        // Restore first so the message lands on the normal screen, not the alternate one.
        crate::out::with_stdout_try_lock(crate::sys::restore_terminal);
        let _ = writeln!(std::io::stderr(), "termtop: internal error: {info}");
        std::process::exit(2);
    }));
}
