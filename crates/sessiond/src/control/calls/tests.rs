//! The parts of the waiting calls that look only at a terminal: the table,
//! read cursors through changes of size, evictions, respawns and resets,
//! text searches, the checks before a run types and the bytes it types,
//! the output of a command and whether its end was confirmed.

use crabitty_core::jobs::{JobsToken, PaneJobs};
use crabitty_session_proto::control::{RUN_OUTPUT_MAX, WAITS_MAX};
use crabitty_vt_core::grid::PromptKind;
use crabitty_vt_core::{Config, Limits, Size};

use super::*;

fn term(cols: u16, rows: u16, scrollback: u32) -> Terminal {
    Terminal::new(Config {
        size: Size::new(cols, rows),
        limits: Limits {
            scrollback_rows: scrollback,
            ..Limits::default()
        },
        ..Config::default()
    })
}

fn feed(t: &mut Terminal, bytes: &str) {
    t.advance(bytes.as_bytes());
    let _ = t.drain_events().count();
}

/// A change of size as the daemon makes one (`PaneHandle::resize_tracked`).
fn resize(t: &mut Terminal, track: &mut Track, cols: u16, rows: u16) {
    let old_epoch = t.primary_grid().geometry_epoch();
    let old_row = ends(t).1;
    let pin = t.pin(RowId(old_row), 0).unwrap();
    t.resize(Size::new(cols, rows));
    let (row, _) = t.pin_position(pin).unwrap();
    t.unpin(pin);
    track.resized(Resize {
        old_epoch,
        old_row,
        new_epoch: t.primary_grid().geometry_epoch(),
        new_row: row.0,
    });
}

const I: Instance = Instance(7);

fn ask(cursor: Option<ReadCursor>) -> ReadAsk {
    ReadAsk {
        cursor,
        start: ReadStart::Oldest,
        max_rows: 0,
        max_bytes: 0,
    }
}

fn texts(o: &ReadOut) -> Vec<&str> {
    o.rows.iter().map(|r| r.text.as_str()).collect()
}

/// Reads everything there is from `c`, as a caller would, and returns the
/// texts and the last cursor.
fn read_all(t: &Terminal, track: &Track, c: Option<ReadCursor>) -> (Vec<String>, ReadOut) {
    let mut c = c;
    let mut all = Vec::new();
    loop {
        let o = read(t, I, track, &ask(c), None);
        all.extend(o.rows.iter().map(|r| r.text.clone()));
        if o.rows.is_empty() {
            return (all, o);
        }
        c = Some(o.cursor);
    }
}

// --- The table ---

#[test]
fn the_table_takes_sixteen_calls_of_which_eight_wait() {
    let mut t: Table<()> = Table::default();
    for call in 0..WAITS_MAX as u32 {
        t.insert(call, true, ()).unwrap();
    }
    // A ninth wait is one too many; a call that does not wait still fits.
    assert_eq!(t.insert(100, true, ()), Err(Admit::Full));
    for call in 8..16 {
        t.insert(call, false, ()).unwrap();
    }
    // The seventeenth call.
    assert_eq!(t.insert(16, false, ()), Err(Admit::Full));
    assert_eq!((t.len(), t.waits()), (CALLS_MAX, WAITS_MAX));
    // A number that is still waiting is refused, whatever the room.
    t.remove(15).unwrap();
    assert_eq!(t.insert(3, false, ()), Err(Admit::Taken));
    assert_eq!(Admit::Taken.refusal().0, Refusal::Invalid);
    assert_eq!(Admit::Full.refusal().0, Refusal::Limit);
    // Taking a wait out frees a place for a wait.
    t.remove(0).unwrap();
    t.insert(200, true, ()).unwrap();
    // A call that is not there is nothing to take.
    assert!(t.remove(9999).is_none());
    assert_eq!(t.drain().len(), 15);
    assert_eq!((t.len(), t.waits()), (0, 0));
}

// --- Read cursors ---

