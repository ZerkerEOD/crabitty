//! Redaction decides on the text a person would read, wherever escape
//! sequences and event boundaries fall: the same events go through the
//! recording writer (as "Record This Pane" writes them), through the
//! recorder that drives it, and through the stored-output redactor, and
//! no part of a made-up secret may be left in what is stored.
//!
//! The events are given exactly (no timing, no shell): an escape sequence
//! between a rule's name and its value, one inside the value, one split
//! across two events, a colour change inside a token, a secret split
//! across two events with nothing between them (after a pause and at the
//! old 4 KiB hold), and a name just before the end of a long line's first
//! window.

mod common;

use common::*;
use crabitty_plugin_audit_log::cast::CastWriter;
use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::frames::{self, FrameRef, OutEvent};
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::outstore::OutStore;
use crabitty_plugin_audit_log::record::{self, Record};
use crabitty_plugin_audit_log::recorder::Recorder;
use crabitty_plugin_audit_log::redact::Redactor;
use crabitty_plugin_audit_log::redact_stream::StreamRedactor;
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{MemStore, Store};
use crabitty_plugin_audit_log::wit::{Event, PaneInfo};
use crabitty_plugin_rpc::capture::{CaptureEvent, CommandBegin, CommandEnd, EndState, OutputData};
use serde_json::Value;

/// One case: events as `(offset in ms, bytes)` and the made-up secret.
struct Case {
    name: &'static str,
    events: Vec<(u64, Vec<u8>)>,
    secret: &'static str,
}

fn ev(ms: u64, b: &[u8]) -> (u64, Vec<u8>) {
    (ms, b.to_vec())
}

const TOKEN: &str = "ghp_Zq7mWx3kPv9Lt2Rb8Nc4Hd6Jf1Gs5Ky0Ue3T";

fn cases() -> Vec<Case> {
    let long_pad = |n: usize| "x".repeat(n).into_bytes();
    // The token with a colour change after its 18th character.
    let mut coloured = b"your token is ".to_vec();
    coloured.extend_from_slice(&TOKEN.as_bytes()[..18]);
    coloured.extend_from_slice(b"\x1b[1;32m");
    coloured.extend_from_slice(&TOKEN.as_bytes()[18..]);
    coloured.extend_from_slice(b"\x1b[0m\r\n");
    // A line whose name ends just where the first window is written.
    let mut window = long_pad(3570);
    window.extend_from_slice(b" GITHUB_TOKEN=Wq4rTy8uIo2pAs6dFg ");
    window.extend(std::iter::repeat_n(b'y', 600));
    window.extend_from_slice(b"\r\n");
    // A secret across the old 4 KiB hold of the recording writer.
    let mut hold = long_pad(4080);
    hold.extend_from_slice(b" PASSWORD=Kx9vB2nM7qL4wE");
    vec![
        Case {
            name: "prompt marks between the name and the value",
            events: vec![ev(
                0,
                b"cord\x1b]133;D;0\x07ed-out-21195 PASSWORD\x1b]7;file://host/tmp\x07=Rj5tYp8wQz2v\r\n",
            )],
            secret: "Rj5tYp8wQz2v",
        },
        Case {
            name: "a colour change with a semicolon inside the value",
            events: vec![ev(0, b"PASSWORD=Mn3bVc\x1b[1;31m7xZa9s\x1b[0m\r\n")],
            secret: "Mn3bVc7xZa9s",
        },
        Case {
            name: "a folder report split across two events",
            events: vec![
                ev(0, b"export DB_PASSWORD\x1b]7;fi"),
                ev(5, b"le://host/srv\x1b\\=Hq6wEr4tUy1i done\r\n"),
            ],
            secret: "Hq6wEr4tUy1i",
        },
        Case {
            name: "a colour change in the middle of a token",
            events: vec![ev(0, &coloured)],
            secret: TOKEN,
        },
        Case {
            name: "a secret split across two events after a pause",
            events: vec![
                ev(0, b"export GITHUB_TOKEN=Pl0kMi9jNu8h"),
                ev(700, b"By7gVt6fCr5d\r\n"),
            ],
            secret: "Pl0kMi9jNu8hBy7gVt6fCr5d",
        },
        Case {
            name: "a secret split across two events at the 4 KiB hold",
            events: vec![ev(0, &hold), ev(1, b"\r\n")],
            secret: "Kx9vB2nM7qL4wE",
        },
        Case {
            name: "a name just before the end of a long line's first window",
            events: vec![ev(0, &window)],
            secret: "Wq4rTy8uIo2pAs6dFg",
        },
    ]
}

