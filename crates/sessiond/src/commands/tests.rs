//! The ring's state table, its limits, its text bounds and its rate, then
//! the rows of a record against a real terminal.

use crabitty_session_proto::command::{
    COMMAND_TEXT_MAX, COMMAND_TEXT_TOTAL_MAX, CommandRec, CommandRows, CommandState, MarkLevel,
    RECORDS_MAX, RowsLost,
};
use crabitty_session_proto::ids::Instance;
use crabitty_session_proto::text;
use crabitty_vt_core::grid::{PromptKind, RowId};
use crabitty_vt_core::{Config, Event, Limits, Size, Terminal};

use super::rows::{self, MARK_SCAN_ROWS};
use super::*;

fn at(ms: u64) -> Clock {
    Clock {
        wall_ms: 1_700_000_000_000 + ms,
        mono_ms: ms,
    }
}

fn open(id: u64) -> Mark {
    Mark::Output(Open {
        id,
        command: Some(format!("cmd {id}")),
        cwd: Some("/home/u".into()),
        start: None,
    })
}

fn whats(out: &Outcome) -> Vec<Quiet> {
    out.events.iter().map(|e| e.what.clone()).collect()
}

fn states(r: &Ring) -> Vec<(u64, CommandState)> {
    r.records().map(|x| (x.id, x.state)).collect()
}

/// A ring whose newest record runs.
fn running() -> Ring {
    let mut r = Ring::new();
    r.apply(open(1), at(0), None);
    assert_eq!(r.running(), Some(1));
    r
}

// --- The state table: each mark, with a running record and without ---

#[test]
fn a_prompt_mark_with_a_running_record_closes_it_as_superseded_then_tells_the_prompt() {
    let mut r = running();
    let out = r.apply(Mark::Prompt, at(250), None);
    assert_eq!(states(&r), [(1, CommandState::Superseded)]);
    assert_eq!(
        whats(&out),
        [
            Quiet::Ended {
                record: 1,
                end: CommandState::Superseded,
                exit_code: None,
                duration_ms: 250,
                alt_screen: false,
                command: Some("cmd 1".into()),
            },
            Quiet::Prompt { after: Some(1) },
        ]
    );
    assert!(!out.finished);
    assert!(r.at_prompt());
    let rec = r.newest().unwrap();
    assert_eq!(rec.ended_ms, Some(at(250).wall_ms));
    assert_eq!(rec.duration_ms, Some(250));
    assert_eq!(rec.exit_code, None);
}

#[test]
fn a_prompt_mark_with_no_running_record_tells_the_prompt_once() {
    let mut r = Ring::new();
    let out = r.apply(Mark::Prompt, at(0), None);
    assert_eq!(whats(&out), [Quiet::Prompt { after: None }]);
    assert!(r.is_empty());
    assert_eq!(r.level(), MarkLevel::Prompt);
    // A second prompt mark with nothing between is no change.
    let out = r.apply(Mark::Prompt, at(1), None);
    assert!(out.events.is_empty());
    assert!(r.at_prompt());
}

#[test]
fn an_input_mark_changes_nothing_with_or_without_a_running_record() {
    let mut r = Ring::new();
    let out = r.apply(Mark::Input, at(0), None);
    assert_eq!(out, Outcome::default());
    assert!(r.is_empty());
    assert!(!r.at_prompt());
    assert_eq!(r.level(), MarkLevel::Prompt);

    let mut r = running();
    let before = states(&r);
    let out = r.apply(Mark::Input, at(5), None);
    assert_eq!(out, Outcome::default());
    assert_eq!(states(&r), before);
    assert_eq!(r.running(), Some(1));
    assert_eq!(r.level(), MarkLevel::Full);
}

#[test]
fn an_output_mark_with_no_running_record_opens_one_even_without_an_input_mark() {
    let mut r = Ring::new();
    let out = r.apply(
        Mark::Output(Open {
            id: 7,
            command: None,
            cwd: None,
            start: None,
        }),
        at(10),
        None,
    );
    assert_eq!(states(&r), [(7, CommandState::Running)]);
    assert_eq!(
        whats(&out),
        [Quiet::Started {
            record: 7,
            command: None,
            started_ms: at(10).wall_ms,
        }]
    );
    assert_eq!(r.level(), MarkLevel::Full);
    assert!(!r.at_prompt());
    let rec = r.newest().unwrap();
    assert_eq!((rec.command.as_deref(), rec.cwd.as_deref()), (None, None));
    assert_eq!((rec.ended_ms, rec.duration_ms), (None, None));
    assert_eq!(rec.start, Anchor::Never);
}

#[test]
fn a_second_output_mark_closes_the_running_record_as_superseded_and_opens_a_new_one() {
    let mut r = running();
    let out = r.apply(open(2), at(40), None);
    assert_eq!(
        states(&r),
        [(1, CommandState::Superseded), (2, CommandState::Running)]
    );
    assert_eq!(out.events.len(), 2);
    assert!(matches!(
        out.events[0].what,
        Quiet::Ended {
            record: 1,
            end: CommandState::Superseded,
            duration_ms: 40,
            ..
        }
    ));
    assert!(matches!(
        out.events[1].what,
        Quiet::Started { record: 2, .. }
    ));
    assert_eq!(r.running(), Some(2));
}

