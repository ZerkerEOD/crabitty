//! The output of `git status --porcelain=v2 --branch --show-stash -z`.

/// Most paths kept in [`Status::paths`]; counts are always complete.
pub const MAX_PATHS: usize = 200;
/// Longest path kept (bytes); a longer one is counted and cut.
pub const MAX_PATH: usize = 4096;

/// How one path differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Differs in the index only.
    Staged,
    /// Differs in the work tree only.
    Changed,
    /// Differs in both.
    StagedAndChanged,
    /// Not tracked.
    Untracked,
    /// Unmerged.
    Conflict,
}

/// One changed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathChange {
    /// The path as git gave it (bytes turned into text lossily).
    pub path: String,
    /// How it differs.
    pub change: Change,
    /// The two status letters as git gave them (`.M`, `A.`, `UU`, `??`).
    pub code: [u8; 2],
}

/// A parsed status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The commit `HEAD` is at; `None` before the first commit.
    pub oid: Option<String>,
    /// The branch; `None` when detached.
    pub branch: Option<String>,
    /// The branch it follows (`origin/main`), when one is set.
    pub follows: Option<String>,
    /// Commits not pushed and commits behind; `None` when nothing is
    /// followed or the followed commit is not present.
    pub ahead_behind: Option<(u32, u32)>,
    /// Stash entries.
    pub stashes: u32,
    /// Paths that differ in the index.
    pub staged: u32,
    /// Paths that differ in the work tree.
    pub changed: u32,
    /// Untracked paths.
    pub untracked: u32,
    /// Unmerged paths.
    pub conflicts: u32,
    /// The first [`MAX_PATHS`] paths, in git's order.
    pub paths: Vec<PathChange>,
}

/// Why an output was not understood.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// A record that is none of the documented kinds, or is cut short.
    Malformed(&'static str),
}

/// Parses the NUL-separated output. Unknown header lines are skipped.
pub fn parse(out: &[u8]) -> Result<Status, ParseError> {
    let mut status = Status::default();
    let mut rest = out;
    while !rest.is_empty() {
        let record = string(&mut rest)?;
        match record.split_first() {
            Some((b'#', header)) => read_header(&mut status, header)?,
            // Kind, letters, submodule, three modes, two object names.
            Some((b'1', _)) => {
                let (code, path) = entry(record, 8)?;
                tracked(&mut status, code, path)?;
            }
            // The same with a score, and the old path as a string of its
            // own.
            Some((b'2', _)) => {
                let (code, path) = entry(record, 9)?;
                if string(&mut rest)?.is_empty() {
                    return Err(ParseError::Malformed("a renamed path without its old path"));
                }
                tracked(&mut status, code, path)?;
            }
            // Kind, letters, submodule, four modes, three object names.
            Some((b'u', _)) => {
                let (code, path) = entry(record, 10)?;
                status.conflicts = status.conflicts.saturating_add(1);
                keep(&mut status, path, Change::Conflict, code);
            }
            Some((b'?', tail)) => {
                let path = own_path(tail)?;
                status.untracked = status.untracked.saturating_add(1);
                keep(&mut status, path, Change::Untracked, *b"??");
            }
            // Ignored paths come only when asked for.
            Some((b'!', tail)) => {
                own_path(tail)?;
            }
            _ => return Err(ParseError::Malformed("a record of an unknown kind")),
        }
    }
    Ok(status)
}

/// Takes the next NUL-ended string.
fn string<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8], ParseError> {
    let end = rest
        .iter()
        .position(|b| *b == 0)
        .ok_or(ParseError::Malformed("the output is cut short"))?;
    let (head, tail) = rest.split_at(end);
    *rest = &tail[1..];
    Ok(head)
}

/// The path after `? ` or `! `.
fn own_path(tail: &[u8]) -> Result<&[u8], ParseError> {
    match tail.strip_prefix(b" ") {
        Some(path) if !path.is_empty() => Ok(path),
        _ => Err(ParseError::Malformed("a record without a path")),
    }
}

/// The letters and the path of a record with `fields` fields before its
/// path (the path may hold spaces).
fn entry(record: &[u8], fields: usize) -> Result<([u8; 2], &[u8]), ParseError> {
    let mut parts = record.splitn(fields + 1, |b| *b == b' ');
    let kind = parts.next().unwrap_or_default();
    let code = parts.next().unwrap_or_default();
    let path = parts.nth(fields - 2).unwrap_or_default();
    if kind.len() != 1 || path.is_empty() {
        return Err(ParseError::Malformed("a record with too few fields"));
    }
    match code {
        &[x, y] if [x, y].iter().all(|c| *c == b'.' || c.is_ascii_uppercase()) => {
            Ok(([x, y], path))
        }
        _ => Err(ParseError::Malformed("status letters that are none")),
    }
}

/// Counts and keeps a tracked path.
fn tracked(status: &mut Status, code: [u8; 2], path: &[u8]) -> Result<(), ParseError> {
    let change = match (code[0] != b'.', code[1] != b'.') {
        (true, true) => Change::StagedAndChanged,
        (true, false) => Change::Staged,
        (false, true) => Change::Changed,
        (false, false) => return Err(ParseError::Malformed("a changed path without a change")),
    };
    if change != Change::Changed {
        status.staged = status.staged.saturating_add(1);
    }
    if change != Change::Staged {
        status.changed = status.changed.saturating_add(1);
    }
    keep(status, path, change, code);
    Ok(())
}

fn keep(status: &mut Status, path: &[u8], change: Change, code: [u8; 2]) {
    if status.paths.len() >= MAX_PATHS {
        return;
    }
    let mut text = String::from_utf8_lossy(&path[..path.len().min(MAX_PATH)]).into_owned();
    // Bytes that are not text grow when they are replaced.
    text.truncate(text.floor_char_boundary(MAX_PATH));
    status.paths.push(PathChange {
        path: text,
        change,
        code,
    });
}

/// Reads one header (the record without its `#`).
fn read_header(status: &mut Status, header: &[u8]) -> Result<(), ParseError> {
    let header = header.strip_prefix(b" ").unwrap_or(header);
    let (name, value) = match header.iter().position(|b| *b == b' ') {
        Some(i) => (&header[..i], &header[i + 1..]),
        None => (header, &header[header.len()..]),
    };
    let text = || String::from_utf8_lossy(value).into_owned();
    match name {
        b"branch.oid" => {
            status.oid = match text() {
                t if t == "(initial)" => None,
                t if crate::find::is_oid(&t) => Some(t),
                _ => return Err(ParseError::Malformed("a commit that is no object name")),
            };
        }
        b"branch.head" => status.branch = Some(text()).filter(|t| t != "(detached)"),
        b"branch.upstream" => status.follows = Some(text()).filter(|t| !t.is_empty()),
        b"branch.ab" => status.ahead_behind = ahead_behind(&text())?,
        b"stash" => {
            status.stashes = text()
                .parse()
                .map_err(|_| ParseError::Malformed("a stash count that is no number"))?;
        }
        _ => {}
    }
    Ok(())
}

/// `+2 -1`; `+? -?` when git was told not to count.
fn ahead_behind(value: &str) -> Result<Option<(u32, u32)>, ParseError> {
    if value == "+? -?" {
        return Ok(None);
    }
    let number = |s: &str, sign: char| s.strip_prefix(sign)?.parse::<u32>().ok();
    value
        .split_once(' ')
        .and_then(|(a, b)| Some((number(a, '+')?, number(b, '-')?)))
        .map(Some)
        .ok_or(ParseError::Malformed("ahead and behind are no numbers"))
}
