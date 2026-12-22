//! Key handling for the process view: a pure state machine, so the loop only does I/O.

use crate::input::{Key, Sort, Table, FILTER_MAX};
use crate::kill::{kill_check, KillVerdict};
use crate::sample::proc::Proc;
use std::path::Path;

/// A kill waiting for confirmation.
pub struct KillPrompt {
    pub target: Proc,
    pub sig: i32,
    /// Protected process: the user must type its name instead of `y`.
    pub need_name: bool,
    pub typed: String,
}

pub enum Mode {
    Normal,
    Filter,
    Kill(KillPrompt),
}

/// What the loop must do after a key.
pub enum Effect {
    None,
    Quit,
    /// Pause (`true`) or resume (`false`) sampling.
    Paused(bool),
    Kill {
        target: Proc,
        sig: i32,
    },
}

pub struct Ui {
    pub table: Table,
    pub mode: Mode,
    pub paused: bool,
    /// One-line message for the footer (kill refused, cancelled, ...).
    pub status: String,
    /// Which visible network interface the net box shows (`n` advances it; wraps at draw time).
    pub iface_sel: usize,
}

impl Ui {
    pub fn new() -> Ui {
        Ui {
            table: Table::new(),
            mode: Mode::Normal,
            paused: false,
            status: String::new(),
            iface_sel: 0,
        }
    }

