//! Pane verification for hook calls (remote-sessions spec 16.3): the
//! daemon takes the caller's pid from the peer credentials and walks its
//! parent chain, at most [`MAX_STEPS`] steps, to the named pane's shell.
//! `verified` only when found. Linux reads `/proc/<pid>/stat`; macOS the
//! process table and Windows a process snapshot, both through
//! `crabitty_pty::proclist::parent_of` (the walk `parent_chain` makes);
//! on any other system a call is never verified.
//!
//! The same walk answers a process that asks which pane it runs in
//! ([`nearest`]).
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

/// The live process tree (`/proc` on Linux; on macOS the process table and
/// on Windows a process snapshot, through `crabitty_pty::proclist::parent_of`;
/// nothing elsewhere).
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

    // `Some(0)` from `parent_of` is a process without a parent (or one
    // whose parent ended and whose number was given again, on Windows):
    // the walk ends there.
    #[cfg(any(target_os = "macos", windows))]
    fn parent(&self, pid: u32) -> Option<u32> {
        crabitty_pty::proclist::parent_of(pid).filter(|p| *p != 0)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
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

/// What `known` says about `pid` or, failing that, about its nearest
/// ancestor `known` has an answer for, within [`MAX_STEPS`] steps (so at
/// most that many reads of the tree). Pid 0 and 1 are never asked about,
/// and the walk ends where a process has no parent to read or names itself.
pub fn nearest<T>(
    tree: &dyn ProcTree,
    pid: u32,
    mut known: impl FnMut(u32) -> Option<T>,
) -> Option<T> {
    let mut cur = pid;
    let mut steps = 0;
    loop {
        if cur <= 1 {
            return None;
        }
        if let Some(found) = known(cur) {
            return Some(found);
        }
        if steps == MAX_STEPS {
            return None;
        }
        steps += 1;
        match tree.parent(cur) {
            Some(p) if p != cur => cur = p,
            _ => return None,
        }
    }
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

    /// A tree that counts how often it is read.
    struct Counting(Tree, std::cell::Cell<usize>);

    impl ProcTree for Counting {
        fn parent(&self, pid: u32) -> Option<u32> {
            self.1.set(self.1.get() + 1);
            self.0.parent(pid)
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

    /// Whole lines as the kernel writes them, with a command name that
    /// holds spaces, parentheses and what looks like the fields after it.
    #[test]
    fn whole_stat_lines_with_spaces_and_parentheses_in_the_name() {
        let tail = "0 0 0 0 20 0 1 0 5000 1000000 200 18446744073709551615 0 0 0 0 0 0 0";
        for (name, want) in [
            ("sh", 4321),
            ("my tool", 4322),
            ("a (b) c", 4323),
            (") S 1 1 1", 4324),
            ("((", 4325),
            ("x) R 7 (y", 4326),
            ("", 4327),
        ] {
            let line = format!("977 ({name}) S {want} 977 977 34817 977 4194304 {tail}\n");
            assert_eq!(parse_stat_ppid(line.as_bytes()), Some(want), "{name:?}");
        }
    }

    #[test]
    fn the_nearest_known_ancestor_is_found_within_the_bound() {
        // 100 → 50 → 10 → 5 → 1; 10 and 5 are both known.
        let t = Tree([(100, 50), (50, 10), (10, 5), (5, 1)].into_iter().collect());
        let known = |p: u32| [10, 5].contains(&p).then_some(p);
        assert_eq!(nearest(&t, 100, known), Some(10), "the inner one wins");
        assert_eq!(nearest(&t, 50, known), Some(10));
        assert_eq!(nearest(&t, 10, known), Some(10), "the process itself");
        assert_eq!(nearest(&t, 5, known), Some(5));
        assert_eq!(nearest(&t, 77, known), None, "no such process");
        assert_eq!(nearest(&t, 100, |_| None::<u32>), None);
        // Pid 0 and 1 are never asked about.
        let all = |p: u32| Some(p);
        assert_eq!(nearest(&t, 0, all), None);
        assert_eq!(nearest(&t, 1, all), None);
        assert_eq!(nearest(&t, 5, |p| (p == 1).then_some(p)), None);
        // A cycle or a self-parent ends the walk.
        let c = Tree([(5, 6), (6, 5)].into_iter().collect());
        assert_eq!(nearest(&c, 5, |p| (p == 99).then_some(p)), None);
        let s = Tree([(5, 5)].into_iter().collect());
        assert_eq!(nearest(&s, 5, |p| (p == 99).then_some(p)), None);
        // 64 steps up and no further, with one read of the tree per step.
        let deep = Counting(
            Tree((2..200).map(|p| (p + 1, p)).collect()),
            std::cell::Cell::new(0),
        );
        let two = |p: u32| (p == 2).then_some(p);
        assert_eq!(nearest(&deep, 66, two), Some(2));
        assert_eq!(deep.1.get(), MAX_STEPS);
        deep.1.set(0);
        assert_eq!(nearest(&deep, 67, two), None);
        assert_eq!(nearest(&deep, 199, two), None);
        assert_eq!(deep.1.get(), 2 * MAX_STEPS);
    }

    /// Broken, this shows a hook call that runs in a pane never verified
    /// on this system (its parent chain not read), or a process verified
    /// against one it does not descend from. Written to run unchanged on
    /// Linux, macOS and Windows, through a real child process.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn this_process_descends_from_its_parent() {
        let me = std::process::id();
        let parent = ProcFs.parent(me).expect("our own parent");
        if parent > 1 {
            assert!(descends_from(&ProcFs, me, parent));
        }
        assert!(!descends_from(&ProcFs, me, u32::MAX));
        // A child of ours names us, and descends from us.
        #[cfg(unix)]
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("a child");
        #[cfg(windows)]
        let mut child = {
            let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            std::process::Command::new(format!(r"{system}\System32\cmd.exe"))
                .args(["/d", "/c", "ping -n 30 127.0.0.1 >NUL"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("a child")
        };
        assert_eq!(ProcFs.parent(child.id()), Some(me));
        assert!(descends_from(&ProcFs, child.id(), me));
        assert!(!descends_from(&ProcFs, me, child.id()));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(ProcFs.parent(u32::MAX), None, "no such process");
    }
}