/// The text a person would read: escape sequences and control strings
/// taken out.
fn screen_text(b: &[u8]) -> String {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != 0x1b {
            if b[i] >= 0x20 || b[i] == b'\n' || b[i] == b'\r' {
                out.push(b[i]);
            }
            i += 1;
            continue;
        }
        i += 1;
        match b.get(i) {
            Some(b'[') => {
                i += 1;
                while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                    i += 1;
                }
                i += 1;
            }
            Some(b']' | b'P' | b'X' | b'^' | b'_') => {
                i += 1;
                while i < b.len() && b[i] != 0x07 && !(b[i] == 0x1b && b.get(i + 1) == Some(&b'\\'))
                {
                    i += 1;
                }
                i += if b.get(i) == Some(&0x07) { 1 } else { 2 };
            }
            _ => i += 1,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The pieces of `secret` (every run of 4 characters) found in `text`.
fn leaked(text: &str, secret: &str) -> Vec<String> {
    let c: Vec<char> = secret.chars().collect();
    c.windows(4)
        .map(|w| w.iter().collect::<String>())
        .filter(|p| text.contains(p.as_str()))
        .collect()
}

/// The output events of a recording, joined; checks the file is a valid
/// asciicast v2 recording on the way.
fn cast_output(data: &[u8]) -> Vec<u8> {
    let text = std::str::from_utf8(data).expect("a recording is UTF-8");
    let mut lines = text.lines();
    let h: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(h["version"], 2);
    let mut last = 0.0f64;
    let mut out = Vec::new();
    for l in lines {
        let e: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}"));
        let t = e[0].as_f64().unwrap();
        assert!(t >= last, "time went back: {l}");
        last = t;
        if e[1] == "o" {
            out.extend_from_slice(e[2].as_str().unwrap().as_bytes());
        }
    }
    out
}

fn through_writer(c: &Case) -> Vec<u8> {
    let mut store = MemStore::new();
    let red = Redactor::builtin();
    let mut w = CastWriter::start(&mut store, "t.cast", 80, 24, 0, 1 << 20).unwrap();
    for (ms, b) in &c.events {
        w.output(&mut store, &red, *ms, b).unwrap();
    }
    w.finish(&mut store, &red).unwrap();
    cast_output(&store.read("t.cast").unwrap())
}

fn through_recorder(c: &Case) -> Vec<u8> {
    let store = MemStore::new();
    let recs = MemStore::new();
    let clock = ManualClock::new(T0 + 5000);
    let (log, recovery) = AuditLog::open(
        Box::new(store.clone()),
        Box::new(clock.clone()),
        LogConfig::default(),
        Some(signer()),
    )
    .unwrap();
    let mut r = Recorder::new(
        log,
        Box::new(recs.clone()),
        Box::new(clock.clone()),
        Settings::default(),
    );
    r.start("x", &recovery, &KeyState::Loaded(signer()));
    r.on_events(&[Event::PaneOpened(PaneInfo {
        id: 7,
        rows: 24,
        cols: 80,
        ..Default::default()
    })]);
    assert!(r.toggle_recording(7));
    for (ms, b) in &c.events {
        r.on_events(&[Event::Recorded(7, *ms, b.clone())]);
    }
    r.end("x", true).unwrap();
    let files = recs.list().unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
    cast_output(&recs.read(&files[0]).unwrap())
}

