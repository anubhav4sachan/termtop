//! Safe-kill rules: what may be signalled, what needs the name typed, and the pid-reuse recheck.

use crate::sample::proc::{parse_stat, Proc};
use std::collections::HashSet;
use std::path::Path;

/// Longest ancestor chain we follow.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillVerdict {
    /// Never allowed; the text says why.
    Refuse(&'static str),
    /// A y/N prompt is enough.
    Confirm,
    /// The user must type the process name (it keeps us or our ssh session alive).
    TypeName,
}

/// Our own ancestors, read straight from `<proc_root>/<pid>/stat` (never from a sampled,
/// possibly filtered or paused process list): `me`'s parent, its parent, and so on.
fn ancestors(me: u32, proc_root: &Path) -> HashSet<u32> {
    let mut seen = HashSet::new();
    let mut pid = me;
    for _ in 0..MAX_DEPTH {
        let Some(stat) = crate::sample::read::read_bounded_max(
            &proc_root.join(pid.to_string()).join("stat"),
            4096,
        ) else {
            break;
        };
        let Some(ppid) = parse_stat(&stat).map(|s| s.ppid) else {
            break;
        };
        if ppid == 0 || !seen.insert(ppid) {
            break;
        }
        pid = ppid;
    }
    seen
}

/// Android's Termux app process: killing it takes sshd and every session with it, and it is not
/// one of our ancestors (sshd detaches to pid 1).
const TERMUX_APP: &str = "com.termux";

/// PID 1, pid 0 and ourselves are refused. Our ancestors (the shell, tmux, sshd that carry
/// this session) and anything named `sshd*` (OpenSSH 9.8+ `sshd-session` hangs off pid 1 under
/// tmux, so the walk alone would miss it) need the name typed; everything else a y/N.
pub fn kill_check(target: &Proc, me: u32, proc_root: &Path) -> KillVerdict {
    if target.pid == 0 || target.pid == 1 {
        return KillVerdict::Refuse("refusing to signal pid 1");
    }
    if target.pid == me {
        return KillVerdict::Refuse("refusing to kill termtop itself");
    }
    if target.name.starts_with("sshd")
        || target.name == TERMUX_APP
        || ancestors(me, proc_root).contains(&target.pid)
    {
        return KillVerdict::TypeName;
    }
    KillVerdict::Confirm
}

