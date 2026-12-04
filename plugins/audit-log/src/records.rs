//! The record list over the `audit` channel (PROTOCOL.md, op 9 `Records`).
//!
//! The serving side's [`Lister`] answers a page of the rows its own record
//! list would show for a filter ([`pager::page`] over every chain of its
//! data folder), a page at a time, within the answer's budget. The window's
//! side puts the service's rows and its own into one list in time order
//! with [`merge`]. Only the list's words travel: no stored output, no
//! recording, nothing the list in an ordinary window would not show.

use std::collections::VecDeque;
use std::path::Path;

use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

use crate::clock::LocalTime;
use crate::pager::{self, Cursor, PAGE_ROWS, RowId};
use crate::query::{self, QueryError};
use crate::service::Filter;
use crate::store::DirStore;
use crate::verify::Place;
use crate::wit::{ListRow, Tone};

/// Most rows of one answer.
pub const MAX_ROWS: usize = PAGE_ROWS;
/// Longest title and detail (bytes).
pub const MAX_LINE: usize = 512;
/// Longest group heading (bytes).
pub const MAX_GROUP: usize = 64;
/// Most badges of a row.
pub const MAX_BADGES: usize = 8;
/// Longest badge (bytes).
pub const MAX_BADGE: usize = 32;
/// Longest text filter (bytes).
pub const MAX_TEXT: usize = 256;
/// Lists whose state the server keeps for their next pages.
pub const MAX_LISTS: usize = 16;
/// The sentence of a page whose state is no longer kept.
pub const PAGE_GONE: &str = "This page of the list is no longer kept. Open the list again.";

/// A row of the list as the protocol carries it: the row and the time
/// the list sorts it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowAt {
    /// Milliseconds since the Unix epoch.
    pub at: u64,
    /// The row; its id names a record of the server's log.
    pub row: ListRow,
}

/// An answer to `Records`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordsPage {
    /// Newest first.
    pub rows: Vec<RowAt>,
    /// The cursor of the next (older) page.
    pub next: Option<String>,
}

fn tone_byte(t: Tone) -> u8 {
    match t {
        Tone::Normal => 0,
        Tone::Accent => 1,
        Tone::Warning => 2,
        Tone::Error => 3,
    }
}

fn s_max(r: &mut Reader<'_>, max: usize) -> Result<String, ValueError> {
    let s = r.string()?;
    if s.len() > max {
        return Err(ValueError("string over its bound"));
    }
    Ok(s)
}

fn os_max(r: &mut Reader<'_>, max: usize) -> Result<Option<String>, ValueError> {
    Ok(if r.option_tag()? {
        Some(s_max(r, max)?)
    } else {
        None
    })
}

impl Value for RowAt {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.row.id);
        self.at.encode(w);
        w.string(&self.row.title);
        self.row.detail.encode(w);
        self.row.group.encode(w);
        self.row.badges.encode(w);
        w.byte(tone_byte(self.row.tone));
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let id = s_max(r, query::MAX_ROW_ID)?;
        if RowId::parse(&id).is_none() {
            return Err(ValueError("bad row id"));
        }
        let at = r.u64()?;
        let title = s_max(r, MAX_LINE)?;
        let detail = os_max(r, MAX_LINE)?;
        let group = os_max(r, MAX_GROUP)?;
        let n = r.len(1)?;
        if n > MAX_BADGES {
            return Err(ValueError("too many badges"));
        }
        let mut badges = Vec::with_capacity(n);
        for _ in 0..n {
            badges.push(s_max(r, MAX_BADGE)?);
        }
        let tone = match r.byte()? {
            0 => Tone::Normal,
            1 => Tone::Accent,
            2 => Tone::Warning,
            3 => Tone::Error,
            _ => return Err(ValueError("bad tone")),
        };
        Ok(Self {
            at,
            row: ListRow {
                id,
                title,
                detail,
                group,
                badges,
                tone,
            },
        })
    }
}

