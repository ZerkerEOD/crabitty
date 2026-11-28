//! Rust shapes of the API 1.3 view types the service RPC carries (the
//! worlds `plugin-ext3` and `service-ext3`: interfaces `views` and
//! `views-guest` of `crates/plugin-api/wit/views.wit`). Field and case
//! order follow the WIT exactly; the encoding is [`crate::value`];
//! `WIRE.md` 5.6 lists the functions and `tests/fixtures/` pins one request
//! and one response of each.
//!
//! These are shapes only: they decode what the other side sent without
//! applying the limits the WIT states (the side that shows or stores a
//! value enforces them). Nothing here changes the frames, the control
//! channel or [`crate::PROTOCOL_VERSION`]: new functions are new names
//! (WIRE.md 8).

use crate::api::WitError;
use crate::value::{Reader, Value, ValueError, Writer};

/// Function names of the views of API 1.3 (`<interface>.<function>`, as in
/// the WIT).
pub mod names {
    /// `views.open-view` (plugin → host).
    pub const OPEN_VIEW: &str = "views.open-view";
    /// `views.close-view` (plugin → host).
    pub const CLOSE_VIEW: &str = "views.close-view";
    /// `views.invalidate` (plugin → host).
    pub const INVALIDATE: &str = "views.invalidate";
    /// `views-guest.search` (host → plugin).
    pub const SEARCH: &str = "views-guest.search";
    /// `views-guest.timeline` (host → plugin).
    pub const TIMELINE: &str = "views-guest.timeline";
    /// `views-guest.details` (host → plugin).
    pub const DETAILS: &str = "views-guest.details";
    /// `views-guest.on-view-action` (host → plugin).
    pub const ON_VIEW_ACTION: &str = "views-guest.on-view-action";
    /// `views-guest.on-view-closed` (host → plugin).
    pub const ON_VIEW_CLOSED: &str = "views-guest.on-view-closed";

    /// The view functions a service may call (WIRE.md 5.6), in WIT order.
    pub const HOST: &[&str] = &[OPEN_VIEW, CLOSE_VIEW, INVALIDATE];

    /// The optional view exports the host may call. A service that does
    /// not implement one answers `failed` (status 1), which the host
    /// treats as "not provided".
    pub const GUEST: &[&str] = &[SEARCH, TIMELINE, DETAILS, ON_VIEW_ACTION, ON_VIEW_CLOSED];
}

/// `views.view-start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewStart {
    /// `search(string)`: start in search with this query.
    Search(String),
    /// `timeline(tuple<string, option<string>>)`: start in a source's
    /// timeline, at a block when given.
    Timeline(String, Option<String>),
}

impl Value for ViewStart {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Search(q) => {
                w.uleb(0);
                w.string(q);
            }
            Self::Timeline(source, block) => {
                w.uleb(1);
                w.string(source);
                block.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(2)? {
            0 => Self::Search(r.string()?),
            _ => Self::Timeline(r.string()?, Option::decode(r)?),
        })
    }
}

/// `views-guest.tone`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    /// `normal`.
    #[default]
    Normal,
    /// `accent`.
    Accent,
    /// `warning`.
    Warning,
    /// `error`.
    Error,
}

impl Value for Tone {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Normal => 0,
            Self::Accent => 1,
            Self::Warning => 2,
            Self::Error => 3,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(4)? {
            0 => Self::Normal,
            1 => Self::Accent,
            2 => Self::Warning,
            _ => Self::Error,
        })
    }
}

/// `views-guest.hit`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hit {
    /// `source`.
    pub source: String,
    /// `block`.
    pub block: Option<String>,
    /// `title`.
    pub title: String,
    /// `detail`.
    pub detail: Option<String>,
    /// `excerpt`.
    pub excerpt: Option<String>,
    /// `badges`.
    pub badges: Vec<String>,
    /// `tone`.
    pub tone: Tone,
    /// `at` (ms since the epoch).
    pub at: Option<u64>,
}

impl Value for Hit {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.source);
        self.block.encode(w);
        w.string(&self.title);
        self.detail.encode(w);
        self.excerpt.encode(w);
        self.badges.encode(w);
        self.tone.encode(w);
        self.at.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            source: r.string()?,
            block: Option::decode(r)?,
            title: r.string()?,
            detail: Option::decode(r)?,
            excerpt: Option::decode(r)?,
            badges: Vec::decode(r)?,
            tone: Tone::decode(r)?,
            at: Option::decode(r)?,
        })
    }
}

/// `views-guest.hits`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hits {
    /// `hits`.
    pub hits: Vec<Hit>,
    /// `next`.
    pub next: Option<String>,
    /// `note`.
    pub note: Option<String>,
    /// `pending`.
    pub pending: bool,
}

