//! The echo model, the ledger and its limits, and the prompt-mark rule.
//! Pure: no terminal, every system. No test touches the process-wide
//! switch (another test of this crate turns it off): the switch is given
//! to the ledger's inner calls instead.

use std::time::Duration;

use super::model::{Flavour, LineModel, Out, Piece, Shape};
use super::*;

/// The flags a Linux terminal starts with (`stty sane`): echo with
/// `ECHOE`, `ECHOK`, `ECHOKE`, `ECHOCTL`; canonical; `ICRNL`, `IXON`;
/// `OPOST`, `ONLCR`.
fn linux() -> EchoModes {
    EchoModes {
        echo: true,
        echoe: true,
        echok: true,
        echoke: true,
        echonl: false,
        echoctl: true,
        echoprt: false,
        icanon: true,
        isig: true,
        iexten: true,
        noflsh: false,
        icrnl: true,
        inlcr: false,
        igncr: false,
        ixon: true,
        iutf8: false,
        opost: true,
        onlcr: true,
        verase: Some(0x7f),
        vkill: Some(0x15),
        vwerase: Some(0x17),
        vreprint: Some(0x12),
        vlnext: Some(0x16),
        vintr: Some(0x03),
        vquit: Some(0x1c),
        vsusp: Some(0x1a),
        veof: Some(0x04),
        vstart: Some(0x11),
        vstop: Some(0x13),
    }
}

/// macOS's: the same but `ECHOK` off.
fn macos() -> EchoModes {
    EchoModes {
        echok: false,
        ..linux()
    }
}

/// The pieces `bytes` produce, as text: `T(..)` typed text that must
/// match, `t(..)` text printed again, `f(..)` formatting.
fn shapes(bytes: &[u8], m: EchoModes, f: Flavour) -> String {
    let mut model = LineModel::new(f);
    let mut out = Out::default();
    for &c in bytes {
        model.feed(c, &m, &mut out);
    }
    describe(&out.pieces)
}

