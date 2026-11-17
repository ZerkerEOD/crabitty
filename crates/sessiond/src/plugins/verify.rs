//! Pane verification for hook calls (remote-sessions spec 16.3): the
//! daemon takes the caller's pid from the peer credentials and walks its
//! parent chain, at most [`MAX_STEPS`] steps, to the named pane's shell.
//! `verified` only when found. Linux reads `/proc/<pid>/stat`; elsewhere
//! (Windows in Phase 5) a call is never verified.
//!
//! Residual: a pid can be reused between the connection and the walk; the
//! flag only lets a plugin hold a decision for the user, never grants
//! anything by itself (spec 17.4).

/// Most parent steps walked.
pub const MAX_STEPS: usize = 64;

/// Largest `/proc/<pid>/stat` read.
pub const MAX_STAT: usize = 4096;

/// The parent pid in a `/proc/<pid>/stat` line: `pid (comm) state ppid …`.
/// `comm` may contain spaces and parentheses, so the fields after it are
/// found after the last `)`.
pub fn parse_stat_ppid(stat: &[u8]) -> Option<u32> {
    if stat.len() > MAX_STAT {
        return None;
    }
    let close = stat.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(stat.get(close + 1..)?).ok()?;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?;
    if state.len() != 1 {
        return None;
    }
    let ppid: u32 = fields.next()?.parse().ok()?;
    Some(ppid)
}

/// The process tree.
pub trait ProcTree {
    /// The parent of `pid`, if it exists.
    fn parent(&self, pid: u32) -> Option<u32>;
}

/// The live process tree (`/proc` on Linux; nothing elsewhere).
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcFs;

impl ProcTree for ProcFs {
    #[cfg(target_os = "linux")]
    fn parent(&self, pid: u32) -> Option<u32> {
        use std::io::Read as _;
        let f = std::fs::File::open(format!("/proc/{pid}/stat")).ok()?;
        let mut buf = Vec::with_capacity(512);
        f.take(MAX_STAT as u64 + 1).read_to_end(&mut buf).ok()?;
        parse_stat_ppid(&buf)
    }

    #[cfg(not(target_os = "linux"))]
    fn parent(&self, pid: u32) -> Option<u32> {
        let _ = pid;
        None
    }
}

/// Whether `pid` is `ancestor` or below it, within [`MAX_STEPS`] steps.
/// Pid 0 and 1 are never an answer (no pane's shell is init).
pub fn descends_from(tree: &dyn ProcTree, pid: u32, ancestor: u32) -> bool {
    if ancestor <= 1 || pid == 0 {
        return false;
    }
    let mut cur = pid;
    for _ in 0..=MAX_STEPS {
        if cur == ancestor {
            return true;
        }
        if cur <= 1 {
            return false;
        }
        match tree.parent(cur) {
            Some(p) if p != cur => cur = p,
            _ => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Tree(HashMap<u32, u32>);

    impl ProcTree for Tree {
        fn parent(&self, pid: u32) -> Option<u32> {
            self.0.get(&pid).copied()
        }
    }

    #[test]
    fn stat_lines_with_hostile_names() {
        assert_eq!(parse_stat_ppid(b"42 (bash) S 7 42 42 0 -1"), Some(7));
        assert_eq!(parse_stat_ppid(b"42 (a) b) S 9 1"), Some(9));
        assert_eq!(parse_stat_ppid(b"42 (x) 1 2) R 11 0"), Some(11));
        assert_eq!(parse_stat_ppid(b"42 (sp ace) S 3"), Some(3));
        assert_eq!(parse_stat_ppid(b"42 (bash) S"), None);
        assert_eq!(parse_stat_ppid(b"42 (bash) S -1"), None);
        assert_eq!(parse_stat_ppid(b"42 bash S 7"), None);
        assert_eq!(parse_stat_ppid(b""), None);
        assert_eq!(parse_stat_ppid(&[b')'; 5000]), None);
        assert_eq!(parse_stat_ppid(b"1 (x) SS 3"), None);
    }

    #[test]
    fn ancestry_walk_is_bounded_and_exact() {
        // 100 → 50 → 10 (shell) → 1
        let t = Tree([(100, 50), (50, 10), (10, 1)].into_iter().collect());
        assert!(descends_from(&t, 100, 10));
        assert!(descends_from(&t, 10, 10));
        assert!(!descends_from(&t, 100, 11));
        assert!(!descends_from(&t, 100, 1), "init is never a pane's shell");
        assert!(!descends_from(&t, 0, 10));
        // A cycle or a self-parent ends the walk.
        let c = Tree([(5, 6), (6, 5)].into_iter().collect());
        assert!(!descends_from(&c, 5, 99));
        let s = Tree([(5, 5)].into_iter().collect());
        assert!(!descends_from(&s, 5, 99));
        // Deeper than 64 steps: not found.
        let deep = Tree((2..200).map(|p| (p + 1, p)).collect());
        assert!(descends_from(&deep, 66, 2));
        assert!(!descends_from(&deep, 199, 2));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_descends_from_its_parent() {
        let me = std::process::id();
        let parent = ProcFs.parent(me).expect("our own stat");
        if parent > 1 {
            assert!(descends_from(&ProcFs, me, parent));
        }
        assert!(!descends_from(&ProcFs, me, u32::MAX));
    }
}
