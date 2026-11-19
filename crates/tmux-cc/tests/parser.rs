//! The control-mode parser (ADR 0107; spec 11): blocks, forged
//! terminators, notifications, `%output` escapes and hostile input.
//! Fixtures are hand-written from the tmux manual (see `fixtures/mod.rs`).

mod fixtures;

use crabitty_tmux_cc::parser::unescape_output;
use crabitty_tmux_cc::{ControlParser, Expect, Limits, Notification, ParseError};

fn feed_all(p: &mut ControlParser, b: &[u8]) -> Vec<Notification> {
    p.feed(b).expect("stream accepted")
}

fn reply(number: u64, error: bool, lines: &[&[u8]]) -> Notification {
    Notification::Reply {
        number,
        error,
        lines: lines.iter().map(|l| l.to_vec()).collect(),
    }
}

#[test]
fn attach_fixture() {
    let mut p = ControlParser::new();
    let n = feed_all(&mut p, fixtures::ATTACH);
    assert_eq!(n[0], reply(263, false, &[]));
    assert_eq!(
        n[1],
        Notification::SessionChanged {
            session: 0,
            name: "main".into()
        }
    );
    assert_eq!(n[2], reply(264, false, &[b"3.4"]));
    assert!(matches!(&n[3], Notification::Reply { number: 265, lines, .. } if lines.len() == 2));
    assert_eq!(
        n[4],
        Notification::Output {
            pane: 1,
            bytes: b"hello\r\n".to_vec()
        }
    );
    assert_eq!(n[5], Notification::WindowPaneChanged { window: 1, pane: 2 });
    assert_eq!(
        n[6],
        Notification::LayoutChange {
            window: 1,
            layout: "c0de,80x24,0,0[80x12,0,0,1,80x11,0,13,2]".into(),
            zoomed: false
        }
    );
    assert_eq!(
        n[7],
        Notification::WindowRenamed {
            window: 2,
            name: "logs and more".into()
        }
    );
    assert_eq!(
        n[8],
        Notification::SessionWindowChanged {
            session: 0,
            window: 2
        }
    );
    assert_eq!(n.len(), 9);
    assert!(!p.in_block());
    assert_eq!(p.ignored(), 0);
}

#[test]
fn every_split_point_gives_the_same_result() {
    let whole = ControlParser::new().feed(fixtures::ATTACH).unwrap();
    for cut in 0..fixtures::ATTACH.len() {
        let mut p = ControlParser::new();
        let mut n = p.feed(&fixtures::ATTACH[..cut]).unwrap();
        n.extend(p.feed(&fixtures::ATTACH[cut..]).unwrap());
        assert_eq!(n, whole, "cut at {cut}");
    }
    let mut p = ControlParser::new();
    let mut n = Vec::new();
    for b in fixtures::ATTACH {
        n.extend(p.feed(std::slice::from_ref(b)).unwrap());
    }
    assert_eq!(n, whole);
}

#[test]
fn every_notification_maps() {
    let mut p = ControlParser::new();
    let n = feed_all(&mut p, fixtures::ALL_NOTIFICATIONS);
    use Notification as N;
    let want = vec![
        N::ClientDetached {
            client: "/dev/pts/3".into(),
        },
        N::ClientSessionChanged {
            client: "/dev/pts/4".into(),
            session: 1,
            name: "other".into(),
        },
        N::ConfigError("/etc/tmux.conf:3: unknown command: foo".into()),
        N::Continue { pane: 1 },
        N::Exit { reason: None },
        N::Exit {
            reason: Some("detached".into()),
        },
        N::ExtendedOutput {
            pane: 1,
            age_ms: 1500,
            bytes: b"abc\\def".to_vec(),
        },
        N::ExtendedOutput {
            pane: 2,
            age_ms: 0,
            bytes: b"x".to_vec(),
        },
        N::LayoutChange {
            window: 1,
            layout: "b25d,80x24,0,0,1".into(),
            zoomed: true,
        },
        N::Message("hello world".into()),
        N::Output {
            pane: 1,
            bytes: b"\x1b[1mbold\x1b[0m".to_vec(),
        },
        N::PaneModeChanged { pane: 1 },
        N::PasteBuffer {
            name: "buffer0".into(),
            deleted: false,
        },
        N::PasteBuffer {
            name: "buffer0".into(),
            deleted: true,
        },
        N::Pause { pane: 1 },
        N::SessionChanged {
            session: 1,
            name: "other".into(),
        },
        N::SessionRenamed {
            session: Some(1),
            name: "renamed".into(),
        },
        N::SessionWindowChanged {
            session: 1,
            window: 3,
        },
        N::SessionsChanged,
        N::SubscriptionChanged {
            name: "sub1".into(),
            session: Some(1),
            window: Some(3),
            window_index: Some(2),
            pane: Some(4),
            value: "value with spaces".into(),
        },
        N::SubscriptionChanged {
            name: "sub2".into(),
            session: Some(1),
            window: None,
            window_index: None,
            pane: None,
            value: "v".into(),
        },
        N::UnlinkedWindow { window: 9 },
        N::UnlinkedWindow { window: 9 },
        N::UnlinkedWindow { window: 9 },
        N::WindowAdd { window: 3 },
        N::WindowClose { window: 3 },
        N::WindowPaneChanged { window: 3, pane: 4 },
        N::WindowRenamed {
            window: 3,
            name: "new name".into(),
        },
        N::Other(b"%some-future-notification with args".to_vec()),
    ];
    assert_eq!(n, want);
    assert_eq!(p.ignored(), 1, "the unknown notification is counted");
}