fn describe(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|p| {
            let kind = match (p.text, p.optional) {
                (true, false) => 'T',
                (true, true) => 't',
                (false, _) => 'f',
            };
            let body = match &p.shape {
                Shape::Exact(b) => b
                    .iter()
                    .flat_map(|&c| std::ascii::escape_default(c))
                    .map(char::from)
                    .collect::<String>(),
                Shape::Tab => "<tab>".to_owned(),
                Shape::Backspaces => "<bs>".to_owned(),
                Shape::Either(c) => format!("<{c:02x}>"),
            };
            format!("{kind}({body})")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Typed with echo on in both readings.
fn typed(l: &mut EchoLedger, bytes: &[u8], m: EchoModes, anchor: u64, now: Instant) {
    l.written_with(true, bytes, Some(m), Some(m), anchor, now);
}

/// What of `chunk` (at `pos`) is kept, checking the holes are in order,
/// inside the chunk and do not overlap.
fn kept_at(
    l: &mut EchoLedger,
    chunk: &[u8],
    pos: u64,
    phase: Phase,
    marks: &[PromptMark],
    now: Instant,
) -> Vec<u8> {
    let mut holes = Vec::new();
    l.holes_with(true, chunk, pos, phase, marks, now, &mut holes);
    let mut kept = Vec::new();
    let mut at = 0;
    for h in &holes {
        assert!(
            h.start >= at && h.end > h.start && h.end <= chunk.len(),
            "{holes:?}"
        );
        kept.extend_from_slice(&chunk[at..h.start]);
        at = h.end;
    }
    kept.extend_from_slice(&chunk[at..]);
    kept
}

fn kept(l: &mut EchoLedger, chunk: &[u8], pos: u64, now: Instant) -> Vec<u8> {
    kept_at(l, chunk, pos, Phase::Unknown, &[], now)
}

// ---------------------------------------------------------------- shapes

/// Broken, this shows the echo of a line typed into `cat` stored, or
/// `cat`'s own copy left out, on either system (the bytes both drivers
/// wrote for `hello` and Enter).
#[test]
fn a_cooked_line_is_left_out_once_on_both_systems() {
    for (f, m) in [(Flavour::Linux, linux()), (Flavour::Bsd, macos())] {
        assert_eq!(shapes(b"hello\n", m, f), r"T(hello) f(\r\n)");
        let mut l = EchoLedger::with_flavour(f);
        let t = Instant::now();
        typed(&mut l, b"hello\n", m, 0, t);
        assert_eq!(kept(&mut l, b"hello\r\nhello\r\n", 0, t), b"hello\r\n");
        assert_eq!(l.counts().matched, 1);
        assert_eq!(l.pending(), 0);
    }
}

/// Broken, this shows a `b` or a rub left in a recording after a typed
/// erase (the bytes both drivers wrote for `ab`, erase, `c`, Enter).
#[test]
fn an_erase_leaves_no_trace() {
    for (f, m) in [(Flavour::Linux, linux()), (Flavour::Bsd, macos())] {
        assert_eq!(
            shapes(b"ab\x7fc\n", m, f),
            r"T(ab) f(\x08 \x08) T(c) f(\r\n)"
        );
        let mut l = EchoLedger::with_flavour(f);
        let t = Instant::now();
        typed(&mut l, b"ab\x7fc\n", m, 0, t);
        assert_eq!(kept(&mut l, b"ab\x08 \x08c\r\nac\r\n", 0, t), b"ac\r\n");
    }
}

/// Broken, this shows `^C` kept, or the line before it still counted
/// as typed (a signal character flushes what was not read yet).
#[test]
fn ctrl_c_with_and_without_echoctl() {
    let m = linux();
    assert_eq!(shapes(b"\x03", m, Flavour::Linux), "f(^C)");
    let raw = EchoModes {
        echoctl: false,
        ..m
    };
    assert_eq!(shapes(b"\x03", raw, Flavour::Linux), r"f(\x03)");
    // What came before may or may not have been echoed; the line is gone,
    // so a kill after it erases nothing.
    assert_eq!(shapes(b"ab\x03\x15", m, Flavour::Linux), "t(ab) f(^C)");
    // Without the flush the line stays.
    let keep = EchoModes { noflsh: true, ..m };
    assert_eq!(
        shapes(b"ab\x03\x15", keep, Flavour::Linux),
        r"T(ab) f(^C) f(\x08 \x08) f(\x08 \x08)"
    );
    let mut l = EchoLedger::with_flavour(Flavour::Linux);
    let t = Instant::now();
    typed(&mut l, b"\x03", m, 0, t);
    assert_eq!(kept(&mut l, b"^C", 0, t), b"");
}

/// Broken, this shows the erase character kept where `ECHOE` is off.
#[test]
fn erase_without_echoe_echoes_the_erase_character() {
    let m = EchoModes {
        echoe: false,
        ..linux()
    };
    assert_eq!(shapes(b"ab\x7f", m, Flavour::Linux), "T(ab) f(^?)");
}

/// Broken, this shows erased characters printed again by `ECHOPRT` kept
/// in a recording.
#[test]
fn echoprt_prints_erased_characters_again() {
    let m = EchoModes {
        echoprt: true,
        ..linux()
    };
    assert_eq!(
        shapes(b"ab\x7f\x7fc", m, Flavour::Linux),
        r"T(ab) f(\\) t(ba) f(/) T(c)"
    );
    let mut l = EchoLedger::with_flavour(Flavour::Linux);
    let t = Instant::now();
    typed(&mut l, b"ab\x7f\x7fc", m, 0, t);
    assert_eq!(kept(&mut l, b"ab\\ba/c", 0, t), b"");
}

/// Broken, this shows a kill with `ECHOKE` not rubbing out each typed
/// character on either system.
#[test]
fn kill_with_echoke_rubs_out_the_line() {
    let rubs = r"T(abc) f(\x08 \x08) f(\x08 \x08) f(\x08 \x08)";
    assert_eq!(shapes(b"abc\x15", linux(), Flavour::Linux), rubs);
    assert_eq!(shapes(b"abc\x15", macos(), Flavour::Bsd), rubs);
}

/// Broken, this shows a kill with `ECHOK` only not echoed as the kill
/// character and a newline.
#[test]
fn kill_with_echok_only_echoes_the_kill_character_and_a_newline() {
    let m = EchoModes {
        echoke: false,
        ..linux()
    };
    assert_eq!(
        shapes(b"abc\x15", m, Flavour::Linux),
        r"T(abc) f(^U) f(\r\n)"
    );
    assert_eq!(shapes(b"abc\x15", m, Flavour::Bsd), r"T(abc) f(^U) f(\r\n)");
}

/// Broken, this shows the one place the two drivers differ for kill
/// shaped the same: with `ECHOKE` but not `ECHOK`, Linux echoes the kill
/// character, BSD rubs out the line.
#[test]
fn kill_with_echoke_but_not_echok_differs_between_the_drivers() {
    assert_eq!(shapes(b"abc\x15", macos(), Flavour::Linux), "T(abc) f(^U)");
    assert_eq!(
        shapes(b"abc\x15", macos(), Flavour::Bsd),
        r"T(abc) f(\x08 \x08) f(\x08 \x08) f(\x08 \x08)"
    );
}

/// Broken, this shows the line printed again by `^R` kept.
#[test]
fn reprint_prints_the_line_again() {
    let m = linux();
    assert_eq!(
        shapes(b"ab\x12", m, Flavour::Linux),
        r"T(ab) f(^R) f(\r\n) t(ab)"
    );
    let mut l = EchoLedger::with_flavour(Flavour::Linux);
    let t = Instant::now();
    typed(&mut l, b"ab\x12", m, 0, t);
    assert_eq!(kept(&mut l, b"ab^R\r\nab", 0, t), b"");
}

/// Broken, this shows a word erase acting on the wrong part of the line
/// (the reprint after it shows what the model holds).
#[test]
fn word_erase_follows_each_drivers_rule() {
    let rub = r"f(\x08 \x08)";
    for (f, m) in [(Flavour::Linux, linux()), (Flavour::Bsd, macos())] {
        assert_eq!(
            shapes(b"foo bar\x17\x12", m, f),
            format!(r"T(foo bar) {rub} {rub} {rub} f(^R) f(\r\n) t(foo )")
        );
    }
    // Linux stops at punctuation, BSD only at a blank.
    let mut out = Out::default();
    let mut lm = LineModel::new(Flavour::Linux);
    for &c in b"a.b-c\x17" {
        lm.feed(c, &linux(), &mut out);
    }
    assert_eq!(lm.line(), b"a.b-");
    let mut lm = LineModel::new(Flavour::Bsd);
    for &c in b"x a.b-c\x17" {
        lm.feed(c, &macos(), &mut out);
    }
    assert_eq!(lm.line(), b"x ");
}

/// Broken, this shows a tab's echo kept, whether the terminal wrote it as
/// a tab or as spaces.
#[test]
fn a_tab_is_a_tab_or_spaces() {
    let m = linux();
    assert_eq!(shapes(b"a\tb", m, Flavour::Linux), "T(a) f(<tab>) T(b)");
    for out in [&b"a   b"[..], b"a\tb", b"a        b"] {
        let mut l = EchoLedger::with_flavour(Flavour::Linux);
        let t = Instant::now();
        typed(&mut l, b"a\tb", m, 0, t);
        assert_eq!(kept(&mut l, out, 0, t), b"", "{out:?}");
    }
}

/// Broken, this shows a carriage return not mapped as `ICRNL`, `IGNCR`
/// and `INLCR` say.
#[test]
fn carriage_return_is_mapped_as_the_flags_say() {
    let m = linux();
    assert_eq!(shapes(b"pw\r", m, Flavour::Linux), r"T(pw) f(\r\n)");
    let no_icrnl = EchoModes { icrnl: false, ..m };
    assert_eq!(shapes(b"pw\r", no_icrnl, Flavour::Linux), "T(pw) f(^M)");
    let igncr = EchoModes { igncr: true, ..m };
    assert_eq!(shapes(b"pw\r", igncr, Flavour::Linux), "T(pw)");
    let inlcr = EchoModes { inlcr: true, ..m };
    assert_eq!(shapes(b"pw\n", inlcr, Flavour::Linux), "T(pw) f(^M)");
}

/// Broken, this shows the start and stop characters of `IXON` expected
/// as echo (the driver takes them and echoes nothing).
#[test]
fn start_and_stop_are_not_echoed() {
    let m = linux();
    assert_eq!(shapes(b"a\x13b\x11c", m, Flavour::Linux), "T(abc)");
    let no_ixon = EchoModes { ixon: false, ..m };
    assert_eq!(
        shapes(b"a\x13b\x11c", no_ixon, Flavour::Linux),
        "T(a) f(^S) T(b) f(^Q) T(c)"
    );
}

/// Broken, this shows an erase with `IUTF8` leaving part of a character
/// in the line, or without it erasing more than one byte.
#[test]
fn utf8_erase_removes_a_whole_character() {
    let utf8 = EchoModes {
        iutf8: true,
        ..linux()
    };
    assert_eq!(
        shapes("é\x7f".as_bytes(), utf8, Flavour::Linux),
        r"T(\xc3\xa9) f(\x08 \x08)"
    );
    let mut out = Out::default();
    let mut lm = LineModel::new(Flavour::Linux);
    for &c in "aé\x7f".as_bytes() {
        lm.feed(c, &utf8, &mut out);
    }
    assert_eq!(lm.line(), b"a");
    let mut lm = LineModel::new(Flavour::Linux);
    for &c in "aé\x7f".as_bytes() {
        lm.feed(c, &linux(), &mut out);
    }
    assert_eq!(lm.line(), b"a\xc3");
}

/// Broken, this shows a character holding a byte Linux counts as a
/// control character (`€` holds `0x82`) kept in one of the two forms a
/// driver may write it in.
#[test]
fn a_byte_linux_counts_as_control_matches_either_form() {
    let m = EchoModes {
        iutf8: true,
        ..linux()
    };
    assert_eq!(
        shapes("€".as_bytes(), m, Flavour::Linux),
        r"T(\xe2) T(<82>) T(\xac)"
    );
    for out in [&b"\xe2\x82\xac"[..], b"\xe2^\xc2\xac"] {
        let mut l = EchoLedger::with_flavour(Flavour::Linux);
        let t = Instant::now();
        typed(&mut l, "€".as_bytes(), m, 0, t);
        assert_eq!(kept(&mut l, out, 0, t), b"", "{out:?}");
    }
}

/// Broken, this shows end of file expected as echo on Linux (it echoes
/// nothing) or BSD's `^D` and backspaces kept.
#[test]
fn end_of_file() {
    assert_eq!(shapes(b"ab\x04", linux(), Flavour::Linux), "T(ab)");
    assert_eq!(
        shapes(b"ab\x04", macos(), Flavour::Bsd),
        "T(ab) f(^D) f(<bs>)"
    );
    let mut l = EchoLedger::with_flavour(Flavour::Bsd);
    let t = Instant::now();
    typed(&mut l, b"\x04", macos(), 0, t);
    assert_eq!(kept(&mut l, b"^D\x08\x08", 0, t), b"");
}

/// Broken, this shows literal next's `^` and backspace kept, or the
/// character after it taken as special.
#[test]
fn literal_next() {
    let mut out = Out::default();
    let mut lm = LineModel::new(Flavour::Linux);
    for &c in b"\x16\x03" {
        lm.feed(c, &linux(), &mut out);
    }
    assert_eq!(describe(&out.pieces), r"f(^\x08) f(^C)");
    assert!(!out.flushed);
    assert_eq!(lm.line(), b"\x03");
    // Not special outside canonical mode on Linux.
    let raw = EchoModes {
        icanon: false,
        ..linux()
    };
    assert_eq!(shapes(b"\x16", raw, Flavour::Linux), "f(^V)");
    assert_eq!(shapes(b"\x16", raw, Flavour::Bsd), r"f(^\x08)");
}

/// Broken, this shows keys a program reads with echo on in raw mode kept
/// (each is echoed as it arrives; erase is not special there).
#[test]
fn raw_mode_with_echo_on() {
    let m = EchoModes {
        icanon: false,
        ..linux()
    };
    assert_eq!(shapes(b"ab\x7f", m, Flavour::Linux), "T(ab) f(^?)");
    let mut l = EchoLedger::with_flavour(Flavour::Linux);
    let t = Instant::now();
    typed(&mut l, b"ab\x7f", m, 0, t);
    assert_eq!(kept(&mut l, b"ab^?", 0, t), b"");
}

// ---------------------------------------------------------------- the ledger

/// Broken, this shows output the program wrote before the keystroke
/// taken for its echo.
#[test]
fn output_before_the_position_is_never_dropped() {
    let mut l = EchoLedger::new();
    let t = Instant::now();
    typed(&mut l, b"secret\n", linux(), 8, t);
    let mut holes = Vec::new();
    l.holes_with(
        true,
        b"secret\r\nsecret\r\n",
        0,
        Phase::Unknown,
        &[],
        t,
        &mut holes,
    );
    assert_eq!(holes, vec![8..16]);
    // In a later chunk the position counts from the chunk's own.
    let mut l = EchoLedger::new();
    typed(&mut l, b"pw\n", linux(), 104, t);
    assert_eq!(kept(&mut l, b"pw\r\nxxpw\r\n", 100, t), b"pw\r\nxx");
}

/// Broken, this shows the keys typed one write each (as a person types)
/// not all left out.
#[test]
fn keys_written_one_at_a_time() {
    let mut l = EchoLedger::new();
    let t = Instant::now();
    for (i, k) in b"Zq7mW".iter().enumerate() {
        typed(&mut l, &[*k], linux(), i as u64, t);
    }
    typed(&mut l, b"\r", linux(), 5, t);
    assert_eq!(l.pending(), 6);
    assert_eq!(kept(&mut l, b"Zq7mW\r\nLEN=5\r\n", 0, t), b"LEN=5\r\n");
    // Five keys and Enter.
    assert_eq!(l.counts().matched, 6);
    assert_eq!(l.pending(), 0);
}

/// Broken, this shows echo that starts after more than 16 KiB of other
/// output still left out (or echo within it kept).
#[test]
fn echo_must_start_within_16_kib() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"pw\n", linux(), 0, t);
    let mut far = vec![b'x'; 16 * 1024 + 1];
    far.extend_from_slice(b"pw\r\n");
    assert_eq!(kept(&mut l, &far, 0, t), far);
    assert_eq!(l.counts().abandoned, 1);
    assert_eq!(l.pending(), 0);
    let mut l = EchoLedger::new();
    typed(&mut l, b"pw\n", linux(), 0, t);
    let mut near = vec![b'x'; 1000];
    near.extend_from_slice(b"pw\r\n");
    assert_eq!(kept(&mut l, &near, 0, t), vec![b'x'; 1000]);
}

