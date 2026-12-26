//! The judge: what is never plain, the stricter rules for fetching, the
//! file format, and the values read with the same parser.

#[allow(dead_code)]
mod support;

use crabitty_gitread::config::{
    self, Judgement, MAX_CONFIG, MAX_NAMED, judge, judge_for_fetch, judge_text,
};
use support::{Temp, repo};

fn reading(text: &str) -> Judgement {
    judge_text(text.as_bytes(), false)
}

fn fetching(text: &str) -> Judgement {
    judge_text(text.as_bytes(), true)
}

fn not_plain(keys: &[&str]) -> Judgement {
    Judgement::NotPlain {
        keys: keys.iter().map(|k| (*k).to_owned()).collect(),
    }
}

/// Broken, a repository could name a program (or a file that brings one
/// in, or another folder to read) and git would be started in it.
#[test]
fn keys_that_name_programs_are_never_plain() {
    for (text, key) in [
        ("[core]\nworktree = /x", "core.worktree"),
        ("[core]\nsshCommand = x", "core.sshcommand"),
        ("[core]\ngitProxy = x", "core.gitproxy"),
        ("[core]\naskPass = x", "core.askpass"),
        ("[core]\npager = x", "core.pager"),
        ("[core]\neditor = x", "core.editor"),
        (
            "[core]\nalternateRefsCommand = x",
            "core.alternaterefscommand",
        ),
        ("[pager]\nstatus = x", "pager.status"),
        ("[hook \"a\"]\ncommand = x", "hook.a.command"),
        ("[hook \"a\"]\nevent = post-index-change", "hook.a.event"),
        ("[include]\npath = x", "include.path"),
        (
            "[includeIf \"gitdir:/\"]\npath = x",
            "includeif.gitdir:/.path",
        ),
        ("[filter \"a\"]\nclean = x", "filter.a.clean"),
        ("[filter \"a\"]\nprocess = x", "filter.a.process"),
        ("[diff]\nexternal = x", "diff.external"),
        ("[diff \"a\"]\ntextconv = x", "diff.a.textconv"),
        ("[diff \"a\"]\ncommand = x", "diff.a.command"),
        ("[diff \"a\"]\nbinary = true", "diff.a.binary"),
        ("[merge \"a\"]\ndriver = x", "merge.a.driver"),
        ("[gpg]\nprogram = x", "gpg.program"),
        ("[gpg \"ssh\"]\nprogram = x", "gpg.ssh.program"),
        ("[credential]\nhelper = x", "credential.helper"),
        (
            "[credential \"https://a\"]\nhelper = x",
            "credential.https://a.helper",
        ),
        ("[url \"ext::x\"]\ninsteadOf = a", "url.ext::x.insteadof"),
        ("[http]\nproxy = x", "http.proxy"),
        ("[protocol \"ext\"]\nallow = always", "protocol.ext.allow"),
        ("[remote \"o\"]\nuploadpack = x", "remote.o.uploadpack"),
        ("[remote \"o\"]\nreceivepack = x", "remote.o.receivepack"),
        ("[remote \"o\"]\nvcs = x", "remote.o.vcs"),
        ("[remote \"o\"]\nproxy = x", "remote.o.proxy"),
        ("[alias]\nst = !x", "alias.st"),
        (
            "[uploadpack]\npackObjectsHook = x",
            "uploadpack.packobjectshook",
        ),
        ("[gc]\nrecentObjectsHook = x", "gc.recentobjectshook"),
        ("[sequence]\neditor = x", "sequence.editor"),
        ("[submodule]\nrecurse = true", "submodule.recurse"),
        ("[submodule \"a\"]\nupdate = !x", "submodule.a.update"),
        (
            "[extensions]\nobjectStorage = files:///x",
            "extensions.objectstorage",
        ),
        (
            "[extensions]\nrefStorage = files:///x",
            "extensions.refstorage",
        ),
        ("[lfs \"extension.a\"]\nclean = x", "lfs.extension.a.clean"),
        (
            "[lfs \"customtransfer.a\"]\npath = x",
            "lfs.customtransfer.a.path",
        ),
        ("[newThing]\nrun = x", "newthing.run"),
        // Known words in the wrong place.
        ("[core \"a\"]\nbare = true", "core.a.bare"),
        ("[core \"a\"]\nhooksPath = x", "core.a.hookspath"),
        ("[core.a]\nfsmonitor = x", "core.a.fsmonitor"),
        ("[branch \"color\"]\nui = x", "branch.color.ui"),
        ("[remote]\nurl = https://a/b", "remote.url"),
        // The old way to write a subsection.
        ("[filter.a]\nclean = x", "filter.a.clean"),
    ] {
        assert_eq!(reading(text), not_plain(&[key]), "{text}");
        assert_eq!(fetching(text), not_plain(&[key]), "{text}");
    }
}

