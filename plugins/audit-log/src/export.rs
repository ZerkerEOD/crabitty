//! The background session service's records in a session window's export
//! (PROTOCOL.md op 10 `Export`, FORMAT.md 1.1).
//!
//! In a session window the record list shows the service's records beside
//! the window's own; an export holds both. The window asks the service for
//! its chain's bytes a page at a time ([`page`] on the serving side), and
//! writes them after its own part behind one line that marks them
//! ([`part_header`]): `{"audit_export_part":1,"source":"session
//! service",…}`. The bytes are the chain's lines exactly as the service
//! keeps them, so the part verifies as an export of that chain
//! ([`split_parts`] for `audit-log verify`). Nothing else of the service
//! travels: no stored output, no recording.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

use crate::log::{SegmentName, segments};
use crate::query::QueryError;
use crate::store::{DirStore, Store};

/// The most bytes of the chain one answer carries.
pub const MAX_PART_BYTES: usize = 40 << 10;
/// The longest chain name a part names.
pub const MAX_CHAIN: usize = 64;
/// The longest cursor.
pub const MAX_CURSOR: usize = 64;
/// How the marking line of the service's part starts.
pub const PART_START: &[u8] = b"{\"audit_export_part\":";
/// What the marking line says the part is: the record list's mark.
pub const SERVICE_SOURCE: &str = "session service";

/// One page of a chain's bytes (the answer to `Export`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportPart {
    /// The chain's folder name.
    pub chain: String,
    /// The chain's bytes from the request's cursor on, ending at a line's
    /// end unless one line is longer than a page.
    pub bytes: Vec<u8>,
    /// Where the next page starts; `None`: this was the last.
    pub next: Option<String>,
    /// Older segments were left out to fit the export's size.
    pub cut: bool,
}

impl Value for ExportPart {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.chain);
        Writer::len(w, self.bytes.len());
        w.extend_from_slice(&self.bytes);
        self.next.encode(w);
        self.cut.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let chain = r.string()?;
        if !chain_name_ok(&chain) {
            return Err(ValueError("bad chain name"));
        }
        let n = r.len(1)?;
        if n > MAX_PART_BYTES {
            return Err(ValueError("part over its bound"));
        }
        let mut bytes = Vec::with_capacity(n);
        for _ in 0..n {
            bytes.push(r.byte()?);
        }
        let next = Option::<String>::decode(r)?;
        if next.as_ref().is_some_and(|c| c.len() > MAX_CURSOR) {
            return Err(ValueError("cursor over its bound"));
        }
        Ok(Self {
            chain,
            bytes,
            next,
            cut: bool::decode(r)?,
        })
    }
}

/// Whether `name` is a chain folder's name as a part may name it: 1 to
/// [`MAX_CHAIN`] bytes of ASCII letters, digits and `@`, `-`, `_`, `.`
/// (written into the marking line as it is).
#[must_use]
pub fn chain_name_ok(name: &str) -> bool {
    (1..=MAX_CHAIN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'-' | b'_' | b'.'))
}

/// The cursor of a page: the segment's index and the byte in it.
fn cursor_of(c: &str) -> Option<(u64, u64)> {
    let (i, o) = c.strip_prefix('s')?.split_once(':')?;
    Some((i.parse().ok()?, o.parse().ok()?))
}