/// Broken, this shows echo that starts more than a second after the keys
/// still left out.
#[test]
fn echo_must_start_within_one_second() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"pw\n", linux(), 0, t);
    let late = t + Duration::from_millis(1500);
    assert_eq!(kept(&mut l, b"pw\r\n", 0, late), b"pw\r\n");
    assert_eq!(l.counts().abandoned, 1);
}

/// Broken, this shows the rest of an echo left out after more than 4 KiB
/// or a second of other output, or other output between its pieces not
/// allowed.
#[test]
fn later_bytes_must_follow_within_4_kib_and_one_second() {
    let t = Instant::now();
    // Within: other output between two pieces is kept, the echo is not.
    let mut l = EchoLedger::new();
    typed(&mut l, b"ab\n", linux(), 0, t);
    assert_eq!(kept(&mut l, b"a", 0, t), b"");
    let mut mid = vec![b'z'; 100];
    mid.extend_from_slice(b"b\r\n");
    assert_eq!(kept(&mut l, &mid, 1, t), vec![b'z'; 100]);
    assert_eq!(l.counts().matched, 1);
    // Beyond 4 KiB.
    let mut l = EchoLedger::new();
    typed(&mut l, b"ab\n", linux(), 0, t);
    assert_eq!(kept(&mut l, b"a", 0, t), b"");
    let mut far = vec![b'z'; 4097];
    far.extend_from_slice(b"b\r\n");
    assert_eq!(kept(&mut l, &far, 1, t), far);
    assert_eq!(l.counts().abandoned, 1);
    // Beyond a second.
    let mut l = EchoLedger::new();
    typed(&mut l, b"ab\n", linux(), 0, t);
    assert_eq!(kept(&mut l, b"a", 0, t), b"");
    let late = t + Duration::from_millis(1200);
    assert_eq!(kept(&mut l, b"b\r\n", 1, late), b"b\r\n");
    assert_eq!(l.counts().abandoned, 1);
}