#[test]
fn a_reader_gets_each_finished_row_once_and_the_unfinished_row_as_tail() {
    let mut t = term(20, 5, 100);
    let track = Track::default();
    feed(&mut t, "one\r\ntwo\r\nthr");
    let (got, last) = read_all(&t, &track, None);
    assert_eq!(got, ["one", "two"]);
    assert_eq!(last.tail.as_deref(), Some("thr"));
    feed(&mut t, "ee\r\nfour\r\n");
    let (got, last) = read_all(&t, &track, Some(last.cursor));
    assert_eq!(got, ["three", "four"]);
    assert_eq!(last.tail, None);
    assert_eq!(last.gap, None);
    // `Now` starts at the end; `Screen` at the top of the screen.
    let now = read(
        &t,
        I,
        &track,
        &ReadAsk {
            start: ReadStart::Now,
            ..ask(None)
        },
        None,
    );
    assert!(now.rows.is_empty());
    assert_eq!(now.cursor, last.cursor);
}

#[test]
fn a_caught_up_reader_goes_on_through_one_four_and_five_changes_of_size() {
    for changes in [1usize, 4, 5] {
        let mut t = term(20, 5, 1000);
        let mut track = Track::default();
        feed(&mut t, "a0\r\na1\r\n");
        let (_, last) = read_all(&t, &track, None);
        let mut c = last.cursor;
        let mut seen = Vec::new();
        for i in 0..changes {
            // Each change comes after the reader caught up.
            resize(&mut t, &mut track, 20 + i as u16, 5 + (i % 2) as u16);
            feed(&mut t, &format!("b{i}\r\n"));
            let (got, last) = read_all(&t, &track, Some(c));
            seen.extend(got);
            assert_eq!(last.gap, None, "{changes}: change {i}");
            c = last.cursor;
        }
        let want: Vec<String> = (0..changes).map(|i| format!("b{i}")).collect();
        assert_eq!(seen, want, "{changes}");
    }
}

#[test]
fn a_reader_left_behind_more_than_four_changes_of_size_gets_a_gap() {
    let mut t = term(20, 5, 1000);
    let mut track = Track::default();
    feed(&mut t, "a0\r\n");
    let (_, last) = read_all(&t, &track, None);
    for i in 0..5u16 {
        resize(&mut t, &mut track, 21 + i, 5);
    }
    let o = read(&t, I, &track, &ask(Some(last.cursor)), None);
    assert_eq!(o.gap, Some(Gap::Resized));
    // A reader that had not read to the end before a change of size does
    // not go on either: its rows got new ids.
    let mut t = term(20, 3, 1000);
    let mut track = Track::default();
    feed(&mut t, "x0\r\nx1\r\nx2\r\nx3\r\n");
    let early = ReadCursor {
        instance: I,
        epoch: t.primary_grid().geometry_epoch(),
        row: t.primary_grid().oldest_row_id().0,
    };
    resize(&mut t, &mut track, 10, 3);
    let o = read(&t, I, &track, &ask(Some(early)), None);
    assert_eq!(o.gap, Some(Gap::Resized));
    // It starts at the top of the screen.
    assert_eq!(o.cursor.row - o.rows.len() as u64, ends(&t).0);
}

#[test]
fn a_reader_behind_the_scrollback_is_told_how_many_rows_it_missed() {
    let mut t = term(20, 3, 100);
    let track = Track::default();
    let (_, first) = read_all(&t, &track, None);
    for i in 0..300 {
        feed(&mut t, &format!("{i}\r\n"));
    }
    let o = read(&t, I, &track, &ask(Some(first.cursor)), None);
    let oldest = t.primary_grid().oldest_row_id().0;
    assert_eq!(
        o.gap,
        Some(Gap::Evicted {
            skipped: oldest - first.cursor.row
        })
    );
    assert_eq!(o.rows.len(), 100 + 2);
}

#[test]
fn a_cursor_of_an_earlier_program_or_from_before_a_reset_says_so() {
    let mut t = term(20, 3, 100);
    let mut track = Track::default();
    feed(&mut t, "a\r\nb\r\n");
    let (_, last) = read_all(&t, &track, None);
    let other = ReadCursor {
        instance: Instance(8),
        ..last.cursor
    };
    assert_eq!(
        read(&t, I, &track, &ask(Some(other)), None).gap,
        Some(Gap::Respawned)
    );
    feed(&mut t, "\x1bc");
    let g = t.primary_grid();
    track.reset(g.geometry_epoch(), g.oldest_row_id().0);
    feed(&mut t, "after\r\n");
    let o = read(&t, I, &track, &ask(Some(last.cursor)), None);
    assert_eq!(o.gap, Some(Gap::Reset));
    assert_eq!(texts(&o), ["after"]);
    // A reset empties the table of changes of size.
    assert_eq!(track.resizes().count(), 0);
}