#[test]
fn an_end_mark_with_a_running_record_closes_it_as_finished_with_the_exit_code() {
    for code in [
        Some(0),
        Some(1),
        Some(-1),
        Some(i32::MAX),
        Some(i32::MIN),
        None,
    ] {
        let mut r = running();
        let out = r.apply(Mark::End { exit_code: code }, at(1500), None);
        assert_eq!(states(&r), [(1, CommandState::Finished)]);
        assert!(out.finished);
        assert_eq!(
            whats(&out),
            [Quiet::Ended {
                record: 1,
                end: CommandState::Finished,
                exit_code: code,
                duration_ms: 1500,
                alt_screen: false,
                command: Some("cmd 1".into()),
            }]
        );
        assert_eq!(r.newest().unwrap().exit_code, code);
        assert_eq!(r.running(), None);
        // The end of a command is not a prompt.
        assert!(!r.at_prompt());
    }
}

#[test]
fn an_end_mark_with_no_running_record_is_ignored_and_so_is_a_second_one() {
    let mut r = Ring::new();
    let out = r.apply(Mark::End { exit_code: Some(3) }, at(0), None);
    assert!(out.events.is_empty() && !out.finished);
    assert!(r.is_empty());

    let mut r = running();
    assert!(
        r.apply(Mark::End { exit_code: Some(0) }, at(10), None)
            .finished
    );
    let out = r.apply(Mark::End { exit_code: Some(9) }, at(20), None);
    assert!(out.events.is_empty() && !out.finished);
    let rec = r.newest().unwrap();
    assert_eq!(rec.exit_code, Some(0));
    assert_eq!(rec.duration_ms, Some(10));
}

#[test]
fn a_screen_change_marks_the_running_record_and_nothing_else() {
    let mut r = running();
    let out = r.apply(Mark::Screen, at(3), None);
    assert_eq!(out, Outcome::default());
    assert!(r.newest().unwrap().alt_screen);
    let out = r.apply(Mark::End { exit_code: Some(0) }, at(4), None);
    assert!(matches!(
        out.events[0].what,
        Quiet::Ended {
            alt_screen: true,
            ..
        }
    ));

    // With no running record nothing is marked, the closed one included.
    let out = r.apply(Mark::Screen, at(5), None);
    assert_eq!(out, Outcome::default());
    let mut r = Ring::new();
    r.apply(open(1), at(0), None);
    r.apply(Mark::End { exit_code: None }, at(1), None);
    r.apply(Mark::Screen, at(2), None);
    assert!(!r.newest().unwrap().alt_screen);
    let mut r = Ring::new();
    assert_eq!(r.apply(Mark::Screen, at(0), None), Outcome::default());
    assert!(r.is_empty());
}

#[test]
fn the_end_of_the_program_closes_the_running_record_and_does_nothing_without_one() {
    let mut r = running();
    let out = r.apply(Mark::Exited, at(77), None);
    assert_eq!(states(&r), [(1, CommandState::PaneExited)]);
    assert!(!out.finished);
    assert!(matches!(
        out.events[..],
        [QuietEvent {
            what: Quiet::Ended {
                record: 1,
                end: CommandState::PaneExited,
                exit_code: None,
                duration_ms: 77,
                ..
            },
            ..
        }]
    ));

    let mut r = Ring::new();
    r.apply(Mark::Prompt, at(0), None);
    let out = r.apply(Mark::Exited, at(1), None);
    assert!(out.events.is_empty());
    assert!(r.is_empty());
    assert!(!r.at_prompt());
}

#[test]
fn a_new_program_in_the_pane_drops_every_record_and_what_the_marks_said() {
    let mut r = running();
    r.apply(Mark::End { exit_code: Some(0) }, at(1), None);
    r.apply(open(2), at(2), None);
    let mut release = Vec::new();
    r.clear(&mut release);
    assert!(r.is_empty() && release.is_empty());
    assert_eq!(r.level(), MarkLevel::None);
    assert_eq!((r.running(), r.at_prompt()), (None, false));
    assert_eq!((r.text_bytes(), r.pins()), (0, 0));
    // The end mark of the command that ran before is ignored.
    let out = r.apply(Mark::End { exit_code: Some(0) }, at(3), None);
    assert!(out.events.is_empty() && r.is_empty());
}

#[test]
fn the_prompt_is_told_only_on_the_change_to_a_prompt() {
    let mut r = Ring::new();
    let mut prompts = 0;
    let mut feed = |r: &mut Ring, m: Mark, ms: u64| {
        let out = r.apply(m, at(ms), None);
        prompts += out
            .events
            .iter()
            .filter(|e| matches!(e.what, Quiet::Prompt { .. }))
            .count();
    };
    // A shell that redraws its prompt: A B A B, then a command, then A.
    feed(&mut r, Mark::Prompt, 0);
    feed(&mut r, Mark::Input, 100);
    feed(&mut r, Mark::Prompt, 200);
    feed(&mut r, Mark::Input, 300);
    feed(&mut r, open(1), 400);
    feed(&mut r, Mark::End { exit_code: Some(0) }, 500);
    feed(&mut r, Mark::Prompt, 600);
    feed(&mut r, Mark::Prompt, 700);
    assert_eq!(prompts, 2);
}

