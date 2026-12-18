//! Tests of the command runner and of `clean`. The tests that start real
//! processes are marked `#[cfg(unix)]` (they need `/bin/sh`) or
//! `#[cfg(windows)]` (they need `cmd.exe`); the rest run everywhere.

use std::time::{Duration, Instant};

use super::*;

// ------------------------------------------------------------------ clean

/// Broken, colour codes, window titles or links written by a command
/// would reach the bar as raw text (or act on the terminal client's own
/// terminal).
#[test]
fn clean_removes_escape_sequences_whole() {
    assert_eq!(clean("\u{1b}[31mred\u{1b}[0m"), "red");
    assert_eq!(clean("\u{1b}[1;38;5;196mbold\u{1b}[m!"), "bold!");
    assert_eq!(clean("\u{1b}]0;a title\u{7}after"), "after");
    assert_eq!(
        clean("\u{1b}]8;;https://example.org\u{1b}\\link\u{1b}]8;;\u{1b}\\"),
        "link"
    );
    assert_eq!(clean("\u{1b}Pq#0;2;0;0;0\u{1b}\\x"), "x");
    assert_eq!(clean("\u{1b}_hidden\u{9c}seen"), "seen");
    assert_eq!(clean("\u{9b}1mC1\u{9d}title\u{7}"), "C1");
    assert_eq!(clean("\u{1b}(Bx\u{1b}7y\u{1b}=z"), "xyz");
    // Cut short at the end of the text: nothing of it is left.
    assert_eq!(clean("abc\u{1b}["), "abc");
    assert_eq!(clean("abc\u{1b}]0;never ends"), "abc");
    assert_eq!(clean("abc\u{1b}"), "abc");
    // A sequence broken by a character that cannot be in it ends there;
    // the character is kept.
    assert_eq!(clean("\u{1b}[12éx"), "éx");
    assert_eq!(clean("\u{1b}é"), "é");
}

/// Broken, a command could turn the bar's text around (bidirectional
/// controls), break it into lines, or carry invisible control characters.
#[test]
fn clean_follows_the_notify_rules_for_controls_and_bidi() {
    assert_eq!(clean("a\u{202E}b\u{2066}c\u{2069}\u{200F}"), "abc");
    assert_eq!(clean("a\tb\nc\rd"), "a b c d");
    assert_eq!(clean("a\u{0}b\u{7f}c\u{85}d"), "abc d");
    assert_eq!(clean("a\u{2028}b\u{2029}c"), "a b c");
    assert_eq!(clean("  padded  "), "padded");
    assert_eq!(clean(""), "");
    assert_eq!(clean("plain words, 42 °C"), "plain words, 42 °C");
}

/// Broken, a long output would widen the bar without bound, or a cut in
/// the middle of a character would panic or leave half a character.
#[test]
fn clean_cuts_at_256_bytes_on_a_character_boundary() {
    assert_eq!(clean(&"a".repeat(300)), "a".repeat(256));
    assert_eq!(clean(&"é".repeat(200)), "é".repeat(128));
    assert_eq!(clean(&"€".repeat(100)), "€".repeat(85));
    assert_eq!(clean(&"😀".repeat(70)), "😀".repeat(64));
    // Removed sequences do not count against the cut.
    let coloured = "\u{1b}[31ma\u{1b}[0m".repeat(300);
    assert_eq!(clean(&coloured), "a".repeat(256));
    for s in ["€".repeat(100), "x😀".repeat(80), "\u{1b}[1m".repeat(99)] {
        assert!(clean(&s).len() <= MAX_OUTPUT);
    }
}

/// Broken, cleaning twice would change the text again (the daemon cleans
/// and a window may clean once more).
#[test]
fn clean_is_idempotent() {
    for s in [
        "\u{1b}[31mred\u{1b}[0m and \u{202E}more",
        "a\tb",
        "é".repeat(200).as_str(),
        " \u{1b}]0;t\u{7} x ",
    ] {
        let once = clean(s);
        assert_eq!(clean(&once), once, "{s:?}");
    }
}

// -------------------------------------------------------------- the line

/// Broken, output arriving in pieces would be cut at a piece, a second
/// line would be shown, or a Windows line ending would leave a space.
#[test]
fn only_the_first_line_is_kept() {
    let mut l = LineBuf::default();
    assert!(!l.push(b"ab"));
    assert!(l.push(b"c\r\nsecond line\n"));
    assert!(l.push(b"more"));
    assert_eq!(l.finish(), "abc");

    let mut l = LineBuf::default();
    assert!(!l.push(b"no line break"));
    assert_eq!(l.finish(), "no line break");

    // No line break within the read cap: reading stops there.
    let mut l = LineBuf::default();
    assert!(!l.push(&[b'z'; READ_CAP - 1]));
    assert!(l.push(b"zz"));
    assert_eq!(l.finish(), "z".repeat(MAX_OUTPUT));

    // Bytes that are not UTF-8 become U+FFFD, not a panic.
    let mut l = LineBuf::default();
    l.push(b"ok \xff\xfe\n");
    assert_eq!(l.finish(), "ok \u{fffd}\u{fffd}");
}

