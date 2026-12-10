//! The SSH Manager's published host list read as hostile input, the alias
//! rule it and every host contact share, and the `directory` fuzz target's
//! seeds.

mod common;

use crabitty_plugin_audit_log::directory::{
    self, DirHost, Directory, MAX_BYTES, MAX_LINES, MAX_MARKED, NOTE_UNREADABLE, header_word,
};
use crabitty_plugin_audit_log::record::body2;
use crabitty_plugin_audit_log::remote;

fn file(lines: &[&str]) -> Vec<u8> {
    let mut s = format!("{} 1\n", header_word());
    for l in lines {
        s.push_str(l);
        s.push('\n');
    }
    s.into_bytes()
}

#[test]
fn a_list_reads_back_as_written() {
    // Broken, the fields land in the wrong places or the mark is misread.
    let d = Directory::parse(&file(&[
        "web1\tacme\tprod\tweb,front\t1\tweb1,web1.acme.example\t/home/u/.ssh/config",
        "db1\tacme\t\t\t0\tdb1",
    ]));
    assert_eq!(d.note, None);
    assert_eq!(
        d.hosts[0],
        DirHost {
            alias: "web1".into(),
            group: Some("acme".into()),
            env: Some("prod".into()),
            tags: vec!["web".into(), "front".into()],
            marked: true,
            names: vec!["web1".into(), "web1.acme.example".into()],
            config_file: Some("/home/u/.ssh/config".into()),
        }
    );
    assert!(!d.hosts[1].marked);
    assert_eq!(d.hosts[1].group.as_deref(), Some("acme"));
    assert_eq!(d.hosts[1].env, None);
    assert_eq!(d.marked().count(), 1);
    assert_eq!(d.get("WEB1").map(|h| h.alias.as_str()), Some("web1"));
}

#[test]
fn escapes_are_undone_and_commas_split_only_lists() {
    // Broken, an escaped comma splits a tag or a tab escape stays as text.
    let d = Directory::parse(&file(&["h1\tClient\\tA\t\ta\\,b,c\t1\th1"]));
    let h = &d.hosts[0];
    // The tab is a control character: cleaned away.
    assert_eq!(h.group.as_deref(), Some("ClientA"));
    assert_eq!(h.tags, vec!["a,b".to_owned(), "c".to_owned()]);
}

#[test]
fn the_ssh_managers_own_bytes_read_back() {
    // Broken, the list as the SSH Manager writes it (its header word, its
    // escapes, the config file in the seventh field, marked hosts first)
    // is misread. The bytes are what its writer gives for two hosts and
    // the config file `C:\Users\me\cfg,x	y` (with a tab).
    let bytes = format!(
        "{} 1\n\
         web\tClient A\tprod\ta,b\\,c\t1\tweb,10.0.0.1\tC:\\\\Users\\\\me\\\\cfg\\,x\\ty\n\
         db\t\t\t\t0\tdb,db.example\tC:\\\\Users\\\\me\\\\cfg\\,x\\ty\n",
        header_word()
    );
    let d = Directory::parse(bytes.as_bytes());
    assert_eq!(d.note, None);
    assert_eq!(d.hosts.len(), 2);
    let web = &d.hosts[0];
    assert_eq!(web.group.as_deref(), Some("Client A"));
    assert_eq!(web.env.as_deref(), Some("prod"));
    assert_eq!(web.tags, vec!["a".to_owned(), "b,c".to_owned()]);
    assert!(web.marked);
    assert_eq!(web.names, vec!["web".to_owned(), "10.0.0.1".to_owned()]);
    // The tab is a control character: cleaned out of the text kept.
    assert_eq!(web.config_file.as_deref(), Some("C:\\Users\\me\\cfg,xy"));
    let db = &d.hosts[1];
    assert!(!db.marked);
    assert_eq!(db.group, None);
    assert_eq!(db.names, vec!["db".to_owned(), "db.example".to_owned()]);
    assert!(header_word().ends_with("-search-hosts"));
    assert!(header_word().starts_with(crabitty_brand::DIR_NAME));
}

#[test]
fn a_line_with_an_unknown_escape_is_dropped_not_the_file() {
    // Broken, an escape the format does not have is read as text, or it
    // makes the whole list unreadable.
    let d = Directory::parse(&file(&[
        "bad1\tg\\x\t\t\t1\tbad1",
        "bad2\tg\t\t\t1\tbad2\\",
        "good\tg\t\t\t1\tgood",
    ]));
    assert_eq!(d.note, None);
    let aliases: Vec<&str> = d.hosts.iter().map(|h| h.alias.as_str()).collect();
    assert_eq!(aliases, ["good"]);
}

#[test]
fn hostile_lines_are_refused_or_cleaned() {
    // Broken, a bad alias, a second copy of an alias, control or
    // direction characters or a `%` name get through.
    let d = Directory::parse(&file(&[
        "bad alias\tg\t\t\t1\tz",
        "-x\tg\t\t\t1\tz",
        "a;rm\tg\t\t\t1\tz",
        "%h\tg\t\t\t1\tz",
        "web1\tacme\u{202e}\x1b[31m\t\t\t1\tweb1,x%y,web1.example",
        "WEB1\tother\t\t\t1\tweb1",
        "short\tg",
    ]));
    assert_eq!(d.hosts.len(), 1, "{:?}", d.hosts);
    let h = &d.hosts[0];
    assert_eq!(h.group.as_deref(), Some("acme[31m"));
    assert_eq!(h.names, vec!["web1".to_owned(), "web1.example".to_owned()]);
}