#[test]
fn the_level_rises_with_the_marks_seen_and_never_falls_by_a_mark() {
    let mut r = Ring::new();
    assert_eq!(r.level(), MarkLevel::None);
    r.apply(Mark::Screen, at(0), None);
    r.apply(Mark::Exited, at(0), None);
    assert_eq!(r.level(), MarkLevel::None);
    r.apply(Mark::Input, at(0), None);
    assert_eq!(r.level(), MarkLevel::Prompt);
    r.apply(Mark::End { exit_code: None }, at(0), None);
    assert_eq!(r.level(), MarkLevel::Full);
    r.apply(Mark::Prompt, at(0), None);
    assert_eq!(r.level(), MarkLevel::Full);
    // A shell that never reports an output start stays at the prompt level
    // and still tells its prompts.
    let mut r = Ring::new();
    for i in 0..5 {
        r.apply(Mark::Prompt, at(i), None);
        r.apply(Mark::Input, at(i), None);
    }
    assert_eq!(r.level(), MarkLevel::Prompt);
    assert!(r.is_empty());
}

#[test]
fn records_are_read_after_an_id_oldest_first() {
    let mut r = Ring::new();
    for id in 1..=10 {
        r.apply(open(id * 3), at(id), None);
    }
    let ids = |after, max| r.after(after, max).map(|x| x.id).collect::<Vec<_>>();
    assert_eq!(ids(0, 3), [3, 6, 9]);
    assert_eq!(ids(9, 128), [12, 15, 18, 21, 24, 27, 30]);
    assert_eq!(ids(10, 2), [12, 15]);
    assert_eq!(ids(30, 128), [0u64; 0]);
    assert_eq!(ids(u64::MAX, 128), [0u64; 0]);
    assert_eq!(r.oldest().map(|x| x.id), Some(3));
    assert_eq!(r.newest().map(|x| x.id), Some(30));
}

// --- The limits ---

#[test]
fn past_the_record_limit_the_oldest_record_goes_first() {
    let mut r = Ring::new();
    for id in 1..=(RECORDS_MAX as u64 + 40) {
        r.apply(open(id), at(id), None);
        assert!(r.len() <= RECORDS_MAX);
        assert_eq!(r.running(), Some(id));
    }
    assert_eq!(r.len(), RECORDS_MAX);
    assert_eq!(r.oldest().unwrap().id, 41);
    assert_eq!(r.newest().unwrap().id, RECORDS_MAX as u64 + 40);
    let sum: usize = r
        .records()
        .map(|x| x.command.as_ref().map_or(0, String::len) + x.cwd.as_ref().map_or(0, String::len))
        .sum();
    assert_eq!(r.text_bytes(), sum);
}

#[test]
fn past_the_text_limit_the_oldest_records_go_first_and_the_running_one_stays() {
    let big = |id: u64| {
        Mark::Output(Open {
            id,
            command: Some("c".repeat(COMMAND_TEXT_MAX)),
            cwd: Some(format!("/{}", "d".repeat(COMMAND_TEXT_MAX - 1))),
            start: None,
        })
    };
    let mut r = Ring::new();
    for id in 1..=20 {
        r.apply(big(id), at(id), None);
        assert!(
            r.text_bytes() <= COMMAND_TEXT_TOTAL_MAX,
            "{}",
            r.text_bytes()
        );
        assert_eq!(r.running(), Some(id));
    }
    // Eight records of 8192 bytes fill the 64 KiB.
    assert_eq!(r.len(), 8);
    assert_eq!(r.text_bytes(), COMMAND_TEXT_TOTAL_MAX);
    assert_eq!(r.oldest().unwrap().id, 13);
    // Small records after that are kept up to the record limit again.
    for id in 21..=200 {
        r.apply(open(id), at(id), None);
        assert!(r.text_bytes() <= COMMAND_TEXT_TOTAL_MAX);
    }
    assert_eq!(r.len(), RECORDS_MAX);
}

#[test]
fn a_running_record_alone_is_never_dropped() {
    let mut r = Ring::new();
    r.apply(
        Mark::Output(Open {
            id: 1,
            command: Some("x".repeat(100_000)),
            cwd: Some("/".into()),
            start: None,
        }),
        at(0),
        None,
    );
    for i in 0..1000 {
        r.apply(Mark::Input, at(i), None);
        r.apply(Mark::Screen, at(i), None);
    }
    assert_eq!(states(&r), [(1, CommandState::Running)]);
    assert_eq!(
        r.newest().unwrap().command.as_ref().unwrap().len(),
        COMMAND_TEXT_MAX
    );
}

// --- Text ---