/// Broken, this shows program output that merely begins like the typed
/// text taken for its echo within a chunk, or a match broken across
/// chunks not starting over when the typed text appears again.
#[test]
fn a_false_start_is_kept_and_a_broken_match_starts_over() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"hello\n", linux(), 0, t);
    assert_eq!(kept(&mut l, b"help hello\r\n", 0, t), b"help ");
    assert_eq!(l.counts().restarted, 0);
    assert_eq!(l.counts().matched, 1);
    // Across chunks the first three bytes looked like the start; the
    // real echo starts it over (the three stay left out).
    let mut l = EchoLedger::new();
    typed(&mut l, b"hello\n", linux(), 0, t);
    assert_eq!(kept(&mut l, b"hel", 0, t), b"");
    assert_eq!(kept(&mut l, b"p hello\r\n", 3, t), b"p ");
    assert_eq!(l.counts().restarted, 1);
    assert_eq!(l.counts().matched, 1);
}

/// Broken, this shows formatting that never came holding up the typed
/// text after it.
#[test]
fn missing_formatting_is_skipped() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"a\tb\n", linux(), 0, t);
    // No tab and no newline came back.
    assert_eq!(kept(&mut l, b"abX", 0, t), b"X");
    assert_eq!(l.counts().matched, 1);
}

/// Broken, this shows more than 64 KiB of expected echo held, or the
/// first 64 KiB of a long paste kept.
#[test]
fn at_most_64_kib_of_echo_is_expected() {
    let t = Instant::now();
    let m = EchoModes {
        icanon: false,
        ..linux()
    };
    let paste = vec![b'a'; 70 * 1024];
    let mut l = EchoLedger::new();
    typed(&mut l, &paste, m, 0, t);
    typed(&mut l, b"b", m, 0, t);
    assert_eq!(l.counts().over_budget, 6 * 1024 + 1);
    assert_eq!(kept(&mut l, &paste, 0, t), vec![b'a'; 6 * 1024]);
    assert_eq!(l.counts().matched, 1);
}

/// Broken, this shows an expectation whose echo cannot come (echo went off
/// in the instant of the write) holding up the keys after it, or a sure
/// one skipped.
#[test]
fn an_expectation_that_may_never_come_is_retired_by_a_later_one() {
    let t = Instant::now();
    let off = EchoModes {
        echo: false,
        ..linux()
    };
    let mut l = EchoLedger::new();
    l.written_with(true, b"x", Some(linux()), Some(off), 0, t);
    typed(&mut l, b"y", linux(), 0, t);
    assert_eq!(kept(&mut l, b"y", 0, t), b"");
    assert_eq!(l.counts().abandoned, 1);
    assert_eq!(l.counts().matched, 1);
    let mut l = EchoLedger::new();
    typed(&mut l, b"x", linux(), 0, t);
    typed(&mut l, b"y", linux(), 0, t);
    assert_eq!(kept(&mut l, b"y", 0, t), b"y");
    assert_eq!(l.pending(), 2);
}

