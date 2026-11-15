//! OSC 8 hyperlinks ("Hyperlinks (a.k.a. HTML-like anchors) in terminal
//! emulators", Egmont Koblinger's specification, gist.github.com/egmontkob).
//!
//! Links are interned per terminal and shared by both screens. Two OSC 8
//! openings with the same explicit `id=` and the same URI are the same link
//! (the specification's rule for hover highlighting across rows); an opening
//! without `id=` is always a new link.

use std::num::NonZeroU32;

/// Identifier of an interned hyperlink. Never 0, so `Option<HyperlinkId>` is
/// 4 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HyperlinkId(NonZeroU32);

impl HyperlinkId {
    /// Builds an id; `None` for 0.
    pub const fn new(v: u32) -> Option<Self> {
        match NonZeroU32::new(v) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    /// The raw value.
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// An accepted hyperlink.
///
/// Acceptance rules (spec 7, "sanitise OSC 8 link schemes"): the URI is at
/// most [`Limits::hyperlink_uri_max_bytes`](crate::config::Limits::hyperlink_uri_max_bytes),
/// every byte is in 0x21..=0x7E (the OSC 8 specification requires
/// percent-encoding of anything else), and its scheme (RFC 3986 section 3.1,
/// compared case-insensitively) is in
/// [`Config::hyperlink_schemes`](crate::config::Config::hyperlink_schemes).
/// Anything else is rejected and the text prints without a link.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hyperlink {
    id: Option<String>,
    uri: String,
}

impl Hyperlink {
    /// Builds a link without checks (for snapshot restore; the restorer
    /// re-applies the acceptance rules).
    pub fn new(id: Option<String>, uri: String) -> Self {
        Self { id, uri }
    }

    /// The explicit `id=` parameter, if any.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The URI exactly as received.
    pub fn uri(&self) -> &str {
        &self.uri
    }
}
