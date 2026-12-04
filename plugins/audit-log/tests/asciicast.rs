//! Session recordings checked against the asciicast v2 format description
//! (docs.asciinema.org/manual/asciicast/v2/: a header object with
//! `version` 2 and integer `width` and `height`; then one event per line,
//! `[time, code, data]`, time a non-negative number of seconds that does
//! not decrease, code `o`, `i`, `r` or `m`, data a string; `r` data is
//! `COLSxROWS`), plus this plugin's rules: never `i`, redaction before
//! writing, a bounded size, per-pane opt-in.

mod common;

use common::*;
use crabitty_plugin_audit_log::cast::CastWriter;
use crabitty_plugin_audit_log::clock::ManualClock;
use crabitty_plugin_audit_log::keys::KeyState;
use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
use crabitty_plugin_audit_log::recorder::Recorder;
use crabitty_plugin_audit_log::redact::Redactor;
use crabitty_plugin_audit_log::settings::Settings;
use crabitty_plugin_audit_log::store::{MemStore, Store};
use crabitty_plugin_audit_log::verify::Options;
use crabitty_plugin_audit_log::wit::{Event, PaneInfo};
use serde_json::Value;

/// Validates one recording; returns the output text and the event codes.
fn validate(data: &[u8]) -> (String, Vec<String>) {
    let text = std::str::from_utf8(data).expect("UTF-8");
    assert!(text.ends_with('\n'));
    let mut lines = text.lines();
    let header: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let h = header.as_object().expect("header is an object");
    assert_eq!(h["version"], 2);
    assert!(h["width"].as_u64().unwrap() > 0);
    assert!(h["height"].as_u64().unwrap() > 0);
    assert!(h.get("timestamp").is_none_or(Value::is_u64));
    let mut last = 0.0f64;
    let mut out = String::new();
    let mut codes = Vec::new();
    for l in lines {
        let e: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}"));
        let a = e.as_array().expect("event is an array");
        assert_eq!(a.len(), 3, "{l}");
        let t = a[0].as_f64().expect("time is a number");
        assert!(t >= last && t >= 0.0, "time went back: {l}");
        last = t;
        let code = a[1].as_str().unwrap();
        let data = a[2].as_str().expect("data is a string");
        match code {
            "o" => out.push_str(data),
            "r" => {
                let (c, r) = data.split_once('x').unwrap();
                assert!(c.parse::<u16>().is_ok() && r.parse::<u16>().is_ok(), "{l}");
            }
            "m" => {}
            other => panic!("event code {other} (input is never recorded): {l}"),
        }
        codes.push(code.to_owned());
    }
    (out, codes)
}

#[test]
fn writer_output_is_valid_and_line_buffered_redaction_sees_split_secrets() {
    let mut store = MemStore::new();
    let red = Redactor::builtin();
    let mut w = CastWriter::start(&mut store, "a.cast", 80, 24, 1_700_000_000, 1 << 20).unwrap();
    // A secret printed in three chunks of one line.
    w.output(&mut store, &red, 0, b"$ export GITHUB_TO")
        .unwrap();
    w.output(&mut store, &red, 40, b"KEN=ghp_0123456789")
        .unwrap();
    w.output(&mut store, &red, 80, b"abcdefghijklmnopqrstuvwxyz\r\n")
        .unwrap();
    // UTF-8 split across chunks.
    let snow = "\u{2603}".as_bytes();
    w.output(&mut store, &red, 100, &[b'a', snow[0]]).unwrap();
    w.output(&mut store, &red, 120, &snow[1..]).unwrap();
    w.output(&mut store, &red, 140, b"\n").unwrap();
    // A prompt without a line feed is held until its line ends.
    w.output(&mut store, &red, 200, b"$ ").unwrap();
    w.output(&mut store, &red, 2000, b"ls\r\n").unwrap();
    w.resize(&mut store, &red, 2100, 120, 40).unwrap();
    w.output(&mut store, &red, 2200, &[0xff, 0xfe, b'\n'])
        .unwrap();
    w.finish(&mut store, &red).unwrap();
    let (out, codes) = validate(&store.read("a.cast").unwrap());
    assert!(!out.contains("ghp_0123"), "{out}");
    assert!(out.contains("[REDACTED:"), "{out}");
    assert!(out.contains("a\u{2603}\n"), "{out:?}");
    assert!(out.contains("$ ") && out.contains("ls\r\n"));
    assert!(codes.contains(&"r".to_owned()));
}