/// Broken, this shows the echo of keys a `^C` threw away holding up the
/// `^C` itself.
#[test]
fn a_signal_character_frees_what_came_before() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"abc", linux(), 0, t);
    typed(&mut l, b"\x03", linux(), 0, t);
    assert_eq!(kept(&mut l, b"^C", 0, t), b"");
    assert_eq!(l.counts().abandoned, 0);
    assert_eq!(l.pending(), 0);
}

/// Broken, this shows the ledger expecting echo from flags it never read.
#[test]
fn flags_never_read_expect_nothing() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    l.written_with(true, b"pw", None, None, 0, t);
    assert_eq!(l.pending(), 0);
    // Once read, the last flags stand in for a failed reading.
    l.written_with(true, b"a", Some(linux()), None, 0, t);
    l.written_with(true, b"b", None, None, 0, t);
    assert_eq!(l.pending(), 2);
    assert_eq!(kept(&mut l, b"ab", 0, t), b"");
}

/// Broken, this shows the ledger asking for flag readings without a
/// recording or capture, or with the switch off, or the switch off still
/// leaving bytes out. The switch is given, never set: the process-wide
/// one belongs to every test of this crate.
#[test]
fn the_switch_and_the_taps_decide() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    assert!(l.wanted_with(true, true));
    assert!(!l.wanted_with(true, false));
    assert!(!l.wanted_with(false, true));
    l.written_with(false, b"pw\n", Some(linux()), Some(linux()), 0, t);
    assert_eq!(l.pending(), 0);
    typed(&mut l, b"pw\n", linux(), 0, t);
    assert_eq!(l.pending(), 1);
    // Turned off while echo was expected: nothing is left out.
    let mut holes = Vec::new();
    l.holes_with(false, b"pw\r\n", 0, Phase::Unknown, &[], t, &mut holes);
    assert!(holes.is_empty());
    assert_eq!(l.pending(), 0);
}

/// Broken, this shows a write told before it reached the terminal (only
/// the reading before it known) expecting nothing, or bytes told twice
/// (echo was off before the write and on after it) expected twice or
/// typed twice into the line, or two equal keys typed in a row taken for
/// one telling.
#[test]
fn a_write_told_ahead_and_told_again() {
    let t = Instant::now();
    let off = EchoModes {
        echo: false,
        ..linux()
    };
    // Told ahead with echo on: expected, and sure.
    let mut l = EchoLedger::new();
    l.written_with(true, b"pw\n", Some(linux()), None, 0, t);
    assert_eq!(l.pending(), 1);
    assert_eq!(kept(&mut l, b"pw\r\n", 0, t), b"");
    // Echo off before, on after: told again with both readings.
    let mut l = EchoLedger::new();
    l.written_with(true, b"ab", Some(off), None, 0, t);
    assert_eq!(l.pending(), 0);
    l.written_with(true, b"ab", Some(off), Some(linux()), 0, t);
    assert_eq!(l.pending(), 1);
    // The line holds "ab" once: a kill rubs out two characters.
    l.written_with(true, b"\x15", Some(linux()), None, 0, t);
    assert_eq!(
        kept(&mut l, b"ab\x08 \x08\x08 \x08\x08 \x08", 0, t),
        b"\x08 \x08"
    );
    // The same key twice at the same position, echo on: two keys.
    let mut l = EchoLedger::new();
    l.written_with(true, b"a", Some(linux()), None, 0, t);
    l.written_with(true, b"a", Some(linux()), None, 0, t);
    assert_eq!(l.pending(), 2);
    assert_eq!(kept(&mut l, b"aa", 0, t), b"");
}

/// Broken, this shows the counters the real-terminal tests print not
/// following what the ledger did.
#[test]
fn the_counters_follow_the_counts() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"a", linux(), 0, t);
    typed(&mut l, b"b", linux(), 0, t);
    assert_eq!(kept(&mut l, b"a", 0, t), b"");
    let late = t + Duration::from_secs(2);
    assert_eq!(kept(&mut l, b"b", 1, late), b"b");
    assert_eq!(l.counters(), (1, 1));
}

/// Broken, this shows what was typed in the ledger's debug text (which
/// can reach a log).
#[test]
fn debug_text_never_holds_what_was_typed() {
    let mut l = EchoLedger::new();
    typed(&mut l, b"hunter2", linux(), 0, Instant::now());
    let d = format!("{l:?}");
    assert!(!d.contains("hunter2"), "{d}");
    assert!(d.contains("pending: 1"), "{d}");
}

/// Broken, this shows the reader's count not adding up.
#[test]
fn the_reader_count_adds_up() {
    let mut l = EchoLedger::new();
    l.read(10);
    l.read(5);
    assert_eq!(l.read_so_far(), 15);
}

// ---------------------------------------------------------------- a long paste

/// What a program prints for every line of a paste in these replays: it
/// shares no byte with the paste but the line end.
const ANSWER: &[u8] = b"ANSWERED\r\n";

/// The first bytes of a paste's echo come whole in these replays: an
/// expectation starts only on 16 bytes (or a chunk's end), so that output
/// which merely begins like the typed text is kept.
const WHOLE_START: usize = 16;

/// `n` lines of `width` bytes and a newline: a number, then lower-case
/// letters in no pattern.
fn lines(n: usize, width: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::new();
    for i in 0..n {
        out.extend_from_slice(format!("ln-{i:04}-").as_bytes());
        for _ in 8..width {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            out.push(b'a' + ((x >> 16) % 26) as u8);
        }
        out.push(b'\n');
    }
    out
}

/// The echo of plain lines with the usual flags: newline as `\r\n`.
fn echo_of(paste: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &c in paste {
        if c == b'\n' {
            out.push(b'\r');
        }
        out.push(c);
    }
    out
}

/// `paste` told as the writer tells it, `piece` bytes per write, every
/// write at `anchor`.
fn tell_pieces(l: &mut EchoLedger, paste: &[u8], piece: usize, anchor: u64, t: Instant) {
    for p in paste.chunks(piece) {
        typed(l, p, linux(), anchor, t);
    }
}