impl Value for Hits {
    fn encode(&self, w: &mut Vec<u8>) {
        self.hits.encode(w);
        self.next.encode(w);
        self.note.encode(w);
        w.bool(self.pending);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            hits: Vec::decode(r)?,
            next: Option::decode(r)?,
            note: Option::decode(r)?,
            pending: r.bool()?,
        })
    }
}

/// `views-guest.output-tail`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputTail {
    /// `skipped`: bytes not kept between the head and this tail.
    pub skipped: u64,
    /// `bytes`.
    pub bytes: Vec<u8>,
}

impl Value for OutputTail {
    fn encode(&self, w: &mut Vec<u8>) {
        self.skipped.encode(w);
        w.bytes(&self.bytes);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            skipped: r.u64()?,
            bytes: r.bytes()?,
        })
    }
}

/// `views-guest.output`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// `bytes` (the head when `tail` is given).
    pub bytes: Vec<u8>,
    /// `cols`.
    pub cols: u16,
    /// `cut-before`.
    pub cut_before: u64,
    /// `tail`.
    pub tail: Option<OutputTail>,
}

impl Value for Output {
    fn encode(&self, w: &mut Vec<u8>) {
        w.bytes(&self.bytes);
        self.cols.encode(w);
        self.cut_before.encode(w);
        self.tail.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            bytes: r.bytes()?,
            cols: r.u16()?,
            cut_before: r.u64()?,
            tail: Option::decode(r)?,
        })
    }
}

/// `views-guest.body`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// `output(output)`.
    Output(Output),
    /// `lines(list<string>)`.
    Lines(Vec<String>),
    /// `missing(string)`: why there is no output.
    Missing(String),
}

impl Value for Body {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Output(o) => {
                w.uleb(0);
                o.encode(w);
            }
            Self::Lines(l) => {
                w.uleb(1);
                l.encode(w);
            }
            Self::Missing(m) => {
                w.uleb(2);
                w.string(m);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Output(Output::decode(r)?),
            1 => Self::Lines(Vec::decode(r)?),
            _ => Self::Missing(r.string()?),
        })
    }
}

/// `views-guest.block`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// `id`.
    pub id: String,
    /// `command`.
    pub command: String,
    /// `detail`.
    pub detail: Option<String>,
    /// `badges`.
    pub badges: Vec<String>,
    /// `tone`.
    pub tone: Tone,
    /// `started` (ms since the epoch).
    pub started: Option<u64>,
    /// `ended` (ms since the epoch).
    pub ended: Option<u64>,
    /// `exit`.
    pub exit: Option<i32>,
    /// `body`.
    pub body: Body,
}

impl Value for Block {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.id);
        w.string(&self.command);
        self.detail.encode(w);
        self.badges.encode(w);
        self.tone.encode(w);
        self.started.encode(w);
        self.ended.encode(w);
        self.exit.encode(w);
        self.body.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            id: r.string()?,
            command: r.string()?,
            detail: Option::decode(r)?,
            badges: Vec::decode(r)?,
            tone: Tone::decode(r)?,
            started: Option::decode(r)?,
            ended: Option::decode(r)?,
            exit: Option::decode(r)?,
            body: Body::decode(r)?,
        })
    }
}

/// `views-guest.direction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// `older`.
    Older,
    /// `newer`.
    Newer,
    /// `around`: both sides of the anchor, the anchor included.
    Around,
}

impl Value for Direction {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Older => 0,
            Self::Newer => 1,
            Self::Around => 2,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Older,
            1 => Self::Newer,
            _ => Self::Around,
        })
    }
}

/// `views-guest.page`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// `title`.
    pub title: String,
    /// `blocks`.
    pub blocks: Vec<Block>,
    /// `older`: there are older blocks.
    pub older: bool,
    /// `newer`: there are newer blocks.
    pub newer: bool,
    /// `note`.
    pub note: Option<String>,
    /// `pending`.
    pub pending: bool,
}

impl Value for Page {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.title);
        self.blocks.encode(w);
        w.bool(self.older);
        w.bool(self.newer);
        self.note.encode(w);
        w.bool(self.pending);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            title: r.string()?,
            blocks: Vec::decode(r)?,
            older: r.bool()?,
            newer: r.bool()?,
            note: Option::decode(r)?,
            pending: r.bool()?,
        })
    }
}

/// `views-guest.field-value`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldValue {
    /// `text(string)`.
    Text(String),
    /// `time(timestamp-ms)`.
    Time(u64),
    /// `duration-ms(u64)`.
    DurationMs(u64),
    /// `exit(s32)`.
    Exit(i32),
}

impl Value for FieldValue {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Text(t) => {
                w.uleb(0);
                w.string(t);
            }
            Self::Time(t) => {
                w.uleb(1);
                t.encode(w);
            }
            Self::DurationMs(d) => {
                w.uleb(2);
                d.encode(w);
            }
            Self::Exit(e) => {
                w.uleb(3);
                e.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(4)? {
            0 => Self::Text(r.string()?),
            1 => Self::Time(r.u64()?),
            2 => Self::DurationMs(r.u64()?),
            _ => Self::Exit(r.s32()?),
        })
    }
}

