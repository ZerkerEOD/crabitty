//! Every parser cap (spec section 7) at limit - 1, limit and limit + 1, with
//! the specified overflow behaviour.

mod parser_support;

use hermitty_vt_core::config::{C1Policy, Limits, MAX_INTERMEDIATES, MAX_PARAM_VALUE, MAX_PARAMS};
use hermitty_vt_core::parser::{Parser, StringKind, Terminator};
use parser_support::{Action, Recorder, normalize, parse, parse_with};

fn csi_params(n: usize) -> Vec<u8> {
    let mut b = b"\x1b[".to_vec();
    let list: Vec<String> = (1..=n).map(|i| i.to_string()).collect();
    b.extend_from_slice(list.join(";").as_bytes());
    b.push(b'm');
    b
}

#[test]
fn parameter_count_cap() {
    assert_eq!(MAX_PARAMS, 32);
    for (n, kept, truncated) in [
        (31, 31, false),
        (32, 32, false),
        (33, 32, true),
        (500, 32, true),
    ] {
        let a = parse(&csi_params(n));
        let [
            Action::Csi {
                params,
                truncated: t,
                ..
            },
        ] = a.as_slice()
        else {
            panic!("{n}: {a:?}");
        };
        assert_eq!(params.len(), kept, "{n} values");
        assert_eq!(*t, truncated, "{n} values");
        assert_eq!(params.last().map(|x| x.0), Some(Some(kept as u16)));
    }
    // Sub-parameters count towards the cap.
    let mut b = b"\x1b[38".to_vec();
    for _ in 0..32 {
        b.extend_from_slice(b":1");
    }
    b.push(b'm');
    let a = parse(&b);
    assert!(matches!(&a[0], Action::Csi { params, truncated: true, .. } if params.len() == 32));
    // An empty 33rd value is still a value.
    let mut b = csi_params(32);
    b.insert(b.len() - 1, b';');
    assert!(
        matches!(&parse(&b)[0], Action::Csi { params, truncated: true, .. } if params.len() == 32)
    );
    // The same cap applies to DCS.
    let mut b = csi_params(33);
    b[1] = b'P';
    b.extend_from_slice(b"\x1b\\");
    assert!(
        matches!(&parse(&b)[0], Action::Hook { params, truncated: true, .. } if params.len() == 32)
    );
}

#[test]
fn parameter_value_saturates() {
    assert_eq!(MAX_PARAM_VALUE, 65535);
    for (text, v) in [
        ("65534", 65534u16),
        ("65535", 65535),
        ("65536", 65535),
        ("99999999999999999999999", 65535),
        ("000000000000000000000065535", 65535),
    ] {
        let a = parse(format!("\x1b[{text}H").as_bytes());
        assert!(
            matches!(&a[0], Action::Csi { params, truncated: false, .. } if params == &vec![(Some(v), false)]),
            "{text}: {a:?}"
        );
    }
}

#[test]
fn intermediate_cap() {
    assert_eq!(MAX_INTERMEDIATES, 2);
    // ESC
    assert_eq!(parse(b"\x1b(B"), vec![Action::Esc(b"(".to_vec(), b'B')]);
    assert_eq!(parse(b"\x1b(%5"), vec![Action::Esc(b"(%".to_vec(), b'5')]);
    assert_eq!(parse(b"\x1b(%%5Z"), vec![Action::Print("Z".into())]);
    // CSI
    assert!(
        matches!(&parse(b"\x1b[1 q")[0], Action::Csi { intermediates, .. } if intermediates == b" ")
    );
    assert!(
        matches!(&parse(b"\x1b[1 !q")[0], Action::Csi { intermediates, .. } if intermediates == b" !")
    );
    assert_eq!(parse(b"\x1b[1 !\"qZ"), vec![Action::Print("Z".into())]);
    // DCS
    assert!(
        matches!(&parse(b"\x1bP$q\x1b\\")[0], Action::Hook { intermediates, .. } if intermediates == b"$")
    );
    assert!(
        matches!(&parse(b"\x1bP$!q\x1b\\")[0], Action::Hook { intermediates, .. } if intermediates == b"$!")
    );
    assert_eq!(
        parse(b"\x1bP$!#qdata\x1b\\Z"),
        vec![Action::Print("Z".into())]
    );
}

fn limits(osc: usize, apc: usize, dcs: usize) -> Limits {
    Limits {
        osc_max_bytes: osc,
        apc_max_bytes: apc,
        dcs_max_bytes: dcs,
        ..Limits::default()
    }
}

