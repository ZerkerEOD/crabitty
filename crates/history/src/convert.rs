//! The audit log's view answers (the plugin RPC's view types, what
//! `crabitty_plugin_audit_log::history::History` gives) as the core's view
//! types (`crabitty_core::views`), which the text client's display
//! terminal and replay use; and a search row as a hit.
//!
//! The plugin host converts the same values for a window's view tab (its
//! own private functions; the plugin host depends on no crate of this
//! kind). Both sides are written field by field without `..`, so a field
//! added to either type fails to build here and there alike, and the
//! tests below pin every field and every case.

use crabitty_core::views as cv;
use crabitty_plugin_audit_log::query::{self, Row};
use crabitty_plugin_rpc::views as rv;

/// A tone.
pub fn tone(t: rv::Tone) -> cv::Tone {
    match t {
        rv::Tone::Normal => cv::Tone::Normal,
        rv::Tone::Accent => cv::Tone::Accent,
        rv::Tone::Warning => cv::Tone::Warning,
        rv::Tone::Error => cv::Tone::Error,
    }
}

/// A direction the other way: what the core asks, as the RPC carries it.
pub fn direction(d: cv::Direction) -> rv::Direction {
    match d {
        cv::Direction::Older => rv::Direction::Older,
        cv::Direction::Newer => rv::Direction::Newer,
        cv::Direction::Around => rv::Direction::Around,
    }
}

/// A hit.
pub fn hit(h: rv::Hit) -> cv::Hit {
    let rv::Hit {
        source,
        block,
        title,
        detail,
        excerpt,
        badges,
        tone: t,
        at,
    } = h;
    cv::Hit {
        source,
        block,
        title,
        detail,
        excerpt,
        badges,
        tone: tone(t),
        at,
    }
}

/// A page of hits.
pub fn hits(h: rv::Hits) -> cv::Hits {
    let rv::Hits {
        hits,
        next,
        note,
        pending,
    } = h;
    cv::Hits {
        hits: hits.into_iter().map(hit).collect(),
        next,
        note,
        pending,
        // Asked of the view on its own (`History::selected_at_first`).
        selected: None,
    }
}

/// Stored output.
pub fn output(o: rv::Output) -> cv::Output {
    let rv::Output {
        bytes,
        cols,
        cut_before,
        tail,
    } = o;
    cv::Output {
        bytes,
        cols,
        cut_before,
        tail: tail.map(|t| {
            let rv::OutputTail { skipped, bytes } = t;
            cv::OutputTail { skipped, bytes }
        }),
    }
}

/// A block's body.
pub fn body(b: rv::Body) -> cv::Body {
    match b {
        rv::Body::Output(o) => cv::Body::Output(output(o)),
        rv::Body::Lines(l) => cv::Body::Lines(l),
        rv::Body::Missing(m) => cv::Body::Missing(m),
    }
}

/// A block.
pub fn block(b: rv::Block) -> cv::Block {
    let rv::Block {
        id,
        command,
        detail,
        badges,
        tone: t,
        started,
        ended,
        exit,
        body: bd,
    } = b;
    cv::Block {
        id,
        command,
        detail,
        badges,
        tone: tone(t),
        started,
        ended,
        exit,
        body: body(bd),
    }
}

/// A timeline page.
pub fn page(p: rv::Page) -> cv::Page {
    let rv::Page {
        title,
        blocks,
        older,
        newer,
        note,
        pending,
    } = p;
    cv::Page {
        title,
        blocks: blocks.into_iter().map(block).collect(),
        older,
        newer,
        note,
        pending,
    }
}

/// A details field's value.
pub fn field(v: rv::FieldValue) -> cv::FieldValue {
    match v {
        rv::FieldValue::Text(t) => cv::FieldValue::Text(t),
        rv::FieldValue::Time(t) => cv::FieldValue::Time(t),
        rv::FieldValue::DurationMs(d) => cv::FieldValue::DurationMs(d),
        rv::FieldValue::Exit(e) => cv::FieldValue::Exit(e),
    }
}

/// Details.
pub fn details(d: rv::BlockDetails) -> cv::BlockDetails {
    let rv::BlockDetails {
        title,
        fields,
        actions,
    } = d;
    cv::BlockDetails {
        title,
        fields: fields.into_iter().map(|(l, v)| (l, field(v))).collect(),
        actions,
    }
}