/// Broken, every repository with a hooks folder of its own (husky's, a
/// guard's) or a file-system monitor would ask the person first, although
/// no run of ours uses either; or a value would matter where it does not.
#[test]
fn what_every_run_forces_is_plain_whatever_its_value() {
    for key in ["fsmonitor", "hooksPath", "HOOKSPATH"] {
        for value in [
            "",
            " =",
            " = true",
            " = false",
            " = .husky/_",
            " = \"/x/a program\"",
        ] {
            let text = format!("[core]\n\t{key}{value}\n");
            assert_eq!(reading(&text), Judgement::Plain, "{text}");
            assert_eq!(fetching(&text), Judgement::Plain, "{text}");
        }
    }
    // It hides nothing that stands beside it, and a file that is brought
    // in is not read here, so its own keys would go unjudged.
    assert_eq!(
        reading("[core]\nhooksPath = x\nsshCommand = x\n[include]\npath = x"),
        not_plain(&["core.sshcommand", "include.path"])
    );
}

/// Broken, a filter that only looks like the one of Git LFS would run.
#[test]
fn only_the_standard_lines_of_git_lfs_are_plain() {
    let lfs = "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\
               \tprocess = git-lfs filter-process\n\trequired = true\n";
    assert_eq!(reading(lfs), Judgement::Plain);
    for (text, key) in [
        (
            "[filter \"lfs\"]\nclean = git-lfs clean -- %f; x",
            "filter.lfs.clean",
        ),
        (
            "[filter \"lfs\"]\nclean = \"git-lfs clean -- %f; x\"",
            "filter.lfs.clean",
        ),
        (
            "[filter \"lfs\"]\nclean = ./git-lfs clean -- %f",
            "filter.lfs.clean",
        ),
        ("[filter \"lfs\"]\nclean", "filter.lfs.clean"),
        (
            "[filter \"lfs\"]\nprocess = git-lfs  filter-process",
            "filter.lfs.process",
        ),
        ("[filter \"lfs\"]\nrequired = false", "filter.lfs.required"),
        (
            "[filter \"LFS\"]\nclean = git-lfs clean -- %f",
            "filter.LFS.clean",
        ),
    ] {
        // The first one ends at the `;`, which starts a comment.
        let want = if text.ends_with("%f; x") {
            Judgement::Plain
        } else {
            not_plain(&[key])
        };
        assert_eq!(reading(text), want, "{text}");
    }
}

/// Broken, an address could start a helper program, or an option of ssh
/// could pass for a host.
#[test]
fn addresses_of_remotes() {
    let judged = |url: &str, fetch: bool| {
        let text = format!("[remote \"o\"]\n\turl = \"{url}\"\n");
        judge_text(text.as_bytes(), fetch) == Judgement::Plain
    };
    for url in [
        "https://example.com/a.git",
        "https://person@example.com:8443/a.git",
        "ssh://git@example.com:22/a.git",
        "git@example.com:a/b.git",
        "example:a/b.git",
        "/srv/a.git",
        "../a.git",
        "C:/a.git",
        r"C:\\a.git",
        "./a:b",
        "a/x://b",
    ] {
        assert!(judged(url, false), "{url}, reading");
        assert!(judged(url, true), "{url}, fetching");
    }
    // Reading contacts nothing; a fetch uses https and ssh alone.
    for url in [
        "file:///srv/a.git",
        "http://example.com/a.git",
        "http://person@example.com:8080/a.git",
        "git://example.com/a.git",
    ] {
        assert!(judged(url, false), "{url}, reading");
        assert!(!judged(url, true), "{url}, fetching");
    }
    for url in [
        "",
        "ext::sh -c x",
        "foo::https://example.com/a",
        "ssh://a::b/c",
        "ext:a",
        "ext://a",
        "http://-x/a",
        "http:///a",
        "git://-x/a",
        "git://a@-x/b",
        "HTTPS://example.com/a.git",
        "-oProxyCommand=x",
        "-oProxyCommand=x:a",
        "a@-oProxyCommand=x:a",
        "ssh://-oProxyCommand=x/a",
        "ssh://a@-oProxyCommand=x/a",
        "https:///a",
        r"https://example.com/a\nb",
    ] {
        assert!(!judged(url, false), "{url}, reading");
        assert!(!judged(url, true), "{url}, fetching");
    }
}