/// A page of the chain `chain` of the data folder `data`: its segments in
/// order from the oldest one that still fits `limit` bytes with every
/// newer one (as a window's own export keeps its newest segments), at
/// most `max` bytes (1 to [`MAX_PART_BYTES`]) from `cursor` (`None`: the
/// start).
///
/// # Errors
/// A chain name that is not one, a cursor that is not one of its pages,
/// and the folder's own errors.
pub fn page(
    data: &Path,
    chain: &str,
    cursor: Option<&str>,
    max: usize,
    limit: usize,
) -> Result<ExportPart, QueryError> {
    if !chain_name_ok(chain) {
        return Err(QueryError::Invalid("not a chain of this log".into()));
    }
    let dir = data.join(chain);
    let store = DirStore::open_existing(&dir)?;
    let segs: Vec<SegmentName> = segments(&store)?;
    let max = max.clamp(1, MAX_PART_BYTES);
    // The newest segments that fit, as `Log::read_all` keeps them.
    let mut first = segs.len();
    let mut total = 0usize;
    for (i, s) in segs.iter().enumerate().rev() {
        let n = usize::try_from(store.len(&s.file())?).unwrap_or(usize::MAX);
        if total.saturating_add(n) > limit && first < segs.len() {
            break;
        }
        total = total.saturating_add(n);
        first = i;
    }
    let cut = first > 0;
    let (mut at, mut off) = match cursor {
        None => match segs.get(first) {
            Some(s) => (s.index, 0),
            None => {
                return Ok(ExportPart {
                    chain: chain.to_owned(),
                    cut,
                    ..ExportPart::default()
                });
            }
        },
        Some(c) => {
            cursor_of(c).ok_or_else(|| QueryError::Invalid("not a page of this export".into()))?
        }
    };
    let mut bytes = Vec::new();
    let mut pos = segs.iter().position(|s| s.index >= at);
    while let Some(i) = pos {
        let s = &segs[i];
        if s.index != at {
            at = s.index;
            off = 0;
        }
        let mut f = std::fs::File::open(dir.join(s.file()))?;
        let len = f.metadata()?.len();
        if off < len {
            f.seek(SeekFrom::Start(off))?;
            let want = (max - bytes.len()) as u64;
            let mut got = Vec::new();
            f.take(want).read_to_end(&mut got)?;
            off += got.len() as u64;
            bytes.extend_from_slice(&got);
        }
        if bytes.len() >= max {
            break;
        }
        pos = (i + 1 < segs.len()).then_some(i + 1);
        if let Some(j) = pos {
            at = segs[j].index;
            off = 0;
        }
    }
    // A page ends at a line's end, so the last one never holds half a
    // record still being written; one line longer than a page goes whole
    // over several.
    if let Some(end) = bytes.iter().rposition(|&b| b == b'\n')
        && end + 1 < bytes.len()
    {
        let back = (bytes.len() - end - 1) as u64;
        bytes.truncate(end + 1);
        off -= back.min(off);
    }
    let more = segs
        .iter()
        .any(|s| s.index > at || (s.index == at && dir_len(&dir, s) > off));
    Ok(ExportPart {
        chain: chain.to_owned(),
        bytes,
        next: more.then(|| format!("s{at}:{off}")),
        cut,
    })
}

fn dir_len(dir: &Path, s: &SegmentName) -> u64 {
    std::fs::metadata(dir.join(s.file())).map_or(0, |m| m.len())
}

/// The line that marks the service's part of an export: its source, its
/// chain and whether older segments were left out. `chain` must pass
/// [`chain_name_ok`] (it is written as it is); another name is written as
/// `unknown`.
#[must_use]
pub fn part_header(chain: &str, cut: bool) -> String {
    let chain = if chain_name_ok(chain) {
        chain
    } else {
        "unknown"
    };
    format!(
        "{{\"audit_export_part\":1,\"source\":\"{SERVICE_SOURCE}\",\"chain\":\"{chain}\",\"cut\":{cut}}}"
    )
}