/// `views-guest.block-details`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockDetails {
    /// `title`.
    pub title: String,
    /// `fields`: label and value.
    pub fields: Vec<(String, FieldValue)>,
    /// `actions`: id and label.
    pub actions: Vec<(String, String)>,
}

impl Value for BlockDetails {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.title);
        self.fields.encode(w);
        self.actions.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            title: r.string()?,
            fields: Vec::decode(r)?,
            actions: Vec::decode(r)?,
        })
    }
}

/// Arguments of `views.open-view`: view, window, start.
pub type OpenViewArgs = (String, Option<u64>, ViewStart);
/// Arguments of `views.close-view`: view.
pub type CloseViewArgs = (String,);
/// Arguments of `views.invalidate`: view, source.
pub type InvalidateArgs = (String, Option<String>);
/// Result of `views.open-view`, `views.close-view` and `views.invalidate`.
pub type ViewResult = Result<(), WitError>;
/// Arguments of `views-guest.search`: view, query, next, max.
pub type SearchArgs = (String, String, Option<String>, u32);
/// Result of `views-guest.search`.
pub type SearchResult = Result<Hits, String>;
/// Arguments of `views-guest.timeline`: view, source, anchor, direction,
/// max.
pub type TimelineArgs = (String, String, Option<String>, Direction, u32);
/// Result of `views-guest.timeline`.
pub type TimelineResult = Result<Page, String>;
/// Arguments of `views-guest.details`: view, source, block.
pub type DetailsArgs = (String, String, String);
/// Result of `views-guest.details`.
pub type DetailsResult = Result<BlockDetails, String>;
/// Arguments of `views-guest.on-view-action`: view, source, block, action.
pub type OnViewActionArgs = (String, String, String, String);
/// Result of `views-guest.on-view-action`.
pub type OnViewActionResult = Result<(), String>;
/// Arguments of `views-guest.on-view-closed`: view (no result).
pub type OnViewClosedArgs = (String,);

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        assert_eq!(T::from_bytes(&v.to_bytes()), Ok(v));
    }

    fn block(body: Body) -> Block {
        Block {
            id: "b1".into(),
            command: "make".into(),
            detail: Some("/srv".into()),
            badges: vec!["root".into()],
            tone: Tone::Warning,
            started: Some(1),
            ended: None,
            exit: Some(-1),
            body,
        }
    }

    #[test]
    fn round_trips_and_refusals() {
        rt(ViewStart::Search(String::new()));
        rt(ViewStart::Timeline("s".into(), Some("b".into())));
        rt(ViewStart::Timeline("s".into(), None));
        rt(Hits {
            hits: vec![Hit {
                source: "s".into(),
                tone: Tone::Accent,
                at: Some(5),
                ..Hit::default()
            }],
            next: Some("n".into()),
            note: None,
            pending: true,
        });
        rt(block(Body::Output(Output {
            bytes: b"\x1b[31mred".to_vec(),
            cols: 80,
            cut_before: 3,
            tail: Some(OutputTail {
                skipped: 1 << 40,
                bytes: b"end".to_vec(),
            }),
        })));
        rt(block(Body::Lines(vec!["a".into(), String::new()])));
        rt(block(Body::Missing("removed".into())));
        rt(Page {
            title: "t".into(),
            blocks: vec![block(Body::Missing("m".into()))],
            older: true,
            newer: false,
            note: Some("n".into()),
            pending: false,
        });
        rt(BlockDetails {
            title: "d".into(),
            fields: vec![
                ("Command".into(), FieldValue::Text("make".into())),
                ("Started".into(), FieldValue::Time(7)),
                ("Took".into(), FieldValue::DurationMs(900)),
                ("Exit".into(), FieldValue::Exit(-130)),
            ],
            actions: vec![("copy".into(), "Copy".into())],
        });
        for d in [Direction::Older, Direction::Newer, Direction::Around] {
            rt(d);
        }
        // Unknown cases and trailing bytes are refused.
        assert!(ViewStart::from_bytes(&[2]).is_err());
        assert!(Tone::from_bytes(&[4]).is_err());
        assert!(Body::from_bytes(&[3]).is_err());
        assert!(Direction::from_bytes(&[3]).is_err());
        assert!(FieldValue::from_bytes(&[4]).is_err());
        assert!(Tone::from_bytes(&[0, 0]).is_err());
        // Every name is `<interface>.<function>` of a views interface.
        for n in names::HOST {
            assert!(n.starts_with("views."), "{n}");
        }
        for n in names::GUEST {
            assert!(n.starts_with("views-guest."), "{n}");
        }
    }
}