/// Broken, a fetch could write the person's own branches or tags.
#[test]
fn a_fetch_is_held_to_stricter_rules() {
    for (spec, plain) in [
        ("+refs/heads/*:refs/remotes/o/*", true),
        ("refs/heads/main:refs/remotes/o/main", true),
        ("^refs/heads/old", true),
        ("+refs/*:refs/*", false),
        ("+refs/heads/*:refs/heads/*", false),
        ("refs/heads/main", false),
        ("refs/heads/a:refs/remotes/../heads/a", false),
        ("refs/heads/a:refs/remotes/", false),
        ("a:refs/remotes/o/a b:refs/heads/b", false),
        ("", false),
    ] {
        let text = format!("[remote \"o\"]\n\tfetch = \"{spec}\"\n");
        assert_eq!(reading(&text), Judgement::Plain, "{spec}");
        assert_eq!(fetching(&text) == Judgement::Plain, plain, "{spec}");
    }
    for text in [
        "[fetch]\npruneTags = true",
        "[fetch]\npruneTags",
        "[remote \"o\"]\npruneTags = yes",
    ] {
        assert_eq!(reading(text), Judgement::Plain, "{text}");
        assert_ne!(fetching(text), Judgement::Plain, "{text}");
    }
}

/// Broken, a repository with a submodule reached over plain http or a path
/// could not be fetched although a fetch never contacts a submodule, or a
/// submodule's address that names a program would pass.
#[test]
fn a_submodules_address_is_judged_as_for_reading_also_before_a_fetch() {
    for (url, plain) in [
        ("https://example.org/lib.git", true),
        ("http://example.org/lib.git", true),
        ("git://example.org/lib.git", true),
        ("file:///srv/lib.git", true),
        ("../lib", true),
        ("ext::sh -c x", false),
        ("-oProxyCommand=x", false),
        ("", false),
    ] {
        let text = format!("[submodule \"lib\"]\n\turl = \"{url}\"\n");
        assert_eq!(reading(&text) == Judgement::Plain, plain, "{url}");
        assert_eq!(fetching(&text) == Judgement::Plain, plain, "{url}");
    }
}

/// Broken, the parser would read a key git reads as another one, and the
/// judgement would be about a different file than git's.
#[test]
fn reads_every_form_of_the_format() {
    // Case: section and key fold, the subsection does not.
    assert_eq!(
        reading("[FILTER \"Ab\"]\nCLEAN = x"),
        not_plain(&["filter.Ab.clean"])
    );
    // Escapes in a subsection; a key on the section's own line; a byte
    // order mark; line ends of Windows; a tab before a subsection.
    assert_eq!(
        reading("\u{feff}[a\t\"b\\\"c\\\\d\\e\"] run = x\r\n"),
        not_plain(&["a.b\"c\\de.run"])
    );
    // A continued line, quotes and a comment do not hide the next key.
    assert_eq!(
        reading("[user]\nname = a \\\n  b \"# ; c\" # d \\\n[core]\nsshCommand = x"),
        not_plain(&["core.sshcommand"])
    );
    // A comment's last backslash does not continue it.
    assert_eq!(
        reading("# words \\\n[core]\nsshCommand = x"),
        not_plain(&["core.sshcommand"])
    );
    // An empty file, a section without keys, a key without a value.
    for text in ["", "\n\n", "[core]", "[core]\nbare", "[core]\nbare\n"] {
        assert_eq!(reading(text), Judgement::Plain, "{text:?}");
    }
}

/// Broken, a file git refuses (or reads otherwise than we do) would pass.
#[test]
fn what_cannot_be_understood_is_not_plain() {
    for (text, line) in [
        ("bare = true", 1),
        ("[core\nbare = true", 1),
        ("[core]\nbare = \"true\n", 2),
        ("[core]\nbare = \"true", 2),
        ("[core]\nbare = a\\x", 2),
        ("[core]\nba_re = true", 2),
        ("[core]\nbare true", 2),
        ("[core]\n\n9a = true", 3),
        ("[core \"a]\nbare = true", 1),
        ("[core \"a\" ]\nbare = true", 1),
        ("[core a]\nbare = true", 1),
        ("[]\nbare = true", 1),
        ("[core]\nbare = tr\0ue", 2),
        ("[core]\n\u{b}bare = true", 2),
    ] {
        assert_eq!(
            reading(text),
            not_plain(&[&format!("line {line} cannot be understood")]),
            "{text:?}"
        );
    }
    let large = vec![b'\n'; usize::try_from(MAX_CONFIG).unwrap() + 1];
    assert_ne!(judge_text(&large, false), Judgement::Plain);
    assert_eq!(judge_text(&large[1..], false), Judgement::Plain);
}