/// An export split at the lines that mark parts of another log: the
/// window's own part, then each marked part's source and chain (from its
/// marking line, `?` when that line cannot be read) and its lines.
#[must_use]
pub fn split_parts(data: &[u8]) -> (&[u8], Vec<(String, &[u8])>) {
    let mut starts = Vec::new();
    let mut at = 0;
    for line in data.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(PART_START) {
            starts.push(at);
        }
        at += line.len();
    }
    let Some(&first) = starts.first() else {
        return (data, Vec::new());
    };
    let mut parts = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(data.len());
        let chunk = &data[s..end];
        let nl = chunk
            .iter()
            .position(|&b| b == b'\n')
            .map_or(chunk.len(), |i| i + 1);
        let (head, body) = chunk.split_at(nl);
        let name = serde_json::from_slice::<serde_json::Value>(head.trim_ascii_end())
            .ok()
            .and_then(|j| {
                let source = j.get("source")?.as_str()?.to_owned();
                let chain = j.get("chain")?.as_str()?.to_owned();
                Some(format!("{source} ({chain})"))
            })
            .unwrap_or_else(|| "?".to_owned());
        parts.push((name, body));
    }
    (&data[..first], parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(test: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("audit-export-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("log2@0123456789abcdef")).unwrap();
        d
    }

    fn write(d: &Path, index: u64, lines: &[&str]) {
        let name = SegmentName { index, day: 20_000 }.file();
        let mut b = Vec::new();
        for l in lines {
            b.extend_from_slice(l.as_bytes());
            b.push(b'\n');
        }
        std::fs::write(d.join("log2@0123456789abcdef").join(name), b).unwrap();
    }

    fn all(d: &Path, max: usize, limit: usize) -> (Vec<u8>, bool, usize) {
        let mut out = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        let mut cut = false;
        loop {
            let p = page(d, "log2@0123456789abcdef", cursor.as_deref(), max, limit).unwrap();
            pages += 1;
            cut |= p.cut;
            out.extend_from_slice(&p.bytes);
            match p.next {
                Some(n) => cursor = Some(n),
                None => break,
            }
            assert!(pages < 10_000);
        }
        (out, cut, pages)
    }

    #[test]
    fn pages_give_the_chain_byte_for_byte_ending_at_lines() {
        let d = folder("pages");
        write(&d, 1, &["{\"seq\":1}", "{\"seq\":2}"]);
        write(
            &d,
            2,
            &["{\"seq\":3,\"x\":\"a longer line\"}", "{\"seq\":4}"],
        );
        let want = b"{\"seq\":1}\n{\"seq\":2}\n{\"seq\":3,\"x\":\"a longer line\"}\n{\"seq\":4}\n";
        for max in [1, 7, 12, 30, 1 << 20] {
            let (got, cut, _) = all(&d, max, 1 << 30);
            assert_eq!(got, want, "pages of {max}");
            assert!(!cut);
        }
        // A limit keeps the newest segments, and says so.
        let (got, cut, _) = all(&d, 1 << 10, 40);
        assert_eq!(got, b"{\"seq\":3,\"x\":\"a longer line\"}\n{\"seq\":4}\n");
        assert!(cut);
        // A chain name that is not one, a cursor that is not one.
        assert!(page(&d, "../x", None, 10, 100).is_err());
        assert!(page(&d, "log2@0123456789abcdef", Some("x1"), 10, 100).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_part_round_trips_and_its_bounds_hold() {
        let p = ExportPart {
            chain: "log2@0123456789abcdef".into(),
            bytes: b"{\"seq\":1}\n".to_vec(),
            next: Some("s1:10".into()),
            cut: true,
        };
        assert_eq!(ExportPart::from_bytes(&p.to_bytes()).unwrap(), p);
        let big = ExportPart {
            bytes: vec![b'x'; MAX_PART_BYTES + 1],
            ..p.clone()
        };
        assert!(ExportPart::from_bytes(&big.to_bytes()).is_err());
        let bad = ExportPart {
            chain: "log2\"}".into(),
            ..p
        };
        assert!(ExportPart::from_bytes(&bad.to_bytes()).is_err());
    }

    #[test]
    fn an_export_splits_at_its_marked_parts() {
        let own = b"{\"seq\":1}\n{\"seq\":2}\n";
        let mut file = own.to_vec();
        file.extend_from_slice(part_header("log2@0123456789abcdef", false).as_bytes());
        file.push(b'\n');
        file.extend_from_slice(b"{\"seq\":9}\n");
        let (main, parts) = split_parts(&file);
        assert_eq!(main, own);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].0, "session service (log2@0123456789abcdef)");
        assert_eq!(parts[0].1, b"{\"seq\":9}\n");
        // Without a marked part the file is the window's own.
        assert_eq!(split_parts(own), (&own[..], Vec::new()));
        // A chain name that could break the line is not written.
        assert!(part_header("a\"b", true).contains("\"chain\":\"unknown\""));
    }
}
