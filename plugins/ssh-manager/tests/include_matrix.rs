//! The `Include` resolver (plugins spec 12.1): relative, `~` and absolute
//! paths, globs in lexical order, hidden names, missing files, conditional
//! includes, cycles, the depth limit, the file and size limits, paths
//! outside the grants (reported, never asked for), `..` escapes, tokens,
//! hosts without a directory listing, and hostile encodings.

use crabitty_plugin_ssh_manager::fake::FakeHost;
use crabitty_plugin_ssh_manager::hosts::inventory;
use crabitty_plugin_ssh_manager::include::{
    Graph, MAX_DEPTH, MAX_FILES, Options, Problem, resolve,
};

const GRANTS: &[&str] = &["fs.read:~/.ssh/config,~/.ssh/config.d/*,~/.ssh/extra,~/.ssh/deep/*"];

fn run(h: &mut FakeHost) -> Graph {
    let grants = h.grants.clone();
    resolve(
        h,
        &grants,
        &Options {
            main: "~/.ssh/config".into(),
            base: "~/.ssh".into(),
            known: vec!["~/.ssh/config.d/managed.conf".into()],
        },
    )
}

fn paths(g: &Graph) -> Vec<&str> {
    g.files.iter().map(|f| f.path.as_str()).collect()
}

#[test]
fn relative_tilde_and_globs_in_order() {
    let mut h = FakeHost::new(GRANTS);
    h.file(
        "~/.ssh/config",
        b"Include config.d/*.conf extra\nInclude ~/.ssh/config.d/b.conf\nHost main\n",
    );
    h.file("~/.ssh/config.d/b.conf", b"Host b\n");
    h.file("~/.ssh/config.d/a.conf", b"Host a\n");
    h.file("~/.ssh/config.d/.hidden.conf", b"Host hidden\n");
    h.file("~/.ssh/config.d/notes.txt", b"Host txt\n");
    h.file("~/.ssh/extra", b"Host extra\n");
    let g = run(&mut h);
    assert_eq!(
        paths(&g),
        [
            "~/.ssh/config",
            "~/.ssh/config.d/a.conf",
            "~/.ssh/config.d/b.conf",
            "~/.ssh/extra"
        ]
    );
    let names: Vec<String> = inventory(&g).into_iter().map(|e| e.alias).collect();
    // b.conf is included twice (as ssh would read it twice): listed twice,
    // the second marked duplicate.
    assert_eq!(names, ["a", "b", "extra", "b", "main"]);
    assert!(g.problems.is_empty(), "{:?}", g.problems);
}

#[test]
fn missing_files_are_skipped_silently() {
    let mut h = FakeHost::new(GRANTS);
    h.file("~/.ssh/config", b"Include extra config.d/none-*.conf\n");
    let g = run(&mut h);
    assert_eq!(paths(&g), ["~/.ssh/config"]);
    assert!(g.problems.is_empty());
    // No main file at all: an empty document to start from.
    let mut h = FakeHost::new(GRANTS);
    let g = run(&mut h);
    assert!(g.files[0].missing && g.files[0].doc.lines.is_empty());
}

#[test]
fn outside_grants_is_reported_and_never_asked_for() {
    let mut h = FakeHost::new(GRANTS);
    h.file(
        "~/.ssh/config",
        b"Include ~/.ssh/id_ed25519\nInclude ../.bashrc\nInclude ~/../../etc/shadow\nInclude ~/.aws/*\n",
    );
    h.file("~/.ssh/id_ed25519", b"PRIVATE KEY");
    let g = run(&mut h);
    assert_eq!(paths(&g), ["~/.ssh/config"]);
    let outside = g
        .problems
        .iter()
        .filter(|p| matches!(p, Problem::OutsideGrants { .. }))
        .count();
    assert_eq!(outside, 4, "{:?}", g.problems);
    // Only the main file was read; nothing else was even asked for.
    let asked: Vec<&str> = h.accesses.iter().map(|(_, p)| p.as_str()).collect();
    assert_eq!(asked, ["~/.ssh/config"]);
    if let Problem::OutsideGrants { at, .. } = &g.problems[0] {
        assert_eq!(at, &("~/.ssh/config".to_owned(), 1));
    }
}

#[test]
fn absolute_paths_are_left_to_the_broker() {
    let mut h = FakeHost::new(GRANTS);
    h.file(
        "~/.ssh/config",
        b"Include /etc/ssh/ssh_config.d/*.conf /tmp/x\n",
    );
    let g = run(&mut h);
    assert_eq!(paths(&g), ["~/.ssh/config"]);
    // The broker refused (the fake applies its rule): reported.
    assert!(
        g.problems
            .iter()
            .any(|p| matches!(p, Problem::OutsideGrants { path, .. } if path == "/tmp/x"))
    );
}

