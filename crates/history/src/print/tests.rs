use super::*;
use crabitty_plugin_audit_log::query::{OutSummary, RowVia};

/// Stored output a hostile program could have written: a clipboard write
/// (OSC 52), a link (OSC 8), a device control string, the alternate
/// screen, a title, a bell, C1 controls (as characters and as a raw
/// byte), a direction override and a line of 1 MiB.
fn hostile() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"before\r\n");
    b.extend_from_slice(b"\x1b]52;c;aGVsbG8=\x07");
    b.extend_from_slice(b"\x1b]8;;https://evil.example/\x1b\\link\x1b]8;;\x1b\\\r\n");
    b.extend_from_slice(b"\x1bPq#0;2;0;0;0#0~~\x1b\\");
    b.extend_from_slice(b"\x1b]0;stolen title\x07\x07");
    b.extend_from_slice("\u{9b}31mc1\u{85}\r\n".as_bytes());
    b.extend_from_slice(b"\x9b2J raw");
    b.extend_from_slice("\u{202e}gnp.exe\r\n".as_bytes());
    b.extend_from_slice(b"\x1b[31mred\x1b[0m\r\n");
    b.extend_from_slice(b"\x1b[?1049hon the other screen");
    b
}

#[test]
fn a_line_of_a_mebibyte_is_bounded_and_harmless() {
    // Broken, one long line would pass escapes through, or the replay
    // would keep more than its bounds.
    let mut b = b"\x1b]52;c;eA==\x07".to_vec();
    b.extend(std::iter::repeat_n(b'x', 1 << 20));
    b.extend_from_slice(b"\x1b]0;t\x07\x1b[?1049h");
    let t = replay_to_text(&b, true);
    assert!(cv::replay::only_text_and_sgr(t.as_bytes()));
    assert!(t.len() < 8 << 20, "{}", t.len());
    assert!(!replay_to_text(&b, false).contains('\x1b'));
}