fn through_stored_output(c: &Case) -> Vec<u8> {
    let red = Redactor::builtin();
    let mut s = StreamRedactor::new();
    let mut out = Vec::new();
    for (_, b) in &c.events {
        s.push(&red, b, &mut out);
    }
    s.finish(&red, &mut out);
    out
}

fn check(path: &str, run: fn(&Case) -> Vec<u8>) {
    let mut failures = Vec::new();
    for c in cases() {
        let stored = run(&c);
        let text = screen_text(&stored);
        let l = leaked(&text, c.secret);
        if !l.is_empty() || !text.contains("[REDACTED:") {
            failures.push(format!(
                "{path}: {}: {} piece(s) of the secret stored",
                c.name,
                l.len()
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn the_recording_writer_redacts_what_a_person_reads() {
    check("recording writer", through_writer);
}

#[test]
fn a_recorded_pane_redacts_what_a_person_reads() {
    check("recorder", through_recorder);
}

#[test]
fn stored_output_redacts_what_a_person_reads() {
    check("stored output", through_stored_output);
}

/// The escape sequences of `b` (CSI and control strings), in order.
fn sequences(b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != 0x1b {
            i += 1;
            continue;
        }
        let s = i;
        i += 1;
        match b.get(i) {
            Some(b'[') => {
                i += 1;
                while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                    i += 1;
                }
                i += 1;
            }
            Some(b']' | b'P' | b'X' | b'^' | b'_') => {
                while i < b.len() && b[i] != 0x07 && !(b[i] == 0x1b && b.get(i + 1) == Some(&b'\\'))
                {
                    i += 1;
                }
                i += if b.get(i) == Some(&0x07) { 1 } else { 2 };
            }
            _ => i += 1,
        }
        out.push(b[s..i.min(b.len())].to_vec());
    }
    out
}

#[test]
fn a_recording_keeps_every_escape_sequence_so_it_replays() {
    for c in cases() {
        let input: Vec<u8> = c.events.iter().flat_map(|(_, b)| b.clone()).collect();
        let stored = through_writer(&c);
        assert_eq!(sequences(&stored), sequences(&input), "{}", c.name);
        // Only the characters of the secret went: the line ends stay.
        let ends = |b: &[u8]| b.iter().filter(|&&x| x == b'\n' || x == b'\r').count();
        assert_eq!(ends(&stored), ends(&input), "{}", c.name);
    }
}

#[test]
fn any_split_of_a_recording_stores_the_same_output() {
    let red = Redactor::builtin();
    for c in cases().into_iter().take(4) {
        let input: Vec<u8> = c.events.iter().flat_map(|(_, b)| b.clone()).collect();
        let whole = {
            let mut s = StreamRedactor::for_recording();
            let mut out = Vec::new();
            s.push_at(&red, 0, &input, &mut out);
            s.finish(&red, &mut out);
            out
        };
        for at in 0..=input.len() {
            let mut s = StreamRedactor::for_recording();
            let mut out = Vec::new();
            s.push_at(&red, 0, &input[..at], &mut out);
            s.push_at(&red, 1, &input[at..], &mut out);
            s.finish(&red, &mut out);
            assert!(out == whole, "{}: split at {at} changed the output", c.name);
        }
    }
}

/// The `[time, code, data]` events of a recording.
fn events(data: &[u8]) -> Vec<(f64, String, String)> {
    std::str::from_utf8(data)
        .unwrap()
        .lines()
        .skip(1)
        .map(|l| {
            let e: Value = serde_json::from_str(l).unwrap();
            (
                e[0].as_f64().unwrap(),
                e[1].as_str().unwrap().to_owned(),
                e[2].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn a_held_line_replays_at_the_times_it_came() {
    let mut store = MemStore::new();
    let red = Redactor::builtin();
    let mut w = CastWriter::start(&mut store, "t.cast", 80, 24, 0, 1 << 20).unwrap();
    w.output(&mut store, &red, 200, b"$ ").unwrap();
    assert_eq!(w.held(), 2, "a prompt is held until its line ends");
    w.output(&mut store, &red, 2000, b"l").unwrap();
    w.output(&mut store, &red, 2150, b"s\r\n").unwrap();
    w.finish(&mut store, &red).unwrap();
    let e = events(&store.read("t.cast").unwrap());
    let o: Vec<(f64, &str)> = e
        .iter()
        .filter(|x| x.1 == "o")
        .map(|x| (x.0, x.2.as_str()))
        .collect();
    assert_eq!(o, [(0.2, "$ "), (2.0, "l"), (2.15, "s\r\n")]);
}

#[test]
fn a_resize_does_not_cut_a_secret_in_two() {
    let mut store = MemStore::new();
    let red = Redactor::builtin();
    let mut w = CastWriter::start(&mut store, "t.cast", 80, 24, 0, 1 << 20).unwrap();
    w.output(&mut store, &red, 0, b"export GITHUB_TOKEN=Pl0kMi9j")
        .unwrap();
    w.resize(&mut store, &red, 10, 120, 40).unwrap();
    w.output(&mut store, &red, 20, b"Nu8hBy7g\r\n").unwrap();
    w.finish(&mut store, &red).unwrap();
    let data = store.read("t.cast").unwrap();
    let text = screen_text(&cast_output(&data));
    assert!(leaked(&text, "Pl0kMi9jNu8hBy7g").is_empty());
    assert_eq!(text, "export GITHUB_TOKEN=[REDACTED:env-assignment]\r\n");
    let codes: Vec<String> = events(&data).into_iter().map(|e| e.1).collect();
    assert_eq!(codes.first().map(String::as_str), Some("r"));
}

#[test]
fn a_scan_lists_where_an_older_recording_holds_a_match_and_never_the_text() {
    use crabitty_plugin_audit_log::cast;
    // As an earlier writer could have stored them: a secret behind a
    // folder report (line 2), a marker only (line 3, not a finding), a
    // secret split across two events (lines 4 and 5), a resize (line 6).
    let lines = [
        r#"{"version":2,"width":80,"height":24,"timestamp":0}"#,
        r#"[0.1, "o", "PASSWORD\u001b]7;file://h/\u0007=Rj5tYp8wQz2v\r\n"]"#,
        r#"[0.2, "o", "TOKEN=[REDACTED:env-assignment]\r\n"]"#,
        r#"[0.3, "o", "export GITHUB_TOKEN=Pl0kMi9j"]"#,
        r#"[1.3, "o", "Nu8hBy7g\r\n"]"#,
        r#"[1.4, "r", "100x30"]"#,
        "not json",
    ];
    let file = lines.join("\n") + "\n";
    let s = cast::scan(&Redactor::builtin(), file.as_bytes()).unwrap();
    assert_eq!(s.lines, 7);
    assert_eq!(s.skipped, 1);
    let at: Vec<(u64, u64, &str)> = s
        .found
        .iter()
        .map(|f| (f.first, f.last, f.rule.as_str()))
        .collect();
    assert_eq!(
        at,
        [(2, 2, "env-assignment"), (4, 5, "env-assignment")],
        "{s:?}"
    );
    let shown = format!("{s:?}");
    for secret in ["Rj5t", "Pl0k", "Nu8h"] {
        assert!(!shown.contains(secret));
    }
    // A recording written now holds nothing a scan finds.
    for c in cases() {
        let mut store = MemStore::new();
        let red = Redactor::builtin();
        let mut w = CastWriter::start(&mut store, "t.cast", 80, 24, 0, 1 << 20).unwrap();
        for (ms, b) in &c.events {
            w.output(&mut store, &red, *ms, b).unwrap();
        }
        w.finish(&mut store, &red).unwrap();
        let data = store.read("t.cast").unwrap();
        let s = cast::scan(&red, data.as_slice()).unwrap();
        assert!(s.found.is_empty(), "{}: {:?}", c.name, s.found);
    }
}

#[test]
fn a_scan_finds_a_private_key_block_line_by_line() {
    use crabitty_plugin_audit_log::cast;
    let lines = [
        r#"{"version":2,"width":80,"height":24,"timestamp":0}"#,
        r#"[0.1, "o", "-----BEGIN OPENSSH PRIVATE KEY-----\r\n"]"#,
        r#"[0.2, "o", "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ\r\n"]"#,
        r#"[0.3, "o", "-----END OPENSSH PRIVATE KEY-----\r\n"]"#,
        r#"[0.4, "o", "$ \r\n"]"#,
    ];
    let file = lines.join("\n") + "\n";
    let s = cast::scan(&Redactor::builtin(), file.as_bytes()).unwrap();
    let lines: Vec<u64> = s.found.iter().map(|f| f.first).collect();
    assert!(lines.contains(&2) && lines.contains(&3), "{s:?}");
    assert!(s.found.iter().all(|f| f.rule == "private-key"), "{s:?}");
    assert!(!format!("{s:?}").contains("b3Bl"));
}

/// What the terminal itself echoed of a command typed ahead while the
/// previous command still ran (`read -rs …; echo`), as the session smoke
/// test captured it on a loaded machine, and what followed: keys that came
/// while echo was off were never echoed, so the value stands without its
/// name, or the program's own line end cuts the name; then the shell shows
/// the whole line at its prompt, where the rule recognises the value.
fn typed_ahead_cases() -> Vec<Case> {
    const PROMPT: &[u8] = b"\x1b]7;file://host/home\x07\x1b]0;@host:~\x07\x1b[?2004h\x1b]133;A\x07[ci@host ~]$ \x1b]133;B\x07";
    let line = |n: &str| format!("echo recorded-out-{n} PASSWORD=Zq7mWx3kPv9Lt");
    let at_prompt = |ms: u64, n: &str| {
        vec![
            ev(ms, PROMPT),
            ev(ms + 1, line(n).as_bytes()),
            ev(ms + 1, b"\r\n\x1b[?2004l\r"),
            ev(
                ms + 5,
                format!("\x1b]133;C\x07recorded-out-{n} PASSWORD=Zq7mWx3kPv9Lt\r\n").as_bytes(),
            ),
            ev(ms + 5, b"\x1b]133;D;0\x07"),
        ]
    };
    let mut one = vec![
        ev(73, b"typed-secret-4071\r\n\x1b[?2004l\r"),
        ev(73, b"\x1b]133;C\x07"),
        ev(75, b"bash: typed-secret-4071: command not found\r\n"),
        ev(75, b"WORD=Zq7mWx3kPv9Lt\r\n"),
        ev(78, b"\x1b]133;D;127\x07"),
    ];
    one.extend(at_prompt(86, "4071"));
    let mut two = vec![
        ev(36, b"read -rs -p 'pass: ' typed; echo\r\n\x1b[?2004l\r"),
        ev(36, b"\x1b]133;C\x07"),
        ev(38, b"pass: "),
        ev(60, b" PAS\r\n"),
        ev(60, b"SW"),
        ev(61, b"ORD=Zq7mW\x1b]133;D;0\x07x3kPv9Lt\r\n"),
    ];
    two.extend(at_prompt(65, "13625"));
    let mut three = vec![
        ev(72, b"ad -rs -p 'pass: ' typed; echo\r\n\x1b[?2004l\r"),
        ev(74, b"\x1b]133;C\x07pass: "),
        ev(107, b"4118 PASS"),
        ev(110, b"\r\n"),
        ev(110, b"\x1b]133;D;0\x07WORD=Zq7mWx3kPv9Lt\r\n"),
    ];
    three.extend(at_prompt(110, "34118"));
    vec![
        Case {
            name: "echo began after the name",
            events: one,
            secret: "Zq7mWx3kPv9Lt",
        },
        Case {
            name: "the program's line end cut the name",
            events: two,
            secret: "Zq7mWx3kPv9Lt",
        },
        Case {
            name: "echo after the command's end mark",
            events: three,
            secret: "Zq7mWx3kPv9Lt",
        },
    ]
}

#[test]
fn a_recording_keeps_no_echo_of_a_secret_typed_ahead() {
    let mut failures = Vec::new();
    for c in typed_ahead_cases() {
        let stored = through_writer(&c);
        let text = screen_text(&stored);
        let l = leaked(&text, c.secret);
        if !l.is_empty() {
            failures.push(format!("{}: {} piece(s) stored", c.name, l.len()));
        }
        // The file is still a valid recording that replays with every
        // escape sequence it had.
        let input: Vec<u8> = c.events.iter().flat_map(|(_, b)| b.clone()).collect();
        assert_eq!(sequences(&stored), sequences(&input), "{}", c.name);
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn a_piece_is_hidden_in_what_follows_while_the_value_is_kept() {
    // Recognised at 0 ms: a piece printed 5 s later is hidden; one printed
    // after the value is forgotten is not (it is not recognised alone).
    let mut store = MemStore::new();
    let red = Redactor::builtin();
    let mut w = CastWriter::start(&mut store, "t.cast", 80, 24, 0, 1 << 20).unwrap();
    w.output(&mut store, &red, 0, b"export PASSWORD=Hq6wEr4tUy1i\r\n")
        .unwrap();
    w.output(&mut store, &red, 5_000, b"later: wEr4tU\r\n")
        .unwrap();
    w.output(&mut store, &red, 30_000, b"much later: wEr4tU\r\n")
        .unwrap();
    w.finish(&mut store, &red).unwrap();
    let text = screen_text(&cast_output(&store.read("t.cast").unwrap()));
    assert!(
        text.contains("later: [REDACTED:env-assignment]\r\n"),
        "{text:?}"
    );
    assert!(text.contains("much later: wEr4tU"), "{text:?}");
}

#[test]
fn a_recording_keeps_its_size_when_pieces_are_hidden_afterwards() {
    let c = &typed_ahead_cases()[0];
    let mut store = MemStore::new();
    let red = Redactor::builtin();
    let mut w = CastWriter::start(&mut store, "t.cast", 80, 24, 0, 1 << 20).unwrap();
    for (ms, b) in &c.events {
        w.output(&mut store, &red, *ms, b).unwrap();
    }
    w.finish(&mut store, &red).unwrap();
    let data = store.read("t.cast").unwrap();
    assert_eq!(data.len() as u64, w.bytes, "the size the record names");
    // The hidden characters read as `*`, in the event they were in.
    let text = String::from_utf8(cast_output(&data)).unwrap();
    assert!(text.contains("WORD=*************\r\n"), "{text:?}");
}

/// A recorder that stores output, over memory: its log, output files and
/// spool.
struct OutRig {
    log: MemStore,
    files: MemStore,
}

impl OutRig {
    fn new() -> (Self, Recorder) {
        let rig = Self {
            log: MemStore::new(),
            files: MemStore::new(),
        };
        let clock = ManualClock::new(T0 + 1000);
        let (log, recovery) = AuditLog::open(
            Box::new(rig.log.clone()),
            Box::new(clock.clone()),
            LogConfig::default(),
            Some(signer()),
        )
        .unwrap();
        let mut r = Recorder::new(
            log,
            Box::new(MemStore::new()),
            Box::new(clock),
            Settings::default(),
        );
        r.start("1.3.0", &recovery, &KeyState::Loaded(signer()));
        let id = r.log.chain_id().unwrap().to_owned();
        let out =
            OutStore::open(Box::new(rig.files.clone()), Box::new(MemStore::new()), &id).unwrap();
        r.attach_output(out, None, None);
        r.set_capture_active(true);
        (rig, r)
    }

    fn commands(&self) -> Vec<Record> {
        let mut out = Vec::new();
        for (_, data) in segs(&self.log) {
            for l in data.split(|&b| b == b'\n') {
                if let Ok(r) = record::parse_line(l)
                    && r.kind == "command"
                {
                    out.push(r);
                }
            }
        }
        out
    }
}

fn begin(capture: u64, command: &str) -> CaptureEvent {
    CaptureEvent::Begin(Box::new(CommandBegin {
        capture,
        run: "00000000000000aa".into(),
        pane: 1,
        cmd: capture,
        command: Some(command.into()),
        ..Default::default()
    }))
}

fn data(capture: u64, ms: u32, bytes: &[u8]) -> CaptureEvent {
    CaptureEvent::Data(OutputData {
        capture,
        pane: 1,
        ms,
        bytes: bytes.to_vec(),
    })
}

fn end(capture: u64, total: u64) -> CaptureEvent {
    CaptureEvent::End(CommandEnd {
        capture,
        pane: 1,
        state: EndState::Finished,
        exit: Some(0),
        finished: T0 + 2000,
        total_bytes: total,
        typed_by: vec![],
    })
}

/// The text of command `n`'s stored output (the `n`-th command record).
fn stored_text(rig: &OutRig, n: usize) -> String {
    let c = rig.commands().into_iter().nth(n).expect("a command record");
    let f = FrameRef::of(&c).expect("output stored");
    let ev = frames::read_frame(&rig.files, &f, None).unwrap();
    let text: Vec<u8> = ev
        .iter()
        .filter_map(|e| match e {
            OutEvent::Data { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    String::from_utf8_lossy(&text).into_owned()
}

/// The pieces of `secret` (four characters or more) in `text`.
fn pieces_in(text: &str, secret: &str) -> usize {
    let c: Vec<char> = secret.chars().collect();
    c.windows(4)
        .filter(|w| text.contains(&w.iter().collect::<String>()))
        .count()
}

#[test]
fn stored_output_keeps_no_echo_of_a_secret_typed_ahead() {
    // What the session smoke test captured: keys typed ahead while a
    // command ran, echoed by the terminal into its output in pieces (the
    // name never shown, or cut by the program's own line end); the next
    // command line, which the shell runs milliseconds later, holds the
    // whole value.
    let secret = "Zq7mWx3kPv9Lt";
    let next = format!("echo recorded-out-13625 PASSWORD={secret}");
    let (rig, mut r) = OutRig::new();
    r.on_capture(&[
        begin(1, "typed-secret-4071"),
        data(1, 2, b"bash: typed-secret-4071: command not found\r\n"),
        data(1, 2, b"WORD=Zq7mWx3kPv9Lt\r\n"),
        end(1, 60),
    ]);
    r.on_capture(&[begin(2, &next)]);
    r.on_capture(&[
        data(2, 1, b"recorded-out-13625 PASSWORD=Zq7mWx3kPv9Lt\r\n"),
        end(2, 50),
    ]);
    r.on_capture(&[
        begin(3, "read -rs -p 'pass: ' typed; echo"),
        data(3, 2, b"pass: "),
        data(3, 24, b" PAS\r\n"),
        data(3, 24, b"SW"),
        data(3, 25, b"ORD=Zq7mW"),
        end(3, 30),
    ]);
    r.on_capture(&[begin(4, &next)]);
    r.end("x", true).unwrap();
    // Commands 1 to 3 stored output (command 4 was still running).
    for n in 0..3 {
        let t = stored_text(&rig, n);
        assert_eq!(pieces_in(&t, secret), 0, "command {n}: {t:?}");
    }
    assert_eq!(
        stored_text(&rig, 0).lines().nth(1),
        Some("WORD=[REDACTED:env-assignment]")
    );
    let first = rig.commands().into_iter().next().unwrap();
    assert_eq!(first.list("out_redacted"), ["env-assignment:1"]);
}