/// What is kept of `chunks`, read one after another from position 0.
fn feed(l: &mut EchoLedger, chunks: &[&[u8]], t: Instant) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    for c in chunks {
        out.extend_from_slice(&kept(l, c, pos, t));
        pos += c.len() as u64;
    }
    out
}

/// `bytes` one byte per chunk.
fn bytewise(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.chunks(1).collect()
}

/// `bytes` without carriage returns and newlines.
fn strip(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'\r' | b'\n'))
        .collect()
}

/// The same text and as many newlines. Where the echo of a newline and a
/// program's newline stand side by side the bytes are the same, and
/// either may be the one left out.
fn same(got: &[u8], want: &[u8]) -> bool {
    strip(got) == strip(want) && count_newlines(got) == count_newlines(want)
}

fn count_newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

/// The upper-case bytes of `bytes` (the program's answers).
fn upper(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .copied()
        .filter(u8::is_ascii_uppercase)
        .collect()
}

/// Bytes of the paste (lower case, digits, `-`) in `bytes`.
fn paste_bytes(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .filter(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || **b == b'-')
        .count()
}

/// Broken, this shows a paste's echo kept once the terminal echoes it in
/// pieces of any size with a program's output between them and inside a
/// line, the chunks cut anywhere (the shape a run on Linux showed: the
/// matcher lost its place at an answer inside a line and kept whole lines
/// after it), or a program's answer cut. Every write is told before any
/// of its echo comes (Linux: the writer is far ahead of the echo).
#[test]
fn the_echo_of_a_paste_cut_anywhere_around_program_output_is_left_out() {
    let t = Instant::now();
    let paste = lines(2, 24, 7);
    let e = echo_of(&paste);
    let want = ANSWER.repeat(3);
    for j in WHOLE_START..=e.len() {
        for k in 1..=8 {
            // A piece of `k` bytes between two answers, then two answers.
            let k = k.min(e.len() - j);
            let stream = [&e[..j], ANSWER, &e[j..j + k], ANSWER, ANSWER, &e[j + k..]].concat();
            for s in 0..=stream.len() {
                let mut l = EchoLedger::new();
                tell_pieces(&mut l, &paste, 20, 0, t);
                let got = feed(&mut l, &[&stream[..s], &stream[s..]], t);
                assert!(same(&got, &want), "j {j} k {k} s {s}: {got:?}");
            }
            let mut l = EchoLedger::new();
            tell_pieces(&mut l, &paste, 20, 0, t);
            let got = feed(&mut l, &bytewise(&stream), t);
            assert!(same(&got, &want), "j {j} k {k} byte by byte: {got:?}");
        }
    }
}

/// Broken, this shows the echo of a write told only after the echo of
/// the write before it was written (macOS: the writer's write returns
/// once the terminal took the bytes, and the reader may already have
/// read past that echo) kept when its start is cut off by a program's
/// output, or a program's answer cut.
#[test]
fn writes_told_after_the_echo_before_them_are_followed() {
    let t = Instant::now();
    let paste = lines(2, 24, 8);
    let e = echo_of(&paste);
    let piece = 20;
    let want = ANSWER.repeat(2);
    for j in WHOLE_START..=e.len() {
        for k in 1..=8 {
            let k = k.min(e.len() - j);
            let stream = [&e[..j], ANSWER, &e[j..j + k], ANSWER, &e[j + k..]].concat();
            // Where the echo of each write begins in the stream.
            let starts: Vec<usize> = (0..paste.len())
                .step_by(piece)
                .map(|n| {
                    let at = echo_of(&paste[..n]).len();
                    let answers = usize::from(at >= j) + usize::from(at >= j + k);
                    at + answers * ANSWER.len()
                })
                .collect();
            let mut cuts: Vec<Vec<&[u8]>> = (0..=stream.len())
                .map(|s| vec![&stream[..s], &stream[s..]])
                .collect();
            cuts.push(bytewise(&stream));
            for chunks in &cuts {
                let mut l = EchoLedger::new();
                let mut got = Vec::new();
                let mut pos = 0;
                let mut next = 0;
                for c in chunks {
                    // Told before the chunk that holds its echo is read,
                    // anchored at what was read by then.
                    while next < starts.len() && starts[next] < pos + c.len() {
                        let from = next * piece;
                        let to = (from + piece).min(paste.len());
                        typed(&mut l, &paste[from..to], linux(), pos as u64, t);
                        next += 1;
                    }
                    got.extend_from_slice(&kept(&mut l, c, pos as u64, t));
                    pos += c.len();
                }
                let cut: Vec<usize> = chunks.iter().map(|c| c.len()).collect();
                assert!(same(&got, &want), "j {j} k {k} chunks {cut:?}: {got:?}");
            }
        }
    }
}

/// Broken, this shows echo after a place where the system lost part of
/// it (macOS, when output is not read as fast as it comes) kept for good,
/// or more than three of its bytes kept where it resumes, or the
/// program's answer cut. Read in one chunk, nothing of it is kept; cut
/// anywhere or read a byte at a time, at most three bytes.
#[test]
fn echo_after_a_place_where_some_was_lost_is_found_again() {
    let t = Instant::now();
    let paste = lines(4, 40, 9);
    let e = echo_of(&paste);
    for j in WHOLE_START..e.len() {
        for lost in [1, 2, 5, 17, 60, 100] {
            if e.len() < j + lost + WHOLE_START {
                continue;
            }
            let stream = [&e[..j], ANSWER, &e[j + lost..]].concat();
            let cut = j + ANSWER.len();
            let mut ways: Vec<Vec<&[u8]>> = vec![vec![&stream[..cut], &stream[cut..]]];
            for s in cut..=stream.len() {
                ways.push(vec![&stream[..s], &stream[s..]]);
            }
            let mut by_byte = vec![&stream[..cut]];
            by_byte.extend(bytewise(&stream[cut..]));
            ways.push(by_byte);
            for (w, chunks) in ways.iter().enumerate() {
                let mut l = EchoLedger::new();
                tell_pieces(&mut l, &paste, 64, 0, t);
                let got = feed(&mut l, chunks, t);
                assert_eq!(
                    upper(&got),
                    b"ANSWERED",
                    "j {j} lost {lost} way {w}: {got:?}"
                );
                let most = if w == 0 { 0 } else { 3 };
                assert!(
                    paste_bytes(&got) <= most,
                    "j {j} lost {lost} way {w}: {got:?}"
                );
                // The echo of a lost newline and the answer's newline are
                // the same bytes: one of them may stand for the other.
                assert!(
                    count_newlines(&got).abs_diff(1) <= 1,
                    "j {j} lost {lost} way {w}: {got:?}"
                );
            }
        }
    }
}