#[test]
fn osc_payload_cap() {
    for cap in [256usize, Limits::default().osc_max_bytes] {
        let l = limits(cap, 64, 64);
        for (len, dispatched) in [(cap - 1, true), (cap, true), (cap + 1, false)] {
            for term in [&b"\x07"[..], b"\x1b\\"] {
                let mut b = b"\x1b]".to_vec();
                b.extend(std::iter::repeat_n(b'x', len));
                b.extend_from_slice(term);
                b.push(b'Z');
                let a = parse_with(&l, C1Policy::Ignore, &b);
                if dispatched {
                    assert!(
                        matches!(&a[0], Action::Osc(p, _) if p.len() == len),
                        "{cap}/{len}"
                    );
                    assert_eq!(a.len(), 2);
                } else {
                    assert_eq!(
                        a,
                        vec![Action::Print("Z".into())],
                        "{cap}/{len}: discarded to terminator"
                    );
                }
            }
        }
    }
    // Multi-byte characters count in bytes; a character that would cross the
    // cap overflows.
    let l = limits(256, 64, 64);
    let mut b = b"\x1b]".to_vec();
    b.extend(std::iter::repeat_n(b'x', 255));
    b.extend_from_slice("é\x07".as_bytes());
    assert_eq!(parse_with(&l, C1Policy::Ignore, &b), vec![]);
}

#[test]
fn osc_overflow_tail_is_introducer_and_discarding() {
    let l = limits(256, 64, 64);
    let mut parser = Parser::new(&l, C1Policy::Ignore);
    let mut r = Recorder::new();
    let mut b = b"\x1b]".to_vec();
    b.extend(std::iter::repeat_n(b'x', 300));
    parser.advance(&mut r, &b);
    let t = parser.tail();
    assert!(t.discarding);
    assert_eq!(t.bytes, b"\x1b]");
    parser.advance(&mut r, b"more\x1b");
    assert_eq!(parser.tail().bytes, b"\x1b]\x1b", "pending ESC kept");
    parser.advance(&mut r, b"\\ok");
    assert!(!parser.tail().discarding);
    assert_eq!(normalize(&r.actions), vec![Action::Print("ok".into())]);
}

#[test]
fn apc_payload_cap() {
    let cap = 64;
    let l = limits(256, cap, 64);
    for (len, dispatched) in [(cap - 1, true), (cap, true), (cap + 1, false)] {
        let mut b = b"\x1b_".to_vec();
        b.extend(std::iter::repeat_n(b'g', len));
        b.extend_from_slice(b"\x1b\\Z");
        let a = parse_with(&l, C1Policy::Ignore, &b);
        if dispatched {
            assert_eq!(a[0], Action::Str(StringKind::Apc, vec![b'g'; len]));
        } else {
            assert_eq!(a, vec![Action::Print("Z".into())]);
        }
    }
    // Default cap.
    let d = Limits::default().apc_max_bytes;
    let mut b = b"\x1b^".to_vec();
    b.extend(std::iter::repeat_n(b'g', d + 1));
    b.extend_from_slice(b"\x1b\\");
    assert_eq!(parse(&b), vec![]);
}

#[test]
fn dcs_data_cap() {
    let cap = 64;
    let l = limits(256, 64, cap);
    for (len, ok) in [(cap - 1, true), (cap, true), (cap + 1, false)] {
        let mut b = b"\x1bP$q".to_vec();
        b.extend(std::iter::repeat_n(b'd', len));
        b.extend_from_slice(b"\x1b\\Z");
        let a = parse_with(&l, C1Policy::Ignore, &b);
        assert!(matches!(&a[0], Action::Hook { .. }));
        if ok {
            assert_eq!(
                &a[1..],
                &[
                    Action::Put(vec![b'd'; len]),
                    Action::Unhook(false),
                    Action::Print("Z".into())
                ]
            );
        } else {
            // The data never exceeds the cap; the request is aborted and the
            // rest is skipped up to the terminator.
            assert_eq!(
                &a[1..],
                &[
                    Action::Put(vec![b'd'; cap]),
                    Action::Unhook(true),
                    Action::Print("Z".into())
                ]
            );
        }
    }
}

#[test]
fn utf8_pending_is_at_most_three_bytes() {
    let mut parser = Parser::new(&Limits::default(), C1Policy::Ignore);
    let mut r = Recorder::new();
    parser.advance(&mut r, b"\xF0\x9F\x98");
    assert_eq!(parser.tail().bytes.len(), 3);
    parser.advance(&mut r, b"\x80");
    assert!(parser.at_ground());
    assert_eq!(normalize(&r.actions), vec![Action::Print("😀".into())]);
}

#[test]
fn osc_terminator_is_reported() {
    assert_eq!(
        parse(b"\x1b]52;c;?\x07"),
        vec![Action::Osc(b"52;c;?".to_vec(), Terminator::Bel)]
    );
    assert_eq!(
        parse(b"\x1b]52;c;?\x1b\\"),
        vec![Action::Osc(b"52;c;?".to_vec(), Terminator::St)]
    );
}