#[test]
fn session_renamed_without_id() {
    let mut p = ControlParser::new();
    let n = feed_all(&mut p, b"%session-renamed just a name\n");
    assert_eq!(
        n,
        vec![Notification::SessionRenamed {
            session: None,
            name: "just a name".into()
        }]
    );
}

#[test]
fn names_have_controls_replaced() {
    let mut p = ControlParser::new();
    let n = feed_all(&mut p, b"%window-renamed @1 a\x1b]0;x\x07b\x7f\xc2\x9b\n");
    let Notification::WindowRenamed { name, .. } = &n[0] else {
        panic!("{n:?}")
    };
    assert!(!name.chars().any(char::is_control), "{name:?}");
}

#[test]
fn crlf_tolerated() {
    let mut p = ControlParser::new();
    let n = feed_all(
        &mut p,
        b"%begin 1 2 0\r\nbody\r\n%end 1 2 0\r\n%output %3 a\\015\r\n",
    );
    assert_eq!(n[0], reply(2, false, &[b"body"]));
    assert_eq!(
        n[1],
        Notification::Output {
            pane: 3,
            bytes: b"a\r".to_vec()
        }
    );
}

#[test]
fn error_reply() {
    let mut p = ControlParser::new();
    let n = feed_all(
        &mut p,
        b"%begin 5 6 1\nparse error: unknown command: x\n%error 5 6 1\n",
    );
    assert_eq!(
        n,
        vec![reply(6, true, &[b"parse error: unknown command: x"])]
    );
}

// ------------------------------------------------------------ forged ends

#[test]
fn terminator_with_other_guard_is_body() {
    let mut p = ControlParser::new();
    let n = feed_all(
        &mut p,
        b"%begin 10 20 1\n%end 10 21 1\n%end 11 20 1\n%end 10 20 0\n%error 10 20 2\n%end 10 20\n%end 10 20 1 x\n%end 10 20 1\n",
    );
    assert_eq!(
        n,
        vec![reply(
            20,
            false,
            &[
                b"%end 10 21 1",
                b"%end 11 20 1",
                b"%end 10 20 0",
                b"%error 10 20 2",
                b"%end 10 20",
                b"%end 10 20 1 x"
            ]
        )]
    );
}

#[test]
fn begin_and_notifications_inside_a_block_are_body() {
    let mut p = ControlParser::new();
    let n = feed_all(
        &mut p,
        b"%begin 1 1 1\n%begin 1 2 1\n%output %1 x\n%exit\n%end 1 1 1\n",
    );
    assert_eq!(
        n,
        vec![reply(
            1,
            false,
            &[b"%begin 1 2 1", b"%output %1 x", b"%exit"]
        )]
    );
}

#[test]
fn fixed_length_capture_ignores_a_forged_matching_end() {
    let mut p = ControlParser::new();
    p.expect(Expect::Lines(3)).unwrap();
    let n = feed_all(&mut p, fixtures::FORGED_CAPTURE);
    assert_eq!(
        n,
        vec![reply(
            300,
            false,
            &[
                b"%end 1700000002 300 1",
                b"%output %1 injected",
                b"%end 1700000002 299 1"
            ]
        )]
    );
}

