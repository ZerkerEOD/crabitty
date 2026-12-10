use super::*;

fn os(w: &[&str]) -> Vec<OsString> {
    w.iter().map(OsString::from).collect()
}

fn usage_of(w: &[&str]) -> String {
    match parse(&os(w)) {
        Err(Bad::Usage(m)) => m,
        other => panic!("{w:?}: {other:?}"),
    }
}

#[test]
fn every_usage_error_says_what_is_wrong() {
    // Broken, a mistyped command would run with something left out (and
    // read computers nobody chose), or fail without saying why.
    assert!(usage_of(&[]).contains("search, show, pane, panes or hosts"));
    assert!(usage_of(&["find"]).contains("search, show, pane, panes or hosts"));
    assert_eq!(usage_of(&["search", "--remote"]), SAY_WHICH);
    assert_eq!(usage_of(&["search", "--no-local"]), NOTHING_LEFT);
    assert_eq!(usage_of(&["panes", "--no-local"]), NOTHING_LEFT);
    assert_eq!(
        usage_of(&["search", "--on", "group:a", "--on", "group:b"]),
        ONE_AT_A_TIME
    );
    assert_eq!(
        usage_of(&["search", "--on", "tag:a", "--on", "prox1"]),
        ONE_AT_A_TIME
    );
    assert_eq!(
        usage_of(&["search", "--on", "remote", "--on", "group:a"]),
        ONE_AT_A_TIME
    );
    assert!(usage_of(&["search", "--on", "-oProxyCommand=x"]).contains("not an SSH alias"));
    assert!(usage_of(&["search", "--on"]).contains("needs a value"));
    assert!(usage_of(&["search", "--on", ""]).contains("needs a value"));
    // Inside the query too, one kind of choice at a time.
    assert_eq!(
        usage_of(&["search", "on:group:a", "--on", "tag:b"]),
        ONE_AT_A_TIME
    );
    assert_eq!(
        usage_of(&["search", "--on", "env:a", "on:prox1"]),
        ONE_AT_A_TIME
    );
    assert_eq!(
        usage_of(&["search", "--local-only", "--on", "prox1"]),
        LOCAL_ONLY_ALONE
    );
    assert_eq!(
        usage_of(&["search", "--local-only", "--remote", "--on", "group:a"]),
        LOCAL_ONLY_ALONE
    );
    assert_eq!(
        usage_of(&["search", "--local-only", "--no-local", "--on", "group:a"]),
        LOCAL_ONLY_NO_LOCAL
    );
    assert_eq!(
        usage_of(&["search", "--local-only", "--no-local"]),
        LOCAL_ONLY_NO_LOCAL
    );
    assert!(usage_of(&["show", "w1.2", "--local-only"]).contains("not an option"));
    assert!(usage_of(&["search", "--limit", "0"]).contains("from 1 to 2000"));
    assert!(usage_of(&["search", "--limit", "2001"]).contains("from 1 to 2000"));
    assert!(usage_of(&["search", "--limit", "x"]).contains("from 1 to 2000"));
    assert!(usage_of(&["search", "--output"]).contains("not an option of history search"));
    assert!(usage_of(&["show"]).contains("needs the ID"));
    assert!(usage_of(&["pane"]).contains("needs the ID"));
    assert!(usage_of(&["show", "w1.2", "w1.3"]).contains("takes no word"));
    assert!(usage_of(&["panes", "x"]).contains("takes no word"));
    assert!(usage_of(&["hosts", "-H", "box"]).contains("not an option"));
    assert!(usage_of(&["show", "w1.2", "--raw-output"]).contains("--raw-output"));
    assert!(usage_of(&["show", "w1.2", "--raw-output", "--json"]).contains("--raw-output"));
    assert!(usage_of(&["pane", "w1.2", "--before", "x"]).contains("from 0 to 500"));
    assert!(usage_of(&["search", "-H", "-x"]).contains("not an SSH alias"));
    for w in [
        &["search", "-H", "box", "--remote", "--on", "prox1"][..],
        &["search", "-H", "box", "--on", "here"],
        &["search", "-H", "box", "--no-local"],
        &["search", "-H", "box", "on:prox1"],
        &["search", "-H", "box", "skip:prox1"],
        &["search", "-H", "box", "on:group:lab"],
        &["search", "-H", "box", "--local-only"],
    ] {
        assert_eq!(usage_of(w), ONLY_SESSIONS, "{w:?}");
    }
    // A word after `--` is a word, never an option.
    let a = parse(&os(&["search", "--", "--remote"])).unwrap();
    assert_eq!(a.words, vec!["--remote".to_owned()]);
    assert!(!a.remote);
}