#[test]
fn a_command_line_is_cut_at_4096_bytes_on_a_character_boundary_with_no_control_character() {
    // Three-byte characters: 4096 is not a multiple of three.
    let long = format!("\u{1b}[31m{}\u{7}\r\n\u{202e}", "\u{20ac}".repeat(3000));
    let mut r = Ring::new();
    r.apply(
        Mark::Output(Open {
            id: 1,
            command: Some(long),
            cwd: None,
            start: None,
        }),
        at(0),
        None,
    );
    let c = r.newest().unwrap().command.clone().unwrap();
    assert!(c.len() <= COMMAND_TEXT_MAX);
    assert!(c.len() > COMMAND_TEXT_MAX - 3);
    assert!(!c.chars().any(text::is_forbidden));
    assert!(c.starts_with("[31m\u{20ac}") && c.ends_with('\u{20ac}'));
    assert_eq!(r.text_bytes(), c.len());

    // Nothing left after cleaning is no command line.
    let mut r = Ring::new();
    r.apply(
        Mark::Output(Open {
            id: 1,
            command: Some("\u{1b}\u{7}\u{0}".into()),
            cwd: None,
            start: None,
        }),
        at(0),
        None,
    );
    assert_eq!(r.newest().unwrap().command, None);
}

#[test]
fn a_folder_is_kept_whole_or_not_at_all() {
    let folder = |cwd: &str| {
        let mut r = Ring::new();
        r.apply(
            Mark::Output(Open {
                id: 1,
                command: None,
                cwd: Some(cwd.to_owned()),
                start: None,
            }),
            at(0),
            None,
        );
        r.newest().unwrap().cwd.clone()
    };
    assert_eq!(folder("/srv/app").as_deref(), Some("/srv/app"));
    let max = format!("/{}", "a".repeat(COMMAND_TEXT_MAX - 1));
    assert_eq!(folder(&max).as_deref(), Some(max.as_str()));
    assert_eq!(folder(&format!("{max}b")), None);
    assert_eq!(folder("/srv/\u{1b}[2Japp"), None);
    assert_eq!(folder("/srv/a\nb"), None);
    assert_eq!(folder("/srv/\u{202e}cod.exe"), None);
    assert_eq!(folder(""), None);
}

#[test]
fn a_folder_reported_for_another_host_gives_records_no_folder() {
    use std::path::Path;
    let local = Some("build-box");
    assert!(!host_is_foreign(None, local));
    assert!(!host_is_foreign(Some("localhost"), local));
    assert!(!host_is_foreign(Some("LocalHost"), None));
    assert!(!host_is_foreign(Some("Build-Box"), local));
    assert!(host_is_foreign(Some("prod1"), local));
    assert!(host_is_foreign(Some("build-box.example"), local));
    // This machine's name is not known: another name is another machine.
    assert!(host_is_foreign(Some("build-box"), None));

    let home = Path::new("/home/u");
    assert_eq!(record_folder(Some(home), false).as_deref(), Some("/home/u"));
    assert_eq!(record_folder(Some(home), true), None);
    assert_eq!(record_folder(None, false), None);
}

