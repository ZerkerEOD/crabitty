//! The start-up probe of the outer terminal (spec 9.2; WP-TUIR): one write
//! of queries, a strict reply decoder, DA1 ends it, 500 ms timeout.
//!
//! Replies are input from the outer terminal and treated as untrusted
//! (threat model B9, item 12): a crafted reply can only turn output
//! features on or off. Numbers are bounded, strings are capped and
//! sanitised, and nothing a reply holds is ever written back.
//!
//! Queries, in this order (the DA1 query last, since every terminal answers
//! it and its reply ends the probe):
//! `XTVERSION` (`CSI > q`), DA2 (`CSI > c`, for the VTE row of the
//! allow-list), the Kitty keyboard query (`CSI ? u`), DECRQM for 2026,
//! 2027, 2004, 1004 and 1006, the Kitty graphics query, `XTGETTCAP` for
//! `RGB` and `Smulx`, `CSI 16 t`, and DA1 (`CSI c`).
//!
//! Bytes that are not replies (keys typed while the probe runs) are kept,
//! in order and capped, for the input decoder: [`Probe::take_unconsumed`].

use std::time::{Duration, Instant};

use crate::caps::{
    CapsOverrides, ColorDepth, NotifyProtocol, OuterCaps, env_color, notify_for_version,
    on_allow_list, sanitize_version,
};
use crate::input::{StrKind, Tok, next_token, parse_params};

/// The probe's timeout (spec 9.2).
pub const PROBE_TIMEOUT_MS: u64 = 500;

/// Most bytes of non-reply input kept for the input decoder.
pub const MAX_UNCONSUMED_BYTES: usize = 4096;

/// Most bytes buffered for an incomplete reply; past it the buffer is
/// handed to the input decoder as it is.
const MAX_PENDING_BYTES: usize = 8192;

/// The Kitty graphics query id (spec 9.2).
pub const GRAPHICS_QUERY_ID: u32 = 31;

/// Where the probe is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeState {
    /// Waiting for more replies.
    Waiting,
    /// Finished (DA1 seen or timed out).
    Done(OuterCaps),
}

/// What the probe knows from outside the terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeContext {
    /// `COLORTERM`.
    pub colorterm: Option<String>,
    /// `TERM`.
    pub term: Option<String>,
    /// `[client.caps]`.
    pub overrides: CapsOverrides,
}

impl ProbeContext {
    /// From the process environment, with no overrides.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            colorterm: std::env::var("COLORTERM").ok(),
            term: std::env::var("TERM").ok(),
            overrides: CapsOverrides::default(),
        }
    }
}

/// Facts collected from replies.
#[derive(Clone, Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
struct Seen {
    version: Option<String>,
    vte: bool,
    kitty_keyboard: bool,
    sync: bool,
    grapheme: bool,
    paste: bool,
    focus: bool,
    sgr_mouse: bool,
    graphics: bool,
    rgb: bool,
    smulx: bool,
    cell_px: (u16, u16),
}

/// The probe.
#[derive(Debug)]
pub struct Probe {
    started: Instant,
    ctx: ProbeContext,
    seen: Seen,
    pending: Vec<u8>,
    unconsumed: Vec<u8>,
    done: Option<OuterCaps>,
}