#[test]
fn shared_accounts_and_paired_devices_are_refused() {
    // Broken, a connection that may not read the audit log would be
    // tried, or refused with a usage error instead of exit 7.
    for w in [
        &["search", "--of", "dana"][..],
        &["show", "w1.2", "-D", "phone"],
        &["panes", "--of", "dana", "--json"],
    ] {
        match parse(&os(w)) {
            Err(b @ Bad::Refused(_)) => {
                assert_eq!(b.code(), exit_code::REFUSED);
                assert!(
                    b.message()
                        .starts_with("Only an administrator connection can read the audit log of"),
                    "{b:?}"
                );
            }
            other => panic!("{w:?}: {other:?}"),
        }
    }
}

#[test]
fn which_logs_the_words_choose() {
    // Broken, a search would read computers it was not asked to read, or
    // leave out this computer when nothing said so.
    let c = |w: &[&str]| choose(&parse(&os(w)).unwrap()).unwrap();
    let all = c(&["search", "x"]);
    assert!(all.here && all.sessions);
    assert_eq!(all.remote, Remote::No);
    // A selector narrows this computer and reads its marked computers.
    let g = c(&["search", "--remote", "--on", "group:lab"]);
    assert!(g.here && g.sessions && g.contact);
    assert_eq!(g.remote, Remote::No);
    assert_eq!(g.selectors, vec![Selector::Group("lab".into())]);
    assert_eq!(
        c(&["search", "--on", "group:lab"]),
        g,
        "a selector alone is enough"
    );
    // The same words inside the query act as the options do.
    assert_eq!(c(&["search", "on:group:lab", "make"]), g);
    let t = c(&["search", "--on", "tag:gpu", "--no-local"]);
    assert!(!t.here && !t.sessions && t.contact);
    assert_eq!(t.selectors, vec![Selector::Tag("gpu".into())]);
    let e = c(&["search", "--on", "env:prod", "--local-only"]);
    assert!(e.here && e.sessions && !e.contact);
    assert_eq!(e.selectors, vec![Selector::Env("prod".into())]);
    let h = c(&["search", "on:prox1", "--on", "prox2", "skip:prox3"]);
    assert_eq!(
        h.remote,
        Remote::Hosts(vec!["prox2".into(), "prox1".into()])
    );
    assert!(h.selectors.is_empty());
    assert_eq!(h.skip, vec!["prox3".to_owned()]);
    assert_eq!(c(&["search", "--on", "remote"]).remote, Remote::All);
    let here = c(&["search", "--on", "here"]);
    assert!(here.here && !here.sessions);
    let s = c(&["panes", "--on", "sessions"]);
    assert!(!s.here && s.sessions);
    // On a host, only its sessions.
    let a = parse(&os(&["search", "-H", "box", "--on", "sessions"])).unwrap();
    assert_eq!(a.host.as_deref(), Some("box"));
}

#[test]
fn query_words_and_times_become_the_filter() {
    // Broken, a word with a space would split, `--since` would be
    // ignored, or `--output-text` would not reach the search.
    let local = LocalTime::fixed(0);
    let now = 10 * 86_400_000;
    let a = parse(&os(&[
        "search",
        "make test",
        "exit:fail",
        "--since",
        "2h",
        "--output-text",
    ]))
    .unwrap();
    let f = filter(&a, now, &local).unwrap();
    assert_eq!(f.words, vec!["make test".to_owned()]);
    assert_eq!(f.from, Some(now - 2 * 3_600_000));
    assert!(f.output);
    assert_ne!(f.exit, Default::default());
    // `via:` and `group:` keep commands of a connection, as in the tab;
    // scope words do not reach the filter.
    let v = parse(&os(&[
        "search",
        "via:web1",
        "GROUP:acme",
        "on:group:acme",
        "ls",
    ]))
    .unwrap();
    let f = filter(&v, now, &local).unwrap();
    assert_eq!(f.via.as_deref(), Some("web1"));
    assert_eq!(f.group.as_deref(), Some("acme"));
    assert_eq!(f.words, vec!["ls".to_owned()]);
    let bad = parse(&os(&["search", "--since", "soon"])).unwrap();
    assert!(matches!(filter(&bad, now, &local), Err(Bad::Usage(m)) if m.contains("--since")));
}