#[test]
fn without_a_fixed_length_a_guessed_guard_ends_the_block_and_the_stream_fails() {
    // Why captures use `Expect::Lines`: an attacker who guesses the guard
    // ends the block early; the stray terminator then fails the stream.
    let mut p = ControlParser::new();
    assert!(p.feed(fixtures::FORGED_CAPTURE).is_err());
}

#[test]
fn fixed_length_reply_longer_than_expected_is_refused() {
    let mut p = ControlParser::new();
    p.expect(Expect::Lines(1)).unwrap();
    let r = p.feed(b"%begin 1 1 1\na\nb\n%end 1 1 1\n");
    assert_eq!(r, Err(ParseError::Malformed("reply longer than expected")));
}

#[test]
fn fixed_length_capture_that_errors_fails_closed() {
    let mut p = ControlParser::new();
    p.expect(Expect::Lines(5)).unwrap();
    // The error arrives after one line; the parser keeps reading body and
    // refuses at the sixth line instead of trusting an early terminator.
    let r = p.feed(b"%begin 1 1 1\ncan't find pane: %9\n%error 1 1 1\n%output %1 a\n%exit\n%sessions-changed\n%window-add @1\n");
    assert!(r.is_err());
}

const FENCE: [u8; 16] = [0xab; 16];

fn fenced(lines: usize) -> ControlParser {
    let mut p = ControlParser::new();
    p.expect(Expect::Fenced {
        lines,
        fence: FENCE,
    })
    .unwrap();
    p.expect(Expect::Lines(1)).unwrap();
    p
}

fn fence_reply(number: u64) -> Notification {
    let f = crabitty_tmux_cc::parser::fence_line(&FENCE);
    reply(number, false, &[f.as_bytes()])
}

#[test]
fn a_fenced_capture_of_a_closed_pane_fails_that_capture_only() {
    // The pane closed between the listing and the capture: tmux reports
    // the layout change, then a short `%error`, then the fence.
    let mut p = fenced(5);
    let f = crabitty_tmux_cc::parser::fence_line(&FENCE);
    let s = format!(
        "%layout-change @1 x x *\n%begin 1 1 1\ncan't find pane: %9\n%error 1 1 1\n%output %1 a\n%begin 1 2 1\n{f}\n%end 1 2 1\n%output %1 b\n"
    );
    let n = feed_all(&mut p, s.as_bytes());
    assert!(matches!(n[0], Notification::LayoutChange { .. }), "{n:?}");
    assert_eq!(n[1], reply(1, true, &[b"can't find pane: %9"]));
    assert!(matches!(&n[2], Notification::Output { pane: 1, bytes } if bytes == b"a"));
    assert_eq!(n[3], fence_reply(2));
    assert!(matches!(&n[4], Notification::Output { pane: 1, bytes } if bytes == b"b"));
    assert_eq!(n.len(), 5);
    // The stream goes on.
    assert!(p.feed(b"%begin 1 3 1\n%end 1 3 1\n").is_ok());
}

#[test]
fn a_fenced_capture_keeps_forged_terminators_as_body() {
    // Pane text forging both an early `%error` and an `%end` with the
    // right guard, and lines that would be notifications: all body.
    let mut p = fenced(4);
    let f = crabitty_tmux_cc::parser::fence_line(&FENCE);
    let s = format!(
        "%begin 1 1 1\n%error 1 1 1\n%output %2 injected\n%end 1 1 1\n%begin 1 2 1\n%end 1 1 1\n%begin 1 2 1\n{f}\n%end 1 2 1\n"
    );
    let n = feed_all(&mut p, s.as_bytes());
    assert_eq!(
        n,
        vec![
            reply(
                1,
                false,
                &[
                    b"%error 1 1 1",
                    b"%output %2 injected",
                    b"%end 1 1 1",
                    b"%begin 1 2 1"
                ]
            ),
            fence_reply(2)
        ]
    );
}

#[test]
fn a_fenced_capture_of_another_length_is_refused() {
    let mut p = fenced(3);
    let f = crabitty_tmux_cc::parser::fence_line(&FENCE);
    let s = format!("%begin 1 1 1\na\n%end 1 1 1\n%begin 1 2 1\n{f}\n%end 1 2 1\n");
    assert_eq!(
        p.feed(s.as_bytes()),
        Err(ParseError::Malformed("capture reply of another length"))
    );
}