#[test]
fn a_folder_report_names_a_folder_of_this_machine_on_each_system() {
    use std::path::PathBuf;
    let local = Some("build-box");
    let p = |s: &str| Some(PathBuf::from(s));
    // Linux and macOS: an absolute path, with no host, `localhost` or
    // this machine's own name (shells send that name).
    for host in [None, Some("localhost"), Some("Build-Box")] {
        assert_eq!(
            reported_folder(host, "/srv/app", local, false),
            p("/srv/app")
        );
    }
    assert_eq!(
        reported_folder(Some("prod1"), "/srv/app", local, false),
        None
    );
    assert_eq!(reported_folder(None, "srv/app", local, false), None);
    assert_eq!(reported_folder(None, "", local, false), None);
    // Windows: the drive form of a file URI, as PowerShell's integration
    // sends it with the machine's name; a path without a drive is not a
    // folder there.
    assert_eq!(
        reported_folder(Some("BUILD-BOX"), "/C:/Users/u/src", local, true),
        p(r"C:\Users\u\src")
    );
    assert_eq!(reported_folder(None, "/d:/", local, true), p(r"d:\"));
    assert_eq!(
        reported_folder(None, r"/C:\Users\u", local, true),
        p(r"C:\Users\u")
    );
    assert_eq!(
        reported_folder(Some("prod1"), "/C:/Users/u", local, true),
        None
    );
    for path in ["/srv/app", "/C:", "C:/Users/u", "/1:/x", "", "/"] {
        assert_eq!(reported_folder(None, path, local, true), None, "{path}");
    }
}

// --- The rate of the quiet events ---

#[test]
fn the_rate_gate_drops_over_the_burst_counts_and_says_so_on_the_next_event() {
    let mut r = Ring::new();
    let mut sent = 0;
    // One started event, then 49 times an ended and a started one: 99.
    for id in 1..=50 {
        let out = r.apply(open(id), at(0), None);
        sent += out.events.len();
        assert!(out.events.iter().all(|e| e.dropped == 0));
    }
    assert_eq!(sent as u64, QUIET_BURST);
    assert_eq!(r.quiet_dropped(), 99 - QUIET_BURST);
    // The records are all there: the gate is on the events only.
    assert_eq!(r.len(), 50);

    // 20 a second: one more after 50 ms, and it carries the count.
    let out = r.apply(Mark::End { exit_code: Some(0) }, at(50), None);
    assert!(out.finished);
    assert_eq!(out.events.len(), 1);
    assert_eq!(out.events[0].dropped, 99 - QUIET_BURST);
    let out = r.apply(Mark::Prompt, at(60), None);
    assert!(out.events.is_empty());
    assert_eq!(r.quiet_dropped(), 99 - QUIET_BURST + 1);
    let out = r.apply(open(60), at(100), None);
    assert_eq!(out.events.len(), 1);
    assert_eq!(out.events[0].dropped, 1);

    // After a quiet time the burst is back and no more.
    let mut n = 0;
    for id in 61..=200 {
        n += r.apply(open(id), at(60_000), None).events.len();
    }
    assert_eq!(n as u64, QUIET_BURST);
    // A clock that goes back gives nothing.
    assert!(r.apply(open(300), at(0), None).events.is_empty());
}

// --- Rows, against a terminal ---

const A: &str = "\x1b]133;A\x07";
const B: &str = "\x1b]133;B\x07";
const C: &str = "\x1b]133;C\x07";
const D0: &str = "\x1b]133;D;0\x07";

/// A pane as the daemon feeds it: a terminal, its ring, and the events of
/// the one applied to the other.
struct Pane {
    ring: Ring,
    t: Terminal,
    next: u64,
    now: u64,
    b_row: Option<RowId>,
    told: Vec<Quiet>,
}

impl Pane {
    fn new(cols: u16, rows: u16, scrollback: u32) -> Self {
        let t = Terminal::new(Config {
            size: Size::new(cols, rows),
            limits: Limits {
                scrollback_rows: scrollback,
                ..Limits::default()
            },
            ..Config::default()
        });
        Self {
            ring: Ring::new(),
            t,
            next: 100,
            now: 0,
            b_row: None,
            told: Vec::new(),
        }
    }

    fn feed(&mut self, bytes: &str) {
        self.t.advance(bytes.as_bytes());
        let events: Vec<Event> = self.t.drain_events().collect();
        for e in events {
            self.now += 10;
            match e {
                Event::PromptMark {
                    kind,
                    row,
                    exit_code,
                    ..
                } => {
                    if kind == PromptKind::CommandStart {
                        self.b_row = Some(row);
                    }
                    let (b, next) = (self.b_row, &mut self.next);
                    let out = rows::mark(
                        &mut self.ring,
                        &mut self.t,
                        kind,
                        row,
                        exit_code,
                        at(self.now),
                        |t| {
                            *next += 1;
                            let line =
                                b.and_then(|b| crabitty_core::pane_access::command_line(t, b, row));
                            (*next, line, Some("/work".into()))
                        },
                    );
                    self.told.extend(out.events.into_iter().map(|e| e.what));
                }
                Event::ScreenChanged => rows::screen(&mut self.ring, at(self.now)),
                _ => {}
            }
            self.check();
        }
    }

    fn exit(&mut self) {
        let out = rows::exited(&mut self.ring, &mut self.t, at(self.now));
        self.told.extend(out.events.into_iter().map(|e| e.what));
        self.check();
    }

    /// The ring's count of pins is the terminal's: none is leaked.
    fn check(&self) {
        assert_eq!(self.t.pins_in_use(), self.ring.pins());
        assert!(self.ring.pins() <= RECORD_PINS_MAX + 2);
        assert!(self.ring.len() <= RECORDS_MAX);
    }

    fn recs(&mut self) -> Vec<CommandRec> {
        let v = rows::answer(&mut self.ring, &mut self.t, Instance(4), 0, RECORDS_MAX);
        self.check();
        v
    }

    fn last(&mut self) -> CommandRec {
        self.recs().pop().expect("a record")
    }

    fn row(&self, active: u16) -> u64 {
        self.t.primary_grid().active_row_id(active).0
    }

    /// The text of the rows `first..end`, each without its trailing
    /// blanks, joined with nothing.
    fn text(&self, rows: CommandRows) -> String {
        let CommandRows::Known { first, end, .. } = rows else {
            panic!("the rows are known: {rows:?}");
        };
        (first..end)
            .map(|r| {
                let row = self.t.primary_grid().row_by_id(RowId(r)).expect("stored");
                row.text().trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("|")
    }
}

#[test]
fn the_rows_run_from_the_start_mark_to_the_end_mark() {
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!("{A}$ {B}ls -l\r\n{C}one\r\ntwo\r\n{D0}"));
    let rec = p.last();
    assert_eq!(rec.state, CommandState::Finished);
    assert_eq!(rec.instance, Instance(4));
    assert_eq!(rec.command.as_deref(), Some("ls -l"));
    assert_eq!(rec.cwd.as_deref(), Some("/work"));
    assert_eq!(rec.exit_code, Some(0));
    let epoch = p.t.primary_grid().geometry_epoch();
    // The end mark stands in column 0 of the fourth row: the rows end there.
    assert_eq!(
        rec.rows,
        CommandRows::Known {
            epoch,
            first: p.row(1),
            end: p.row(3),
            clipped: false
        }
    );
    assert_eq!(p.text(rec.rows), "one|two");

    // An end mark after text on its row: that row is the last one.
    p.feed(&format!("{A}$ {B}printf x\r\n{C}x\x1b]133;D;1\x07\r\n"));
    let rec = p.last();
    assert_eq!(rec.exit_code, Some(1));
    assert_eq!(p.text(rec.rows), "x");
    assert_eq!(
        p.told
            .iter()
            .filter(|q| matches!(q, Quiet::Ended { .. }))
            .count(),
        2
    );
}

#[test]
fn a_running_record_ends_one_past_the_cursor_row() {
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!("{A}$ {B}make\r\n{C}cc a.c\r\ncc b.c\r\nld"));
    let rec = p.last();
    assert_eq!(rec.state, CommandState::Running);
    assert_eq!((rec.ended_ms, rec.duration_ms), (None, None));
    assert_eq!(p.text(rec.rows), "cc a.c|cc b.c|ld");
    assert_eq!(p.ring.running(), Some(rec.id));
}

#[test]
fn a_record_closed_by_a_prompt_or_by_a_new_start_ends_at_that_mark() {
    let mut p = Pane::new(20, 8, 100);
    // Interrupted: the shell prints a new prompt with no end mark.
    p.feed(&format!("{A}$ {B}sleep 9\r\n{C}^C\r\n{A}$ {B}"));
    let rec = p.last();
    assert_eq!(rec.state, CommandState::Superseded);
    assert_eq!(rec.exit_code, None);
    assert_eq!(p.text(rec.rows), "^C");
    // Two starts in a row.
    p.feed(&format!("x\r\n{C}first\r\n{C}second\r\n"));
    let recs = p.recs();
    assert_eq!(recs.len(), 3);
    assert_eq!(recs[1].state, CommandState::Superseded);
    assert_eq!(p.text(recs[1].rows), "first");
    assert_eq!(recs[2].state, CommandState::Running);
    assert_eq!(p.text(recs[2].rows), "second|");
}

#[test]
fn a_record_closed_by_the_end_of_the_program_ends_at_the_cursor() {
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!("{C}half a li"));
    p.exit();
    let rec = p.last();
    assert_eq!(rec.state, CommandState::PaneExited);
    assert_eq!(p.text(rec.rows), "half a li");
    assert!(matches!(
        p.told.last(),
        Some(Quiet::Ended {
            end: CommandState::PaneExited,
            ..
        })
    ));
}

#[test]
fn when_the_start_scrolled_out_the_rows_are_clipped_and_when_all_did_they_are_evicted() {
    let mut p = Pane::new(12, 3, 5);
    p.feed(&format!("{A}$ {B}seq\r\n{C}"));
    for i in 0..20 {
        p.feed(&format!("line {i}\r\n"));
    }
    // Running, its start gone: from the oldest row kept to the cursor.
    let rec = p.last();
    let oldest = p.t.primary_grid().oldest_row_id().0;
    let epoch = p.t.primary_grid().geometry_epoch();
    assert_eq!(
        rec.rows,
        CommandRows::Known {
            epoch,
            first: oldest,
            end: p.row(2) + 1,
            clipped: true
        }
    );
    p.feed(D0);
    let rec = p.last();
    assert!(matches!(rec.rows, CommandRows::Known { clipped: true, .. }));
    assert!(p.text(rec.rows).ends_with("line 19"));
    // The dead start pin was given back when it was found.
    assert_eq!(p.ring.pins(), 1);
    assert_eq!(
        p.ring.newest().unwrap().start,
        Anchor::Gone(PinLoss::Evicted)
    );

    for i in 0..20 {
        p.feed(&format!("later {i}\r\n"));
    }
    assert_eq!(p.last().rows, CommandRows::Lost(RowsLost::Evicted));
    assert_eq!(p.ring.pins(), 0);
    assert_eq!(p.t.pins_in_use(), 0);
}

#[test]
fn clearing_the_scrollback_erases_the_rows_of_a_record_in_it() {
    let mut p = Pane::new(12, 3, 100);
    p.feed(&format!("{A}$ {B}ls\r\n{C}a\r\nb\r\n{D0}"));
    for i in 0..10 {
        p.feed(&format!("more {i}\r\n"));
    }
    assert_eq!(
        p.text(p.ring.newest().map(|r| rows::rows_of(r, &p.t)).unwrap()),
        "a|b"
    );
    p.feed("\x1b[3J");
    assert_eq!(p.last().rows, CommandRows::Lost(RowsLost::Erased));
    assert_eq!(p.t.pins_in_use(), 0);
}

#[test]
fn a_start_row_that_lost_its_mark_gives_erased_rows() {
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!("{A}$ {B}ls\r\n{C}out\r\n{D0}next\r\n"));
    let rows = p.last().rows;
    assert_eq!(p.text(rows), "out");
    // Delete the start's line: the row that moves in has no start mark.
    p.feed("\x1b[2;1H\x1b[M");
    assert_eq!(p.last().rows, CommandRows::Lost(RowsLost::Erased));
    // A full reset removes everything.
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!("{A}$ {B}ls\r\n{C}out\r\n{D0}"));
    p.feed("\x1bc");
    assert_eq!(p.last().rows, CommandRows::Lost(RowsLost::Erased));
}

