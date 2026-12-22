//! Key parsing and the process table's sort, filter, tree and cursor logic.

use crate::sample::proc::Proc;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Char(char),
    Esc,
    Enter,
    Backspace,
}

/// Bytes of a sequence split across reads (a lone ESC, an unfinished CSI, half a UTF-8 char).
#[derive(Default)]
pub struct KeyState {
    pending: Vec<u8>,
}

impl KeyState {
    /// An unfinished sequence is waiting; the loop must call `parse_keys(&[])` after a short wait.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

/// Turns terminal input bytes into keys. An empty `buf` means "the read timed out":
/// a lone ESC that has waited is then a real Esc, and any unfinished sequence is dropped.
pub fn parse_keys(buf: &[u8], state: &mut KeyState) -> Vec<Key> {
    let timed_out = buf.is_empty();
    let mut data = std::mem::take(&mut state.pending);
    data.extend_from_slice(buf);
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            0x1b => match data.get(i + 1) {
                None if timed_out => {
                    out.push(Key::Esc);
                    i += 1;
                }
                None => {
                    state.pending = data[i..].to_vec();
                    break;
                }
                Some(b'[') | Some(b'O') => {
                    // parameter/intermediate bytes, then one final byte 0x40..=0x7e
                    let mut j = i + 2;
                    while j < data.len() && j - i <= MAX_SEQ && (0x20..=0x3f).contains(&data[j]) {
                        j += 1;
                    }
                    if j - i > MAX_SEQ {
                        // overlong: not a key we know; drop it whole instead of leaking its tail
                        while j < data.len() && (0x20..=0x3f).contains(&data[j]) {
                            j += 1;
                        }
                    }
                    match data.get(j) {
                        None if !timed_out && j - i <= MAX_SEQ => {
                            state.pending = data[i..].to_vec();
                            break;
                        }
                        None => i = data.len(), // unfinished at timeout: drop it
                        Some(&f @ 0x40..=0x7e) => {
                            match f {
                                b'A' => out.push(Key::Up),
                                b'B' => out.push(Key::Down),
                                _ => {}
                            }
                            i = j + 1;
                        }
                        Some(_) => i = j, // malformed: resume at the offending byte
                    }
                }
                Some(_) => {
                    out.push(Key::Esc); // ESC then an ordinary key
                    i += 1;
                }
            },
            b'\r' | b'\n' => {
                out.push(Key::Enter);
                i += 1;
            }
            0x7f | 0x08 => {
                out.push(Key::Backspace);
                i += 1;
            }
            0x00..=0x1f => i += 1,
            b @ 0x20..=0x7e => {
                out.push(Key::Char(b as char));
                i += 1;
            }
            lead => {
                let need = match lead {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 0, // stray continuation or invalid lead
                };
                if need == 0 {
                    i += 1;
                } else if i + need > data.len() {
                    if timed_out {
                        break;
                    }
                    state.pending = data[i..].to_vec();
                    break;
                } else {
                    match std::str::from_utf8(&data[i..i + need]) {
                        Ok(s) => {
                            out.extend(s.chars().next().map(Key::Char));
                            i += need;
                        }
                        Err(_) => i += 1,
                    }
                }
            }
        }
    }
    out
}

/// Longest escape sequence we wait for before giving up on it.
const MAX_SEQ: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Cpu,
    Mem,
    Pid,
    Io,
}

/// Longest filter text.
pub const FILTER_MAX: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    /// Index into the `procs` slice.
    pub idx: usize,
    /// Tree depth (always 0 outside tree mode).
    pub depth: u16,
}

pub struct Table {
    pub sort: Sort,
    pub tree: bool,
    filter: String,
    selected: Option<u32>,
    /// The user has moved the cursor: until then it stays on the top row.
    moved: bool,
    order: Vec<u32>,
}

/// Tree nesting beyond this is shown flat (a runaway chain cannot overflow anything).
const MAX_DEPTH: u16 = 32;