#[test]
fn a_reader_without_history_starts_at_its_floor() {
    let mut t = term(20, 3, 100);
    let track = Track::default();
    feed(&mut t, "old0\r\nold1\r\nold2\r\nold3\r\n");
    let floor = Floor::now(&t, I);
    feed(&mut t, "new\r\n");
    let o = read(&t, I, &track, &ask(None), Some(floor.row()));
    assert!(!texts(&o).contains(&"old0"));
    assert!(texts(&o).contains(&"new"));
    // A cursor from before the floor (a forged one) counts the rows as
    // gone.
    let forged = ReadCursor {
        instance: I,
        epoch: t.primary_grid().geometry_epoch(),
        row: t.primary_grid().oldest_row_id().0,
    };
    let o = read(&t, I, &track, &ask(Some(forged)), Some(floor.row()));
    assert!(matches!(o.gap, Some(Gap::Evicted { .. })));
    assert!(!texts(&o).contains(&"old0"));
    // A floor that cannot be carried moves up, never down.
    let mut track = Track::default();
    let mut t2 = term(20, 3, 100);
    feed(&mut t2, "a\r\nb\r\nc\r\nd\r\n");
    let f = Floor::now(&t2, I);
    for i in 0..5u16 {
        resize(&mut t2, &mut track, 21 + i, 3);
    }
    let carried = f.carried(&t2, I, &track);
    assert_eq!(carried.row(), ends(&t2).0);
}

#[test]
fn reads_keep_to_their_limits_and_always_get_on() {
    let mut t = term(40, 3, 5000);
    let track = Track::default();
    for i in 0..3000 {
        feed(&mut t, &format!("row {i}\r\n"));
    }
    let o = read(&t, I, &track, &ask(None), None);
    assert_eq!(o.rows.len(), CAPTURE_ROWS_MAX);
    let o = read(
        &t,
        I,
        &track,
        &ReadAsk {
            max_rows: 10,
            ..ask(None)
        },
        None,
    );
    assert_eq!(o.rows.len(), 10);
    // A row longer than the caller's byte limit comes cut, so the next
    // read gets on.
    let o = read(
        &t,
        I,
        &track,
        &ReadAsk {
            max_bytes: 3,
            ..ask(None)
        },
        None,
    );
    assert_eq!(texts(&o), ["row"]);
    assert_eq!(o.cursor.row, t.primary_grid().oldest_row_id().0 + 1);
    // A cursor far ahead (none the daemon gave) goes on at the end.
    let ahead = ReadCursor {
        row: u64::MAX,
        ..o.cursor
    };
    let o = read(&t, I, &track, &ask(Some(ahead)), None);
    assert!(o.rows.is_empty());
    assert_eq!(o.cursor.row, ends(&t).1);
}

#[test]
fn nothing_is_finished_while_the_alternate_screen_is_shown() {
    let mut t = term(20, 4, 100);
    let track = Track::default();
    feed(&mut t, "before\r\n");
    let (_, last) = read_all(&t, &track, None);
    feed(&mut t, "\x1b[?1049hfull screen\r\nmore\r\n");
    let o = read(&t, I, &track, &ask(Some(last.cursor)), None);
    assert!(o.alt_screen && o.rows.is_empty() && o.tail.is_none());
    assert_eq!(o.cursor, last.cursor);
    assert!(!read_has_news(&t, I, &track, &ask(Some(last.cursor)), None));
    feed(&mut t, "\x1b[?1049lafter\r\n");
    let (got, _) = read_all(&t, &track, Some(last.cursor));
    assert_eq!(got, ["after"]);
}

// --- Text searches ---

#[test]
fn a_search_finds_new_text_across_wrapped_rows_and_not_what_was_there() {
    let mut t = term(10, 4, 100);
    let track = Track::default();
    feed(&mut t, "$ wait for done");
    let mut s = SeekNew::new(&t, I, "done".into());
    // What the row held before the call is not new.
    assert_eq!(s.look(&t, I, &track), Seek::No);
    feed(&mut t, "\r\nnothing\r\n");
    assert_eq!(s.look(&t, I, &track), Seek::No);
    // `do` ends one row and `ne` starts the next: one wrapped line.
    feed(&mut t, "12345678do");
    feed(&mut t, "ne\r\n");
    let Seek::Found(row) = s.look(&t, I, &track) else {
        panic!("not found");
    };
    let g = t.primary_grid();
    assert!(g.row_by_id(RowId(row)).unwrap().text().contains("do"));
    // The screen as it is.
    assert!(seek_screen(&t, "nothing").is_some());
    assert!(seek_screen(&t, "absent").is_none());
}

