//! Test-only helpers.

use std::ops::Deref;
use std::path::{Path, PathBuf};

/// The repository root for fixtures. `TERMTOP_TEST_ROOT` overrides the compile-time path so a
/// cross-compiled test binary can run on another machine (copy `tests/fixtures` there).
pub fn manifest_dir() -> PathBuf {
    std::env::var_os("TERMTOP_TEST_ROOT")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
}

/// A path under the temp directory that is cleared before use (a crashed earlier run with the
/// same pid cannot leak into this one) and removed on drop, so a failing test cleans up too.
pub struct TmpPath(PathBuf);

impl TmpPath {
    pub fn new(name: &str) -> TmpPath {
        let p = std::env::temp_dir().join(format!("termtop-{}-{name}", std::process::id()));
        clear(&p);
        TmpPath(p)
    }
}

fn clear(p: &Path) {
    let _ = if p.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    };
}

impl Drop for TmpPath {
    fn drop(&mut self) {
        clear(&self.0);
    }
}

impl Deref for TmpPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TmpPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tmp_path_is_cleared_first_and_removed_on_drop_even_after_a_panic() {
        let name = "testutil-guard";
        let p = std::env::temp_dir().join(format!("termtop-{}-{name}", std::process::id()));
        std::fs::write(&p, "stale from an earlier run").unwrap();
        let t = TmpPath::new(name);
        assert!(!t.exists(), "stale content must not survive new()");
        std::fs::write(&t, "x").unwrap();
        let caught = std::panic::catch_unwind(move || {
            let _held = t; // dropped while unwinding
            panic!("a failing test");
        });
        assert!(caught.is_err());
        assert!(!p.exists(), "the file outlived a panicking test");
        // directories too
        let d = TmpPath::new("testutil-dir");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        let dp = d.to_path_buf();
        drop(d);
        assert!(!dp.exists());
    }
}