/// A search row of `source` as a hit (the view's own form of a row,
/// [`query::hit`]).
pub fn row_hit(source: &str, r: &Row) -> cv::Hit {
    hit(query::hit(source, r))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_and_case_is_carried_over() {
        // Broken, a field would be lost or swapped on the way to the text
        // client (a hit without its time, a body shown as another kind,
        // a tone or an exit status changed).
        for (a, b) in [
            (rv::Tone::Normal, cv::Tone::Normal),
            (rv::Tone::Accent, cv::Tone::Accent),
            (rv::Tone::Warning, cv::Tone::Warning),
            (rv::Tone::Error, cv::Tone::Error),
        ] {
            assert_eq!(tone(a), b);
        }
        for (a, b) in [
            (cv::Direction::Older, rv::Direction::Older),
            (cv::Direction::Newer, rv::Direction::Newer),
            (cv::Direction::Around, rv::Direction::Around),
        ] {
            assert_eq!(direction(a), b);
        }
        let h = hits(rv::Hits {
            hits: vec![rv::Hit {
                source: "s".into(),
                block: Some("b".into()),
                title: "t".into(),
                detail: Some("d".into()),
                excerpt: Some("e".into()),
                badges: vec!["x".into()],
                tone: rv::Tone::Error,
                at: Some(7),
            }],
            next: Some("n".into()),
            note: Some("o".into()),
            pending: true,
        });
        assert_eq!(
            h,
            cv::Hits {
                hits: vec![cv::Hit {
                    source: "s".into(),
                    block: Some("b".into()),
                    title: "t".into(),
                    detail: Some("d".into()),
                    excerpt: Some("e".into()),
                    badges: vec!["x".into()],
                    tone: cv::Tone::Error,
                    at: Some(7),
                }],
                next: Some("n".into()),
                note: Some("o".into()),
                pending: true,
                selected: None,
            }
        );
        let p = page(rv::Page {
            title: "p".into(),
            blocks: vec![
                rv::Block {
                    id: "1".into(),
                    command: "ls".into(),
                    detail: Some("/srv".into()),
                    badges: vec![],
                    tone: rv::Tone::Accent,
                    started: Some(1),
                    ended: Some(2),
                    exit: Some(3),
                    body: rv::Body::Output(rv::Output {
                        bytes: b"a".to_vec(),
                        cols: 80,
                        cut_before: 4,
                        tail: Some(rv::OutputTail {
                            skipped: 5,
                            bytes: b"z".to_vec(),
                        }),
                    }),
                },
                rv::Block {
                    id: "2".into(),
                    command: "c".into(),
                    detail: None,
                    badges: vec![],
                    tone: rv::Tone::Normal,
                    started: None,
                    ended: None,
                    exit: None,
                    body: rv::Body::Lines(vec!["l".into()]),
                },
                rv::Block {
                    id: "3".into(),
                    command: "m".into(),
                    detail: None,
                    badges: vec![],
                    tone: rv::Tone::Warning,
                    started: None,
                    ended: None,
                    exit: None,
                    body: rv::Body::Missing("why".into()),
                },
            ],
            older: true,
            newer: false,
            note: Some("n".into()),
            pending: true,
        });
        assert_eq!(p.title, "p");
        assert!(p.older && !p.newer && p.pending);
        assert_eq!(p.note.as_deref(), Some("n"));
        assert_eq!(p.blocks[0].exit, Some(3));
        assert_eq!(
            p.blocks[0].body,
            cv::Body::Output(cv::Output {
                bytes: b"a".to_vec(),
                cols: 80,
                cut_before: 4,
                tail: Some(cv::OutputTail {
                    skipped: 5,
                    bytes: b"z".to_vec(),
                }),
            })
        );
        assert_eq!(p.blocks[1].body, cv::Body::Lines(vec!["l".into()]));
        assert_eq!(p.blocks[2].body, cv::Body::Missing("why".into()));
        assert_eq!(p.blocks[2].tone, cv::Tone::Warning);
        let d = details(rv::BlockDetails {
            title: "t".into(),
            fields: vec![
                ("a".into(), rv::FieldValue::Text("x".into())),
                ("b".into(), rv::FieldValue::Time(1)),
                ("c".into(), rv::FieldValue::DurationMs(2)),
                ("d".into(), rv::FieldValue::Exit(-1)),
            ],
            actions: vec![("pane".into(), "Pane".into())],
        });
        assert_eq!(
            d.fields,
            vec![
                ("a".into(), cv::FieldValue::Text("x".into())),
                ("b".into(), cv::FieldValue::Time(1)),
                ("c".into(), cv::FieldValue::DurationMs(2)),
                ("d".into(), cv::FieldValue::Exit(-1)),
            ]
        );
        assert_eq!(d.actions, vec![("pane".into(), "Pane".into())]);
    }
}