#[test]
fn cycles_and_self_includes_are_cut() {
    let mut h = FakeHost::new(GRANTS);
    h.file(
        "~/.ssh/config",
        b"Include config\nInclude config.d/a\nHost top\n",
    );
    h.file("~/.ssh/config.d/a", b"Include config.d/b\nHost a\n");
    h.file(
        "~/.ssh/config.d/b",
        b"Include config.d/a ~/.ssh/config\nHost b\n",
    );
    let g = run(&mut h);
    assert_eq!(
        paths(&g),
        ["~/.ssh/config", "~/.ssh/config.d/a", "~/.ssh/config.d/b"]
    );
    let cycles = g
        .problems
        .iter()
        .filter(|p| matches!(p, Problem::Cycle { .. }))
        .count();
    assert_eq!(cycles, 3, "{:?}", g.problems);
    let names: Vec<String> = inventory(&g).into_iter().map(|e| e.alias).collect();
    assert_eq!(names, ["b", "a", "top"]);
}

#[test]
fn depth_is_limited() {
    let mut h = FakeHost::new(GRANTS);
    h.file("~/.ssh/config", b"Include deep/0\n");
    for i in 0..40 {
        h.file(
            &format!("~/.ssh/deep/{i}"),
            format!("Include deep/{}\nHost d{i}\n", i + 1).as_bytes(),
        );
    }
    let g = run(&mut h);
    assert_eq!(g.files.len(), MAX_DEPTH + 1);
    assert!(g.files.iter().all(|f| f.depth <= MAX_DEPTH));
    assert!(
        g.problems
            .iter()
            .any(|p| matches!(p, Problem::TooDeep { .. }))
    );
}

#[test]
fn file_count_and_size_are_limited() {
    let mut h = FakeHost::new(GRANTS);
    h.file("~/.ssh/config", b"Include config.d/*\n");
    for i in 0..(MAX_FILES + 50) {
        h.file(&format!("~/.ssh/config.d/f{i:04}"), b"Host x\n");
    }
    let g = run(&mut h);
    assert!(g.files.len() <= MAX_FILES);
    assert!(g.problems.contains(&Problem::TooMany));

    let mut h = FakeHost::new(GRANTS);
    h.file("~/.ssh/config", b"Include config.d/*\n");
    let big = vec![b'#'; 3 << 20];
    for i in 0..8 {
        h.file(&format!("~/.ssh/config.d/big{i}"), &big);
    }
    let g = run(&mut h);
    let total: usize = g.files.iter().map(|f| f.bytes.len()).sum();
    assert!(total <= 16 << 20);
    assert!(!g.problems.is_empty());
}

#[test]
fn no_listing_falls_back_on_known_files() {
    let mut h = FakeHost::new(GRANTS);
    h.listing = false;
    h.file("~/.ssh/config", b"Include config.d/*\n");
    h.file("~/.ssh/config.d/managed.conf", b"Host managed\n");
    h.file("~/.ssh/config.d/other.conf", b"Host other\n");
    let g = run(&mut h);
    assert_eq!(paths(&g), ["~/.ssh/config", "~/.ssh/config.d/managed.conf"]);
    assert!(
        g.problems
            .iter()
            .any(|p| matches!(p, Problem::NotListable { .. }))
    );
}

#[test]
fn conditional_includes_tokens_and_encodings() {
    let mut h = FakeHost::new(GRANTS);
    h.file(
        "~/.ssh/config",
        b"Match host x\n  Include config.d/cond\nHost y\n  Include config.d/%h.conf ${HOME}/z\nInclude config.d/u16 config.d/bom config.d/bin\n",
    );
    h.file("~/.ssh/config.d/cond", b"Host cond\n");
    h.file("~/.ssh/config.d/u16", b"\xff\xfeH\x00o\x00");
    h.file("~/.ssh/config.d/bom", b"\xef\xbb\xbfHost bom\n");
    h.file("~/.ssh/config.d/bin", b"Host a\x00\x01\x02\n");
    let g = run(&mut h);
    let inv = inventory(&g);
    assert!(inv.iter().find(|e| e.alias == "cond").unwrap().conditional);
    assert_eq!(
        g.problems
            .iter()
            .filter(|p| matches!(p, Problem::Tokens { .. }))
            .count(),
        2
    );
    assert!(
        g.problems
            .iter()
            .any(|p| matches!(p, Problem::Utf16 { .. }))
    );
    assert!(g.problems.iter().any(|p| matches!(p, Problem::Bom { .. })));
    assert!(
        g.problems
            .iter()
            .any(|p| matches!(p, Problem::Binary { .. }))
    );
    for p in &g.problems {
        assert!(!p.describe().is_empty());
    }
}

#[test]
fn command_directives_are_found() {
    let mut h = FakeHost::new(GRANTS);
    h.file(
        "~/.ssh/config",
        b"Host a\n  ProxyCommand nc %h %p\nMatch exec \"true\"\n  User x\nInclude extra\n",
    );
    h.file(
        "~/.ssh/extra",
        b"Host b\n  LocalCommand id\n  KnownHostsCommand /bin/kh\n",
    );
    let g = run(&mut h);
    let d = g.command_directives();
    let kinds: Vec<&str> = d.iter().map(|(_, _, k)| k.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "proxycommand",
            "match exec",
            "localcommand",
            "knownhostscommand"
        ]
    );
    assert!(g.evaluation_runs_commands());
}
