//! The history tools' pure parts: who gets them, their arguments with and
//! without the two flags, the scope a search may read, and the cleaning
//! and placing of what they return. The server around them is tested in
//! `tests.rs`.

use std::path::PathBuf;
use std::time::Duration;

use crabitty_core::launch::PairedVia;
use crabitty_core::launch::control::Reach;
use crabitty_core::views as cv;
use crabitty_plugin_audit_log::clock::LocalTime;
use crabitty_plugin_audit_log::query::{Row, RowKind, RowParent, RowVia};
use crabitty_plugin_audit_log::remote::{DetailsView, Reach as HostReach, Verdict};
use crabitty_plugin_audit_log::scope::Selector;
use crabitty_plugin_rpc::hosts::ReachKind;
use crabitty_plugin_rpc::views::FieldValue;
use crabitty_session_proto::control::Rights;
use serde_json::{Map, Value, json};

use super::*;

/// A command line, a folder and titles a program in a pane could have
/// chosen: escape sequences (a clipboard write, a title, a colour), a bell,
/// C1 controls, a direction override, a zero-width joiner, line breaks.
pub(crate) const HOSTILE: &str = "rm -rf x\u{1b}]52;c;Zm9v\u{7}\u{1b}]0;owned\u{7}\u{1b}[31m\u{9b}2J\u{202e}gnp.exe\u{200d}\r\nnext";

/// A row of `source` whose texts are `text`.
pub(crate) fn row(id: &str, text: &str) -> Row {
    Row {
        id: id.to_owned(),
        kind: RowKind::Command,
        at: 1_765_000_000_000,
        ended: Some(1_765_000_001_000),
        exit: Some(1),
        run: "00112233aabbccdd".to_owned(),
        pane: 4,
        cmd: 7,
        state: Some("finished".to_owned()),
        command: Some(text.to_owned()),
        cwd: Some(text.to_owned()),
        host: Some(text.to_owned()),
        user: Some(text.to_owned()),
        session_name: Some(text.to_owned()),
        window_title: Some(text.to_owned()),
        tab_title: Some(text.to_owned()),
        elevated: None,
        elevated_by: None,
        out: None,
        text: None,
        excerpt: Some(text.to_owned()),
        // The command it ran inside: its line is text a pane chose too.
        parent: Some(RowParent {
            cmd: 6,
            command: Some(text.to_owned()),
        }),
        via: Some(RowVia {
            alias: "prox1".to_owned(),
            target: Some("me@prox1:22".to_owned()),
            group: Some("lab".to_owned()),
        }),
    }
}

/// Access as a server has it; no folder is read by these tests.
pub(crate) fn access(output: bool, remote: bool) -> Access {
    Access {
        output,
        remote,
        host: None,
        data_root: None,
        state_dir: None,
        endpoint: None,
        wait: Duration::from_secs(1),
    }
}

fn args(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(o) => o,
        other => panic!("not an object: {other}"),
    }
}

/// Every string anywhere in `v` (keys too).
fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => {
            for (k, x) in o {
                out.push(k.clone());
                strings(x, out);
            }
        }
        _ => {}
    }
}