#[test]
fn a_selector_that_names_nothing_is_said_with_the_audit_logs_sentence() {
    // Broken, a group that does not exist would read every host, or say
    // so in a second wording.
    let c = choose(&parse(&os(&["search", "--on", "group:nope"])).unwrap()).unwrap();
    let notes = vec![scope::note_no_group("nope")];
    assert_eq!(
        names_nothing(&c, &notes),
        Some(scope::note_no_group("nope"))
    );
    assert_eq!(names_nothing(&c, &[]), None);
}

#[test]
fn the_exit_status_follows_the_table() {
    // Broken, a script could not tell "nothing matched" from "nothing
    // could be read" or from "a computer did not answer".
    let o = |rows, read_any, unreachable, refused| Outcome {
        rows,
        read_any,
        unreachable,
        refused,
    };
    assert_eq!(status(o(3, true, false, false)), 0);
    assert_eq!(status(o(0, true, false, false)), 1);
    assert_eq!(status(o(0, false, false, false)), 4);
    assert_eq!(status(o(3, true, true, false)), 6);
    assert_eq!(status(o(0, false, true, false)), 6);
    assert_eq!(status(o(0, false, false, true)), 7);
    assert_eq!(status(o(2, true, true, true)), 6);
    assert_eq!(Bad::Usage(String::new()).code(), 2);
}

/// The subset of JSON Schema the schemas beside the commands use.
fn check(s: &serde_json::Value, v: &serde_json::Value, at: &str, errors: &mut Vec<String>) {
    use serde_json::Value;
    let Some(obj) = s.as_object() else {
        errors.push(format!("{at}: not a schema"));
        return;
    };
    for (k, kw) in obj {
        match k.as_str() {
            "$schema" | "title" | "description" => {}
            "type" => {
                let types: Vec<&str> = match kw {
                    Value::String(t) => vec![t.as_str()],
                    Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                    _ => vec![],
                };
                let ok = types.iter().any(|t| match *t {
                    "object" => v.is_object(),
                    "array" => v.is_array(),
                    "string" => v.is_string(),
                    "boolean" => v.is_boolean(),
                    "null" => v.is_null(),
                    "integer" => v.is_u64() || v.is_i64(),
                    _ => false,
                });
                if !ok {
                    errors.push(format!("{at}: {v} is not {types:?}"));
                }
            }
            "const" if kw != v => errors.push(format!("{at}: {v} is not {kw}")),
            "const" => {}
            "enum" => {
                if !kw.as_array().is_some_and(|a| a.contains(v)) {
                    errors.push(format!("{at}: {v} is not one of {kw}"));
                }
            }
            "required" => {
                for r in kw
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if v.as_object().is_some_and(|o| !o.contains_key(r)) {
                        errors.push(format!("{at}: lacks {r}"));
                    }
                }
            }
            "properties" => {
                if let (Some(p), Some(o)) = (kw.as_object(), v.as_object()) {
                    for (name, sub) in p {
                        if let Some(x) = o.get(name) {
                            check(sub, x, &format!("{at}.{name}"), errors);
                        }
                    }
                    for name in o.keys() {
                        if !p.contains_key(name) {
                            errors.push(format!("{at}: key {name} is not in the schema"));
                        }
                    }
                }
            }
            "items" => {
                for (i, x) in v.as_array().into_iter().flatten().enumerate() {
                    check(kw, x, &format!("{at}[{i}]"), errors);
                }
            }
            "minimum" => {
                if let (Some(m), Some(x)) = (kw.as_f64(), v.as_f64())
                    && x < m
                {
                    errors.push(format!("{at}: {x} < {m}"));
                }
            }
            "pattern" => {
                let re = regex::Regex::new(kw.as_str().unwrap_or("")).unwrap();
                if let Some(x) = v.as_str()
                    && !re.is_match(x)
                {
                    errors.push(format!("{at}: {x:?} does not match"));
                }
            }
            other => errors.push(format!("{at}: keyword {other}")),
        }
    }
}