impl Table {
    pub fn new() -> Table {
        Table {
            sort: Sort::Cpu,
            tree: false,
            filter: String::new(),
            selected: None,
            moved: false,
            order: Vec::new(),
        }
    }
    pub fn filter(&self) -> &str {
        &self.filter
    }
    /// Appends to the filter; `false` once it is at [`FILTER_MAX`] characters.
    pub fn push_filter(&mut self, c: char) -> bool {
        if self.filter.chars().count() >= FILTER_MAX {
            return false;
        }
        self.filter.push(c);
        true
    }
    pub fn pop_filter(&mut self) {
        self.filter.pop();
    }
    pub fn clear_filter(&mut self) {
        self.filter.clear();
    }
    #[cfg(test)]
    pub fn select_pid(&mut self, pid: u32) {
        self.selected = Some(pid);
        self.moved = true;
    }
    pub fn selected(&self) -> Option<u32> {
        self.selected
    }
    /// Sorted (and filtered, and tree-ordered) indices into `procs`; `procs` is never reordered.
    pub fn visible(&self, procs: &[Proc]) -> Vec<usize> {
        self.rows(procs).into_iter().map(|r| r.idx).collect()
    }

    /// Larger values first (CPU, memory, I/O) or by PID ascending; unknown values last,
    /// ties by PID so the order never flickers.
    fn compare(&self, a: &Proc, b: &Proc) -> Ordering {
        fn desc(x: Option<f64>, y: Option<f64>) -> Ordering {
            match (x, y) {
                (Some(x), Some(y)) => y.partial_cmp(&x).unwrap_or(Ordering::Equal),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        }
        let io = |p: &Proc| match (p.io_read_bps, p.io_write_bps) {
            (None, None) => None,
            (r, w) => Some(r.unwrap_or(0.0) + w.unwrap_or(0.0)),
        };
        match self.sort {
            Sort::Pid => Ordering::Equal,
            Sort::Cpu => desc(a.cpu_pct.map(f64::from), b.cpu_pct.map(f64::from)),
            Sort::Mem => desc(Some(a.rss_kb as f64), Some(b.rss_kb as f64)),
            Sort::Io => desc(io(a), io(b)),
        }
        .then(a.pid.cmp(&b.pid))
    }

    pub fn rows(&self, procs: &[Proc]) -> Vec<Row> {
        let needle = self.filter.to_lowercase(); // once, not per process
        let mut idx: Vec<usize> = (0..procs.len())
            .filter(|&i| needle.is_empty() || procs[i].name.to_lowercase().contains(&needle))
            .collect();
        idx.sort_by(|&a, &b| self.compare(&procs[a], &procs[b]));
        if !self.tree {
            return idx.into_iter().map(|idx| Row { idx, depth: 0 }).collect();
        }
        // Children by parent, in sort order. A process whose parent is not in the (filtered)
        // set is a root; anything left unreached afterwards (a parent cycle) is promoted too.
        let by_pid: HashMap<u32, usize> = idx.iter().map(|&i| (procs[i].pid, i)).collect();
        let mut kids: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut roots = Vec::new();
        for &i in &idx {
            let (pid, ppid) = (procs[i].pid, procs[i].ppid);
            if ppid == pid || !by_pid.contains_key(&ppid) {
                roots.push(i);
            } else {
                kids.entry(ppid).or_default().push(i);
            }
        }
        let mut out = Vec::with_capacity(idx.len());
        let mut seen: HashSet<usize> = HashSet::new();
        let walk = |root: usize, out: &mut Vec<Row>, seen: &mut HashSet<usize>| {
            let mut stack = vec![(root, 0u16)];
            while let Some((i, depth)) = stack.pop() {
                if !seen.insert(i) {
                    continue;
                }
                out.push(Row {
                    idx: i,
                    depth: depth.min(MAX_DEPTH),
                });
                if let Some(k) = kids.get(&procs[i].pid) {
                    stack.extend(k.iter().rev().map(|&c| (c, depth + 1)));
                }
            }
        };
        for r in roots {
            walk(r, &mut out, &mut seen);
        }
        for &i in &idx {
            if !seen.contains(&i) {
                walk(i, &mut out, &mut seen);
            }
        }
        out
    }
    /// Re-anchors the cursor after new samples. Once moved it follows its pid, or goes to the
    /// neighbour at the same position if that pid is gone; before that it stays on the top row.
    pub fn update(&mut self, procs: &[Proc]) {
        let new: Vec<u32> = self
            .visible(procs)
            .into_iter()
            .map(|i| procs[i].pid)
            .collect();
        self.selected = match self.selected.filter(|_| self.moved) {
            Some(p) if new.contains(&p) => Some(p),
            Some(p) => {
                // gone: the process now at its old row, or the last row
                let at = self.order.iter().position(|&o| o == p).unwrap_or(0);
                new.get(at.min(new.len().saturating_sub(1))).copied()
            }
            None => new.first().copied(),
        };
        self.order = new;
    }

    pub fn move_cursor(&mut self, delta: i32) {
        if self.order.is_empty() {
            return;
        }
        let at = self
            .selected
            .and_then(|p| self.order.iter().position(|&o| o == p))
            .unwrap_or(0) as i64;
        let to = (at + i64::from(delta)).clamp(0, self.order.len() as i64 - 1);
        self.selected = Some(self.order[to as usize]);
        self.moved = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        parse_keys(bytes, &mut KeyState::default())
    }

    fn p(pid: u32, ppid: u32, name: &str, cpu: Option<f32>) -> Proc {
        Proc {
            pid,
            ppid,
            name: name.into(),
            state: 'S',
            cpu_pct: cpu,
            rss_kb: u64::from(pid) * 10,
            threads: 1,
            start_ticks: 1,
            io_read_bps: None,
            io_write_bps: None,
        }
    }

    fn pids(t: &Table, procs: &[Proc]) -> Vec<u32> {
        t.visible(procs).into_iter().map(|i| procs[i].pid).collect()
    }

    #[test]
    fn an_overlong_csi_is_dropped_whole_not_leaked_as_keys() {
        // 40 parameter bytes (incl. '/', which would open the filter) then a final byte
        let mut seq = b"\x1b[".to_vec();
        seq.extend(b"1;/".iter().cycle().take(40));
        seq.push(b'~');
        seq.extend(b"q");
        assert_eq!(keys(&seq), vec![Key::Char('q')]);
    }

    #[test]
    fn arrow_sequences() {
        assert_eq!(keys(b"\x1b[A"), vec![Key::Up]);
        assert_eq!(keys(b"\x1b[B"), vec![Key::Down]);
        assert_eq!(keys(b"\x1bOA\x1bOB"), vec![Key::Up, Key::Down]);
        assert_eq!(
            keys(b"\x1b[1;5A"),
            vec![Key::Up],
            "modified arrows still move"
        );
        assert_eq!(
            keys(b"q/ab\r\x7f\n"),
            vec![
                Key::Char('q'),
                Key::Char('/'),
                Key::Char('a'),
                Key::Char('b'),
                Key::Enter,
                Key::Backspace,
                Key::Enter,
            ]
        );
        assert_eq!(keys("é€".as_bytes()), vec![Key::Char('é'), Key::Char('€')]);
    }

    #[test]
    fn unknown_sequences_are_swallowed_not_leaked_as_chars() {
        assert_eq!(
            keys(b"\x1b[C\x1b[2~x"),
            vec![Key::Char('x')],
            "right arrow and Insert ignored"
        );
        assert_eq!(keys(b"\x1b[<0;10;5M"), vec![], "mouse report ignored");
        assert_eq!(
            keys(b"\x03\x00\x07z"),
            vec![Key::Char('z')],
            "control bytes ignored"
        );
        assert_eq!(
            keys(b"\xff\xfeq"),
            vec![Key::Char('q')],
            "invalid UTF-8 skipped"
        );
        assert_eq!(keys(&b"\x1b[".repeat(40)).len(), 0);
    }

    #[test]
    fn esc_alone_after_timeout() {
        let mut st = KeyState::default();
        assert_eq!(
            parse_keys(b"\x1b", &mut st),
            vec![],
            "might be the start of an arrow"
        );
        assert!(st.has_pending());
        assert_eq!(
            parse_keys(&[], &mut st),
            vec![Key::Esc],
            "no more bytes arrived: it was Esc"
        );
        assert_eq!(parse_keys(&[], &mut st), vec![], "and only once");
    }

    #[test]
    fn sequences_split_across_reads_are_joined() {
        let mut st = KeyState::default();
        assert_eq!(parse_keys(b"\x1b", &mut st), vec![]);
        assert_eq!(parse_keys(b"[", &mut st), vec![]);
        assert_eq!(parse_keys(b"A", &mut st), vec![Key::Up]);
        assert_eq!(parse_keys(&[0xe2, 0x82], &mut st), vec![]);
        assert_eq!(parse_keys(&[0xac], &mut st), vec![Key::Char('€')]);
        assert_eq!(parse_keys(b"\x1b[", &mut st), vec![]);
        assert_eq!(
            parse_keys(&[], &mut st),
            vec![],
            "unfinished CSI dropped at timeout"
        );
        assert_eq!(
            keys(b"\x1bx"),
            vec![Key::Esc, Key::Char('x')],
            "ESC then a plain key"
        );
    }

    #[test]
    fn sorts_put_unknown_last_and_break_ties_by_pid() {
        let procs = [
            p(3, 1, "c", Some(5.0)),
            p(1, 0, "a", None),
            p(2, 1, "b", Some(50.0)),
            p(4, 1, "d", Some(5.0)),
        ];
        let mut t = Table::new();
        t.sort = Sort::Cpu;
        assert_eq!(pids(&t, &procs), vec![2, 3, 4, 1]);
        t.sort = Sort::Pid;
        assert_eq!(pids(&t, &procs), vec![1, 2, 3, 4]);
        t.sort = Sort::Mem; // rss = pid * 10
        assert_eq!(pids(&t, &procs), vec![4, 3, 2, 1]);
        let mut io = procs.clone();
        io[0].io_read_bps = Some(10.0);
        io[0].io_write_bps = Some(5.0);
        io[2].io_read_bps = Some(100.0);
        t.sort = Sort::Io;
        assert_eq!(pids(&t, &io), vec![2, 3, 1, 4], "read+write, unknown last");
    }

    #[test]
    fn cursor_follows_pid_across_resort() {
        let mut procs = vec![
            p(1, 0, "a", Some(1.0)),
            p(2, 0, "b", Some(2.0)),
            p(3, 0, "c", Some(3.0)),
        ];
        let mut t = Table::new();
        t.sort = Sort::Cpu;
        t.update(&procs); // order 3,2,1; cursor starts on the first row
        assert_eq!(t.selected(), Some(3));
        t.select_pid(2);
        procs[0].cpu_pct = Some(99.0); // resort: 1,3,2
        t.update(&procs);
        assert_eq!(t.selected(), Some(2), "same pid, new row");
        t.move_cursor(-1);
        assert_eq!(t.selected(), Some(3));
        t.move_cursor(-5);
        assert_eq!(t.selected(), Some(1), "clamped at the top");
        t.move_cursor(99);
        assert_eq!(t.selected(), Some(2), "clamped at the bottom");
    }

    #[test]
    fn cursor_moves_to_neighbor_when_pid_gone() {
        let mut procs = vec![
            p(1, 0, "a", None),
            p(2, 0, "b", None),
            p(3, 0, "c", None),
            p(4, 0, "d", None),
        ];
        let mut t = Table::new();
        t.sort = Sort::Pid;
        t.update(&procs);
        t.select_pid(3);
        procs.remove(2);
        t.update(&procs);
        assert_eq!(t.selected(), Some(4), "the process that took its place");
        procs.remove(2); // pid 4 was last
        t.update(&procs);
        assert_eq!(t.selected(), Some(2), "falls back to the new last row");
        procs.clear();
        t.update(&procs);
        assert_eq!(t.selected(), None);
        t.move_cursor(1); // no panic on an empty table
    }

    #[test]
    fn filter_is_substring_and_capped_at_64() {
        let procs = [
            p(1, 0, "sshd", None),
            p(2, 0, "SSH-agent", None),
            p(3, 0, "bash", None),
        ];
        let mut t = Table::new();
        t.sort = Sort::Pid;
        for c in "ssh".chars() {
            assert!(t.push_filter(c));
        }
        assert_eq!(pids(&t, &procs), vec![1, 2], "case-insensitive substring");
        t.pop_filter();
        t.pop_filter();
        t.pop_filter();
        assert_eq!(pids(&t, &procs), vec![1, 2, 3]);
        for _ in 0..FILTER_MAX {
            assert!(t.push_filter('x'));
        }
        assert!(!t.push_filter('x'), "65th character refused");
        assert_eq!(t.filter().chars().count(), FILTER_MAX);
        t.clear_filter();
        assert_eq!(t.filter(), "");
        t.push_filter('.');
        assert_eq!(
            pids(&t, &procs),
            Vec::<u32>::new(),
            "no regex: '.' is a literal dot"
        );
    }

    #[test]
    fn tree_orphans_become_roots_and_cycle_terminates() {
        let procs = [
            p(1, 0, "init", None),
            p(2, 1, "child", None),
            p(3, 2, "grandchild", None),
            p(10, 999, "orphan", None), // parent unreadable: a root
            p(20, 21, "loopa", None),
            p(21, 20, "loopb", None), // a cycle with no root
            p(30, 30, "self", None),
        ];
        let mut t = Table::new();
        t.sort = Sort::Pid;
        t.tree = true;
        let rows = t.rows(&procs);
        let got: Vec<(u32, u16)> = rows.iter().map(|r| (procs[r.idx].pid, r.depth)).collect();
        assert_eq!(
            got,
            vec![(1, 0), (2, 1), (3, 2), (10, 0), (30, 0), (20, 0), (21, 1)]
        );
        assert_eq!(
            t.visible(&procs).len(),
            procs.len(),
            "every process exactly once"
        );
    }

    #[test]
    fn tree_with_a_filter_roots_the_survivors() {
        let procs = [
            p(1, 0, "init", None),
            p(2, 1, "child", None),
            p(3, 2, "grandchild", None),
        ];
        let mut t = Table::new();
        t.tree = true;
        t.sort = Sort::Pid;
        for c in "child".chars() {
            t.push_filter(c);
        }
        let got: Vec<(u32, u16)> = t
            .rows(&procs)
            .iter()
            .map(|r| (procs[r.idx].pid, r.depth))
            .collect();
        assert_eq!(
            got,
            vec![(2, 0), (3, 1)],
            "init is filtered out so child becomes a root"
        );
    }

    #[test]
    fn the_cursor_stays_on_the_top_row_until_the_user_moves_it() {
        let mut t = Table::new();
        let mut procs = [p(10, 1, "a", None), p(20, 1, "b", None)];
        t.update(&procs);
        assert_eq!(t.selected(), Some(10), "no rates yet: lowest pid is on top");
        procs[1].cpu_pct = Some(5.0);
        t.update(&procs);
        assert_eq!(
            t.selected(),
            Some(20),
            "nobody chose pid 10: stay on the top row"
        );
        t.move_cursor(1);
        assert_eq!(t.selected(), Some(10));
        procs[0].cpu_pct = Some(50.0);
        t.update(&procs);
        assert_eq!(
            t.selected(),
            Some(10),
            "a chosen process is followed by pid"
        );
    }

    #[test]
    fn a_csi_late_in_the_buffer_is_still_read_whole() {
        // the length limit counts from the escape, not from the start of the read
        let mut bytes = vec![b'a'; 20];
        bytes.extend_from_slice(b"\x1b[1;5A");
        let got = keys(&bytes);
        assert_eq!(got.len(), 21, "{got:?}");
        assert_eq!(got.last(), Some(&Key::Up));
    }

    #[test]
    fn an_unfinished_sequence_is_dropped_when_the_grace_runs_out() {
        let mut state = KeyState::default();
        assert!(parse_keys(b"\x1b[1", &mut state).is_empty());
        assert!(state.has_pending());
        assert!(parse_keys(&[], &mut state).is_empty());
        assert!(!state.has_pending());
    }
}