#[test]
fn a_search_looks_at_a_bounded_number_of_rows_at_a_time() {
    let mut t = term(20, 3, 10_000);
    let track = Track::default();
    let mut s = SeekNew::new(&t, I, "needle".into());
    for i in 0..(SEEK_ROWS + 50) {
        feed(&mut t, &format!("hay {i}\r\n"));
    }
    feed(&mut t, "needle\r\n");
    assert_eq!(s.look(&t, I, &track), Seek::Behind);
    assert!(matches!(s.look(&t, I, &track), Seek::Found(_)));
}

// --- Runs ---

#[test]
fn a_command_is_one_line_of_at_most_4096_bytes() {
    assert!(check_command("make test").is_ok());
    assert!(check_command("a\tb").is_ok());
    assert_eq!(check_command("").unwrap_err().0, Refusal::Invalid);
    assert_eq!(check_command("  \t ").unwrap_err().0, Refusal::Invalid);
    assert!(check_command("  ls  ").is_ok());
    assert_eq!(check_command("a\nb").unwrap_err().0, Refusal::Invalid);
    assert_eq!(check_command("a\rb").unwrap_err().0, Refusal::Invalid);
    assert_eq!(check_command("a\x1bb").unwrap_err().0, Refusal::Invalid);
    assert_eq!(check_command("a\u{85}b").unwrap_err().0, Refusal::Invalid);
    assert!(check_command(&"x".repeat(4096)).is_ok());
    assert_eq!(
        check_command(&"x".repeat(4097)).unwrap_err().0,
        Refusal::TooLarge
    );
    assert_eq!(output_limit(0), 0);
    assert_eq!(output_limit(u32::MAX), 64 << 10);
    assert_eq!(output_limit(u32::MAX - 1), RUN_OUTPUT_MAX);
    assert_eq!(output_limit(10), 10);
}

#[test]
fn a_run_types_a_paste_or_the_line_and_one_carriage_return() {
    let mut t = term(40, 5, 100);
    assert_eq!(run_bytes(&t, "ls -l").unwrap(), b"ls -l\r");
    assert_eq!(run_bytes(&t, "a\tb").unwrap_err().0, Refusal::Invalid);
    feed(&mut t, "\x1b[?2004h");
    let b = run_bytes(&t, "a\tb").unwrap();
    assert_eq!(b, b"\x1b[200~a\tb\x1b[201~\r");
    // A command that holds the end of a paste cannot end it early.
    let b = run_bytes(&t, "x\x1b[201~y").unwrap();
    assert_eq!(b.windows(6).filter(|w| w == b"\x1b[201~").count(), 1);
    assert_eq!(b.iter().filter(|&&c| c == b'\r').count(), 1);
}

fn at_prompt() -> PromptFacts {
    PromptFacts {
        exited: false,
        alt_screen: false,
        level: MarkLevel::Full,
        integrated: false,
        at_prompt: true,
        input_at: Some((10, 2)),
        cursor: (10, 2),
        secret: true,
        fresh: true,
        busy: false,
    }
}

/// One change to the facts of a prompt.
type Change = fn(&mut PromptFacts);

