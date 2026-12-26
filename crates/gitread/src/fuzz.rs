//! Bodies of the fuzz targets (`crates/gitread/fuzz`), replayed on the
//! stable toolchain by `tests/fuzz_replay.rs`. Each checks what its parser
//! promises, not only that it does not panic.

use crate::config::{Judgement, MAX_KEY, MAX_NAMED, judge_text};
use crate::{find, status, worktree};

/// `status`: the output of a status run.
pub fn status(data: &[u8]) {
    let Ok(s) = status::parse(data) else {
        return;
    };
    assert!(s.paths.len() <= status::MAX_PATHS);
    assert!(s.paths.iter().all(|p| p.path.len() <= status::MAX_PATH));
    assert!(s.oid.as_deref().is_none_or(find::is_oid));
    // A path counts once, or twice when it differs in both places.
    let counted = u64::from(s.staged)
        + u64::from(s.changed)
        + u64::from(s.untracked)
        + u64::from(s.conflicts);
    assert!(counted >= s.paths.len() as u64);
}

/// `config`: a repository's config file.
pub fn config(data: &[u8]) {
    let reading = judge_text(data, false);
    let fetching = judge_text(data, true);
    for j in [&reading, &fetching] {
        if let Judgement::NotPlain { keys } = j {
            assert!((1..=MAX_NAMED).contains(&keys.len()));
            assert!(keys.iter().all(|k| k.chars().count() <= MAX_KEY));
        }
    }
    // The rules for fetching only ever take more away.
    assert!(reading == Judgement::Plain || fetching != Judgement::Plain);
    // Whatever stands before it, a key that names a program is seen.
    if reading == Judgement::Plain {
        let mut more = data.to_vec();
        more.extend_from_slice(b"\n[filter \"f\"]\n\tclean = a-program\n");
        assert_ne!(judge_text(&more, false), Judgement::Plain);
    }
}

/// `worktree_list`: the output of a worktree list.
pub fn worktree_list(data: &[u8]) {
    let list = worktree::parse(data);
    assert!(list.len() <= worktree::MAX_WORKTREES);
    for l in &list {
        assert!(!l.path.as_os_str().is_empty());
        assert!(l.path.as_os_str().len() <= worktree::MAX_PATH);
        assert!(l.oid.as_deref().is_none_or(find::is_oid));
        assert!(l.branch.as_deref().is_none_or(|b| !b.contains("..")));
    }
}

/// `dot_git_file`: the small files that name a folder or a branch.
pub fn dot_git_file(data: &[u8]) {
    for path in [find::parse_dot_git_file(data), find::path_line(data)]
        .into_iter()
        .flatten()
    {
        assert!(!path.as_os_str().is_empty());
        assert!(!path.as_os_str().as_encoded_bytes().contains(&0));
    }
    match find::parse_head(data) {
        Some(find::HeadText::Commit(oid)) => assert!(find::is_oid(&oid)),
        Some(find::HeadText::Ref(name)) => {
            // A branch's name is used as a path below `refs/heads`.
            if let Some(branch) = find::branch_of(&name) {
                let path = std::path::Path::new(&branch);
                assert!(
                    path.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                );
            }
        }
        None => {}
    }
}