#[test]
fn a_resize_gives_rows_of_the_new_epoch_with_the_same_text() {
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!(
        "{A}$ {B}cat f\r\n{C}0123456789abcdefghij\r\nxyz\r\n{D0}"
    ));
    let before = p.last().rows;
    assert_eq!(p.text(before), "0123456789abcdefghij|xyz");
    let CommandRows::Known { epoch: e0, .. } = before else {
        unreachable!()
    };
    for (cols, rows) in [(7, 6), (40, 3), (5, 12), (20, 6)] {
        p.t.resize(Size::new(cols, rows));
        let rec = p.last();
        let CommandRows::Known { epoch, clipped, .. } = rec.rows else {
            panic!("{cols}x{rows}: {:?}", rec.rows);
        };
        assert!(epoch > e0 && !clipped);
        assert_eq!(epoch, p.t.primary_grid().geometry_epoch());
        assert_eq!(
            p.text(rec.rows).replace('|', ""),
            "0123456789abcdefghijxyz",
            "{cols}x{rows}"
        );
    }
    let rows = p.last().rows;
    assert_eq!(p.text(rows), "0123456789abcdefghij|xyz");
}

#[test]
fn the_other_screen_marks_the_record_and_holds_no_mark() {
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!("{A}$ {B}vi\r\n{C}"));
    p.feed("\x1b[?1049h");
    assert!(p.ring.newest().unwrap().alt_screen);
    // Marks written on the other screen are not stored and close nothing.
    p.feed(&format!("{D0}{A}{C}text"));
    assert_eq!(p.ring.len(), 1);
    let rec = p.last();
    assert_eq!(rec.state, CommandState::Running);
    // While the other screen shows, a running record ends at the bottom of
    // the first one.
    assert!(matches!(rec.rows, CommandRows::Known { end, .. } if end == p.row(5) + 1));
    p.feed("\x1b[?1049l");
    p.feed(&format!("{D0}\r\n{A}$ {B}"));
    let rec = p.last();
    assert_eq!(rec.state, CommandState::Finished);
    assert!(rec.alt_screen);
    assert!(matches!(
        rec.rows,
        CommandRows::Known { clipped: false, .. }
    ));
    // The next command did not see another screen.
    p.feed(&format!("ls\r\n{C}a\r\n{D0}"));
    assert!(!p.last().alt_screen);

    // A program that ends while the other screen shows: no end position.
    let mut p = Pane::new(20, 6, 100);
    p.feed(&format!("{C}\x1b[?1049h"));
    p.exit();
    let rec = p.last();
    assert_eq!(rec.state, CommandState::PaneExited);
    assert_eq!(rec.rows, CommandRows::Lost(RowsLost::Untracked));
}