/// Broken, a config with a thousand odd keys would fill the screen, or a
/// key would be named twice.
#[test]
fn names_a_few_keys_once() {
    let mut text = String::from("[a]\nx = 1\nx = 2\n");
    for i in 0..100 {
        text.push_str(&format!("k{i} = 1\n"));
    }
    let Judgement::NotPlain { keys } = reading(&text) else {
        panic!("plain");
    };
    assert_eq!(keys.len(), MAX_NAMED);
    assert_eq!(keys[..3], ["a.x", "a.k0", "a.k1"]);
}

const CLONE: &str = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\
    [remote \"origin\"]\n\turl = https://example.com/a.git\n\
    \tfetch = +refs/heads/*:refs/remotes/origin/*\n\
    [branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n";

/// Broken, a program named in a worktree's own config would be missed, or
/// a repository without a readable config would be read.
#[test]
fn judges_both_files_of_a_repository() {
    let t = Temp::new();
    t.git_folder("a/.git", CLONE);
    let r = repo(&t.path().join("a"));
    assert_eq!(judge(&r), Judgement::Plain);
    assert_eq!(judge_for_fetch(&r), Judgement::Plain);
    for scheme in ["http", "git"] {
        let text = CLONE.replace("https", scheme);
        t.write("a/.git/config", text);
        assert_eq!(judge(&r), Judgement::Plain, "{scheme}");
        assert_eq!(judge_for_fetch(&r), not_plain(&["remote.origin.url"]));
    }
    t.write("a/.git/config", CLONE);
    t.write("a/.git/config.worktree", "[core]\nsshCommand = x\n");
    assert_eq!(judge(&r), not_plain(&["core.sshcommand"]));
    std::fs::remove_file(t.path().join("a/.git/config.worktree")).unwrap();
    std::fs::remove_file(t.path().join("a/.git/config")).unwrap();
    assert_eq!(judge(&r), not_plain(&["the file \"config\" is missing"]));
    // Not a file at all.
    t.folder("a/.git/config");
    assert_eq!(
        judge(&r),
        not_plain(&["the file \"config\" cannot be read"])
    );
}

/// Broken, a trusted repository would stay trusted after its config was
/// changed, or would ask again although nothing changed.
#[test]
fn the_stamp_follows_the_bytes_of_both_files() {
    let t = Temp::new();
    t.git_folder("a/.git", "[core]\nsshCommand = x\n");
    let r = repo(&t.path().join("a"));
    let first = config::stamp(&r).unwrap();
    assert_eq!(config::stamp(&r).unwrap(), first);
    t.write("a/.git/config", "[core]\nsshCommand = y\n");
    let second = config::stamp(&r).unwrap();
    assert_ne!(second, first);
    t.write("a/.git/config.worktree", "");
    assert_ne!(config::stamp(&r).unwrap(), second);
    std::fs::remove_file(t.path().join("a/.git/config")).unwrap();
    assert_eq!(config::stamp(&r), None);
}

/// Broken, the wrong remote would be fetched or shown.
#[test]
fn values_read_with_the_same_parser() {
    let t = Temp::new();
    t.git_folder(
        "a/.git",
        "[remote \"origin\"]\n\turl = https://example.com/a.git ; words\n\turl = other\n\
         [remote \"Origin\"]\n\turl = capital\n\
         [remote \"again\"]\n\turl = one\n\turl =\n\turl = two\n\
         [branch \"feature/x\"]\n\tremote = old\n\tremote = origin\n\
         [user]\n\temail = \"a@example.com\"\n",
    );
    let r = repo(&t.path().join("a"));
    let url = |name| config::remote_url(&r, name);
    assert_eq!(url("origin").as_deref(), Some("https://example.com/a.git"));
    assert_eq!(url("Origin").as_deref(), Some("capital"));
    assert_eq!(url("again").as_deref(), Some("two"));
    assert_eq!(url("none"), None);
    assert_eq!(
        config::branch_remote(&r, "feature/x").as_deref(),
        Some("origin")
    );
    assert_eq!(config::branch_remote(&r, "main"), None);
    assert_eq!(config::user_email(&r).as_deref(), Some("a@example.com"));
    t.write("a/.git/config.worktree", "[user]\nemail = b@example.com\n");
    assert_eq!(config::user_email(&r).as_deref(), Some("b@example.com"));
}
