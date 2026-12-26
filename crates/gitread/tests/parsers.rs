//! The parsers of git's output, with input written by hand.

use std::path::PathBuf;

use crabitty_gitread::status::{Change, MAX_PATH, MAX_PATHS, ParseError, PathChange, parse};
use crabitty_gitread::worktree::{self, Listed, MAX_WORKTREES};

const OID: &str = "1234567890abcdef1234567890abcdef12345678";

fn joined(records: &[String]) -> Vec<u8> {
    records
        .iter()
        .flat_map(|r| [r.as_str(), "\0"])
        .collect::<String>()
        .into_bytes()
}

fn ordinary(code: &str, path: &str) -> String {
    format!("1 {code} N... 100644 100644 100644 {OID} {OID} {path}")
}

/// Broken, the columns of a row would show wrong numbers.
#[test]
fn the_headers() {
    let s = parse(&joined(&[
        format!("# branch.oid {OID}"),
        "# branch.head feature/a b".to_owned(),
        "# branch.upstream origin/feature".to_owned(),
        "# branch.ab +12 -3".to_owned(),
        "# stash 4".to_owned(),
        "# something.new 1 2 3".to_owned(),
        "#".to_owned(),
    ]))
    .unwrap();
    assert_eq!(s.oid.as_deref(), Some(OID));
    assert_eq!(s.branch.as_deref(), Some("feature/a b"));
    assert_eq!(s.follows.as_deref(), Some("origin/feature"));
    assert_eq!(s.ahead_behind, Some((12, 3)));
    assert_eq!(s.stashes, 4);
    assert!(s.paths.is_empty());

    let s = parse(&joined(&[
        "# branch.oid (initial)".to_owned(),
        "# branch.head (detached)".to_owned(),
        "# branch.ab +? -?".to_owned(),
    ]))
    .unwrap();
    assert_eq!((s.oid, s.branch, s.ahead_behind), (None, None, None));
}

/// Broken, a renamed file would be read as two, and everything after it
/// as something else; or a path with spaces would be cut.
#[test]
fn every_kind_of_entry() {
    let s = parse(&joined(&[
        ordinary(".M", "a file with spaces"),
        ordinary("A.", "new"),
        ordinary("MD", "both"),
        format!("2 R. N... 100644 100644 100644 {OID} {OID} R100 to here"),
        "? the old name".to_owned(),
        format!("u UU N... 100644 100644 100644 100644 {OID} {OID} {OID} in conflict"),
        "? line\nbreak".to_owned(),
        "! ignored".to_owned(),
    ]))
    .unwrap();
    assert_eq!(
        (s.staged, s.changed, s.untracked, s.conflicts),
        (3, 2, 1, 1)
    );
    let entry = |path: &str, change, code: &[u8; 2]| PathChange {
        path: path.to_owned(),
        change,
        code: *code,
    };
    assert_eq!(
        s.paths,
        [
            entry("a file with spaces", Change::Changed, b".M"),
            entry("new", Change::Staged, b"A."),
            entry("both", Change::StagedAndChanged, b"MD"),
            entry("to here", Change::Staged, b"R."),
            entry("in conflict", Change::Conflict, b"UU"),
            entry("line\nbreak", Change::Untracked, b"??"),
        ]
    );
}

/// Broken, a repository with many changes would show fewer than it has.
#[test]
fn counts_are_complete_when_paths_are_not_kept() {
    let mut out = Vec::new();
    for i in 0..MAX_PATHS + 50 {
        out.extend_from_slice(format!("? file{i}\0").as_bytes());
    }
    let s = parse(&out).unwrap();
    assert_eq!(s.untracked as usize, MAX_PATHS + 50);
    assert_eq!(s.paths.len(), MAX_PATHS);
    // A long path is cut on a character's edge; one that is not text is
    // kept as well as it can be.
    let mut out = b"? ".to_vec();
    out.extend_from_slice("é".repeat(MAX_PATH).as_bytes());
    out.extend_from_slice(b"\0? \xff\xfe\0");
    let s = parse(&out).unwrap();
    assert_eq!(s.untracked, 2);
    assert_eq!(s.paths[0].path.len(), MAX_PATH);
    assert_eq!(s.paths[1].path, "\u{fffd}\u{fffd}");
}

/// Broken, half an answer would be shown as a whole one.
#[test]
fn what_is_not_the_documented_form_is_an_error() {
    let whole = ordinary(".M", "a");
    for out in [
        whole.clone(),
        "words\0".to_owned(),
        "\0".to_owned(),
        "1 .M N... 100644 100644 100644 a b\0".to_owned(),
        "1 .M\0".to_owned(),
        "? \0".to_owned(),
        "?\0".to_owned(),
        format!("{}\0", ordinary("..", "a")),
        format!("{}\0", ordinary("?x", "a")),
        format!("{}\0", ordinary("M", "a")),
        format!("2 R. N... 100644 100644 100644 {OID} {OID} R100 to\0"),
        "# branch.ab 1 2\0".to_owned(),
        "# branch.ab +99999999999 -1\0".to_owned(),
        "# branch.oid main\0".to_owned(),
        "# stash many\0".to_owned(),
    ] {
        assert!(
            matches!(parse(out.as_bytes()), Err(ParseError::Malformed(_))),
            "{out:?}"
        );
    }
    assert!(parse(format!("{whole}\0").as_bytes()).is_ok());
    assert_eq!(parse(b""), Ok(crabitty_gitread::status::Status::default()));
}

/// Broken, worktrees outside every location would be missing under their
/// repository, or be shown with a wrong branch.
#[test]
fn a_list_of_worktrees() {
    let out = format!(
        "worktree /a/main\0HEAD {OID}\0branch refs/heads/main\0\0\
         worktree /a/linked one\0HEAD {OID}\0detached\0locked\0\0\
         worktree /gone\0HEAD {OID}\0branch refs/heads/x/y\0locked why\0prunable gone\0later x\0\0"
    );
    let listed = |path: &str, branch: Option<&str>, locked, prunable| Listed {
        path: PathBuf::from(path),
        branch: branch.map(str::to_owned),
        oid: Some(OID.to_owned()),
        bare: false,
        locked,
        prunable,
    };
    assert_eq!(
        worktree::parse(out.as_bytes()),
        [
            listed("/a/main", Some("main"), false, false),
            listed("/a/linked one", None, true, false),
            listed("/gone", Some("x/y"), true, true),
        ]
    );
    let bare = worktree::parse(b"worktree /srv/a.git\0bare\0\0");
    assert_eq!(bare.len(), 1);
    assert!(bare[0].bare && bare[0].oid.is_none() && bare[0].branch.is_none());
}

/// Broken, a hostile list would grow without end, or its lines would be
/// added to the wrong worktree.
#[test]
fn a_hostile_list_of_worktrees() {
    let many = "worktree /a\0\0".repeat(MAX_WORKTREES + 10);
    assert_eq!(worktree::parse(many.as_bytes()).len(), MAX_WORKTREES);
    let long = format!("worktree /{}\0locked\0\0", "a".repeat(5000));
    assert!(worktree::parse(long.as_bytes()).is_empty());
    // Lines before the first folder, a folder without a name, an end that
    // is missing.
    let out = b"locked\0\0worktree \0bare\0\0worktree /b\0branch refs/heads/../x\0HEAD x\0locked";
    let list = worktree::parse(out);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].path, PathBuf::from("/b"));
    assert_eq!((&list[0].branch, &list[0].oid), (&None, &None));
    assert!(list[0].locked && !list[0].bare);
    assert!(worktree::parse(b"").is_empty());
}