#[test]
fn a_mark_is_found_on_its_row_or_among_the_last_rows_and_not_further() {
    let mut p = Pane::new(20, 4, 4000);
    p.feed(&format!("{A}$ {B}one\r\n{C}out\r\n"));
    let c_row = RowId(p.row(1));
    // Two start marks on one row: the rightmost.
    p.feed(&format!("ab{C}cd{C}\r\n"));
    let two = RowId(p.row(2));
    assert_eq!(
        rows::find_mark(&p.t, two, PromptKind::OutputStart),
        Some((two, 4))
    );
    // A row id that names no row, or a row without that mark: the newest
    // row that has one.
    for stale in [RowId(u64::MAX), RowId(0), RowId(p.row(3))] {
        assert_eq!(
            rows::find_mark(&p.t, stale, PromptKind::OutputStart),
            Some((two, 4)),
            "{stale:?}"
        );
    }
    assert_eq!(
        rows::find_mark(&p.t, c_row, PromptKind::OutputStart),
        Some((c_row, 0))
    );
    assert_eq!(rows::find_mark(&p.t, two, PromptKind::CommandEnd), None);
    // Past the rows that are looked at, a stale id finds nothing and the
    // record that opens has no rows.
    for i in 0..MARK_SCAN_ROWS + 10 {
        p.feed(&format!("{i}\r\n"));
    }
    assert_eq!(
        rows::find_mark(&p.t, RowId(u64::MAX), PromptKind::OutputStart),
        None
    );
    let mut ring = Ring::new();
    let out = rows::output(&mut ring, &mut p.t, RowId(u64::MAX), at(0), 900, None, None);
    assert!(out.release.is_empty());
    assert_eq!(ring.newest().unwrap().start, Anchor::Never);
    assert_eq!(
        rows::rows_of(ring.newest().unwrap(), &p.t),
        CommandRows::Lost(RowsLost::Untracked)
    );
    // The row itself is still found by its id.
    assert_eq!(
        rows::find_mark(&p.t, c_row, PromptKind::OutputStart),
        Some((c_row, 0))
    );
}