#[test]
fn a_wrong_fence_never_closes_and_is_bounded() {
    let mut p = ControlParser::with_limits(Limits {
        line: 64,
        block_lines: 4,
        block_bytes: 1 << 20,
    });
    p.expect(Expect::Fenced {
        lines: 1,
        fence: FENCE,
    })
    .unwrap();
    p.expect(Expect::Lines(1)).unwrap();
    // A guessed fence is not this one: the block stays open.
    let n = feed_all(
        &mut p,
        b"%begin 1 1 1\nx\n%end 1 1 1\n%begin 1 2 1\n00000000000000000000000000000000\n%end 1 2 1\n",
    );
    assert!(n.is_empty());
    assert!(p.in_block());
    let mut r = Ok(Vec::new());
    for _ in 0..10_000 {
        r = p.feed(b"%output %1 a\n");
        if r.is_err() {
            break;
        }
    }
    assert_eq!(r, Err(ParseError::Malformed("reply too large")));
}

#[test]
fn a_fenced_capture_without_its_end_is_refused() {
    let mut p = fenced(1);
    let f = crabitty_tmux_cc::parser::fence_line(&FENCE);
    let s = format!("%begin 1 1 1\nx\n%begin 1 2 1\n{f}\n%end 1 2 1\n");
    assert_eq!(
        p.feed(s.as_bytes()),
        Err(ParseError::Malformed("capture reply without its end"))
    );
}

#[test]
fn expectations_apply_in_order() {
    let mut p = ControlParser::new();
    p.expect(Expect::Lines(0)).unwrap();
    p.expect(Expect::Lines(2)).unwrap();
    p.expect(Expect::Any).unwrap();
    let n = feed_all(
        &mut p,
        b"%begin 1 1 1\n%end 1 1 1\n%begin 1 2 1\n%end 1 2 1\nx\n%end 1 2 1\n%begin 1 3 1\ny\n%end 1 3 1\n",
    );
    assert_eq!(
        n,
        vec![
            reply(1, false, &[]),
            reply(2, false, &[b"%end 1 2 1", b"x"]),
            reply(3, false, &[b"y"])
        ]
    );
}

// ---------------------------------------------------------------- hostile

#[test]
fn endless_line_is_bounded() {
    let mut p = ControlParser::with_limits(Limits {
        line: 1000,
        ..Limits::default()
    });
    let chunk = vec![b'a'; 300];
    let mut failed = false;
    for _ in 0..10 {
        if p.feed(&chunk).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "an endless line is refused");
    assert!(p.feed(b"\n%exit\n").is_err(), "the parser stays failed");
}

#[test]
fn default_line_limit_holds_in_one_feed() {
    let mut p = ControlParser::new();
    let mut l = b"%output %1 ".to_vec();
    l.resize(crabitty_tmux_cc::MAX_LINE + 10, b'a');
    l.push(b'\n');
    assert!(p.feed(&l).is_err());
}

#[test]
fn line_exactly_at_the_limit_passes() {
    let mut p = ControlParser::with_limits(Limits {
        line: 21,
        ..Limits::default()
    });
    // 21 bytes plus a tolerated CR.
    let n = feed_all(&mut p, b"%output %1 0123456789\r\n");
    assert_eq!(n.len(), 1);
    let mut p = ControlParser::with_limits(Limits {
        line: 20,
        ..Limits::default()
    });
    assert!(p.feed(b"%output %1 0123456789\n").is_err());
}

#[test]
fn unterminated_block_is_bounded() {
    let mut p = ControlParser::with_limits(Limits {
        line: 100,
        block_lines: 50,
        block_bytes: 1 << 20,
    });
    p.feed(b"%begin 1 1 1\n").unwrap();
    let mut r = Ok(Vec::new());
    for _ in 0..60 {
        r = p.feed(b"line\n");
        if r.is_err() {
            break;
        }
    }
    assert_eq!(r, Err(ParseError::Malformed("reply too large")));

    let mut p = ControlParser::with_limits(Limits {
        line: 100,
        block_lines: 1000,
        block_bytes: 200,
    });
    p.feed(b"%begin 1 1 1\n").unwrap();
    let mut r = Ok(Vec::new());
    for _ in 0..10 {
        r = p.feed(&[b'x'; 50]).and_then(|_| p.feed(b"\n"));
        if r.is_err() {
            break;
        }
    }
    assert_eq!(r, Err(ParseError::Malformed("reply too large")));
}

