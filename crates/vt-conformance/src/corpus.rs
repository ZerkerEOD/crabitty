//! The differential corpus: one directory per case holding `case.toml`
//! (metadata and byte-offset events) and `stream.bin` (the exact bytes a
//! program wrote to the terminal). Format from due-diligence report 18.
//!
//! ```toml
//! schema = 1
//! id = "basic/plain-text"
//! description = "..."
//! cols = 20
//! rows = 5
//! provenance = "hand-written from ECMA-48 ..."
//! licence = "Apache-2.0"
//! tags = ["text"]
//! oracle = true            # compare against the oracle
//!
//! [[event]]                # optional; a checkpoint named "end" is implied
//! at = 12                  # byte offset into stream.bin
//! kind = "checkpoint"      # checkpoint | resize
//! name = "after-hello"
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::BoxError;

/// Largest stream accepted for a committed case (report 18: under 1 MiB).
pub const MAX_STREAM: usize = 1024 * 1024;

/// The corpus shipped in this crate.
pub fn default_corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus")
}

/// Kind of a corpus event.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// Compare full snapshots here.
    Checkpoint,
    /// Resize both engines to `cols` x `rows`.
    Resize,
}

/// One event at a byte offset into `stream.bin`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    /// Byte offset: the event happens after this many bytes have been fed.
    pub at: usize,
    /// What happens.
    pub kind: EventKind,
    /// Checkpoint name (required for checkpoints).
    #[serde(default)]
    pub name: Option<String>,
    /// New width (resize only).
    #[serde(default)]
    pub cols: Option<u16>,
    /// New height (resize only).
    #[serde(default)]
    pub rows: Option<u16>,
}

/// Parsed `case.toml`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseMeta {
    /// Format version; only 1 exists.
    pub schema: u32,
    /// Stable identifier, `<suite>/<case>`.
    pub id: String,
    /// What the case exercises, with the spec sections it relies on.
    pub description: String,
    /// Initial width.
    pub cols: u16,
    /// Initial height.
    pub rows: u16,
    /// Where the bytes came from.
    pub provenance: String,
    /// Licence of the case content.
    pub licence: String,
    /// Feature tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Whether to compare against the oracle.
    pub oracle: bool,
    /// Events, by byte offset.
    #[serde(default, rename = "event")]
    pub events: Vec<Event>,
    /// What the specifications say the state must be at named checkpoints
    /// (checked by `expect`, independent of the oracle).
    #[serde(default, rename = "expect")]
    pub expects: Vec<crate::expect::Expectation>,
}

/// A loaded, validated case.
#[derive(Clone, Debug)]
pub struct Case {
    /// Metadata.
    pub meta: CaseMeta,
    /// Raw stream.
    pub stream: Vec<u8>,
    /// Directory it was loaded from.
    pub dir: PathBuf,
}

impl Case {
    /// Loads and validates the case in `dir`.
    pub fn load(dir: &Path) -> Result<Self, BoxError> {
        let ctx = |e: &dyn std::fmt::Display| format!("{}: {e}", dir.display());
        let text = fs::read_to_string(dir.join("case.toml")).map_err(|e| ctx(&e))?;
        let meta: CaseMeta = toml::from_str(&text).map_err(|e| ctx(&e))?;
        let stream = fs::read(dir.join("stream.bin")).map_err(|e| ctx(&e))?;
        let case = Self {
            meta,
            stream,
            dir: dir.to_path_buf(),
        };
        case.validate().map_err(|e| ctx(&e))?;
        Ok(case)
    }

    fn validate(&self) -> Result<(), String> {
        let m = &self.meta;
        if m.schema != 1 {
            return Err(format!("unsupported schema {}", m.schema));
        }
        if m.cols == 0 || m.rows == 0 {
            return Err("cols and rows must be at least 1".into());
        }
        if self.stream.len() > MAX_STREAM {
            return Err(format!(
                "stream is {} bytes; limit {MAX_STREAM}",
                self.stream.len()
            ));
        }
        let mut last = 0;
        for (i, ev) in m.events.iter().enumerate() {
            if ev.at > self.stream.len() {
                return Err(format!(
                    "event {i} at {} is past the end ({})",
                    ev.at,
                    self.stream.len()
                ));
            }
            if ev.at < last {
                return Err(format!("event {i} is out of order"));
            }
            last = ev.at;
            match ev.kind {
                EventKind::Checkpoint if ev.name.as_deref().is_none_or(str::is_empty) => {
                    return Err(format!("checkpoint event {i} needs a name"));
                }
                EventKind::Resize if !matches!((ev.cols, ev.rows), (Some(c), Some(r)) if c > 0 && r > 0) =>
                {
                    return Err(format!("resize event {i} needs cols and rows >= 1"));
                }
                _ => {}
            }
        }
        if m.provenance.trim().is_empty() || m.licence.trim().is_empty() {
            return Err("provenance and licence are required".into());
        }
        let names: Vec<&str> = m
            .events
            .iter()
            .filter(|e| e.kind == EventKind::Checkpoint)
            .filter_map(|e| e.name.as_deref())
            .chain(std::iter::once("end"))
            .collect();
        for (i, x) in m.expects.iter().enumerate() {
            if !names.contains(&x.at.as_str()) {
                return Err(format!("expect {i} names unknown checkpoint {:?}", x.at));
            }
            x.validate().map_err(|e| format!("expect {i}: {e}"))?;
        }
        Ok(())
    }
}

/// Loads every case under `root` (directories containing `case.toml`, at any
/// depth), sorted by id.
pub fn load_all(root: &Path) -> Result<Vec<Case>, BoxError> {
    let mut dirs = Vec::new();
    collect(root, &mut dirs)?;
    let mut cases = dirs
        .iter()
        .map(|d| Case::load(d))
        .collect::<Result<Vec<_>, _>>()?;
    cases.sort_by(|a, b| a.meta.id.cmp(&b.meta.id));
    for pair in cases.windows(2) {
        if pair[0].meta.id == pair[1].meta.id {
            return Err(format!("duplicate case id {}", pair[0].meta.id).into());
        }
    }
    Ok(cases)
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), BoxError> {
    if dir.join("case.toml").is_file() {
        out.push(dir.to_path_buf());
        return Ok(());
    }
    let mut entries = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::path);
    for e in entries {
        if e.file_type()?.is_dir() {
            collect(&e.path(), out)?;
        }
    }
    Ok(())
}