/// A character no answer may carry: a control (line breaks only inside
/// output text), a direction or invisible format character.
fn hostile_char(c: char, in_output: bool) -> bool {
    (c.is_control() && !(in_output && c == '\n'))
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

fn assert_clean(v: &Value) {
    let mut all = Vec::new();
    strings(v, &mut all);
    for s in &all {
        let output = s.contains('\n');
        assert!(
            !s.chars().any(|c| hostile_char(c, output)),
            "a hostile character came through: {s:?}"
        );
    }
}

// ------------------------------------------------------------ who

#[test]
fn listed_only_for_the_own_daemon_with_read_history_and_never_widened_by_a_token() {
    // Broken, this would offer the audit log to another account's or a
    // paired device's connection, to a server whose --rights left
    // read_history out, or through a token that lacks it or is bound to
    // one session.
    let all = Rights::ALL;
    let host = Reach::Host("box".into());
    assert_eq!(why_not(&Reach::Own, all, &TokenHolds::NoToken), None);
    assert_eq!(why_not(&host, all, &TokenHolds::NoToken), None);
    assert_eq!(
        why_not(
            &Reach::Own,
            Rights(Rights::READ_HISTORY),
            &TokenHolds::NoToken
        ),
        None
    );
    assert!(why_not(&Reach::Of("dana".into()), all, &TokenHolds::NoToken).is_some());
    for via in [None, Some(PairedVia::Direct), Some(PairedVia::Hosted)] {
        let paired = Reach::Paired {
            name: "phone".into(),
            via,
        };
        assert!(why_not(&paired, all, &TokenHolds::NoToken).is_some());
    }
    for asked in [
        Rights(Rights::READ_SCREEN),
        Rights(Rights::READ_SCREEN | Rights::WRITE),
        Rights(Rights::WRITE),
    ] {
        assert!(
            why_not(&Reach::Own, asked, &TokenHolds::NoToken).is_some(),
            "{asked:?}"
        );
    }
    let holds = |rights: u8, one_session: bool| TokenHolds::Holds {
        rights: Rights(rights),
        one_session,
    };
    assert_eq!(
        why_not(&Reach::Own, all, &holds(Rights::READS, false)),
        None
    );
    assert_eq!(
        why_not(&Reach::Own, all, &holds(Rights::KNOWN, false)),
        None
    );
    assert!(why_not(&Reach::Own, all, &holds(Rights::READ_SCREEN, false)).is_some());
    assert!(why_not(&Reach::Own, all, &holds(Rights::WRITE, false)).is_some());
    assert!(why_not(&Reach::Own, all, &holds(Rights::READS, true)).is_some());
    assert!(why_not(&Reach::Own, all, &TokenHolds::Unknown).is_some());
    // A token never adds what --rights took away.
    assert!(
        why_not(
            &Reach::Own,
            Rights(Rights::READ_SCREEN),
            &holds(Rights::KNOWN, false)
        )
        .is_some()
    );
    // Without a daemon, a token's rights are not learnt.
    let nowhere = super::super::super::port::Live::at(std::path::Path::new(
        "/nonexistent/folder/for/a/test.sock",
    ));
    assert_eq!(token_holds(&nowhere, "agent"), TokenHolds::Unknown);
}

// ------------------------------------------------------------ arguments

#[test]
fn output_and_marked_computers_are_refused_without_their_flags_and_taken_with_them() {
    // Broken, an agent would get stored output or contact marked
    // computers from a server started without --history-output or
    // --history-remote, or the refusal would not tell the person which
    // flag opens it.
    let plain = access(false, false);
    let out = access(true, false);
    let far = access(false, true);
    for (tool, a) in [
        ("history_search", json!({ "output_text": true })),
        ("history_show", json!({ "id": "s0.1", "output": true })),
        ("history_pane", json!({ "id": "w2.3", "output": true })),
    ] {
        let e = read(tool, &args(a.clone()), &plain).unwrap_err();
        assert_eq!(e, NEEDS_OUTPUT, "{tool}");
        assert!(e.contains("--history-output"));
        assert!(read(tool, &args(a.clone()), &far).is_err(), "{tool}");
        assert!(read(tool, &args(a), &out).is_ok(), "{tool}");
    }
    // false asks for nothing.
    assert!(
        read(
            "history_show",
            &args(json!({ "id": "s0.1", "output": false })),
            &plain
        )
        .is_ok()
    );
    for (tool, a) in [
        ("history_search", json!({ "on": ["group:acme"] })),
        ("history_search", json!({ "on": "tag:db" })),
        ("history_show", json!({ "id": "prox1/0.5" })),
        ("history_pane", json!({ "id": "host:prox1|local|log2|0|5" })),
    ] {
        let e = read(tool, &args(a.clone()), &plain).unwrap_err();
        assert_eq!(e, NEEDS_REMOTE, "{tool}");
        assert!(e.contains("--history-remote"));
        assert!(read(tool, &args(a.clone()), &out).is_err(), "{tool}");
        assert!(read(tool, &args(a), &far).is_ok(), "{tool}");
    }
    assert_eq!(
        read(
            "history_search",
            &args(json!({ "on": ["group:acme", "tag:db"] })),
            &far
        ),
        Ok(Ask::Search {
            words: vec![],
            on: vec!["group:acme".into(), "tag:db".into()],
            since: None,
            before: None,
            limit: cmd::DEFAULT_LIMIT,
            output_text: false,
        })
    );
}

#[test]
fn every_argument_is_checked_at_its_edge() {
    // Broken, a value past a limit would reach the reader, or a mistake
    // would come back without the argument's name.
    let a = access(true, true);
    let ok = |t: &str, v: Value| read(t, &args(v), &a).is_ok();
    let bad = |t: &str, v: Value, key: &str| {
        let e = read(t, &args(v.clone()), &a).unwrap_err();
        assert!(e.starts_with(key), "{t} {v}: {e}");
    };
    assert!(ok("history_search", json!({})));
    assert!(ok("history_search", json!({ "limit": 1 })));
    assert!(ok("history_search", json!({ "limit": LIMIT_MAX })));
    bad("history_search", json!({ "limit": 0 }), "limit");
    bad("history_search", json!({ "limit": LIMIT_MAX + 1 }), "limit");
    bad("history_search", json!({ "limit": "5" }), "limit");
    assert!(ok(
        "history_search",
        json!({ "query": "x".repeat(QUERY_MAX) })
    ));
    bad(
        "history_search",
        json!({ "query": "x".repeat(QUERY_MAX + 1) }),
        "query",
    );
    bad("history_search", json!({ "query": "ls\u{1b}[2J" }), "query");
    bad("history_search", json!({ "query": 3 }), "query");
    assert!(ok(
        "history_search",
        json!({ "since": "2h", "before": "2026-12-01" })
    ));
    assert!(ok("history_search", json!({ "since": "30m" })));
    bad("history_search", json!({ "since": "soon" }), "since");
    bad(
        "history_search",
        json!({ "before": "x".repeat(WHEN_MAX + 1) }),
        "before",
    );
    bad("history_search", json!({ "on": [] }), "on");
    bad(
        "history_search",
        json!({ "on": vec!["a"; ON_MAX + 1] }),
        "on",
    );
    bad("history_search", json!({ "on": [""] }), "on");
    bad("history_search", json!({ "on": [3] }), "on");
    bad(
        "history_search",
        json!({ "on": ["x".repeat(ON_VALUE_MAX + 1)] }),
        "on",
    );
    bad("history_search", json!({ "target": "work" }), "target");
    bad(
        "history_search",
        json!({ "output_text": "yes" }),
        "output_text",
    );
    for t in ["history_show", "history_pane"] {
        bad(t, json!({}), "id");
        bad(t, json!({ "id": "" }), "id");
        bad(t, json!({ "id": "not a handle" }), "id");
        bad(t, json!({ "id": "x".repeat(ID_MAX + 1) }), "id");
        bad(t, json!({ "id": "s1.2", "query": "x" }), "query");
        assert!(ok(t, json!({ "id": "s1.2" })));
        assert!(ok(t, json!({ "id": "w3.17" })));
        assert!(ok(t, json!({ "id": "service|local|log2|1|2" })));
    }
    assert!(ok(
        "history_pane",
        json!({ "id": "s1.2", "before": 0, "after": AROUND_MAX })
    ));
    bad(
        "history_pane",
        json!({ "id": "s1.2", "before": AROUND_MAX + 1 }),
        "before",
    );
    bad(
        "history_pane",
        json!({ "id": "s1.2", "after": -1 }),
        "after",
    );
    assert_eq!(
        read("history_pane", &args(json!({ "id": "w3.17" })), &a),
        Ok(Ask::Pane {
            source: remote::LOCAL.into(),
            row: "local|log2|3|17".into(),
            before: cmd::AROUND,
            after: cmd::AROUND,
            output: false,
        })
    );
    // With -H only the sessions of that host.
    let mut h = access(true, true);
    h.host = Some("box".into());
    assert!(read("history_show", &args(json!({ "id": "s1.2" })), &h).is_ok());
    assert_eq!(
        read("history_show", &args(json!({ "id": "w1.2" })), &h),
        Err(cmd::ONLY_SESSIONS.to_owned())
    );
}

#[test]
fn a_query_splits_as_the_history_tab_reads_it() {
    // Broken, a quoted phrase would be searched as separate words, or a
    // scope word inside quotes would be lost.
    assert_eq!(split_query(""), Vec::<String>::new());
    assert_eq!(split_query("  git   push "), ["git", "push"]);
    assert_eq!(
        split_query("\"git push\" cwd:\"/my dir\" exit:fail"),
        ["git push", "cwd:/my dir", "exit:fail"]
    );
    assert_eq!(split_query("on:group:acme ls"), ["on:group:acme", "ls"]);
}

#[test]
fn without_the_remote_flag_a_query_never_contacts_a_marked_computer() {
    // Broken, `on:` words typed inside the query would reach marked
    // computers from a server started without --history-remote, or `out:`
    // would search stored output without --history-output.
    let local = LocalTime::fixed(0);
    let now = 1_765_000_000_000;
    let search = |q: &str, on: &[&str]| Ask::Search {
        words: split_query(q),
        on: on.iter().map(|s| (*s).to_owned()).collect(),
        since: None,
        before: None,
        limit: 10,
        output_text: false,
    };
    let plain = access(false, false);
    for q in ["on:remote ls", "on:prox1 ls", "ls on:remote"] {
        assert_eq!(
            plan(&search(q, &[]), &plain, now, &local).unwrap_err(),
            NEEDS_REMOTE,
            "{q}"
        );
    }
    assert_eq!(
        plan(&search("out:secret", &[]), &plain, now, &local).unwrap_err(),
        NEEDS_OUTPUT
    );
    // A group only narrows this computer's commands; nobody is contacted.
    let (c, f) = plan(&search("on:group:acme ls", &[]), &plain, now, &local).unwrap();
    assert_eq!(c.selectors, vec![Selector::Group("acme".into())]);
    assert!(!c.contact);
    assert_eq!(c.remote, Remote::No);
    assert!(c.here && c.sessions);
    assert_eq!(f.words, vec!["ls".to_owned()]);
    assert!(!f.output);
    // With the flags: contacted, and output searched.
    let both = access(true, true);
    let (c, _) = plan(&search("ls", &["group:acme"]), &both, now, &local).unwrap();
    assert!(c.contact);
    assert_eq!(c.selectors, vec![Selector::Group("acme".into())]);
    let (c, _) = plan(&search("on:remote", &[]), &both, now, &local).unwrap();
    assert_eq!(c.remote, Remote::All);
    let (_, f) = plan(&search("out:secret", &[]), &both, now, &local).unwrap();
    assert!(f.output);
    // One kind of choice at a time, as the command.
    assert_eq!(
        plan(&search("", &["group:a", "tag:b"]), &both, now, &local).unwrap_err(),
        cmd::ONE_AT_A_TIME
    );
    // With -H: the sessions of that host only.
    let mut h = access(true, true);
    h.host = Some("box".into());
    assert_eq!(
        plan(&search("", &["group:a"]), &h, now, &local).unwrap_err(),
        cmd::ONLY_SESSIONS
    );
    assert_eq!(
        plan(&search("on:here ls", &[]), &h, now, &local).unwrap_err(),
        cmd::ONLY_SESSIONS
    );
    assert!(plan(&search("on:sessions ls", &[]), &h, now, &local).is_ok());
}

// ------------------------------------------------------------ results

fn title(s: &str) -> String {
    print::source_title(s, None)
}

#[test]
fn hostile_command_lines_come_back_cleaned_and_under_terminal_with_the_note() {
    // Broken, a command line, folder or title would carry escape
    // sequences, controls or direction overrides to the AI tool, or would
    // sit outside the field that says it is data.
    let f = Found {
        rows: vec![
            ("local".to_owned(), row("local|log2|3|17", HOSTILE)),
            ("service".to_owned(), row("local|log2|0|5", HOSTILE)),
        ],
        truncated: true,
        local: vec![
            ("local".to_owned(), None),
            ("service".to_owned(), Some(host::NOT_RUNNING.to_owned())),
        ],
        reach: vec![(
            "prox1".to_owned(),
            HostReach::Failed(ReachKind::NeedsSignIn, format!("Needs sign-in: {HOSTILE}")),
        )],
        summary: Some("1 computer searched, 1 needs sign-in.".to_owned()),
        notes: vec![format!("note {HOSTILE}")],
        read_any: true,
    };
    let v = search_value(&f, &title, false);
    assert_clean(&v);
    assert_eq!(v["ok"], true);
    assert_eq!(v["terminal"]["untrusted"], true);
    assert_eq!(v["terminal"]["note"], tools::NOTE);
    assert_eq!(v["count"], 2);
    assert_eq!(v["truncated"], true);
    // Nothing a pane or a host chose is outside terminal.
    let mut outside = v.clone();
    outside.as_object_mut().unwrap().remove("terminal");
    let text = outside.to_string();
    assert!(!text.contains("rm -rf") && !text.contains("gnp"), "{text}");
    let rows = v["terminal"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let cmd0 = rows[0]["command"].as_str().unwrap();
    assert!(
        cmd0.starts_with("rm -rf x") && cmd0.ends_with("next"),
        "{cmd0}"
    );
    assert_eq!(rows[0]["handle"], "w3.17");
    assert_eq!(rows[1]["handle"], "s0.5");
    assert_eq!(rows[0]["id"], "local|local|log2|3|17");
    assert_eq!(rows[0]["via"]["alias"], "prox1");
    // The command it ran inside, cleaned like every other string.
    assert_eq!(rows[0]["inside"]["cmd"], 6);
    let inside = rows[0]["inside"]["command"].as_str().unwrap();
    assert!(inside.starts_with("rm -rf x"), "{inside}");
    // A line of stored output only with --history-output.
    assert!(rows[0]["excerpt"].is_null());
    let v2 = search_value(&f, &title, true);
    assert!(v2["terminal"]["rows"][0]["excerpt"].is_string());
    for r in rows {
        assert!(r.get("v").is_none() && r.get("type").is_none() && r.get("untrusted").is_none());
    }
    // How each log stood; the reasons under terminal.
    let st = v["sources"].as_array().unwrap();
    assert_eq!(st[0]["state"], "done");
    assert_eq!(st[1]["state"], "not-running");
    assert_eq!(st[2]["id"], "host:prox1");
    assert_eq!(st[2]["state"], "unreachable");
    let msgs = v["terminal"]["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert!(
        msgs[1]["message"]
            .as_str()
            .unwrap()
            .starts_with("Needs sign-in: rm -rf")
    );
    assert!(
        v["terminal"]["notes"][0]
            .as_str()
            .unwrap()
            .starts_with("note rm -rf")
    );
}

/// Stored output a program could have written: a clipboard write, a
/// title, a device control string, a bell, direction overrides, colours,
/// carriage returns.
pub(crate) fn hostile_output() -> cv::Output {
    let mut bytes = b"start \x1b]52;c;Zm9vYmFy\x07\x1b]0;owned\x07\x1b[31mred\x1b[0m \x07".to_vec();
    bytes.extend_from_slice("\u{202e}gnp\u{2066}".as_bytes());
    bytes.extend_from_slice(b"\r\nsecond\x1bP1$qm\x1b\\ third\r\nlast line\r\n");
    cv::Output {
        bytes,
        cols: 80,
        cut_before: 0,
        tail: None,
    }
}

#[test]
fn hostile_stored_output_comes_back_as_text_only() {
    // Broken, an escape sequence, control or direction override stored by
    // a program would reach the AI tool, or the text it printed would be
    // lost on the way.
    let text = print::output_text(&hostile_output(), false);
    let (t, cut) = bounded(&text, SHOW_OUTPUT_MAX);
    assert!(!cut);
    assert!(
        !t.chars().any(|c| hostile_char(c, true)),
        "a hostile character came through: {t:?}"
    );
    for w in ["start", "red", "second", "last line"] {
        assert!(t.contains(w), "{w} lost: {t:?}");
    }
    let d = DetailsView {
        row: row("local|log2|3|17", HOSTILE),
        fields: vec![
            ("Command".to_owned(), FieldValue::Text(HOSTILE.to_owned())),
            ("Exit".to_owned(), FieldValue::Exit(1)),
        ],
        seq: 9,
        verdict: Verdict::Verified,
        verdict_text: "The signed log vouches for this record.".to_owned(),
    };
    let out = OutText {
        text: Some(t),
        note: Some(format!("only part {HOSTILE}")),
        truncated: false,
    };
    let v = show_value(
        "local",
        "Windows on this computer",
        &d,
        Some(&out),
        &[],
        true,
    );
    assert_clean(&v);
    assert_eq!(v["terminal"]["note"], tools::NOTE);
    assert_eq!(v["verified"], "verified");
    assert_eq!(v["handle"], "w3.17");
    assert!(
        v["terminal"]["output_text"]
            .as_str()
            .unwrap()
            .contains("last line")
    );
    assert!(v.get("output_text").is_none() && v.get("fields").is_none() && v.get("row").is_none());
    assert!(
        v["terminal"]["fields"][0]["value"]
            .as_str()
            .unwrap()
            .starts_with("rm -rf")
    );
    // Without output asked, none is given.
    let v = show_value("local", "Windows on this computer", &d, None, &[], false);
    assert!(v["terminal"]["output_text"].is_null());
    assert!(v["terminal"]["row"]["excerpt"].is_null());
}

#[test]
fn long_output_keeps_its_end_on_a_character_boundary() {
    // Broken, an answer would grow past its bound, or a cut would split a
    // character and break the JSON text.
    let text = format!("{}\n{}", "é".repeat(4000), "tail end");
    let (t, cut) = bounded(&text, 101);
    assert!(cut);
    assert!(t.len() <= 101 && t.ends_with("tail end"), "{t}");
    assert!(t.is_char_boundary(0));
    let (t, cut) = bounded("a\tb\u{1b}[2Jc\nd", 100);
    assert!(!cut);
    assert_eq!(t, "a b[2Jc\nd");
}

#[test]
fn a_panes_commands_carry_their_output_under_terminal() {
    // Broken, a pane's commands or their output would sit outside the
    // field that says it is data, or the counts would not say what is
    // there.
    let rows = vec![
        (
            row_value(
                "service",
                "Sessions on this computer",
                &row("local|log2|0|1", HOSTILE),
                true,
            ),
            None,
        ),
        (
            row_value(
                "service",
                "Sessions on this computer",
                &row("local|log2|0|2", "make"),
                true,
            ),
            Some(OutText {
                text: Some("built".to_owned()),
                note: None,
                truncated: false,
            }),
        ),
    ];
    let v = pane_value(
        "service",
        "local|log2|0|2",
        "Sessions on this computer",
        rows,
        true,
        false,
        &[],
    );
    assert_clean(&v);
    assert_eq!(v["count"], 2);
    assert_eq!(v["earlier"], true);
    assert_eq!(v["later"], false);
    assert_eq!(v["id"], "service|local|log2|0|2");
    assert_eq!(v["terminal"]["note"], tools::NOTE);
    assert_eq!(v["terminal"]["rows"][1]["output_text"], "built");
    assert!(v["terminal"]["rows"][0].get("output_text").is_none());
    assert!(v.get("rows").is_none());
}

#[test]
fn access_follows_the_command_line() {
    // Broken, -H would read this computer's logs instead of that host's
    // sessions, or a flag would be lost between the command line and the
    // tools.
    let a = Access::of(&crabitty_core::launch::control::McpArgs {
        reach: Reach::Host("box".into()),
        history_output: true,
        ..Default::default()
    });
    assert_eq!(a.host.as_deref(), Some("box"));
    assert!(a.output && !a.remote);
    assert_eq!(a.endpoint, None::<PathBuf>);
    assert_eq!(a.wait, LOCAL_WAIT);
    let o = options(&a, true, true);
    assert!(!o.window_log, "with -H the window's log is not read");
    assert!(o.output);
    let o = options(&access(false, false), true, true);
    assert!(o.window_log);
    assert!(!o.output, "output is never read without --history-output");
}