fn valid(line: &str) -> serde_json::Value {
    let schema: serde_json::Value = serde_json::from_str(SCHEMA).unwrap();
    let v: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
    let mut errors = Vec::new();
    check(&schema, &v, "$", &mut errors);
    assert!(errors.is_empty(), "{errors:?}\n{line}");
    v
}

fn sample_row() -> Row {
    use crabitty_plugin_audit_log::query::{OutSummary, RowVia};
    Row {
        id: "local|log2|3|17".into(),
        kind: RowKind::Command,
        at: 1_765_000_000_000,
        ended: Some(1_765_000_001_000),
        exit: Some(0),
        run: "00000000000000aa".into(),
        pane: 4,
        cmd: 9,
        state: Some("finished".into()),
        command: Some("make test".into()),
        cwd: Some("/srv".into()),
        host: Some("box".into()),
        user: Some("me".into()),
        session_name: Some("work".into()),
        window_title: None,
        tab_title: None,
        elevated: None,
        elevated_by: None,
        out: Some(OutSummary {
            state: "stored".into(),
            bytes: Some(10),
            stored: Some(10),
            cut: None,
            lost: None,
        }),
        text: None,
        excerpt: None,
        parent: None,
        via: Some(RowVia {
            alias: "prox1".into(),
            target: None,
            group: Some("lab".into()),
        }),
    }
}