/// Re-reads the target's start time and only then signals it, so a recycled pid is never hit.
pub fn send_kill(proc_root: &Path, target: &Proc, sig: i32) -> Result<(), String> {
    let pid = i32::try_from(target.pid).map_err(|_| "pid out of range".to_string())?;
    let stat = crate::sample::read::read_bounded_max(
        &proc_root.join(target.pid.to_string()).join("stat"),
        4096,
    )
    .ok_or("process is gone")?;
    let now = parse_stat(&stat).ok_or("cannot read the process")?;
    if now.start_ticks != target.start_ticks {
        return Err("pid was reused by another process; nothing signalled".into());
    }
    crate::sys::kill(pid, sig).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    struct Tree(PathBuf);
    impl Tree {
        fn new(name: &str) -> Tree {
            let p =
                std::env::temp_dir().join(format!("termtop-kill-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Tree(p)
        }
        fn add(&self, pid: u32, comm: &str, ppid: u32, start: u64) {
            let d = self.0.join(pid.to_string());
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join("stat"),
                format!("{pid} ({comm}) S {ppid} 1 0 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 {start} 1000000 10 0\n"),
            )
            .unwrap();
        }
    }
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn proc(pid: u32, ppid: u32, name: &str, start: u64) -> Proc {
        Proc {
            pid,
            ppid,
            name: name.into(),
            state: 'S',
            cpu_pct: None,
            rss_kb: 0,
            threads: 1,
            start_ticks: start,
            io_read_bps: None,
            io_write_bps: None,
        }
    }

    #[test]
    fn kill_refuses_pid1_and_self() {
        let t = Tree::new("refuse");
        t.add(1, "init", 0, 1);
        t.add(100, "termtop", 1, 5);
        assert!(matches!(
            kill_check(&proc(1, 0, "init", 1), 100, &t.0),
            KillVerdict::Refuse(_)
        ));
        assert!(matches!(
            kill_check(&proc(100, 1, "termtop", 5), 100, &t.0),
            KillVerdict::Refuse(_)
        ));
        assert!(matches!(
            kill_check(&proc(0, 0, "x", 0), 100, &t.0),
            KillVerdict::Refuse(_)
        ));
    }

    #[test]
    fn the_termux_app_needs_its_name_but_its_api_plugin_does_not() {
        // killing the app takes sshd and every session with it, and it is not our ancestor
        let t = Tree::new("termux");
        t.add(100, "termtop", 1, 5);
        let check = |name| kill_check(&proc(5458, 1, name, 5), 100, &t.0);
        assert_eq!(check("com.termux"), KillVerdict::TypeName);
        assert_eq!(check("com.termux.api"), KillVerdict::Confirm);
    }

    #[test]
    fn kill_requires_name_for_sshd_and_ancestors() {
        let t = Tree::new("typename");
        // tmux-style: our shell's parent chain is bash(90) <- tmux(50) <- pid 1, and an sshd
        // session (40) hangs off pid 1 directly, so it is NOT an ancestor.
        t.add(1, "init", 0, 1);
        t.add(50, "tmux: server", 1, 2);
        t.add(90, "bash", 50, 3);
        t.add(100, "termtop", 90, 4);
        t.add(40, "sshd-session", 1, 5);
        t.add(77, "sleep", 1, 6);
        let v = |p: Proc| kill_check(&p, 100, &t.0);
        assert_eq!(
            v(proc(90, 50, "bash", 3)),
            KillVerdict::TypeName,
            "parent shell"
        );
        assert_eq!(
            v(proc(50, 1, "tmux: server", 2)),
            KillVerdict::TypeName,
            "grandparent"
        );
        assert_eq!(
            v(proc(40, 1, "sshd-session", 5)),
            KillVerdict::TypeName,
            "sshd by name, parent is 1"
        );
        assert_eq!(v(proc(41, 1, "sshd", 5)), KillVerdict::TypeName);
        assert_eq!(v(proc(77, 1, "sleep", 6)), KillVerdict::Confirm);
    }

    #[test]
    fn kill_ancestor_walk_ignores_filtered_snapshot() {
        // the ancestor exists only under proc_root; nothing here consults a process list
        let t = Tree::new("walk");
        t.add(100, "termtop", 60, 4);
        t.add(60, "mysterious-wrapper", 1, 3);
        t.add(1, "init", 0, 1);
        assert_eq!(
            kill_check(&proc(60, 1, "mysterious-wrapper", 3), 100, &t.0),
            KillVerdict::TypeName
        );
    }

    #[test]
    fn ancestor_walk_survives_cycles_and_missing_stat() {
        let t = Tree::new("cycle");
        t.add(100, "termtop", 101, 4);
        t.add(101, "loop", 100, 4); // a cycle
        assert_eq!(
            kill_check(&proc(5, 1, "x", 1), 100, &t.0),
            KillVerdict::Confirm
        );
        let empty = Tree::new("empty");
        assert_eq!(
            kill_check(&proc(5, 1, "x", 1), 100, &empty.0),
            KillVerdict::Confirm
        );
    }

    #[test]
    fn kill_rechecks_start_ticks() {
        use std::process::Command;
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let start = crate::sample::proc::parse_stat(&stat).unwrap().start_ticks;
        let root = Path::new("/proc");
        // wrong start time: a recycled pid. Nothing is signalled.
        let e = send_kill(root, &proc(pid, 1, "sleep", start + 1), libc::SIGTERM).unwrap_err();
        assert!(e.contains("reused") || e.contains("changed"), "{e}");
        assert!(child.try_wait().unwrap().is_none(), "still running");
        send_kill(root, &proc(pid, 1, "sleep", start), libc::SIGTERM).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        // gone now
        assert!(send_kill(root, &proc(pid, 1, "sleep", start), libc::SIGTERM).is_err());
    }

    #[test]
    fn send_kill_refuses_nonsense_pids() {
        let r = Path::new("/proc");
        assert!(send_kill(r, &proc(0, 0, "x", 0), libc::SIGTERM).is_err());
        assert!(send_kill(r, &proc(u32::MAX, 0, "x", 0), libc::SIGTERM).is_err());
    }
}
