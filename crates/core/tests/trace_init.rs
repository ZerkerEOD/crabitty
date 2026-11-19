//! `trace::init` starts no thread: the GTK shell calls `std::env::set_var`
//! after it (ADR 0109 start-up rule 1), which is only sound while the
//! process has a single thread. Alone in its own test binary so no other
//! test starts threads meanwhile.

#![cfg(target_os = "linux")]

use crabitty_core::trace;

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("procfs")
        .count()
}

#[test]
fn init_mark_and_info_start_no_thread() {
    let before = threads();
    let path = std::env::temp_dir().join(format!("core-trace-init-{}.jsonl", std::process::id()));
    trace::init(trace::TraceSink::File(path.clone()));
    trace::mark("main");
    trace::mark_with("config_loaded", &[trace::Field::Bool("cached", false)]);
    trace::set_info("session", "test");
    assert_eq!(threads(), before, "trace::init or a mark started a thread");
    trace::finish();
    assert_eq!(threads(), before, "trace::finish started a thread");
    let text = std::fs::read_to_string(&path).expect("trace written");
    assert!(text.contains("\"name\":\"config_loaded\""), "{text}");
    let _ = std::fs::remove_file(path);
}