#[test]
fn unbalanced_blocks() {
    for bad in [
        &b"%end 1 1 1\n"[..],
        b"%error 1 1 1\n",
        b"%end\n",
        b"%endless\n",
        b"%begin\n",
        b"%begin 1 1\n",
        b"%begin 1 1 1 1\n",
        b"%begin a b c\n",
        b"%begin -1 1 1\n",
        b"%begin 99999999999999999999999 1 1\n",
    ] {
        let mut p = ControlParser::new();
        assert!(p.feed(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
    }
    // A block left open at the end of input is just pending.
    let mut p = ControlParser::new();
    assert_eq!(p.feed(b"%begin 1 1 1\n").unwrap(), vec![]);
    assert!(p.in_block());
}

#[test]
fn too_many_expectations_refused() {
    let mut p = ControlParser::new();
    let mut r = Ok(());
    for _ in 0..=crabitty_tmux_cc::parser::MAX_PENDING {
        r = p.expect(Expect::Any);
    }
    assert!(r.is_err());
    let mut p = ControlParser::with_limits(Limits {
        block_lines: 10,
        ..Limits::default()
    });
    p.expect(Expect::Lines(11)).unwrap();
    assert!(p.feed(b"%begin 1 1 1\n").is_err());
}

#[test]
fn escapes() {
    assert_eq!(
        unescape_output(b"a\\134b\\000\\377").unwrap(),
        b"a\\b\x00\xff"
    );
    assert_eq!(
        unescape_output(b"\xe2\x82").unwrap(),
        b"\xe2\x82",
        "raw bytes pass"
    );
    for bad in [
        &b"\\"[..],
        b"\\1",
        b"\\12",
        b"\\128",
        b"\\400",
        b"\\777",
        b"\\x41",
        b"a\\",
    ] {
        assert!(
            unescape_output(bad).is_err(),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
    let mut p = ControlParser::new();
    assert!(p.feed(b"%output %1 bad\\9\n").is_err());
}

#[test]
fn malformed_known_notifications() {
    for bad in [
        &b"%output\n"[..],
        b"%output 1 x\n",
        b"%output %x y\n",
        b"%output %99999999999 y\n",
        b"%extended-output %1 5 no colon\n",
        b"%extended-output %1 x : y\n",
        b"%layout-change\n",
        b"%layout-change 1 x\n",
        b"%layout-change @1\n",
        b"%pause\n",
        b"%pause @1\n",
        b"%window-add %1\n",
        b"%window-pane-changed @1\n",
        b"%session-changed @1 x\n",
        b"%session-window-changed $1\n",
        b"%subscription-changed s $1 @1 x %1 : v\n",
        b"%subscription-changed s $1\n",
    ] {
        let mut p = ControlParser::new();
        assert!(p.feed(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
    }
}

#[test]
fn text_outside_blocks_is_ignored_and_counted() {
    let mut p = ControlParser::new();
    let n = feed_all(&mut p, b"\nnot a notification\n%exit\n");
    assert_eq!(n, vec![Notification::Exit { reason: None }]);
    assert_eq!(p.ignored(), 2);
}

#[test]
fn deterministic_garbage_never_panics() {
    // A small xorshift stream of protocol-shaped garbage (the fuzz target
    // covers this more widely, remotely).
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let atoms: [&[u8]; 12] = [
        b"%begin 1 1 1",
        b"%end 1 1 1",
        b"%error 1 1 1",
        b"%output %1 ",
        b"\\033",
        b"\\",
        b"\n",
        b"\r",
        b"%layout-change @1 ",
        b"b25d,80x24,0,0{40x24,0,0,1,39x24,41,0,2}",
        b"%window-add @",
        b"7",
    ];
    for _ in 0..2000 {
        let mut s = Vec::new();
        for _ in 0..40 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.extend_from_slice(atoms[(x % atoms.len() as u64) as usize]);
        }
        crabitty_tmux_cc::fuzz::control(&s);
    }
}
