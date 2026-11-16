//! Marks recorded after `trace::finish` (Phase 3: `ipc_request_received`,
//! `window_mapped`, `profiles_detected`, `themes_listed` arrive long after
//! start-up) are appended to the same file, at most
//! `trace::MAX_LATE_MARKS` of them. Alone in its own test binary: the
//! tracer is per process.

use hermitty_core::trace;

#[test]
fn late_marks_are_appended_and_bounded() {
    let dir = std::env::temp_dir().join(format!("core-trace-late-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("trace.jsonl");
    trace::init(trace::TraceSink::File(path.clone()));
    trace::mark("main");
    trace::mark_once("themes_listed");
    trace::finish();
    let first = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = first.lines().collect();
    assert!(
        lines.last().unwrap().contains("\"kind\":\"summary\""),
        "{first}"
    );
    let before = lines.len();

    trace::mark("ipc_request_received");
    trace::mark_with("window_mapped", &[trace::Field::Int("window", 2)]);
    // Once means once, also across `finish`.
    trace::mark_once("themes_listed");
    trace::mark_once("profiles_detected");
    trace::mark_once("profiles_detected");
    // A second `finish` does not rewrite the file.
    trace::finish();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(&first), "the written trace is kept");
    let late: Vec<&str> = text.lines().skip(before).collect();
    assert_eq!(late.len(), 3, "{text}");
    assert!(late[0].contains("\"name\":\"ipc_request_received\""));
    assert!(late[1].contains("\"name\":\"window_mapped\"") && late[1].contains("\"window\":2"));
    assert!(late[2].contains("\"name\":\"profiles_detected\""));
    for l in &late {
        assert!(l.starts_with("{\"v\":1,\"kind\":\"mark\","), "{l}");
        assert!(l.contains("\"t_ns\":"), "{l}");
    }

    // Bounded: at most MAX_LATE_MARKS lines after `finish`.
    for _ in 0..trace::MAX_LATE_MARKS + 50 {
        trace::mark("ipc_request_received");
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        text.lines().count(),
        before + trace::MAX_LATE_MARKS,
        "late marks are capped"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