impl Value for RecordsPage {
    fn encode(&self, w: &mut Vec<u8>) {
        Writer::len(w, self.rows.len());
        for r in &self.rows {
            r.encode(w);
        }
        self.next.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let n = r.len(1)?;
        if n > MAX_ROWS {
            return Err(ValueError("list over its bound"));
        }
        let mut rows = Vec::with_capacity(n.min(64));
        for _ in 0..n {
            rows.push(RowAt::decode(r)?);
        }
        Ok(Self {
            rows,
            next: os_max(r, query::MAX_CURSOR)?,
        })
    }
}

/// Writes the list's filter as the protocol carries it.
pub fn encode_filter(f: &Filter, w: &mut Vec<u8>) {
    f.from.encode(w);
    f.to.encode(w);
    w.byte(match f.exit.as_str() {
        "ok" => 1,
        "failed" => 2,
        _ => 0,
    });
    f.pane.encode(w);
    w.string(&f.text);
    w.bool(f.checkpoints);
    w.bool(f.housekeeping);
}

/// Reads the list's filter, every field bounded.
pub fn decode_filter(r: &mut Reader<'_>) -> Result<Filter, ValueError> {
    let from = Option::<u64>::decode(r)?;
    let to = Option::<u64>::decode(r)?;
    let exit = match r.byte()? {
        0 => String::new(),
        1 => "ok".to_owned(),
        2 => "failed".to_owned(),
        _ => return Err(ValueError("bad exit filter")),
    };
    Ok(Filter {
        from,
        to,
        exit,
        pane: Option::<u64>::decode(r)?,
        text: s_max(r, MAX_TEXT)?,
        checkpoints: r.bool()?,
        housekeeping: r.bool()?,
    })
}

/// A row cut to the protocol's bounds (the server's side).
pub fn bounded(mut row: ListRow) -> ListRow {
    row.title = crate::record::clip(&row.title, MAX_LINE);
    row.detail = row.detail.map(|d| crate::record::clip(&d, MAX_LINE));
    row.group = row.group.map(|g| crate::record::clip(&g, MAX_GROUP));
    row.badges.truncate(MAX_BADGES);
    for b in &mut row.badges {
        *b = crate::record::clip(b, MAX_BADGE);
    }
    row
}

/// A row from another log with every string cleaned of control and
/// bidirectional characters (the reading side: the server is not trusted).
pub fn cleaned(mut row: ListRow) -> ListRow {
    row.title = query::clean(&row.title, MAX_LINE);
    row.detail = row.detail.map(|d| query::clean(&d, MAX_LINE));
    row.group = row.group.map(|g| query::clean(&g, MAX_GROUP));
    for b in &mut row.badges {
        *b = query::clean(b, MAX_BADGE);
    }
    row
}

// ------------------------------------------------------------- the server

/// One list being read: where the pager goes on, and the rows built and
/// not sent yet.
#[derive(Clone, Debug)]
struct Saved {
    filter: Filter,
    cursor: Option<Cursor>,
    buf: VecDeque<(u64, ListRow)>,
    done: bool,
}

/// What a `Records` question needs besides its own fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListCtx {
    /// The serving instance's chain and its `session start` sequence
    /// number (its run shows "Running since").
    pub running: Option<(String, u64)>,
    /// Now (ms), for "Today".
    pub now: u64,
}

/// The serving side: pages of the record list, with the state of each
/// list kept for its next page.
#[derive(Debug, Default)]
pub struct Lister {
    lists: VecDeque<(u64, Saved)>,
    next: u64,
    local: Option<LocalTime>,
    foreign_v1: Option<Vec<(Place, Place)>>,
}

impl Lister {
    /// Writes times in `local` (tests).
    pub fn with_local_time(local: LocalTime) -> Self {
        Self {
            local: Some(local),
            ..Self::default()
        }
    }