/// Broken, `read_line` would wait for more than the first line or lose
/// the bytes before the break.
#[test]
fn read_line_stops_at_the_first_break() {
    let l = read_line(&b"first\nsecond\n"[..]);
    assert_eq!(l.finish(), "first");
    let l = read_line(&b""[..]);
    assert_eq!(l.finish(), "");
}

// ---------------------------------------------------------- slot, errors

/// Broken, two runs of one command item could overlap (a slow command
/// would pile up runs at every interval).
#[test]
fn a_slot_allows_one_run_at_a_time() {
    let slot = Slot::new();
    let shared = slot.clone();
    let taken = slot.try_take().expect("a free slot");
    assert!(slot.busy() && shared.busy());
    assert!(shared.try_take().is_none());
    drop(taken);
    assert!(!slot.busy());
    let again = shared.try_take().expect("free again");
    assert!(slot.try_take().is_none());
    drop(again);
    assert!(slot.try_take().is_some());
}

/// Broken, an empty command would start the shell with nothing, or panic
/// on the missing program.
#[test]
fn an_empty_command_is_refused() {
    for spec in [
        Spec::Argv(vec![]),
        Spec::Argv(vec![String::new(), "x".into()]),
        Spec::Shell("   ".into()),
    ] {
        assert!(matches!(
            run(&spec, Duration::from_secs(1)),
            Err(RunError::Empty)
        ));
    }
    assert_eq!(
        RunError::Empty.to_string(),
        "The command names no program to run."
    );
}