#[test]
fn seeding_reads_the_newest_mark_and_makes_no_record() {
    let seeded = |bytes: &str| {
        let mut p = Pane::new(20, 4, 4000);
        p.t.advance(bytes.as_bytes());
        let mut ring = Ring::new();
        let s = rows::seed(&mut ring, &p.t);
        assert!(ring.is_empty());
        assert_eq!(p.t.pins_in_use(), 0);
        (s.map(|s| (s.kind, s.col)), ring.level(), ring.at_prompt())
    };
    assert_eq!(
        seeded("no marks at all\r\n"),
        (None, MarkLevel::None, false)
    );
    assert_eq!(
        seeded(&format!("{A}$ ")),
        (Some((PromptKind::PromptStart, 0)), MarkLevel::Prompt, true)
    );
    assert_eq!(
        seeded(&format!("{A}$ {B}typed")),
        (Some((PromptKind::CommandStart, 2)), MarkLevel::Prompt, true)
    );
    assert_eq!(
        seeded(&format!("{A}$ {B}make\r\n{C}cc\r\n")),
        (Some((PromptKind::OutputStart, 0)), MarkLevel::Full, false)
    );
    assert_eq!(
        seeded(&format!("{A}$ {B}make\r\n{C}cc\r\n{D0}")),
        (Some((PromptKind::CommandEnd, 0)), MarkLevel::Full, false)
    );
    // Only the last rows are read.
    let far = format!(
        "{A}$ {B}x\r\n{}",
        "y\r\n".repeat(MARK_SCAN_ROWS as usize + 5)
    );
    assert_eq!(seeded(&far), (None, MarkLevel::None, false));

    // The end mark of a command that ran before the pane was taken over is
    // ignored, and the next command has a record.
    let mut p = Pane::new(20, 4, 100);
    p.t.advance(format!("{A}$ {B}make\r\n{C}cc\r\n").as_bytes());
    let _ = p.t.drain_events().count();
    rows::seed(&mut p.ring, &p.t);
    p.feed(D0);
    assert!(p.ring.is_empty() && p.told.is_empty());
    p.feed(&format!("{A}$ {B}ls\r\n{C}a\r\n{D0}"));
    assert_eq!(p.ring.len(), 1);
    assert!(matches!(p.told[0], Quiet::Prompt { after: None }));
}

#[test]
fn many_commands_keep_the_ring_and_the_pins_within_their_limits() {
    // A large scrollback: every pin stays alive, the limits do the work.
    let mut p = Pane::new(30, 5, 10_000);
    for i in 0..300 {
        p.feed(&format!(
            "{A}$ {B}echo {i}\r\n{C}{i}\r\n\x1b]133;D;{}\x07",
            i % 3
        ));
    }
    assert_eq!(p.ring.len(), RECORDS_MAX);
    assert_eq!(p.ring.pins(), RECORD_PINS_MAX);
    assert_eq!(p.t.pins_in_use(), RECORD_PINS_MAX);
    let recs = p.recs();
    assert_eq!(recs.len(), RECORDS_MAX);
    assert!(recs.windows(2).all(|w| w[0].id < w[1].id));
    assert_eq!(recs[0].command.as_deref(), Some("echo 172"));
    assert_eq!(p.text(recs[127].rows), "299");
    assert!(
        recs.iter()
            .all(|r| matches!(r.rows, CommandRows::Known { clipped: false, .. }))
    );

    // A small one: pins die as rows leave and are given back.
    let mut p = Pane::new(30, 5, 20);
    for i in 0..300 {
        p.feed(&format!("{A}$ {B}echo {i}\r\n{C}{i}\r\n{D0}"));
    }
    assert_eq!(p.ring.len(), RECORDS_MAX);
    let recs = p.recs();
    assert!(p.ring.pins() < 40, "{}", p.ring.pins());
    assert_eq!(recs[0].rows, CommandRows::Lost(RowsLost::Evicted));
    assert_eq!(p.text(recs[127].rows), "299");

    // A new program: every record goes and every pin comes back.
    let mut release = Vec::new();
    p.ring.clear(&mut release);
    for pin in release {
        p.t.unpin(pin);
    }
    assert_eq!(p.t.pins_in_use(), 0);
}

/// The fuzz body over inputs from a fixed generator: marks in any order,
/// output, resizes, clears and screen changes never take the ring past a
/// limit and never leak a pin (the body asserts both).
#[test]
fn random_marks_output_resizes_and_clears_keep_every_limit() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 24) as u8
    };
    for round in 0..200 {
        let len = 40 + round * 3;
        let mut data: Vec<u8> = (0..len).map(|_| next()).collect();
        // Half of the inputs lean on the marks.
        if round % 2 == 0 {
            for b in data.iter_mut().skip(3).step_by(2) {
                *b %= 13;
            }
        }
        fuzz_command_marks(&data);
    }
}