#[test]
fn each_condition_of_a_prompt_refuses_with_its_own_name() {
    assert!(may_type(&at_prompt()).is_ok());
    let cases: [(Change, Refusal); 8] = [
        (|f| f.exited = true, Refusal::PaneExited),
        (|f| f.alt_screen = true, Refusal::AltScreen),
        (|f| f.level = MarkLevel::Prompt, Refusal::NoIntegration),
        (|f| f.at_prompt = false, Refusal::NotAtPrompt),
        (|f| f.input_at = None, Refusal::NotAtPrompt),
        (|f| f.cursor = (10, 5), Refusal::LineNotEmpty),
        (|f| f.fresh = false, Refusal::NotAtPrompt),
        (|f| f.busy = true, Refusal::Busy),
    ];
    for (change, want) in cases {
        let mut f = at_prompt();
        change(&mut f);
        assert_eq!(may_type(&f).unwrap_err().0, want);
    }
    // The bundled integration of a shell that sends start marks stands for
    // marks not seen yet; a pane with no secret needs no fresh report.
    let f = PromptFacts {
        level: MarkLevel::None,
        integrated: true,
        secret: false,
        fresh: false,
        ..at_prompt()
    };
    assert!(may_type(&f).is_ok());
    // The order: an ended program is said first.
    let f = PromptFacts {
        exited: true,
        alt_screen: true,
        busy: true,
        ..at_prompt()
    };
    assert_eq!(may_type(&f).unwrap_err().0, Refusal::PaneExited);
}

/// The jobs state and the verdict, fed the marks and reports of a run.
fn confirm(steps: &str) -> Option<bool> {
    let token = JobsToken::generate().unwrap();
    let report = format!("jobs;{};", token.as_str());
    let mut jobs = PaneJobs::with_token(Some(token));
    let mut c = Confirm::default();
    let mut started = false;
    for step in steps.chars() {
        match step {
            'R' => {
                let _ = jobs.report(report.as_bytes());
            }
            'C' => {
                jobs.mark(PromptKind::OutputStart, None);
                if started {
                    c.start();
                }
                started = true;
            }
            'D' => {
                jobs.mark(PromptKind::CommandEnd, None);
                c.end();
            }
            'A' => jobs.mark(PromptKind::PromptStart, None),
            'B' => {
                jobs.mark(PromptKind::CommandStart, Some((0, 0)));
                c.input(jobs.token.is_some(), jobs.fresh);
            }
            _ => unreachable!(),
        }
    }
    c.decided()
}

#[test]
fn an_end_is_confirmed_only_for_the_exact_sequence() {
    assert_eq!(confirm("CDRAB"), Some(true));
    // A second end mark: one was printed by the output.
    assert_eq!(confirm("CDDRAB"), Some(false));
    // No report after the end.
    assert_eq!(confirm("CDAB"), Some(false));
    // A report before the start does not count.
    assert_eq!(confirm("RCDAB"), Some(false));
    // Another start in between.
    assert_eq!(confirm("CCDRAB"), Some(false));
    // No prompt yet: no verdict.
    assert_eq!(confirm("CDR"), None);
    // Without a secret nothing is confirmed.
    let mut c = Confirm::default();
    c.end();
    c.input(false, true);
    assert_eq!(c.decided(), Some(false));
}

#[test]
fn the_output_runs_from_the_start_mark_to_the_end_mark_and_keeps_its_end() {
    let mut t = term(10, 6, 100);
    feed(&mut t, "$ cmd\r\n");
    let start = (ends(&t).1, 0);
    feed(&mut t, "line one\r\n0123456789abc\r\nlast  \r\n");
    let end = (ends(&t).1, 0);
    let (s, cut) = output(&t, start, end, 1000);
    assert_eq!(s, "line one\n0123456789abc\nlast");
    assert!(!cut);
    let (s, cut) = output(&t, start, end, 8);
    assert_eq!(s, "abc\nlast");
    assert!(cut);
    assert_eq!(output(&t, start, end, 0), (String::new(), false));
    // The end column cuts the last row: the next prompt is not output.
    feed(&mut t, "tail$ ");
    let end = (ends(&t).1, 4);
    let (s, _) = output(&t, start, end, 1000);
    assert!(s.ends_with("last\ntail"), "{s:?}");
}

#[test]
fn nothing_is_typed_without_the_right_to_write() {
    assert_eq!(write_gate(Rights(Rights::WRITE)), Some(false));
    assert_eq!(write_gate(Rights(Rights::WRITE_ASK)), Some(true));
    assert_eq!(write_gate(Rights(Rights::READS)), None);
    assert_eq!(write_gate(Rights::ALL), Some(false));
}

#[test]
fn the_fuzz_body_takes_any_bytes() {
    fuzz_control_calls(&[]);
    fuzz_control_calls(&[3, 3, 3]);
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..200 {
        let data: Vec<u8> = (0..256)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 24) as u8
            })
            .collect();
        fuzz_control_calls(&data);
    }
}