#[test]
fn an_unknown_first_line_gives_an_empty_list_and_a_note() {
    // Broken, a list of another version or kind is read as hosts.
    for bad in [
        b"something-else 1\nweb1\tg\t\t\t1\tweb1\n".to_vec(),
        format!("{} 2\nweb1\tg\t\t\t1\tweb1\n", header_word()).into_bytes(),
        format!("{} 1 extra\n", header_word()).into_bytes(),
        Vec::new(),
    ] {
        let d = Directory::parse(&bad);
        assert!(d.hosts.is_empty());
        assert_eq!(d.note.as_deref(), Some(NOTE_UNREADABLE));
    }
}

#[test]
fn the_bounds_hold() {
    // Broken, a long list is read past its line, byte, mark, tag or name
    // bounds.
    let lines: Vec<String> = (0..MAX_LINES + 50)
        .map(|i| format!("h{i}\t\t\t\t1\th{i}"))
        .collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let bytes = file(&refs);
    assert!(
        bytes.len() <= MAX_BYTES,
        "the lines test stays under the bytes"
    );
    let d = Directory::parse(&bytes);
    assert_eq!(d.hosts.len(), MAX_LINES - 1);
    assert_eq!(d.marked().count(), MAX_MARKED);
    // Bytes: a file over 256 KiB is read up to its last whole line there.
    let long = format!("h1\tg\t\t\t1\th1,{}", "n".repeat(MAX_BYTES));
    let d = Directory::parse(&file(&["first\t\t\t\t1\tfirst", long.as_str()]));
    assert_eq!(d.hosts.len(), 1);
    assert_eq!(d.hosts[0].alias, "first");
    // Tags and names.
    let tags: Vec<String> = (0..40).map(|i| format!("t{i}")).collect();
    let names: Vec<String> = (0..40).map(|i| format!("n{i}")).collect();
    let line = format!(
        "h\t{}\t\t{},{}\t1\t{}",
        "g".repeat(200),
        tags.join(","),
        "x".repeat(100),
        names.join(",")
    );
    let h = &Directory::parse(&file(&[line.as_str()])).hosts[0];
    assert_eq!(h.tags.len(), directory::MAX_TAGS);
    assert_eq!(h.names.len(), directory::MAX_NAMES);
    assert_eq!(h.group.as_ref().unwrap().len(), directory::MAX_GROUP);
}

#[test]
fn the_alias_rule_takes_a_bracketed_ipv6_host_as_the_terminal_does() {
    // Broken, `user@[fe80::1]` is refused (no connection record, no
    // search of it), or a colon outside brackets gets through.
    for ok in [
        "web1",
        "u@web1.example",
        "[::1]",
        "user@[fe80::1]",
        "a_b-c.d",
    ] {
        assert!(remote::alias_ok(ok), "{ok}");
        assert!(directory::alias_ok(ok), "{ok}");
    }
    let too_long = "a".repeat(256);
    for bad in [
        "",
        "-oProxyCommand=x",
        "a:b",
        "_x",
        "u@",
        "@h",
        "a@b@c",
        "[fe80::1",
        "[nothost]",
        "[::1]:22",
        "h%h",
        "a b",
        too_long.as_str(),
    ] {
        assert!(!remote::alias_ok(bad), "{bad}");
    }
    // The connection record of such a pane is written.
    let v = body2::Via::new(
        "user@[fe80::1]",
        None,
        None,
        None,
        None,
        body2::MARKS_PLAIN,
        crabitty_plugin_audit_log::describe::SSH_MANAGER,
    );
    assert!(v.is_some());
    let d = Directory::parse(&file(&["user@[fe80::1]\t\t\t\t1\tv6.example"]));
    assert_eq!(d.hosts.len(), 1);
}

#[test]
fn the_path_helper_and_the_file_reader() {
    // Broken, the list is looked for elsewhere, a link is followed or a
    // missing list is called unreadable.
    let root = common::temp_dir("dir-path");
    let p = directory::path(&root);
    assert!(
        p.ends_with(
            std::path::Path::new("plugins")
                .join(directory::SSH_MANAGER)
                .join("data")
                .join("shared")
                .join(directory::SHARE)
        )
    );
    assert_eq!(directory::read_file(&p), Directory::default());
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, file(&["web1\tacme\t\t\t1\tweb1"])).unwrap();
    assert_eq!(directory::read_file(&p).hosts.len(), 1);
    #[cfg(unix)]
    {
        let real = root.join("elsewhere");
        std::fs::rename(&p, &real).unwrap();
        std::os::unix::fs::symlink(&real, &p).unwrap();
        assert_eq!(
            directory::read_file(&p).note.as_deref(),
            Some(NOTE_UNREADABLE)
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The `directory` fuzz target's seeds, each cut short at every length:
/// never a panic, every bound holds.
#[test]
fn directory_fuzz_seeds_replay() {
    // Broken, a seed (or a cut of one) panics the reader or breaks a bound.
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
    let mut n = 0;
    for dir in ["seeds/directory", "regressions/directory"] {
        let Ok(rd) = std::fs::read_dir(base.join(dir)) else {
            continue;
        };
        for e in rd.flatten() {
            let b = std::fs::read(e.path()).unwrap();
            crabitty_plugin_audit_log::fuzz::directory(&b);
            for cut in 0..b.len() {
                crabitty_plugin_audit_log::fuzz::directory(&b[..cut]);
            }
            n += 1;
        }
    }
    assert!(n >= 4, "the seeds are there");
}