#[test]
fn the_json_lines_keep_their_golden_form_and_their_schema() {
    // Broken, a key would be renamed, moved, dropped or added without the
    // schema saying so, and programs reading version 1 would break.
    let r = sample_row();
    let line = print::json_row("service", "Sessions on this computer", Some("s3.17"), &r);
    assert_eq!(
        line,
        concat!(
            r#"{"v":1,"type":"row","id":"service|local|log2|3|17","handle":"s3.17","source":"service","#,
            r#""source_title":"Sessions on this computer","kind":"command","at":1765000000000,"#,
            r#""ended":1765000001000,"exit":0,"state":"finished","run":"00000000000000aa","pane":4,"#,
            r#""cmd":9,"command":"make test","cwd":"/srv","host":"box","user":"me","session":"work","#,
            r#""window":null,"tab":null,"elevated":null,"elevated_by":null,"#,
            r#""output":{"state":"stored","bytes":10,"stored":10,"cut":null,"lost":null},"#,
            r#""excerpt":null,"text":null,"via":{"alias":"prox1","target":null,"group":"lab"},"#,
            r#""inside":null,"#,
            r#""untrusted":["command","cwd","host","user","session","window","tab","excerpt","text","inside"]}"#
        )
    );
    valid(&line);
    // An entry under another command says which one: its count and its
    // line, cleaned.
    let mut entry = sample_row();
    entry.parent = Some(crabitty_plugin_audit_log::query::RowParent {
        cmd: 3,
        command: Some("ssh -J bastion \u{1b}[31mbox".to_owned()),
    });
    let line = print::json_row(
        "service",
        "Sessions on this computer",
        Some("s3.17"),
        &entry,
    );
    assert!(
        line.contains(r#""inside":{"cmd":3,"command":"ssh -J bastion [31mbox"},"#),
        "{line}"
    );
    valid(&line);
    valid(&print::json_source(
        "host:prox1",
        "prox1",
        "unreachable",
        Some("Offline: prox1 could not be reached."),
    ));
    valid(&print::json_source(
        "local",
        "Windows on this computer",
        "done",
        None,
    ));
    valid(&print::json_note("1 computer searched, 1 offline."));
    valid(&print::json_end(3, true));
    valid(&print::json_error("usage", SAY_WHICH));
    valid(&print::json_host(
        "prox1",
        Some("lab"),
        None,
        &["gpu"],
        "needs-sign-in",
        Some("x"),
    ));
    let p = crabitty_plugin_audit_log::query::PaneSummary {
        run: "00000000000000aa".into(),
        pane: 4,
        session_name: Some("work".into()),
        window_title: None,
        tab_title: None,
        host: None,
        first: 1,
        last: 2,
        count: 3,
    };
    valid(&print::json_pane("local", &p));
    let d = remote::DetailsView {
        row: r.clone(),
        fields: vec![(
            "Command".into(),
            crabitty_plugin_rpc::views::FieldValue::Exit(0),
        )],
        seq: 17,
        verdict: remote::Verdict::Verified,
        verdict_text: "Verified".into(),
    };
    let local = LocalTime::fixed(0);
    let v = valid(&print::json_details(
        &print::Shown {
            source: "local",
            details: &d,
            output_text: Some("a\nb"),
            output_note: None,
            output_raw: Some(b"\x1b]52;c;x\x07"),
        },
        &local,
    ));
    assert_eq!(v["output_text"], "a\nb");
    assert_eq!(v["output_b64"], print::base64(b"\x1b]52;c;x\x07"));
    let out = print::Obj::line("output")
        .text("id", "local|local|log2|3|17")
        .lines("output_text", Some("x"))
        .opt("output_note", None)
        .list("untrusted", &["output_text"])
        .done();
    valid(&out);
}

#[test]
fn the_help_is_asked_for_in_the_usual_ways_and_not_by_a_search_word() {
    // Broken, `history --help` would answer with a usage error and seven
    // lines (there was no way to read the whole help), or a search for
    // the word after `--` would print the help instead of searching.
    for yes in [
        &[][..],
        &["help"],
        &["--help"],
        &["-h"],
        &["search", "--help"],
        &["show", "w3.17", "-h"],
    ] {
        assert!(asks_for_help(&os(yes)), "{yes:?}");
    }
    for no in [
        &["search", "make"][..],
        &["search", "--", "--help"],
        &["search", "--", "-h"],
        &["hosts"],
    ] {
        assert!(!asks_for_help(&os(no)), "{no:?}");
    }
}

#[test]
fn usage_and_help_name_every_command() {
    // Broken, a command or an option would be missing from the help a
    // person reads.
    let u = usage();
    for w in [
        "history search",
        "history show",
        "history pane",
        "history panes",
        "history hosts",
        "--remote",
        "--no-local",
        "--on WHICH",
        "--since",
        "--limit",
        "--output-text",
        "--raw-output",
        "-H HOST",
        "Exit status",
    ] {
        assert!(u.contains(w), "{w}");
    }
    assert!(!u.chars().any(|c| c == '\t'));
}

/// Broken, this shows the table of `history hosts` with its cells not
/// under their titles (a short name followed at once by its group, an
/// empty cell shifting the rest of the line).
#[test]
fn the_hosts_table_lines_up_under_its_titles() {
    let cells = [
        ["web1".to_owned(), "acme".to_owned(), "-".to_owned()],
        [
            "a-long-computer-name".to_owned(),
            "-".to_owned(),
            "db,prod".to_owned(),
        ],
    ];
    let w = host_widths(&cells);
    assert_eq!(w, [20, 5, 7]);
    let head = host_line(HOST_TITLES, w, "STATE");
    let rows: Vec<String> = cells
        .iter()
        .map(|c| {
            host_line(
                [c[0].as_str(), c[1].as_str(), c[2].as_str()],
                w,
                "unchecked",
            )
        })
        .collect();
    assert_eq!(head, "COMPUTER              GROUP  TAGS     STATE");
    assert_eq!(rows[0], "web1                  acme   -        unchecked");
    assert_eq!(rows[1], "a-long-computer-name  -      db,prod  unchecked");
    // Every column starts at the same place on every line.
    for l in &rows {
        assert_eq!(l.find("unchecked"), head.find("STATE"));
    }
    // With short cells the titles set the widths.
    assert_eq!(host_widths(&[]), [8, 5, 4]);
}