impl Probe {
    /// A probe started at `now` with no environment facts.
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self::with_context(now, ProbeContext::default())
    }

    /// A probe started at `now`.
    #[must_use]
    pub fn with_context(now: Instant, ctx: ProbeContext) -> Self {
        Self {
            started: now,
            ctx,
            seen: Seen::default(),
            pending: Vec::new(),
            unconsumed: Vec::new(),
            done: None,
        }
    }

    /// The bytes to write once.
    #[must_use]
    pub fn request_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(160);
        out.extend_from_slice(b"\x1b[>q"); // XTVERSION
        out.extend_from_slice(b"\x1b[>c"); // DA2
        out.extend_from_slice(b"\x1b[?u"); // Kitty keyboard
        for m in [2026u16, 2027, 2004, 1004, 1006] {
            out.extend_from_slice(format!("\x1b[?{m}$p").as_bytes()); // DECRQM
        }
        out.extend_from_slice(
            format!("\x1b_Gi={GRAPHICS_QUERY_ID},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\").as_bytes(),
        );
        // XTGETTCAP RGB, Smulx (names hex-encoded).
        out.extend_from_slice(b"\x1bP+q524742\x1b\\");
        out.extend_from_slice(b"\x1bP+q536d756c78\x1b\\");
        out.extend_from_slice(b"\x1b[16t"); // cell size in pixels
        out.extend_from_slice(b"\x1b[c"); // DA1, last
        out
    }

    /// Feeds reply bytes (attacker-controlled: strict and capped).
    pub fn feed(&mut self, bytes: &[u8], now: Instant) -> ProbeState {
        if let Some(c) = self.done.clone() {
            // After the probe, bytes are input.
            self.keep(bytes);
            return ProbeState::Done(c);
        }
        self.pending.extend_from_slice(bytes);
        self.lex(false);
        if self.pending.len() > MAX_PENDING_BYTES {
            let p = std::mem::take(&mut self.pending);
            self.keep(&p);
        }
        self.poll(now)
    }

    /// Checks the timeout without new bytes.
    pub fn poll(&mut self, now: Instant) -> ProbeState {
        if self.done.is_none()
            && now.saturating_duration_since(self.started)
                >= Duration::from_millis(PROBE_TIMEOUT_MS)
        {
            self.lex(true);
            self.finish();
        }
        match &self.done {
            Some(c) => ProbeState::Done(c.clone()),
            None => ProbeState::Waiting,
        }
    }

    /// When the probe times out.
    #[must_use]
    pub fn deadline(&self) -> Instant {
        self.started + Duration::from_millis(PROBE_TIMEOUT_MS)
    }

    /// Non-reply bytes received so far (typed keys), for the input decoder.
    pub fn take_unconsumed(&mut self) -> Vec<u8> {
        if self.done.is_some() && !self.pending.is_empty() {
            let p = std::mem::take(&mut self.pending);
            self.keep(&p);
        }
        std::mem::take(&mut self.unconsumed)
    }

    fn keep(&mut self, b: &[u8]) {
        let room = MAX_UNCONSUMED_BYTES.saturating_sub(self.unconsumed.len());
        self.unconsumed.extend_from_slice(&b[..b.len().min(room)]);
    }

    fn lex(&mut self, at_end: bool) {
        let buf = std::mem::take(&mut self.pending);
        let mut pos = 0;
        while pos < buf.len() && self.done.is_none() {
            let Some(lx) = next_token(&buf[pos..], at_end) else {
                break;
            };
            let s = &buf[pos..pos + lx.len];
            pos += lx.len;
            if lx.alt || !self.reply(&lx.tok, s) {
                self.keep(s);
            }
        }
        if self.done.is_some() {
            // Whatever follows DA1 is input.
            self.keep(&buf[pos..]);
        } else {
            self.pending = buf[pos..].to_vec();
        }
    }

    /// Handles one token; `false` when it is not a reply.
    fn reply(&mut self, tok: &Tok, s: &[u8]) -> bool {
        match tok {
            Tok::Csi {
                private,
                params,
                inter,
                fin,
            } => {
                let body = &s[params.start..params.end];
                let Some(p) = parse_params(body) else {
                    return false;
                };
                let first = |i: usize| p.get(i).and_then(|v| v.first().copied().flatten());
                match (*private, *inter, *fin) {
                    (b'?', 0, b'c') => {
                        self.finish();
                        true
                    }
                    (b'>', 0, b'c') => {
                        // DA2: VTE answers `65 ; version ; 1` (Unverified,
                        // see the report); version 5200 is 0.52.
                        if first(0) == Some(65) && first(1).is_some_and(|v| v >= 5200) {
                            self.seen.vte = true;
                        }
                        true
                    }
                    (b'?', b'$', b'y') => {
                        let (Some(mode), Some(state)) = (first(0), first(1)) else {
                            return false;
                        };
                        // 1 set, 2 reset, 3 permanently set: usable.
                        let ok = matches!(state, 1..=3);
                        match mode {
                            2026 => self.seen.sync = ok,
                            2027 => self.seen.grapheme = ok,
                            2004 => self.seen.paste = ok,
                            1004 => self.seen.focus = ok,
                            1006 => self.seen.sgr_mouse = ok,
                            _ => return false,
                        }
                        true
                    }
                    (b'?', 0, b'u') if p.len() <= 1 => {
                        self.seen.kitty_keyboard = true;
                        true
                    }
                    (0, 0, b't') if first(0) == Some(6) && p.len() == 3 => {
                        let (h, w) = (first(1).unwrap_or(0), first(2).unwrap_or(0));
                        if (1..=1024).contains(&h) && (1..=1024).contains(&w) {
                            self.seen.cell_px = (w as u16, h as u16);
                        }
                        true
                    }
                    _ => false,
                }
            }
            Tok::Str { kind, body } => {
                let b = &s[body.start..body.end];
                match kind {
                    StrKind::Dcs => {
                        if let Some(v) = b.strip_prefix(b">|") {
                            self.seen.version = sanitize_version(v);
                            true
                        } else if let Some(r) = b.strip_prefix(b"1+r") {
                            for item in r.split(|&c| c == b';') {
                                let name = item.split(|&c| c == b'=').next().unwrap_or(&[]);
                                if name.eq_ignore_ascii_case(b"524742") {
                                    self.seen.rgb = true;
                                } else if name.eq_ignore_ascii_case(b"536d756c78") {
                                    self.seen.smulx = true;
                                }
                            }
                            true
                        } else {
                            b.starts_with(b"0+r")
                        }
                    }
                    StrKind::Apc => {
                        // `G i=31;OK`
                        let Some(g) = b.strip_prefix(b"G") else {
                            return false;
                        };
                        let mut parts = g.splitn(2, |&c| c == b';');
                        let keys = parts.next().unwrap_or(&[]);
                        let msg = parts.next().unwrap_or(&[]);
                        let ours = keys
                            .split(|&c| c == b',')
                            .any(|kv| kv == format!("i={GRAPHICS_QUERY_ID}").as_bytes());
                        if !ours {
                            return false;
                        }
                        if msg == b"OK" {
                            self.seen.graphics = true;
                        }
                        true
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn finish(&mut self) {
        if self.done.is_some() {
            return;
        }
        let s = &self.seen;
        let mut color = env_color(self.ctx.colorterm.as_deref(), self.ctx.term.as_deref());
        if s.rgb {
            color = ColorDepth::TrueColor;
        }
        let listed = s.version.as_deref().is_some_and(on_allow_list);
        let mut caps = OuterCaps {
            color,
            styled_underline: listed || s.vte || s.smulx,
            sync_output: s.sync,
            kitty_keyboard: s.kitty_keyboard,
            sgr_mouse: s.sgr_mouse,
            bracketed_paste: s.paste,
            focus_events: s.focus,
            hyperlinks: listed || s.vte,
            osc52: true,
            kitty_graphics: s.graphics,
            cell_px: s.cell_px,
            version: s.version.clone(),
            grapheme_clusters: s.grapheme,
            notify: match s.version.as_deref() {
                Some(v) => notify_for_version(v),
                None if s.vte => NotifyProtocol::Osc777,
                None => NotifyProtocol::None,
            },
        };
        if caps.notify == NotifyProtocol::None && s.vte {
            caps.notify = NotifyProtocol::Osc777;
        }
        self.ctx.overrides.apply(&mut caps);
        self.done = Some(caps);
    }
}