    /// A page of the rows the record list over the data folder `data`
    /// shows for `filter`, from `cursor` (`None`: the newest), at most
    /// `limit` rows (1 to 500) and `bytes` bytes of rows as the protocol
    /// encodes them (at least one row).
    pub fn page(
        &mut self,
        data: &Path,
        filter: &Filter,
        cursor: Option<&str>,
        limit: usize,
        bytes: usize,
        ctx: &ListCtx,
    ) -> Result<RecordsPage, QueryError> {
        let limit = limit.clamp(1, MAX_ROWS);
        let mut saved = match cursor {
            None => Saved {
                filter: filter.clone(),
                cursor: None,
                buf: VecDeque::new(),
                done: false,
            },
            Some(c) => {
                let n = c
                    .strip_prefix('l')
                    .and_then(|n| n.parse::<u64>().ok())
                    .ok_or(QueryError::PageGone)?;
                let s = self
                    .lists
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, s)| s.clone())
                    .ok_or(QueryError::PageGone)?;
                if s.filter != *filter {
                    return Err(QueryError::Invalid(
                        "the filter is not the one this list was started with".into(),
                    ));
                }
                s
            }
        };
        if saved.buf.len() < limit && !saved.done {
            let local = self.local.get_or_insert_with(LocalTime::system).clone();
            let foreign = self
                .foreign_v1
                .get_or_insert_with(|| pager::foreign_of_v1(data))
                .clone();
            let names = match crate::folder::chains(data) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(e.into()),
            };
            let stores: Vec<(String, DirStore)> = names
                .into_iter()
                .filter_map(|n| Some((n.clone(), DirStore::open_existing(&data.join(&n)).ok()?)))
                .collect();
            let chains: Vec<pager::Chain<'_>> = stores
                .iter()
                .map(|(n, st)| pager::Chain {
                    name: n,
                    store: st,
                    foreign: if n == crate::folder::V1_CHAIN {
                        foreign.as_slice()
                    } else {
                        &[]
                    },
                })
                .collect();
            let view = pager::View {
                filter: &saved.filter,
                local: &local,
                now: ctx.now,
                running: ctx.running.as_ref().map(|(c, s)| (c.as_str(), *s)),
            };
            let p = pager::page(&chains, saved.cursor.as_ref(), &view, PAGE_ROWS)?;
            saved
                .buf
                .extend(p.times.into_iter().zip(p.rows.into_iter().map(bounded)));
            saved.done = p.next.is_none();
            saved.cursor = p.next;
        }
        let mut rows = Vec::new();
        let mut used = 0usize;
        while rows.len() < limit {
            let Some((at, row)) = saved.buf.front() else {
                break;
            };
            let r = RowAt {
                at: *at,
                row: row.clone(),
            };
            let n = r.to_bytes().len();
            if !rows.is_empty() && used + n > bytes {
                break;
            }
            used += n;
            rows.push(r);
            saved.buf.pop_front();
        }
        let next = (!saved.buf.is_empty() || !saved.done).then(|| {
            self.next += 1;
            let k = self.next;
            self.lists.push_back((k, saved));
            while self.lists.len() > MAX_LISTS {
                self.lists.pop_front();
            }
            format!("l{k}")
        });
        Ok(RecordsPage { rows, next })
    }
}

// ----------------------------------------------------------- the window

/// One log's place in the merged list: where its next fetch starts, the
/// rows fetched and not shown, whether nothing more is to come.
#[derive(Clone, Debug, PartialEq)]
pub struct Part<C> {
    /// The next fetch's cursor (`None`: the newest).
    pub cursor: Option<C>,
    /// Fetched, not shown yet, newest first.
    pub buf: VecDeque<(u64, ListRow)>,
    /// Nothing more to fetch.
    pub done: bool,
}

impl<C> Default for Part<C> {
    fn default() -> Self {
        Self {
            cursor: None,
            buf: VecDeque::new(),
            done: false,
        }
    }
}

impl<C> Part<C> {
    /// Whether rows are left to show or fetch.
    pub fn more(&self) -> bool {
        !self.buf.is_empty() || !self.done
    }
}

/// What a fetch of one log gave.
#[derive(Clone, Debug, PartialEq)]
pub enum Fetch<C> {
    /// Rows, newest first, and the next page's cursor (`None`: the last).
    Got(Vec<(u64, ListRow)>, Option<C>),
    /// Asked; not here yet.
    Loading,
    /// It cannot be read (one sentence, maybe empty).
    Failed(String),
}

/// How the other log's part of a merged page stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OtherState {
    /// Its rows are in (or it has none left).
    Done,
    /// Still loading: the page shows the rows merged so far, then this
    /// log's own rows.
    Loading,
    /// It cannot be read.
    Failed(String),
}

/// A row of a merged page and whether it is the other log's.
pub type Merged = (bool, ListRow);