/// Broken, this shows the echo of a paste kept for whole lines when its
/// lines begin alike: the echo of a line's first eight bytes stood between
/// two answers of the program, and the same eight bytes of a later line
/// were the last thing told so far (the writer had not told its next piece
/// yet), so they were taken as that later line's and everything up to it
/// was kept (a run showed seven lines of a paste recorded this way, once
/// in tens of thousands of pastes).
#[test]
fn a_line_start_a_later_line_shares_stays_where_the_echo_was_due() {
    let t = Instant::now();
    let mut x: u32 = 0x1234_5678;
    let mut paste = Vec::new();
    for i in 0..8 {
        paste.extend_from_slice(format!("paste-{i:04}-").as_bytes());
        for _ in 0..18 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            paste.push(b'a' + ((x >> 16) % 26) as u8);
        }
        paste.push(b'\n');
    }
    let line = 30;
    let e = echo_of(&paste);
    let at = |n: usize| echo_of(&paste[..n]).len();
    // Told so far: up to and with the first eight bytes of the sixth line.
    let told = 5 * line + 8;
    // In one write, and in several (the shared bytes then end another
    // expectation than the one the echo is in).
    for piece in [told, 64] {
        let mut l = EchoLedger::new();
        tell_pieces(&mut l, &paste[..told], piece, 0, t);
        // The first line's echo, an answer, the second line's first eight
        // bytes, an answer.
        let first = [&e[..at(line)], ANSWER, &e[at(line)..at(line + 8)], ANSWER].concat();
        let mut got = kept(&mut l, &first, 0, t);
        let pos = first.len() as u64;
        // The rest is told only now, and its echo comes.
        tell_pieces(&mut l, &paste[told..], 64, pos, t);
        got.extend_from_slice(&kept(&mut l, &e[at(line + 8)..], pos, t));
        assert_eq!(paste_bytes(&got), 0, "piece {piece}: {got:?}");
        assert_eq!(upper(&got), b"ANSWEREDANSWERED", "piece {piece}");
        assert_eq!(l.counts().abandoned, 0, "piece {piece}");
        assert_eq!(l.pending(), 0, "piece {piece}");
    }
}

/// Broken, this shows one byte of a program's output that equals the next
/// typed byte shift the match, so that the echo after it is kept (in the
/// middle of a match, without other output before it).
#[test]
fn a_byte_of_output_equal_to_the_next_typed_byte_does_not_shift_the_match() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"abcdefghijklmnopqrstuvwxyz\n", linux(), 0, t);
    let stream = [
        &b"abcdefghijklmnopq"[..],
        &b"rZZ\r\n"[..],
        &b"rstuvwxyz\r\n"[..],
    ]
    .concat();
    // The program's `r` is taken for the echo's, and the echo's `r` too.
    assert_eq!(kept(&mut l, &stream, 0, t), b"ZZ\r\n");
    assert_eq!(l.counts().matched, 1);
    assert_eq!(l.pending(), 0);
}

/// Broken, this shows an expectation whose echo the system lost holding
/// up the echo of the writes after it (it is sure, so only later echo can
/// end it before its limits run out).
#[test]
fn an_expectation_whose_echo_was_lost_is_passed_over() {
    let t = Instant::now();
    let paste = lines(2, 40, 10);
    let mut l = EchoLedger::new();
    tell_pieces(&mut l, &paste, 41, 0, t);
    let second = echo_of(&paste[41..]);
    let stream = [&b"xyz"[..], &second].concat();
    assert_eq!(kept(&mut l, &stream, 0, t), b"xyz");
    assert_eq!(l.counters(), (1, 1));
    assert_eq!(l.pending(), 0);
}

/// Broken, this shows echo that repeats itself (lines of `=` between the
/// lines of a paste) not found again after a place where some of it was
/// lost, now that a jump compares at most so many bytes: whole lines of
/// it kept, or a program's answer cut. A place not found would keep at
/// least the rest of a line, sixteen bytes or more.
#[test]
fn echo_that_repeats_itself_is_found_again_after_a_loss() {
    let t = Instant::now();
    let mut paste = Vec::new();
    for line in lines(6, 38, 11).split_inclusive(|&b| b == b'\n') {
        paste.extend_from_slice(&[b'='; 60]);
        paste.push(b'\n');
        paste.extend_from_slice(line);
    }
    let e = echo_of(&paste);
    for j in WHOLE_START..e.len() {
        for lost in [1, 5, 17, 60, 100] {
            if e.len() < j + lost + WHOLE_START {
                continue;
            }
            let stream = [&e[..j], ANSWER, &e[j + lost..]].concat();
            let cut = j + ANSWER.len();
            let ways: [Vec<&[u8]>; 2] = [vec![&stream[..cut], &stream[cut..]], vec![&stream[..]]];
            for (w, chunks) in ways.iter().enumerate() {
                let mut l = EchoLedger::new();
                tell_pieces(&mut l, &paste, 64, 0, t);
                let got = feed(&mut l, chunks, t);
                assert_eq!(
                    upper(&got),
                    b"ANSWERED",
                    "j {j} lost {lost} way {w}: {got:?}"
                );
                let kept = paste_bytes(&got) + got.iter().filter(|&&b| b == b'=').count();
                assert!(kept < 16, "j {j} lost {lost} way {w}: {got:?}");
            }
        }
    }
}