fn no_bidi_or_controls(s: &str, colours: bool) -> bool {
    s.chars().all(|c| {
        (c == '\n' || (colours && c == '\x1b') || !c.is_control())
            && !crabitty_core::plugin_ui::is_hidden_format(c)
            && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

pub(super) fn row(command: &str) -> Row {
    Row {
        id: "local|log2|3|17".into(),
        kind: RowKind::Command,
        at: 1_765_000_000_000,
        ended: Some(1_765_000_002_500),
        exit: Some(1),
        run: "00000000000000aa".into(),
        pane: 4,
        cmd: 9,
        state: Some("finished".into()),
        command: Some(command.into()),
        cwd: Some("/srv\u{202e}x".into()),
        host: Some("box\x1b]0;t\x07".into()),
        user: Some("me".into()),
        session_name: Some("work\u{9b}".into()),
        window_title: None,
        tab_title: Some("tab".into()),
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
        excerpt: Some("ex\u{7}cerpt".into()),
        parent: None,
        via: Some(RowVia {
            alias: "prox1".into(),
            target: Some("me@prox1.lan:22".into()),
            group: Some("lab".into()),
        }),
    }
}

#[test]
fn stored_output_never_reaches_the_terminal_as_stored() {
    // Broken, a command's stored output could write the clipboard, make
    // a link, set the title, ring the bell, switch screens or reorder text
    // on the terminal that runs the history command.
    let b = hostile();
    let coloured = replay_to_text(&b, true);
    assert!(
        cv::replay::only_text_and_sgr(coloured.as_bytes()),
        "only text and SGR"
    );
    assert!(no_bidi_or_controls(&coloured, true));
    assert!(coloured.contains("before"));
    assert!(coloured.contains("link"));
    assert!(!coloured.contains("evil.example"));
    assert!(!coloured.contains("stolen title"));
    // The replay writes each change of style from a reset (`0;` first), so
    // the red the program asked for comes back as `0;31` before its text.
    assert!(
        coloured.contains("\x1b[0;31mred"),
        "colours stay when asked: {coloured:?}"
    );
    let plain = replay_to_text(&b, false);
    assert!(!plain.contains('\x1b'), "no escape at all without colours");
    assert!(no_bidi_or_controls(&plain, false));
    assert!(plain.contains("red"));
    assert!(!plain.contains('\r'));
}

#[test]
fn every_printed_string_is_cleaned_in_the_table() {
    // Broken, a command line or a folder recorded with escapes, C1 or a
    // direction override (this computer's own text included) would act
    // on the terminal that prints the table.
    let r = row("rm -rf \x1b]52;c;eA==\x07/tmp\u{202e}\u{9b}31m\ttail");
    let lines = [Line {
        handle: "w3.17".into(),
        source: LOCAL,
        row: &r,
    }];
    let local = LocalTime::fixed(0);
    let plain = table(&lines, &local, r.at, PIPE_WIDTH, false, "\n");
    assert!(!plain.contains('\x1b'));
    assert!(no_bidi_or_controls(&plain, false));
    assert!(plain.contains("w3.17"));
    assert!(
        plain.lines().all(|l| l.chars().count() <= PIPE_WIDTH),
        "{plain}"
    );
    let coloured = table(&lines, &local, r.at, PIPE_WIDTH, true, "\n");
    assert!(cv::replay::only_text_and_sgr(coloured.as_bytes()));
    assert!(coloured.contains("\x1b[31m"), "a failed command in red");
}

#[test]
fn an_entry_under_a_command_shows_the_tabs_badge_and_says_its_parent_in_json() {
    // Broken, a command typed in a remote shell after `ssh` would print
    // as if typed at this computer's prompt, or the command line it ran
    // inside (text a program chose) would reach the terminal or a script
    // uncleaned.
    let mut r = row("ls");
    r.parent = Some(crabitty_plugin_audit_log::query::RowParent {
        cmd: 3,
        command: Some("ssh -J bastion\u{1b}]0;t\u{7} box".into()),
    });
    let lines = [Line {
        handle: "w3.17".into(),
        source: LOCAL,
        row: &r,
    }];
    let local = LocalTime::fixed(0);
    let plain = table(&lines, &local, r.at, PIPE_WIDTH, false, "\n");
    let badge = query::parent_badge(r.parent.as_ref().unwrap());
    assert_eq!(badge, "inside ssh -J ba");
    assert!(plain.contains("[inside ssh -J ba] ls"), "{plain}");
    assert!(no_bidi_or_controls(&plain, false));
    // A row of its own prints as before.
    let own = row("ls");
    let lines = [Line {
        handle: "w3.18".into(),
        source: LOCAL,
        row: &own,
    }];
    let plain = table(&lines, &local, own.at, PIPE_WIDTH, false, "\n");
    assert!(!plain.contains("inside"), "{plain}");
    let line = json_row(LOCAL, "Windows on this computer", Some("w3.17"), &r);
    assert!(!line.contains('\x1b'));
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["inside"]["cmd"], 3);
    assert_eq!(v["inside"]["command"], "ssh -J bastion]0;t box");
    assert!(ROW_UNTRUSTED.contains(&"inside"));
    // Without a line of its parent: the count only.
    r.parent = Some(crabitty_plugin_audit_log::query::RowParent {
        cmd: 3,
        command: None,
    });
    let v: serde_json::Value = serde_json::from_str(&json_row(LOCAL, "t", None, &r)).unwrap();
    assert!(v["inside"]["command"].is_null());
    assert!(
        table(
            &[Line {
                handle: "w3.17".into(),
                source: LOCAL,
                row: &r,
            }],
            &local,
            r.at,
            PIPE_WIDTH,
            false,
            "\n"
        )
        .contains("[inside a command] ls")
    );
    let v: serde_json::Value = serde_json::from_str(&json_row(LOCAL, "t", None, &own)).unwrap();
    assert!(v["inside"].is_null());
}

#[test]
fn json_lines_are_whole_harmless_and_in_their_fixed_order() {
    // Broken, a JSON line would carry a raw escape or direction override
    // (harmful when a script prints a value), lose its order, or not be
    // JSON at all.
    let r = row("echo \x1b]8;;x\x1b\\hi\u{202e}");
    let line = json_row(LOCAL, "Windows on this computer", Some("w3.17"), &r);
    assert!(!line.contains('\x1b'));
    assert!(!line.chars().any(|c| c.is_control()));
    assert!(!line.contains('\u{202e}'));
    assert!(
        line.starts_with("{\"v\":1,\"type\":\"row\",\"id\":\"local|local|log2|3|17\""),
        "{line}"
    );
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    for k in ROW_UNTRUSTED {
        if let Some(s) = v[k].as_str() {
            assert!(no_bidi_or_controls(s, false), "{k}: {s:?}");
        }
    }
    assert_eq!(v["via"]["alias"], "prox1");
    assert_eq!(v["exit"], 1);
    let e = json_error("usage", "bad \x1b[2J word");
    let v: serde_json::Value = serde_json::from_str(&e).unwrap();
    assert_eq!(v["v"], 1);
    assert_eq!(v["error"]["message"], "bad [2J word");
    // A character a JSON reader would hand back as a control is escaped.
    assert_eq!(json_string("a\u{85}b"), "\"a\\u0085b\"");
    assert_eq!(json_string("a\u{202e}b"), "\"a\\u202eb\"");
}

#[test]
fn show_output_in_json_is_text_and_its_raw_form_only_base64() {
    // Broken, `show --output --json` would carry the stored bytes as they
    // are, and a script piping the value to a terminal would replay them.
    let b = hostile();
    let text = replay_to_text(&b, false);
    let d = remote::DetailsView {
        row: row("ls"),
        fields: vec![(
            "Command".into(),
            crabitty_plugin_rpc::views::FieldValue::Text("ls\u{202e}".into()),
        )],
        seq: 17,
        verdict: remote::Verdict::NotSignedYet,
        verdict_text: "Not signed yet".into(),
    };
    let local = LocalTime::fixed(0);
    let line = json_details(
        &Shown {
            source: LOCAL,
            details: &d,
            output_text: Some(&text),
            output_note: None,
            output_raw: Some(&b),
        },
        &local,
    );
    assert!(!line.contains('\x1b'));
    assert!(!line.chars().any(|c| c.is_control()));
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    let t = v["output_text"].as_str().unwrap();
    assert!(!t.contains('\x1b'));
    assert!(t.contains("before\n"), "line breaks kept");
    assert_eq!(v["output_b64"].as_str().unwrap(), base64(&b));
    assert_eq!(v["fields"][0]["value"], "ls");
}

#[test]
fn base64_is_the_standard_form() {
    // Broken, a script could not decode `output_b64`.
    for (i, o) in [
        (&b""[..], ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"\xff\x00\x1b", "/wAb"),
    ] {
        assert_eq!(base64(i), o);
    }
}

#[test]
fn colours_only_on_a_terminal_without_no_color_or_a_dumb_term() {
    // Broken, colours would be written into a file or a pipe, or against
    // the person's NO_COLOR.
    fn s(v: &str) -> Option<&OsStr> {
        Some(OsStr::new(v))
    }
    assert!(colours_allowed(true, None, s("xterm-256color")));
    assert!(colours_allowed(true, None, None));
    assert!(!colours_allowed(false, None, s("xterm")));
    assert!(!colours_allowed(true, s(""), s("xterm")));
    assert!(!colours_allowed(true, s("1"), s("xterm")));
    assert!(!colours_allowed(true, None, s("dumb")));
}

#[test]
fn handles_name_rows_and_come_back_to_them() {
    // Broken, the handle printed in the table would not be taken by a
    // later `show`, or would name another row or source.
    for (src, id, h) in [
        (LOCAL, "local|log2|3|17", "w3.17"),
        (SERVICE, "local|log2|0|5", "s0.5"),
        ("host:prox1", "local|log2|12|400", "prox1/12.400"),
        (LOCAL, "local|log|1|2", "wv1:1.2"),
        (
            SERVICE,
            "local|log2@00112233445566ff|4|9",
            "s00112233445566ff:4.9",
        ),
    ] {
        assert_eq!(handle_of(src, id).as_deref(), Some(h), "{id}");
        assert_eq!(
            parse_handle(h),
            Some((src.to_owned(), id.to_owned())),
            "{h}"
        );
        let full = full_id(src, id);
        assert_eq!(parse_handle(&full), Some((src.to_owned(), id.to_owned())));
    }
    for bad in [
        "",
        "x3.17",
        "w3",
        "w3.0",
        "-o/1.2",
        "host:-x|local|log2|1|1",
        "local|../x|1|1",
        "service|local|log2|1|1\u{1b}",
    ] {
        assert_eq!(parse_handle(bad), None, "{bad:?}");
    }
}

#[test]
fn a_value_is_cut_with_an_ellipsis_only_when_cut() {
    // Broken, a long command would overflow its column, or a short one
    // would lose its last character.
    assert_eq!(clean("abc", 3), "abc");
    assert_eq!(clean("abcd", 3), "ab\u{2026}");
    assert_eq!(clean("a\tb\nc", 10), "a b c");
    assert_eq!(clean("a\u{1b}[2Jb", 10), "a[2Jb");
}