    pub fn handle(&mut self, key: Key, procs: &[Proc], me: u32, proc_root: &Path) -> Effect {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.normal(key, procs, me, proc_root),
            Mode::Filter => {
                self.filter(key);
                Effect::None
            }
            Mode::Kill(prompt) => self.kill_prompt(prompt, key),
        }
    }

    fn normal(&mut self, key: Key, procs: &[Proc], me: u32, proc_root: &Path) -> Effect {
        self.status.clear();
        match key {
            Key::Char('q') => return Effect::Quit,
            Key::Char(' ') => {
                self.paused = !self.paused;
                return Effect::Paused(self.paused);
            }
            Key::Char('c') => self.table.sort = Sort::Cpu,
            Key::Char('m') => self.table.sort = Sort::Mem,
            Key::Char('p') => self.table.sort = Sort::Pid,
            Key::Char('i') => self.table.sort = Sort::Io,
            Key::Char('t') => self.table.tree = !self.table.tree,
            Key::Char('/') => self.mode = Mode::Filter,
            Key::Char('n') => self.iface_sel = self.iface_sel.wrapping_add(1),
            Key::Char(c @ ('k' | 'K')) => {
                let sig = if c == 'k' {
                    libc::SIGTERM
                } else {
                    libc::SIGKILL
                };
                self.start_kill(sig, procs, me, proc_root);
            }
            Key::Up => self.table.move_cursor(-1),
            Key::Down => self.table.move_cursor(1),
            _ => {}
        }
        Effect::None
    }

    fn filter(&mut self, key: Key) {
        match key {
            Key::Char(c) => {
                self.table.push_filter(c);
            }
            Key::Backspace => self.table.pop_filter(),
            Key::Up => self.table.move_cursor(-1),
            Key::Down => self.table.move_cursor(1),
            Key::Esc => {
                self.table.clear_filter();
                return;
            }
            Key::Enter => return,
        }
        self.mode = Mode::Filter;
    }

    fn start_kill(&mut self, sig: i32, procs: &[Proc], me: u32, proc_root: &Path) {
        let Some(target) = self
            .table
            .selected()
            .and_then(|pid| procs.iter().find(|p| p.pid == pid))
        else {
            return;
        };
        match kill_check(target, me, proc_root) {
            KillVerdict::Refuse(why) => self.status = why.to_string(),
            v => {
                self.mode = Mode::Kill(KillPrompt {
                    target: target.clone(),
                    sig,
                    need_name: v == KillVerdict::TypeName,
                    typed: String::new(),
                });
            }
        }
    }

    /// `y` confirms an ordinary kill and any other key cancels. A protected process needs its
    /// exact name typed and Enter; Esc cancels.
    fn kill_prompt(&mut self, mut k: KillPrompt, key: Key) -> Effect {
        if !k.need_name {
            if key == Key::Char('y') {
                return Effect::Kill {
                    target: k.target,
                    sig: k.sig,
                };
            }
            self.status = "kill cancelled".into();
            return Effect::None;
        }
        match key {
            Key::Enter if k.typed == k.target.name => {
                return Effect::Kill {
                    target: k.target,
                    sig: k.sig,
                };
            }
            Key::Enter => self.status = "name did not match, nothing sent".into(),
            Key::Esc => self.status = "kill cancelled".into(),
            Key::Char(c) => {
                if k.typed.chars().count() < FILTER_MAX {
                    k.typed.push(c);
                }
                self.mode = Mode::Kill(k);
            }
            Key::Backspace => {
                k.typed.pop();
                self.mode = Mode::Kill(k);
            }
            Key::Up | Key::Down => self.mode = Mode::Kill(k),
        }
        Effect::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn p(pid: u32, name: &str) -> Proc {
        Proc {
            pid,
            ppid: 1,
            name: name.into(),
            state: 'S',
            cpu_pct: None,
            rss_kb: 0,
            threads: 1,
            start_ticks: 1,
            io_read_bps: None,
            io_write_bps: None,
        }
    }

    /// A scratch /proc where only termtop (pid 100, parent 1) exists, removed when dropped.
    struct Root(PathBuf);

    impl std::ops::Deref for Root {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn root() -> Root {
        // one directory per test thread: the tests run in parallel and rewrite these files
        let d = std::env::temp_dir().join(format!(
            "termtop-ctl-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(d.join("100")).unwrap();
        fs::write(
            d.join("100/stat"),
            "100 (termtop) S 1 1 0 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 5 1000 10 0\n",
        )
        .unwrap();
        Root(d)
    }

    #[test]
    fn each_scratch_root_is_its_own_directory_and_is_removed_after_use() {
        let other = std::thread::spawn(|| root().to_path_buf()).join().unwrap();
        let mine = root();
        assert_ne!(*mine, *other);
        assert!(!other.exists(), "the other thread's directory is gone");
        let path = mine.to_path_buf();
        assert!(path.exists());
        drop(mine);
        assert!(!path.exists(), "dropping the root removes it");
    }

    fn feed(ui: &mut Ui, procs: &[Proc], keys: &[Key]) -> Vec<&'static str> {
        let r = root();
        keys.iter()
            .map(|&k| {
                ui.table.update(procs);
                match ui.handle(k, procs, 100, &r) {
                    Effect::None => "none",
                    Effect::Quit => "quit",
                    Effect::Paused(true) => "pause",
                    Effect::Paused(false) => "resume",
                    Effect::Kill { .. } => "kill",
                }
            })
            .collect()
    }

    fn typed(s: &str) -> Vec<Key> {
        s.chars().map(Key::Char).collect()
    }

    #[test]
    fn sort_keys_c_m_p_i() {
        let mut ui = Ui::new();
        for (c, s) in [
            ('m', Sort::Mem),
            ('p', Sort::Pid),
            ('i', Sort::Io),
            ('c', Sort::Cpu),
        ] {
            feed(&mut ui, &[], &[Key::Char(c)]);
            assert_eq!(ui.table.sort, s, "{c}");
        }
    }

    #[test]
    fn n_cycles_the_interface_and_is_text_while_filtering() {
        let mut ui = Ui::new();
        feed(&mut ui, &[], &[Key::Char('n'), Key::Char('n')]);
        assert_eq!(ui.iface_sel, 2);
        feed(&mut ui, &[], &[Key::Char('/'), Key::Char('n')]);
        assert_eq!((ui.iface_sel, ui.table.filter()), (2, "n"));
    }

    #[test]
    fn q_quits_space_pauses_t_toggles_tree() {
        let mut ui = Ui::new();
        assert_eq!(
            feed(
                &mut ui,
                &[],
                &[Key::Char(' '), Key::Char(' '), Key::Char('q')]
            ),
            vec!["pause", "resume", "quit"]
        );
        assert!(!ui.paused);
        feed(&mut ui, &[], &[Key::Char('t')]);
        assert!(ui.table.tree);
        feed(&mut ui, &[], &[Key::Char('t')]);
        assert!(!ui.table.tree);
    }

    #[test]
    fn arrows_move_the_cursor_even_while_paused() {
        let procs = [p(5, "a"), p(6, "b"), p(7, "c")];
        let mut ui = Ui::new();
        ui.table.sort = Sort::Pid;
        feed(&mut ui, &procs, &[Key::Char(' '), Key::Down, Key::Down]);
        assert!(ui.paused);
        assert_eq!(ui.table.selected(), Some(7));
        feed(&mut ui, &procs, &[Key::Up]);
        assert_eq!(ui.table.selected(), Some(6));
    }

    #[test]
    fn filter_flow_enter_keeps_esc_clears_and_q_is_text_while_typing() {
        let procs = [p(1, "qux"), p(2, "bash")];
        let mut ui = Ui::new();
        let mut keys = vec![Key::Char('/')];
        keys.extend(typed("qu"));
        assert_eq!(
            feed(&mut ui, &procs, &keys),
            vec!["none"; 3],
            "q is text in filter mode"
        );
        assert_eq!(ui.table.filter(), "qu");
        feed(&mut ui, &procs, &[Key::Backspace, Key::Char('x')]);
        assert_eq!(ui.table.filter(), "qx");
        feed(&mut ui, &procs, &[Key::Enter]);
        assert!(matches!(ui.mode, Mode::Normal));
        assert_eq!(ui.table.filter(), "qx", "Enter keeps it");
        assert_eq!(feed(&mut ui, &procs, &[Key::Char('q')]), vec!["quit"]);
        feed(&mut ui, &procs, &[Key::Char('/'), Key::Esc]);
        assert_eq!(ui.table.filter(), "", "Esc clears it");
        assert!(matches!(ui.mode, Mode::Normal));
    }

    #[test]
    fn kill_confirm_flow_needs_y_and_anything_else_cancels() {
        let procs = [p(77, "sleep")];
        let mut ui = Ui::new();
        assert_eq!(
            feed(&mut ui, &procs, &[Key::Char('k'), Key::Char('y')]),
            vec!["none", "kill"]
        );
        let mut ui = Ui::new();
        feed(&mut ui, &procs, &[Key::Char('k')]);
        assert!(matches!(ui.mode, Mode::Kill(_)));
        assert_eq!(feed(&mut ui, &procs, &[Key::Char('n')]), vec!["none"]);
        assert!(matches!(ui.mode, Mode::Normal));
        assert!(ui.status.contains("cancel"), "{}", ui.status);
        for k in [Key::Enter, Key::Esc, Key::Char('x')] {
            let mut ui = Ui::new();
            feed(&mut ui, &procs, &[Key::Char('k')]);
            assert_eq!(feed(&mut ui, &procs, &[k]), vec!["none"], "{k:?}");
        }
    }

    #[test]
    fn k_sends_term_and_shift_k_sends_kill() {
        let procs = [p(77, "sleep")];
        let r = root();
        for (key, sig) in [('k', libc::SIGTERM), ('K', libc::SIGKILL)] {
            let mut ui = Ui::new();
            ui.table.update(&procs);
            ui.handle(Key::Char(key), &procs, 100, &r);
            ui.table.update(&procs);
            match ui.handle(Key::Char('y'), &procs, 100, &r) {
                Effect::Kill { target, sig: got } => assert_eq!((target.pid, got), (77, sig)),
                _ => panic!("no kill for {key}"),
            }
        }
    }

    #[test]
    fn protected_process_needs_its_exact_name() {
        let procs = [p(40, "sshd-session")];
        let mut ui = Ui::new();
        feed(&mut ui, &procs, &[Key::Char('k')]);
        let Mode::Kill(k) = &ui.mode else {
            panic!("no prompt")
        };
        assert!(k.need_name);
        assert_eq!(
            feed(&mut ui, &procs, &[Key::Char('y')]),
            vec!["none"],
            "y is just text here"
        );
        assert_eq!(
            feed(&mut ui, &procs, &[Key::Enter]),
            vec!["none"],
            "wrong name: nothing sent"
        );
        assert!(ui.status.contains("name"), "{}", ui.status);
        feed(&mut ui, &procs, &[Key::Char('k')]);
        let mut keys = typed("sshd-session");
        keys.push(Key::Enter);
        let out = feed(&mut ui, &procs, &keys);
        assert_eq!(out.last(), Some(&"kill"));
        feed(&mut ui, &procs, &[Key::Char('k'), Key::Esc]);
        assert!(
            matches!(ui.mode, Mode::Normal),
            "Esc cancels the typed confirm"
        );
    }

    #[test]
    fn refused_targets_never_open_a_prompt() {
        let procs = [p(1, "init")];
        let mut ui = Ui::new();
        feed(&mut ui, &procs, &[Key::Char('k')]);
        assert!(matches!(ui.mode, Mode::Normal));
        assert!(ui.status.contains("pid 1"), "{}", ui.status);
        let me = [p(100, "termtop")];
        let mut ui = Ui::new();
        feed(&mut ui, &me, &[Key::Char('K')]);
        assert!(matches!(ui.mode, Mode::Normal));
        assert!(ui.status.contains("itself"), "{}", ui.status);
        feed(&mut ui, &me, &[Key::Char('c')]);
        assert_eq!(ui.status, "", "the next key clears a stale message");
    }

    #[test]
    fn kill_with_nothing_selected_is_a_no_op() {
        let mut ui = Ui::new();
        assert_eq!(
            feed(&mut ui, &[], &[Key::Char('k'), Key::Char('y')]),
            vec!["none", "none"]
        );
        assert!(matches!(ui.mode, Mode::Normal));
    }

    #[test]
    fn a_typed_confirmation_stops_growing_at_the_filter_limit() {
        let procs = [p(40, "sshd-session")];
        let mut ui = Ui::new();
        feed(&mut ui, &procs, &[Key::Char('k')]);
        feed(&mut ui, &procs, &vec![Key::Char('x'); FILTER_MAX + 5]);
        let Mode::Kill(k) = &ui.mode else {
            panic!("no prompt")
        };
        assert_eq!(k.typed.len(), FILTER_MAX);
    }
}