/// Broken, this shows the writer on macOS, which waits for the echo of
/// each piece of a paste before it writes the next, told that the echo
/// was read before it was (the next piece could then overfill the output
/// waiting to be read) or never told (every piece would wait its whole
/// bound): the number a telling returns, and when its echo counts as
/// read.
#[test]
fn a_telling_is_numbered_and_its_echo_is_known_once_read() {
    let t = Instant::now();
    let off = EchoModes {
        echo: false,
        ..linux()
    };
    // Nothing expected, nothing numbered: echo off in both readings, or
    // flags never read.
    let mut l = EchoLedger::new();
    assert_eq!(
        l.written_with(true, b"pw", Some(off), Some(off), 0, t),
        None
    );
    assert_eq!(
        EchoLedger::new().written_with(true, b"x", None, None, 0, t),
        None
    );
    // Two pieces of a paste.
    let first = l.written_with(true, b"abcdef", Some(linux()), None, 0, t);
    let second = l.written_with(true, b"ghij\n", Some(linux()), None, 0, t);
    let (Some(first), Some(second)) = (first, second) else {
        panic!("both pieces expect echo: {first:?} {second:?}");
    };
    assert_ne!(first, second);
    assert!(!l.echoed(first) && !l.echoed(second));
    // Half of the first piece's echo (taken on trust at the chunk's end).
    assert_eq!(kept(&mut l, b"abc", 0, t), b"");
    assert!(!l.echoed(first));
    assert_eq!(kept(&mut l, b"def", 3, t), b"");
    assert!(l.echoed(first));
    assert!(!l.echoed(second));
    // Its text found and its line end not yet: read.
    assert_eq!(kept(&mut l, b"ghij", 6, t), b"");
    assert!(l.echoed(second));
    // One whose limits run out leaves, and nothing waits for it.
    let third = l.written_with(true, b"klm", Some(linux()), None, 10, t);
    let Some(third) = third else {
        panic!("the third piece expects echo");
    };
    assert!(!l.echoed(third));
    let late = t + Duration::from_secs(2);
    assert_eq!(kept(&mut l, b"zz", 10, late), b"zz");
    assert!(l.echoed(third));
    // Told again with the reading after the write: the new number is the
    // one whose echo is waited for.
    let mut l = EchoLedger::new();
    assert_eq!(l.written_with(true, b"ab", Some(off), None, 0, t), None);
    let again = l.written_with(true, b"ab", Some(off), Some(linux()), 0, t);
    let Some(again) = again else {
        panic!("echo on after the write: expected");
    };
    assert!(!l.echoed(again));
    assert_eq!(kept(&mut l, b"ab", 0, t), b"");
    assert!(l.echoed(again));
}

/// Broken, this shows the start of an echo cut by the chunk's end and
/// then by a program's output (its first bytes are taken on trust) given
/// up, so that the rest of the echo is kept.
#[test]
fn a_start_cut_by_the_chunk_end_survives_output_after_it() {
    let t = Instant::now();
    let mut l = EchoLedger::new();
    typed(&mut l, b"hfwyptaskqsxeumvp\n", linux(), 0, t);
    let chunks: [&[u8]; 3] = [b"hf", ANSWER, b"wyptaskqsxeumvp\r\n"];
    let got = feed(&mut l, &chunks, t);
    assert_eq!(got, b"ANSWERED\r\n");
    assert_eq!(l.counters(), (1, 0));
}

// ---------------------------------------------------------------- prompt marks

/// Broken, this shows a command line typed into a shell without a line
/// editor left out (or looked for again later), or echo after a command
/// ended, in its output or without marks kept.
#[test]
fn the_prompt_mark_rule() {
    let t = Instant::now();
    let m = linux();
    // Between B and C: kept, and not looked for again.
    let mut l = EchoLedger::new();
    typed(&mut l, b"ls\n", m, 0, t);
    assert_eq!(
        kept_at(&mut l, b"ls\r\n", 0, Phase::CommandLine, &[], t),
        b"ls\r\n"
    );
    assert_eq!(l.pending(), 0);
    assert_eq!(l.counts().matched, 1);
    // A chunk that also holds C, D or A: left out.
    for mark in [
        PromptMark::OutputStart,
        PromptMark::CommandEnd,
        PromptMark::PromptStart,
    ] {
        let mut l = EchoLedger::new();
        typed(&mut l, b"ls\n", m, 0, t);
        assert_eq!(
            kept_at(&mut l, b"ls\r\n", 0, Phase::CommandLine, &[mark], t),
            b"",
            "{mark:?}"
        );
    }
    // After D, in output, without marks: left out.
    for phase in [Phase::Ended, Phase::Output, Phase::Unknown, Phase::Prompt] {
        let mut l = EchoLedger::new();
        typed(&mut l, b"pw\n", m, 0, t);
        assert_eq!(
            kept_at(&mut l, b"pw\r\n", 0, phase, &[], t),
            b"",
            "{phase:?}"
        );
    }
    assert!(keeps_echo(Phase::CommandLine, &[PromptMark::CommandStart]));
    assert!(!keeps_echo(Phase::Prompt, &[PromptMark::CommandStart]));
}

/// Broken, this shows the phase after a chunk's marks wrong.
#[test]
fn the_phase_follows_the_last_mark() {
    use PromptMark::{CommandEnd, CommandStart, OutputStart, PromptStart};
    assert_eq!(Phase::Unknown.after(&[]), Phase::Unknown);
    assert_eq!(Phase::Ended.after(&[PromptStart]), Phase::Prompt);
    assert_eq!(Phase::Prompt.after(&[CommandStart]), Phase::CommandLine);
    assert_eq!(
        Phase::CommandLine.after(&[OutputStart, CommandEnd]),
        Phase::Ended
    );
    assert_eq!(
        Phase::Unknown.after(&[PromptStart, CommandStart, OutputStart]),
        Phase::Output
    );
}