/// Broken, a command naming a program that does not exist would panic or
/// hang the caller instead of giving an error to show.
#[test]
fn a_missing_program_gives_an_error() {
    let spec = Spec::Argv(vec!["no-such-program-for-the-status-bar-test".into()]);
    let started = Instant::now();
    match run(&spec, Duration::from_secs(5)) {
        Err(RunError::Spawn(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("{other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(5));
}

// ------------------------------------------------- real processes: Unix

/// Whether process `pid` still runs (a zombie waiting for a parent that
/// never reaps, as under a container's first process, counts as ended).
#[cfg(unix)]
fn alive(pid: i32) -> bool {
    let Some(p) = rustix::process::Pid::from_raw(pid) else {
        return false;
    };
    if rustix::process::test_kill_process(p).is_err() {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some(i) = stat.rfind(')')
        && matches!(stat[i + 1..].trim_start().chars().next(), Some('Z' | 'X'))
    {
        return false;
    }
    true
}

/// Waits, by condition, up to `limit` for process `pid` to end.
#[cfg(unix)]
fn ends_within(pid: i32, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while alive(pid) {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[cfg(unix)]
fn sh(line: &str) -> Spec {
    Spec::Shell(line.into())
}

/// Broken, the second line would be shown, the exit code lost, or a
/// command without a shell would not run.
#[cfg(unix)]
#[test]
fn unix_first_line_and_exit_code() {
    // Reading stops at the end of the first line. A shell that writes its
    // second line by itself may then find the pipe closed and be ended by
    // that signal (no exit code), so this run is asked for its line only.
    let out = run(&sh("printf 'one\\ntwo\\n'"), Duration::from_secs(5)).unwrap();
    assert_eq!(out.line, "one");
    assert!(matches!(out.end, End::Exited(_)), "{out:?}");
    let out = run(&sh("echo one"), Duration::from_secs(5)).unwrap();
    assert_eq!((out.line.as_str(), out.end), ("one", End::Exited(Some(0))));
    let out = run(&sh("echo x; exit 3"), Duration::from_secs(5)).unwrap();
    assert_eq!((out.line.as_str(), out.end), ("x", End::Exited(Some(3))));
    let argv = Spec::Argv(vec!["/bin/sh".into(), "-c".into(), "echo argv".into()]);
    assert_eq!(run(&argv, Duration::from_secs(5)).unwrap().line, "argv");
}

/// Broken, a long or coloured line would reach the bar whole.
#[cfg(unix)]
#[test]
fn unix_output_is_capped_and_cleaned() {
    let out = run(&sh("printf '%0300d\\n' 0"), Duration::from_secs(5)).unwrap();
    assert_eq!(out.line, "0".repeat(256));
    let out = run(
        &sh("printf '\\033[31mred\\033[0m\\n'"),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(out.line, "red");
}

/// Broken (standard input not null), `cat` would wait on the caller's
/// input until the timeout instead of seeing its end at once.
#[cfg(unix)]
#[test]
fn unix_standard_input_is_null() {
    let started = Instant::now();
    let out = run(&sh("cat; echo done"), Duration::from_secs(8)).unwrap();
    assert_eq!(out.line, "done");
    assert_eq!(out.end, End::Exited(Some(0)));
    assert!(started.elapsed() < Duration::from_secs(8));
}

/// Broken, the timeout would leave the command or what it started
/// running (a status command started every few seconds would pile up
/// processes), or the caller would wait past the timeout.
#[cfg(unix)]
#[test]
fn unix_timeout_kills_the_child_and_its_grandchild() {
    let started = Instant::now();
    let out = run(&sh("sleep 30 & echo $!; wait"), Duration::from_secs(1)).unwrap();
    assert!(started.elapsed() < Duration::from_secs(6));
    assert_eq!(out.end, End::TimedOut);
    let grandchild: i32 = out.line.parse().expect("the grandchild's id");
    assert!(ends_within(grandchild, Duration::from_secs(10)));
    assert!(ends_within(
        i32::try_from(out.pid).unwrap(),
        Duration::from_secs(10)
    ));

    let started = Instant::now();
    let out = run(&sh("sleep 30"), Duration::from_millis(500)).unwrap();
    assert_eq!((out.line.as_str(), out.end), ("", End::TimedOut));
    assert!(started.elapsed() < Duration::from_secs(6));
}

/// Broken, a process the command started in the background would outlive
/// a run that ended normally.
#[cfg(unix)]
#[test]
fn unix_what_a_finished_command_left_behind_is_ended() {
    let out = run(&sh("sleep 30 & echo $!"), Duration::from_secs(5)).unwrap();
    assert_eq!(out.end, End::Exited(Some(0)));
    let grandchild: i32 = out.line.parse().expect("the grandchild's id");
    assert!(ends_within(grandchild, Duration::from_secs(10)));
}

/// Broken, a taken slot would stay taken after its run.
#[cfg(unix)]
#[test]
fn unix_a_run_through_a_slot_frees_it() {
    let slot = Slot::new();
    let out = slot
        .try_take()
        .unwrap()
        .run(&sh("echo slot"), Duration::from_secs(5))
        .unwrap();
    assert_eq!(out.line, "slot");
    assert!(!slot.busy());
}

// ---------------------------------------------- real processes: Windows

#[cfg(windows)]
fn cmd(line: &str) -> Spec {
    Spec::Shell(line.into())
}

/// Broken, the second line would be shown, the exit code lost, or the
/// line given to `cmd` would be quoted wrongly.
#[cfg(windows)]
#[test]
fn windows_first_line_and_exit_code() {
    let out = run(&cmd("echo one& echo two"), Duration::from_secs(5)).unwrap();
    assert_eq!(out.line, "one");
    assert_eq!(out.end, End::Exited(Some(0)));
    let out = run(&cmd("echo x& exit /b 3"), Duration::from_secs(5)).unwrap();
    assert_eq!((out.line.as_str(), out.end), ("x", End::Exited(Some(3))));
    let out = run(&cmd("echo \"quoted words\""), Duration::from_secs(5)).unwrap();
    assert_eq!(out.line, "\"quoted words\"");
}

/// Broken, a long line would reach the bar whole.
#[cfg(windows)]
#[test]
fn windows_output_is_capped() {
    let out = run(
        &cmd(&format!("echo {}", "a".repeat(300))),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(out.line, "a".repeat(256));
}

/// Broken (standard input not null), `sort` would wait on the caller's
/// input until the timeout instead of seeing its end at once.
#[cfg(windows)]
#[test]
fn windows_standard_input_is_null() {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let sort = Spec::Argv(vec![format!(r"{root}\System32\sort.exe")]);
    let started = Instant::now();
    let out = run(&sort, Duration::from_secs(8)).unwrap();
    assert!(matches!(out.end, End::Exited(_)), "{out:?}");
    assert!(started.elapsed() < Duration::from_secs(8));
}

/// Broken, the timeout would leave the command or what it started running
/// (the job object not holding the grandchild), or the caller would wait
/// past the timeout.
#[cfg(windows)]
#[test]
fn windows_timeout_kills_the_child_and_its_grandchild() {
    let started = Instant::now();
    let out = run(
        &cmd("echo go& ping -n 30 127.0.0.1 >NUL"),
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(7));
    assert_eq!((out.line.as_str(), out.end), ("go", End::TimedOut));
    let end = Instant::now() + Duration::from_secs(10);
    while !crate::sys::live_children(out.pid).is_empty() {
        assert!(Instant::now() < end, "the grandchild outlived the run");
        std::thread::sleep(Duration::from_millis(10));
    }
}