fn refill<C>(p: &mut Part<C>, fetch: &mut impl FnMut(Option<&C>) -> Fetch<C>) -> OtherState {
    // A fetch that gives no rows and a cursor again is asked once more at
    // most: a page of only filtered-out records is empty.
    for _ in 0..4 {
        if !p.buf.is_empty() || p.done {
            return OtherState::Done;
        }
        match fetch(p.cursor.as_ref()) {
            Fetch::Got(rows, next) => {
                p.buf.extend(rows);
                p.done = next.is_none();
                p.cursor = next;
            }
            Fetch::Loading => return OtherState::Loading,
            Fetch::Failed(s) => return OtherState::Failed(s),
        }
    }
    OtherState::Done
}

/// One page of the merged list, newest first, at most `limit` rows: this
/// log's rows and the other log's, by time (this log's first at the same
/// time). Takes from the parts what it shows; the parts are then where the
/// next page starts (meaningful when the state is not `Loading`).
///
/// While the other log loads, the rows merged so far come first, then this
/// log's own rows in their order, so the list is usable; once it answers,
/// the same parts give the whole page. When it fails, this log's rows alone.
pub fn merge<A, B>(
    own: &mut Part<A>,
    other: &mut Part<B>,
    limit: usize,
    mut fetch_own: impl FnMut(Option<&A>) -> Fetch<A>,
    mut fetch_other: impl FnMut(Option<&B>) -> Fetch<B>,
) -> (Vec<Merged>, OtherState) {
    let mut out: Vec<Merged> = Vec::new();
    let mut state = OtherState::Done;
    while out.len() < limit {
        // This log's own failures end its part (its page says nothing).
        if refill(own, &mut fetch_own) != OtherState::Done {
            own.done = true;
            own.buf.clear();
        }
        if state == OtherState::Done {
            state = refill(other, &mut fetch_other);
        }
        if state == OtherState::Loading && other.buf.is_empty() {
            break;
        }
        let o = if matches!(state, OtherState::Failed(_)) {
            None
        } else {
            other.buf.front().map(|(t, _)| *t)
        };
        let l = own.buf.front().map(|(t, _)| *t);
        let take_own = match (l, o) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(b)) => a >= b,
        };
        let next = if take_own {
            own.buf.pop_front()
        } else {
            other.buf.pop_front()
        };
        if let Some((_, row)) = next {
            out.push((!take_own, row));
        }
    }
    if state == OtherState::Loading {
        while out.len() < limit {
            if refill(own, &mut fetch_own) != OtherState::Done {
                break;
            }
            let Some((_, row)) = own.buf.pop_front() else {
                break;
            };
            out.push((false, row));
        }
    }
    (out, state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> ListRow {
        ListRow {
            id: id.into(),
            title: id.into(),
            detail: None,
            group: None,
            badges: Vec::new(),
            tone: Tone::Normal,
        }
    }

    /// Pages of `rows` (newest first), `n` at a time, cursors the index.
    fn pages(rows: &[u64], n: usize) -> impl FnMut(Option<&usize>) -> Fetch<usize> + '_ {
        move |c| {
            let at = c.copied().unwrap_or(0);
            let end = (at + n).min(rows.len());
            let got = rows[at..end]
                .iter()
                .map(|t| (*t, row(&format!("{t}"))))
                .collect();
            Fetch::Got(got, (end < rows.len()).then_some(end))
        }
    }

    fn ids(v: &[Merged]) -> Vec<(bool, String)> {
        v.iter().map(|(o, r)| (*o, r.id.clone())).collect()
    }

    #[test]
    fn merges_two_logs_by_time_across_their_pages() {
        let own_rows = [90, 70, 50, 30, 10];
        let other_rows = [100, 80, 60, 40, 20];
        let mut own = Part::<usize>::default();
        let mut other = Part::<usize>::default();
        let (p1, st) = merge(
            &mut own,
            &mut other,
            4,
            pages(&own_rows, 2),
            pages(&other_rows, 3),
        );
        assert_eq!(st, OtherState::Done);
        assert_eq!(
            ids(&p1),
            [(true, "100"), (false, "90"), (true, "80"), (false, "70")]
                .map(|(o, s)| (o, s.to_owned()))
        );
        let (p2, _) = merge(
            &mut own,
            &mut other,
            10,
            pages(&own_rows, 2),
            pages(&other_rows, 3),
        );
        assert_eq!(
            ids(&p2),
            [
                (true, "60"),
                (false, "50"),
                (true, "40"),
                (false, "30"),
                (true, "20"),
                (false, "10")
            ]
            .map(|(o, s)| (o, s.to_owned()))
        );
        assert!(!own.more() && !other.more());
    }

    #[test]
    fn while_the_other_log_loads_the_own_rows_show_after_the_merged_ones() {
        let own_rows = [90, 70, 50];
        let mut own = Part::<usize>::default();
        let mut other = Part::<usize> {
            buf: [(80, row("80"))].into_iter().collect(),
            cursor: Some(1),
            done: false,
        };
        let (p, st) = merge(&mut own, &mut other, 10, pages(&own_rows, 10), |_| {
            Fetch::Loading
        });
        assert_eq!(st, OtherState::Loading);
        // 90 and 80 are known to be the newest; 70 and 50 follow as this
        // log's own rows.
        assert_eq!(
            ids(&p),
            [(false, "90"), (true, "80"), (false, "70"), (false, "50")]
                .map(|(o, s)| (o, s.to_owned()))
        );
    }

    #[test]
    fn a_failing_other_log_leaves_the_own_rows() {
        let own_rows = [90, 70];
        let mut own = Part::<usize>::default();
        let mut other = Part::<usize>::default();
        let (p, st) = merge(&mut own, &mut other, 10, pages(&own_rows, 1), |_| {
            Fetch::Failed("gone".into())
        });
        assert_eq!(st, OtherState::Failed("gone".into()));
        assert_eq!(
            ids(&p),
            [(false, "90"), (false, "70")].map(|(o, s)| (o, s.to_owned()))
        );
    }

    #[test]
    fn rows_and_filters_round_trip_within_their_bounds() {
        let r = RowAt {
            at: 7,
            row: ListRow {
                id: "local|log2|3|17".into(),
                title: "make".into(),
                detail: Some("13:12 \u{b7} exit 0".into()),
                group: Some("Today".into()),
                badges: vec!["Exit 1".into()],
                tone: Tone::Error,
            },
        };
        let p = RecordsPage {
            rows: vec![r.clone()],
            next: Some("l3".into()),
        };
        assert_eq!(RecordsPage::from_bytes(&p.to_bytes()).unwrap(), p);
        // A row id that names no position of a log is refused.
        let mut bad = r.clone();
        bad.row.id = "../etc".into();
        assert!(RowAt::from_bytes(&bad.to_bytes()).is_err());
        // A title over its bound is refused.
        let mut long = r;
        long.row.title = "x".repeat(MAX_LINE + 1);
        assert!(RowAt::from_bytes(&long.to_bytes()).is_err());
        let f = Filter {
            from: Some(1),
            to: None,
            exit: "failed".into(),
            pane: Some(3),
            text: "make".into(),
            checkpoints: true,
            housekeeping: false,
        };
        let mut w = Vec::new();
        encode_filter(&f, &mut w);
        let mut rd = Reader::new(&w);
        assert_eq!(decode_filter(&mut rd).unwrap(), f);
        rd.finish().unwrap();
    }

    #[test]
    fn bounded_and_cleaned_rows_fit_the_protocol() {
        let r = ListRow {
            id: "local|log2|1|2".into(),
            title: "t\u{202e}x".repeat(400),
            detail: Some("d\u{7}".into()),
            group: Some("g".repeat(100)),
            badges: (0..12).map(|i| format!("{i}").repeat(40)).collect(),
            tone: Tone::Normal,
        };
        let b = bounded(r.clone());
        assert!(b.title.len() <= MAX_LINE);
        assert!(b.group.as_deref().is_some_and(|g| g.len() <= MAX_GROUP));
        assert_eq!(b.badges.len(), MAX_BADGES);
        assert!(b.badges.iter().all(|x| x.len() <= MAX_BADGE));
        let c = cleaned(b);
        assert!(!c.title.contains('\u{202e}'));
        assert_eq!(c.detail.as_deref(), Some("d"));
    }
}
