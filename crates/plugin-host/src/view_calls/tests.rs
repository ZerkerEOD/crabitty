//! The conversions of views between the interface's values and the
//! core's: field by field, nothing cut or cleaned, and the pinned RPC
//! fixtures of `crates/plugin-rpc/tests/fixtures` both ways.

use crabitty_core::views as cv;
use crabitty_plugin_rpc::call::{Response, parse_request};
use crabitty_plugin_rpc::views as rv;

use super::*;

/// The bytes of a pinned fixture (`#` starts a comment).
fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../plugin-rpc/tests/fixtures")
        .join(format!("{name}.hex"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let digits: String = text
        .lines()
        .map(|l| l.split('#').next().unwrap_or(""))
        .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
        .collect();
    (0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap())
        .collect()
}

fn returned(name: &str) -> Vec<u8> {
    match Response::parse(&fixture(name)).unwrap() {
        Response::Returned(b) => b,
        Response::Failed(m) => panic!("{name}: failed {m}"),
    }
}

/// A request the host builds for a service is the pinned one.
#[test]
fn service_requests_are_the_pinned_ones() {
    let cases = [
        (
            "request-views-search",
            cv::ViewRequest::Search {
                query: "make".into(),
                next: None,
                max: 500,
            },
        ),
        (
            "request-views-timeline",
            cv::ViewRequest::Timeline {
                source: "pane-7".into(),
                anchor: Some("b-12".into()),
                direction: cv::Direction::Around,
                max: 50,
            },
        ),
        (
            "request-views-details",
            cv::ViewRequest::Details {
                source: "pane-7".into(),
                block: "b-12".into(),
            },
        ),
        (
            "request-views-on-view-action",
            cv::ViewRequest::Action {
                source: "pane-7".into(),
                block: "b-12".into(),
                action: "copy".into(),
            },
        ),
        ("request-views-on-view-closed", cv::ViewRequest::Closed),
    ];
    for (name, request) in cases {
        let pinned = fixture(name);
        let (fname, args) = parse_request(&pinned).unwrap();
        let (n, a) = service_call("history", &request);
        assert_eq!((n, a.as_slice()), (fname.as_str(), args), "{name}");
        assert_eq!(n, format!("views-guest.{}", export_name(&request)));
    }
}

/// The pinned answers of a service reach the core field by field.
#[test]
fn pinned_service_answers_reach_the_core_unchanged() {
    let search = cv::ViewRequest::Search {
        query: String::new(),
        next: None,
        max: 1,
    };
    let Some(cv::ViewAnswer::Hits(Ok(h))) =
        service_answer(&search, &returned("response-views-search")).unwrap()
    else {
        panic!("hits")
    };
    assert_eq!(
        h,
        cv::Hits {
            hits: vec![cv::Hit {
                source: "pane-7".into(),
                block: Some("b-12".into()),
                title: "make release".into(),
                detail: Some("work · window 1 · pane 7".into()),
                excerpt: Some("error: missing file".into()),
                badges: vec!["root".into()],
                tone: cv::Tone::Error,
                at: Some(1_700_000_000_000),
            }],
            next: Some("p2".into()),
            note: None,
            pending: false,
            selected: None,
        }
    );

    let timeline = cv::ViewRequest::Timeline {
        source: "pane-7".into(),
        anchor: None,
        direction: cv::Direction::Older,
        max: 1,
    };
    let Some(cv::ViewAnswer::Page(Ok(p))) =
        service_answer(&timeline, &returned("response-views-timeline")).unwrap()
    else {
        panic!("page")
    };
    assert_eq!(p.title, "work · pane 7");
    assert!(p.older && !p.newer && p.pending && p.note.is_none());
    assert_eq!(p.blocks.len(), 3);
    let b = &p.blocks[0];
    assert_eq!(
        (b.id.as_str(), b.command.as_str(), b.detail.as_deref()),
        ("b-12", "make release", Some("/srv/app"))
    );
    assert_eq!(
        (b.started, b.ended, b.exit, b.tone),
        (
            Some(1_700_000_000_000),
            Some(1_700_000_001_500),
            Some(2),
            cv::Tone::Normal
        )
    );
    assert_eq!(
        b.body,
        cv::Body::Output(cv::Output {
            bytes: b"\x1b[31merror\x1b[0m\r\n".to_vec(),
            cols: 120,
            cut_before: 0,
            tail: Some(cv::OutputTail {
                skipped: 1_048_576,
                bytes: b"\x1b[31mdone\r\n".to_vec(),
            }),
        }),
        "stored bytes pass unchanged, escapes included"
    );
    assert_eq!(
        p.blocks[1].body,
        cv::Body::Lines(vec!["a".into(), "b".into()])
    );
    assert_eq!(p.blocks[1].tone, cv::Tone::Accent);
    assert_eq!(
        p.blocks[2].body,
        cv::Body::Missing("a full-screen program".into())
    );
    assert_eq!(p.blocks[2].badges, ["full screen"]);
    assert_eq!(p.blocks[2].tone, cv::Tone::Warning);

    let details = cv::ViewRequest::Details {
        source: "s".into(),
        block: "b".into(),
    };
    let Some(cv::ViewAnswer::Details(Ok(d))) =
        service_answer(&details, &returned("response-views-details")).unwrap()
    else {
        panic!("details")
    };
    assert_eq!(
        d,
        cv::BlockDetails {
            title: "make release".into(),
            fields: vec![
                ("Folder".into(), cv::FieldValue::Text("/srv/app".into())),
                ("Started".into(), cv::FieldValue::Time(1_700_000_000_000)),
                ("Took".into(), cv::FieldValue::DurationMs(1500)),
                ("Exit".into(), cv::FieldValue::Exit(-2)),
            ],
            actions: vec![("copy".into(), "Copy".into())],
        }
    );

    // The plugin's error sentence passes as it is: the core cleans it.
    let action = cv::ViewRequest::Action {
        source: "s".into(),
        block: "b".into(),
        action: "copy".into(),
    };
    assert_eq!(
        service_answer(&action, &returned("response-views-on-view-action-err")).unwrap(),
        Some(cv::ViewAnswer::Done(Err("the record is gone".into())))
    );
    // `on-view-closed` has no result; anything else is malformed.
    assert_eq!(service_answer(&cv::ViewRequest::Closed, &[]).unwrap(), None);
    assert!(service_answer(&cv::ViewRequest::Closed, &[0]).is_err());
    assert!(service_answer(&search, &[9, 9, 9]).is_err());
}

/// A component's values reach the core field by field, with nothing cut:
/// control characters and over-long strings stay for the core to clamp.
#[test]
fn component_answers_reach_the_core_unchanged() {
    let raw = "\u{1b}]0;title\u{7}x".repeat(100);
    let hits = hits_of_wit(vg::Hits {
        hits: vec![vg::Hit {
            source: "s".into(),
            block: None,
            title: raw.clone(),
            detail: Some("d".into()),
            excerpt: None,
            badges: vec!["a".into(); 9],
            tone: vg::Tone::Warning,
            at: None,
        }],
        next: None,
        note: Some("n".into()),
        pending: true,
    });
    assert_eq!(hits.hits[0].title, raw);
    assert_eq!(hits.hits[0].badges.len(), 9);
    assert_eq!(hits.hits[0].tone, cv::Tone::Warning);
    assert!(hits.pending);
    assert_eq!(hits.note.as_deref(), Some("n"));

    let page = page_of_wit(vg::Page {
        title: "t".into(),
        blocks: vec![vg::Block {
            id: "b".into(),
            command: "c".into(),
            detail: None,
            badges: Vec::new(),
            tone: vg::Tone::Error,
            started: Some(1),
            ended: Some(2),
            exit: Some(-1),
            body: vg::Body::Output(vg::Output {
                bytes: vec![0x1b, b'c'],
                cols: 0,
                cut_before: 5,
                tail: Some(vg::OutputTail {
                    skipped: 7,
                    bytes: vec![1],
                }),
            }),
        }],
        older: false,
        newer: true,
        note: None,
        pending: false,
    });
    assert_eq!(page.blocks[0].tone, cv::Tone::Error);
    assert_eq!(
        page.blocks[0].body,
        cv::Body::Output(cv::Output {
            bytes: vec![0x1b, b'c'],
            cols: 0,
            cut_before: 5,
            tail: Some(cv::OutputTail {
                skipped: 7,
                bytes: vec![1],
            }),
        })
    );
    assert!(page.newer && !page.older);

    let d = details_of_wit(vg::BlockDetails {
        title: "t".into(),
        fields: vec![
            ("a".into(), vg::FieldValue::Text("x".into())),
            ("b".into(), vg::FieldValue::Time(3)),
            ("c".into(), vg::FieldValue::DurationMs(4)),
            ("d".into(), vg::FieldValue::Exit(5)),
        ],
        actions: vec![("id".into(), "Label".into())],
    });
    assert_eq!(
        d.fields,
        [
            ("a".to_owned(), cv::FieldValue::Text("x".into())),
            ("b".to_owned(), cv::FieldValue::Time(3)),
            ("c".to_owned(), cv::FieldValue::DurationMs(4)),
            ("d".to_owned(), cv::FieldValue::Exit(5)),
        ]
    );
    assert_eq!(d.actions, [("id".to_owned(), "Label".to_owned())]);
}

/// Where a view starts, from either side, and the directions to either.
#[test]
fn starts_and_directions_convert_case_by_case() {
    assert_eq!(
        start_of_rpc(rv::ViewStart::Timeline("s".into(), Some("b".into()))),
        cv::ViewStart::Timeline("s".into(), Some("b".into()))
    );
    assert_eq!(
        start_of_rpc(rv::ViewStart::Search("q".into())),
        cv::ViewStart::Search("q".into())
    );
    assert_eq!(
        start_of_wit(views::ViewStart::Timeline(("s".into(), None))),
        cv::ViewStart::Timeline("s".into(), None)
    );
    assert_eq!(
        start_of_wit(views::ViewStart::Search(String::new())),
        cv::ViewStart::Search(String::new())
    );
    for (c, r, w) in [
        (
            cv::Direction::Older,
            rv::Direction::Older,
            vg::Direction::Older,
        ),
        (
            cv::Direction::Newer,
            rv::Direction::Newer,
            vg::Direction::Newer,
        ),
        (
            cv::Direction::Around,
            rv::Direction::Around,
            vg::Direction::Around,
        ),
    ] {
        assert_eq!(direction_to_rpc(c), r);
        assert!(direction_to_wit(c) == w, "the component's direction");
    }
}