#[test]
fn size_is_bounded_with_a_marker() {
    let mut store = MemStore::new();
    let red = Redactor::builtin();
    let max = 64 * 1024;
    let mut w = CastWriter::start(&mut store, "b.cast", 80, 24, 0, max).unwrap();
    for i in 0..2000u64 {
        w.output(
            &mut store,
            &red,
            i * 10,
            format!("line {i} {}\n", "x".repeat(60)).as_bytes(),
        )
        .unwrap();
    }
    w.finish(&mut store, &red).unwrap();
    let data = store.read("b.cast").unwrap();
    assert!(data.len() as u64 <= max, "{}", data.len());
    assert!(w.truncated && w.dropped > 0);
    let (_, codes) = validate(&data);
    assert_eq!(codes.last().map(String::as_str), Some("m"));
}

#[test]
fn recordings_are_per_pane_opt_in_and_logged() {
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
    let settings = Settings {
        recording_profiles: vec!["prod".into()],
        recording_max_mb: 1,
        ..Settings::default()
    };
    let mut r = Recorder::new(
        log,
        Box::new(recs.clone()),
        Box::new(clock.clone()),
        settings,
    );
    r.start("x", &recovery, &KeyState::Loaded(signer()));
    let pane = |id: u64, profile: &str| {
        Event::PaneOpened(PaneInfo {
            id,
            profile: Some(profile.into()),
            rows: 30,
            cols: 100,
            ..Default::default()
        })
    };
    r.on_events(&[pane(1, "bash"), pane(2, "prod"), pane(3, "bash")]);
    // Pane 1: not switched on; pane 2: by its profile; pane 3: by the
    // action; pane 4: by the host's recording-changed event.
    assert!(r.toggle_recording(3));
    r.on_events(&[
        Event::Recorded(1, 0, b"not recorded\n".to_vec()),
        Event::Recorded(2, 0, b"prod output\n".to_vec()),
        Event::Recorded(3, 0, b"pane three\n".to_vec()),
        Event::RecordingChanged(4, 24, 80, true),
        Event::Recorded(4, 10, b"PASSWORD=hunter2 ./run\n".to_vec()),
    ]);
    assert_eq!(r.recording(), vec![2, 3, 4]);
    assert!(!r.toggle_recording(3));
    r.on_events(&[
        Event::Recorded(3, 50, b"after stop\n".to_vec()),
        Event::RecordingChanged(4, 24, 80, false),
        Event::PaneClosed(2),
    ]);
    assert!(r.recording().is_empty());
    r.end("x", true).unwrap();
    let files = recs.list().unwrap();
    assert_eq!(files.len(), 3, "{files:?}");
    let mut all = String::new();
    for f in &files {
        assert!(f.starts_with("pane-") && f.ends_with(".cast"), "{f}");
        let (out, _) = validate(&recs.read(f).unwrap());
        all.push_str(&out);
    }
    assert!(all.contains("prod output") && all.contains("pane three"));
    assert!(!all.contains("not recorded") && !all.contains("after stop"));
    assert!(!all.contains("hunter2"), "{all}");
    let rep = check(&segs(&store), &Options::default());
    assert!(rep.ok(), "{rep}");
    let log_text: String = segs(&store)
        .iter()
        .map(|(_, d)| String::from_utf8_lossy(d).into_owned())
        .collect();
    assert_eq!(
        log_text
            .matches("\"kind\":\"recording\",\"event\":\"start\"")
            .count(),
        3
    );
    assert_eq!(
        log_text
            .matches("\"kind\":\"recording\",\"event\":\"stop\"")
            .count(),
        3
    );
}
