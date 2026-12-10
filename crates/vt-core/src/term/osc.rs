//! Operating system commands. Owned by WP-osc.
//!
//! Phase 1 set: 0, 1, 2 (titles), 4 and 104 (palette), 5 and 105 (special
//! colours), 7 (cwd), 8
//! (hyperlinks), 9 and 777 (notifications), 10, 11, 12 and 110, 111, 112
//! (dynamic colours), 52 (clipboard), 133 (semantic prompts). Phase 3
//! (`docs/specs/daily-driver.md` section 13): 9;4 (progress), 22 (pointer
//! shape), 99 (kitty desktop notifications). Every other command is ignored. All text is capped by `Limits`; nothing here may
//! allocate beyond the payload size the parser already bounded.
//!
//! Terminal output is attacker-controlled (spec section 7): every field is
//! validated here, and every rejection is silent (no reply, no event).

use super::TermState;
use super::state::{SPECIAL_COLORS, WorkingDirectory};
use super::window::ReplyIntro;
use crate::config::{ClipboardAccess, EngineRole};
use crate::event::{
    ClipboardRequestId, ClipboardTargets, Event, NotificationSource, PointerShapeName,
    ProgressState,
};
use crate::grid::{Hyperlink, HyperlinkId, PromptKind, PromptMark, Rgb, Screen};
use crate::parser::{Osc, Terminator};

use super::ClipboardRequest;

impl TermState {
    /// Handles one complete OSC.
    pub(super) fn osc(&mut self, osc: &Osc<'_>) {
        let Some(cmd) = osc.command() else {
            return;
        };
        // The payload after `Ps ;`. `Ps` alone (no `;`) gives an empty rest
        // for the commands where that means something (104, 110-112).
        let rest = osc
            .payload
            .iter()
            .position(|&b| b == b';')
            .and_then(|i| osc.payload.get(i + 1..));
        let term = osc.terminator;
        match (cmd, rest) {
            (0, Some(text)) => {
                self.set_title(text, true);
                self.set_title(text, false);
            }
            (1, Some(text)) => self.set_title(text, true),
            (2, Some(text)) => self.set_title(text, false),
            (4, Some(args)) => self.osc_palette(args, term),
            (104, args) => self.osc_palette_reset(args.unwrap_or(b"")),
            (5, Some(args)) => self.osc_special(args, term),
            (105, args) => self.osc_special_reset(args.unwrap_or(b"")),
            (7, Some(uri)) => self.osc_cwd(uri),
            (8, Some(args)) => self.osc_hyperlink(args),
            (9, Some(text)) => self.osc_notify9(text),
            (22, Some(name)) => self.osc_pointer_shape(name),
            (99, Some(args)) => self.osc_notify99(args, term),
            (10..=12, Some(args)) => self.osc_dynamic(cmd, args, term),
            (110..=112, _) => self.osc_dynamic_reset(cmd),
            (52, Some(args)) => self.osc_clipboard(args, term),
            (133, Some(args)) => self.osc_prompt(args),
            (777, Some(args)) => self.osc_notify777(args),
            (6133, Some(args)) => self.osc_shell_jobs(args),
            _ => {}
        }
    }

    // ------------------------------------------------------------ titles

    /// OSC 0, 1, 2 (xterm ctlseqs): the text after `Ps ;`, semicolons
    /// included, with control characters removed and truncated at a
    /// character boundary to `title_max_bytes` (spec "Titles").
    fn set_title(&mut self, text: &[u8], icon: bool) {
        let t = clean_text(text, self.config.limits.title_max_bytes);
        if icon {
            self.icon_title = t;
            self.emit(Event::IconTitleChanged);
        } else {
            self.title = t;
            self.emit(Event::TitleChanged);
        }
    }

    // ------------------------------------------------------------ colours

    /// OSC 4 (`OSC 4 ; c ; spec ; c ; spec … ST`, xterm ctlseqs): sets or,
    /// for `?`, queries palette entries. An index outside 0..=255 or an
    /// unparsable spec makes that pair ignored (spec section 7); the other
    /// pairs still apply.
    ///
    /// Indices 256..=260 name the special colours (ctlseqs OSC 5: "The
    /// special colors can also be set by adding the maximum number of colors
    /// (e.g., 88 or 256) to these codes in an OSC 4 control"; XTGETTCAP
    /// reports 256 colours). The reply keeps the OSC 4 form and index.
    fn osc_palette(&mut self, args: &[u8], term: Terminator) {
        let mut it = args.split(|&b| b == b';');
        while let (Some(index), Some(spec)) = (it.next(), it.next()) {
            if let Some(n) = parse_index(index)
                .and_then(|i| i.checked_sub(256))
                .map(usize::from)
            {
                self.special_pair(4, 256, n, spec, term);
                continue;
            }
            let Some(index) = parse_u8_index(index) else {
                continue;
            };
            if spec == b"?" {
                if self.config.reports.color_query {
                    let c = self.palette_rgb(index);
                    let body = format!("4;{index};{}", rgb_spec(c));
                    self.reply_seq(ReplyIntro::Osc(term), body.as_bytes());
                }
            } else if let Some(c) = parse_color(spec) {
                self.set_palette(index, c);
            }
        }
    }

    /// The effective palette colour (theme plus OSC 4 override).
    fn palette_rgb(&self, index: u8) -> Rgb {
        self.colors
            .palette
            .iter()
            .find(|(i, _)| *i == index)
            .map_or(self.config.colors.palette[usize::from(index)], |(_, c)| *c)
    }

    /// Records an override, replacing an earlier one for the same index, so
    /// the list never exceeds 256 entries.
    fn set_palette(&mut self, index: u8, c: Rgb) {
        if let Some(e) = self.colors.palette.iter_mut().find(|(i, _)| *i == index) {
            e.1 = c;
        } else {
            self.colors.palette.push((index, c));
        }
        self.full_damage();
    }

    /// OSC 104 (`OSC 104 ; c ; c … ST`): restores the listed entries, or the
    /// whole palette when no index is given. Invalid indices are ignored.
    fn osc_palette_reset(&mut self, args: &[u8]) {
        let fields = args.split(|&b| b == b';').filter(|f| !f.is_empty());
        let mut any = false;
        for f in fields {
            any = true;
            if let Some(index) = parse_u8_index(f) {
                self.colors.palette.retain(|(i, _)| *i != index);
            }
        }
        if !any {
            self.colors.palette.clear();
        }
        self.full_damage();
    }

    /// OSC 5 (`OSC 5 ; c ; spec ; c ; spec … ST`, xterm ctlseqs "Change
    /// Special Color Number c"): `c` is 0 bold, 1 underline, 2 blink,
    /// 3 reverse, 4 italic. Same rules as OSC 4: `?` queries, an unknown
    /// number or an unparsable spec makes that pair ignored.
    fn osc_special(&mut self, args: &[u8], term: Terminator) {
        let mut it = args.split(|&b| b == b';');
        while let (Some(index), Some(spec)) = (it.next(), it.next()) {
            if let Some(n) = parse_index(index).map(usize::from) {
                self.special_pair(5, 0, n, spec, term);
            }
        }
    }

    /// One special-colour pair for OSC `cmd` (4 or 5); the reply names the
    /// colour as `base + n`, the form the request used. `n` beyond the five
    /// special colours is ignored.
    fn special_pair(&mut self, cmd: u8, base: usize, n: usize, spec: &[u8], term: Terminator) {
        if n >= SPECIAL_COLORS {
            return;
        }
        if spec == b"?" {
            if self.config.reports.color_query {
                let c = self.special_rgb(n);
                let body = format!("{cmd};{};{}", base + n, rgb_spec(c));
                self.reply_seq(ReplyIntro::Osc(term), body.as_bytes());
            }
        } else if let Some(c) = parse_color(spec) {
            self.colors.special[n] = Some(c);
        }
    }

    /// A special colour: its override, else the theme foreground (xterm(1):
    /// colorBD, colorUL, colorBL, colorRV and colorIT default to
    /// "XtDefaultForeground").
    fn special_rgb(&self, n: usize) -> Rgb {
        self.colors
            .special
            .get(n)
            .copied()
            .flatten()
            .unwrap_or(self.config.colors.foreground)
    }

    /// OSC 105 (`OSC 105 ; c ; c … ST`, xterm ctlseqs "Reset Special Color
    /// Number c"): restores the listed special colours, or all of them when
    /// no number is given. Invalid numbers are ignored.
    fn osc_special_reset(&mut self, args: &[u8]) {
        let mut any = false;
        for f in args.split(|&b| b == b';').filter(|f| !f.is_empty()) {
            any = true;
            if let Some(slot) = parse_index(f)
                .map(usize::from)
                .and_then(|n| self.colors.special.get_mut(n))
            {
                *slot = None;
            }
        }
        if !any {
            self.colors.special = [None; SPECIAL_COLORS];
        }
    }

    /// OSC 10, 11, 12 (xterm ctlseqs "dynamic colours"): foreground,
    /// background, cursor. Each further `;`-separated value applies to the
    /// next number (`OSC 10 ; fg ; bg ST`); numbers above 12 are not
    /// supported and ignored. `?` queries, answered with the request's
    /// terminator.
    fn osc_dynamic(&mut self, first: u32, args: &[u8], term: Terminator) {
        for (n, spec) in (first..=12).zip(args.split(|&b| b == b';')) {
            if spec == b"?" {
                if self.config.reports.color_query {
                    let c = match n {
                        10 => self.fg_rgb(),
                        11 => self.bg_rgb(),
                        _ => self
                            .colors
                            .cursor
                            .or(self.config.colors.cursor)
                            .unwrap_or_else(|| self.fg_rgb()),
                    };
                    let body = format!("{n};{}", rgb_spec(c));
                    self.reply_seq(ReplyIntro::Osc(term), body.as_bytes());
                }
            } else if let Some(c) = parse_color(spec) {
                match n {
                    10 => self.colors.foreground = Some(c),
                    11 => self.colors.background = Some(c),
                    _ => self.colors.cursor = Some(c),
                }
                self.full_damage();
            }
        }
    }

    fn fg_rgb(&self) -> Rgb {
        self.colors
            .foreground
            .unwrap_or(self.config.colors.foreground)
    }

    fn bg_rgb(&self) -> Rgb {
        self.colors
            .background
            .unwrap_or(self.config.colors.background)
    }

    /// OSC 110, 111, 112: restore the theme's foreground, background, cursor.
    fn osc_dynamic_reset(&mut self, cmd: u32) {
        match cmd {
            110 => self.colors.foreground = None,
            111 => self.colors.background = None,
            _ => self.colors.cursor = None,
        }
        self.full_damage();
    }

    /// Colours changed: every visible cell may render differently.
    fn full_damage(&mut self) {
        self.grid_mut().mark_full_damage();
    }

    // ------------------------------------------------------------ OSC 7

    /// OSC 7 (`OSC 7 ; file://host/path ST`). The URI must be a `file` URI
    /// with an authority (RFC 8089 section 2, RFC 3986 section 3.2): the
    /// scheme compared case-insensitively (RFC 3986 3.1), a host (possibly
    /// empty), and an absolute path. The path ends at `?` or `#` (RFC 3986
    /// 3.3), is percent-decoded (2.1; a malformed escape rejects the URI),
    /// capped at `cwd_max_bytes`, and must be valid UTF-8 without control
    /// characters. Anything else is ignored (spec "OSC 7").
    fn osc_cwd(&mut self, uri: &[u8]) {
        if let Some(wd) = parse_file_uri(uri, self.config.limits.cwd_max_bytes) {
            self.cwd = Some(wd);
            self.emit(Event::WorkingDirectoryChanged);
        }
    }

    // ------------------------------------------------------------ OSC 8

    /// OSC 8 (`OSC 8 ; params ; URI ST`, the OSC 8 hyperlink
    /// specification). An empty URI closes the link. `params` is a
    /// `:`-separated list of `key=value`; only `id` is used. A link that
    /// breaks any rule of spec "OSC 8" is not attached: the pen loses any
    /// link and the text prints plain.
    fn osc_hyperlink(&mut self, args: &[u8]) {
        let mut it = args.splitn(2, |&b| b == b';');
        let (Some(params), Some(uri)) = (it.next(), it.next()) else {
            return;
        };
        if uri.is_empty() {
            self.cursor.pen.hyperlink = None;
            return;
        }
        let link = self.accept_link(params, uri);
        if link.is_none() {
            self.stats.hyperlinks_rejected += 1;
        }
        self.cursor.pen.hyperlink = link;
    }

    /// Validates and interns a link; `None` when rejected.
    fn accept_link(&mut self, params: &[u8], uri: &[u8]) -> Option<HyperlinkId> {
        let mut id: Option<&[u8]> = None;
        for p in params.split(|&b| b == b':') {
            if let Some(v) = p.strip_prefix(b"id=") {
                id = Some(v);
            }
        }
        let id = id.filter(|v| !v.is_empty());
        if !link_acceptable(&self.config, id, uri) {
            return None;
        }
        // Both are checked above: the URI is printable ASCII and the payload
        // the id comes from is valid UTF-8 (the parser re-encodes it; `:`
        // and `=` cannot split a character).
        let id = match id {
            Some(v) => Some(std::str::from_utf8(v).ok()?.to_owned()),
            None => None,
        };
        let uri = std::str::from_utf8(uri).ok()?.to_owned();
        let limits = &self.config.limits;
        let max = limits.hyperlinks_max;
        // GC roots outside the grids: the pen's link and both saved cursors'.
        let roots: Vec<HyperlinkId> = [
            self.cursor.pen.hyperlink,
            self.saved[0].and_then(|s| s.cursor.pen.hyperlink),
            self.saved[1].and_then(|s| s.cursor.pen.hyperlink),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut grids = vec![&self.primary];
        grids.extend(self.alternate.as_ref());
        self.hyperlinks
            .intern(Hyperlink::new(id, uri), max, &grids, &roots)
    }

    // ------------------------------------------------------------ notifications

    /// OSC 9 (`OSC 9 ; text ST`, iTerm2 form): a notification with no title.
    /// `OSC 9 ; 4 ; …` is the progress report ([`Self::osc_progress`]),
    /// never a notification; `OSC 9 ; 4` alone is ignored.
    fn osc_notify9(&mut self, text: &[u8]) {
        if text == b"4" {
            return;
        }
        if let Some(args) = text.strip_prefix(b"4;") {
            self.osc_progress(args);
            return;
        }
        let body = clean_text(text, self.config.limits.notification_max_bytes);
        self.emit(Event::Notification {
            source: NotificationSource::Osc9,
            title: String::new(),
            body,
            urgency: None,
        });
    }

    /// OSC 777 (`OSC 777 ; notify ; title ; body ST`, urxvt form). Other
    /// sub-commands are ignored. Title plus body are capped together at
    /// `notification_max_bytes`, the title first.
    fn osc_notify777(&mut self, args: &[u8]) {
        let mut it = args.splitn(3, |&b| b == b';');
        if it.next() != Some(b"notify".as_slice()) {
            return;
        }
        let cap = self.config.limits.notification_max_bytes;
        let title = clean_text(it.next().unwrap_or(b""), cap);
        let body = clean_text(it.next().unwrap_or(b""), cap.saturating_sub(title.len()));
        self.emit(Event::Notification {
            source: NotificationSource::Osc777,
            title,
            body,
            urgency: None,
        });
    }

    /// Queues an event that keeps only its latest value per drain: an
    /// earlier queued event of the same variant is overwritten in place
    /// (its queue position kept), so a flood takes one slot.
    fn emit_latest(&mut self, event: Event) {
        let kind = std::mem::discriminant(&event);
        if let Some(slot) = self
            .events
            .iter_mut()
            .find(|e| std::mem::discriminant(*e) == kind)
        {
            *slot = event;
        } else {
            self.emit(event);
        }
    }

    // ------------------------------------------------------------ OSC 9;4

    /// `OSC 9 ; 4 ; st ; pr ST` (ConEmu "ANSI escape codes": 0 remove, 1 set
    /// value `pr` 0-100, 2 error with optional `pr`, 3 indeterminate, 4
    /// paused with optional `pr`; Microsoft Learn, Windows Terminal "Set the
    /// progress bar": `<progress>` 0..=100 inclusive, state 3 ignores it).
    ///
    /// `pr` is decimal digits, clamped to 100 (daily-driver spec 13);
    /// fields after `pr` are ignored. Ignored whole (our choice where the
    /// sources are silent): an unknown or non-canonical state, a `pr` that
    /// is not all digits, and state 1 without `pr` (ConEmu makes it
    /// required). States 0 and 3 report no percent.
    fn osc_progress(&mut self, args: &[u8]) {
        let mut it = args.split(|&b| b == b';');
        let state = match it.next() {
            Some(b"0") => ProgressState::Hidden,
            Some(b"1") => ProgressState::Normal,
            Some(b"2") => ProgressState::Error,
            Some(b"3") => ProgressState::Indeterminate,
            Some(b"4") => ProgressState::Paused,
            _ => return,
        };
        let percent = match it.next() {
            None | Some(b"") => None,
            Some(p) => {
                if !p.iter().all(u8::is_ascii_digit) {
                    return;
                }
                Some(p.iter().fold(0u8, |n, d| {
                    n.saturating_mul(10).saturating_add(d - b'0').min(100)
                }))
            }
        };
        let percent = match state {
            ProgressState::Hidden | ProgressState::Indeterminate => None,
            ProgressState::Normal if percent.is_none() => return,
            _ => percent,
        };
        self.emit_latest(Event::Progress { state, percent });
    }

    // ------------------------------------------------------------ OSC 22

    /// `OSC 22 ; Pt ST` (xterm ctlseqs "Change pointer cursor shape to Pt";
    /// "If Pt is empty … xterm uses the resource's default"). Names are the
    /// CSS cursor names of [`POINTER_SHAPES`] (daily-driver spec 13); kitty
    /// "Mouse pointer shapes" adds an optional `=` before a set, accepted
    /// here. kitty's push (`>`), pop (`<`) and query (`?`) forms, name
    /// lists and X cursor-font names are not in the spec's scope and are
    /// ignored (no event, no reply). Coalesces to the latest per drain.
    fn osc_pointer_shape(&mut self, name: &[u8]) {
        let name = name.strip_prefix(b"=").unwrap_or(name);
        if !name.is_empty() && !POINTER_SHAPES.iter().any(|s| s.as_bytes() == name) {
            return;
        }
        // Allow-listed or empty: ASCII.
        let name = String::from_utf8_lossy(name).into_owned();
        self.emit_latest(Event::PointerShape(PointerShapeName(name)));
    }

    // ------------------------------------------------------------ OSC 99

    /// `OSC 99 ; metadata ; payload ST` (kitty "Desktop notifications").
    ///
    /// Metadata is `:`-separated `key=value`; the keys used are `i`
    /// (identifier), `d` (done, default 1), `p` (`title`, default, `body`,
    /// or `?` query), `e` (`1`: payload is RFC 4648 base64) and `u`
    /// (urgency `0`, `1` or `2`, carried on the event; any other value is
    /// ignored like an absent key); every other key is ignored, as the
    /// protocol requires of unknown keys (daily-driver spec 13: `a`, `o`,
    /// buttons, icons and close reports are not supported). Ignored whole: a missing second `;`
    /// (the protocol: "the two semicolons must always be present"), a bad
    /// value for `d` or `e`, an identifier outside `[a-zA-Z0-9_-+.]` or
    /// longer than [`OSC99_ID_MAX`], and the payload types `close`,
    /// `alive`, `icon`, `buttons` and unknown ones.
    ///
    /// Chunks with `d=0` are held per identifier (chunks without one share
    /// one slot, our choice) and concatenated per part (the last chunk that
    /// names an urgency sets it); the chunk without
    /// `d=0` completes the notification and emits it. Limits (our choice):
    /// title plus body at most `notification_max_bytes` raw bytes, cut at a
    /// character boundary; at most [`OSC99_PENDING_MAX`] notifications in
    /// assembly, the oldest dropped for a new one. A notification with an
    /// empty title and body emits nothing. Held chunks are not snapshot
    /// state (like events, they are lost across save and restore).
    fn osc_notify99(&mut self, args: &[u8], term: Terminator) {
        let mut it = args.splitn(2, |&b| b == b';');
        let (Some(meta), Some(payload)) = (it.next(), it.next()) else {
            return;
        };
        let Some(meta) = Osc99Meta::parse(meta) else {
            return;
        };
        let part = match meta.payload {
            b"title" => Part::Title,
            b"body" => Part::Body,
            b"?" => {
                self.osc99_query(meta.id, term);
                return;
            }
            _ => return,
        };
        let cap = self.config.limits.notification_max_bytes;
        let pending = &mut self.osc99;
        let held = pending.entries.iter().position(|e| e.id == meta.id);
        let mut entry = match (held, meta.done) {
            (Some(i), true) => pending.entries.remove(i),
            (Some(i), false) => {
                let e = &mut pending.entries[i];
                e.urgency = meta.urgency.or(e.urgency);
                e.add(part, payload, meta.base64, cap);
                return;
            }
            // A single-chunk notification never touches the held ones.
            (None, true) => Osc99Entry::default(),
            (None, false) => {
                if pending.entries.len() >= OSC99_PENDING_MAX {
                    pending.entries.remove(0);
                }
                let mut entry = Osc99Entry {
                    id: meta.id.to_vec(),
                    urgency: meta.urgency,
                    ..Osc99Entry::default()
                };
                entry.add(part, payload, meta.base64, cap);
                pending.entries.push(entry);
                return;
            }
        };
        entry.urgency = meta.urgency.or(entry.urgency);
        entry.add(part, payload, meta.base64, cap);
        entry.finish(cap);
        let title = clean_text(&entry.title, cap);
        let body = clean_text(&entry.body, cap.saturating_sub(title.len()));
        if title.is_empty() && body.is_empty() {
            return;
        }
        self.emit(Event::Notification {
            source: NotificationSource::Osc99,
            title,
            body,
            urgency: entry.urgency,
        });
    }

    /// The `p=?` reply (kitty: `OSC 99 ; i=<id> : p=? ; key=value : … ST`):
    /// `a=focus` (activation focuses the pane), `o=always` (the `o` key is
    /// not honoured, the protocol's answer for "none supported"),
    /// `p=title,body`, `u=0,1,2` (every urgency is carried to the
    /// desktop). `c`, `s` and `w` are omitted (unsupported).
    /// The id was validated to the protocol's character set, so echoing it
    /// cannot inject anything.
    fn osc99_query(&mut self, id: &[u8], term: Terminator) {
        let mut body = b"99;".to_vec();
        if !id.is_empty() {
            body.extend_from_slice(b"i=");
            body.extend_from_slice(id);
            body.push(b':');
        }
        body.extend_from_slice(b"p=?;a=focus:o=always:p=title,body:u=0,1,2");
        self.reply_seq(ReplyIntro::Osc(term), &body);
    }

    // ------------------------------------------------------------ OSC 52

    /// OSC 52 (`OSC 52 ; Pc ; Pd ST`, xterm ctlseqs "Manipulate Selection
    /// Data"). `Pd` = `?` reads, anything else writes: valid base64 is
    /// decoded, anything else clears (an empty write). The engine never
    /// touches a clipboard; it emits events under `ClipboardPolicy`.
    fn osc_clipboard(&mut self, args: &[u8], term: Terminator) {
        let mut it = args.splitn(2, |&b| b == b';');
        let (Some(pc), Some(pd)) = (it.next(), it.next()) else {
            return;
        };
        let Some(targets) = parse_targets(pc) else {
            return;
        };
        if pd == b"?" {
            self.clipboard_read(targets, term);
            return;
        }
        if self.config.clipboard.write == ClipboardAccess::Deny {
            return;
        }
        let data = base64_decode(pd).unwrap_or_default();
        self.emit(Event::ClipboardWrite { targets, data });
    }

    /// An OSC 52 read: refused silently under `Deny` or when
    /// `clipboard_requests_max` reads are already outstanding; otherwise
    /// recorded and announced with `Event::ClipboardReadRequest`.
    fn clipboard_read(&mut self, targets: ClipboardTargets, terminator: Terminator) {
        if self.config.clipboard.read == ClipboardAccess::Deny
            || self.clipboard_requests.len() >= self.config.limits.clipboard_requests_max
        {
            return;
        }
        let id = ClipboardRequestId(self.next_request);
        self.next_request = self.next_request.wrapping_add(1).max(1);
        let dropped = self.stats.events_dropped;
        self.emit(Event::ClipboardReadRequest { id, targets });
        // The embedder never learns of a request whose event was dropped, so
        // it must not hold one of the outstanding slots.
        if self.stats.events_dropped == dropped {
            self.clipboard_requests.push(ClipboardRequest {
                id,
                targets,
                terminator,
            });
        }
    }

    /// The reply to an answered OSC 52 read: `OSC 52 ; Pc ; base64` with the
    /// request's terminator. Returns whether it was queued; a reply that
    /// would not fit the reply buffer is not built at all.
    pub(super) fn clipboard_reply(&mut self, request: ClipboardRequest, data: &[u8]) -> bool {
        // A mirror never answers (ADR 0112), so nothing is built.
        if self.config.role == EngineRole::Mirror {
            return false;
        }
        let pc = targets_string(request.targets);
        let encoded_len = data.len().div_ceil(3).saturating_mul(4);
        // `52;` + Pc + `;` + base64 + the longest framing (ESC ] … ESC \).
        let total = encoded_len.saturating_add(pc.len() + 8);
        if total
            > self
                .config
                .limits
                .replies_max_bytes
                .saturating_sub(self.replies.len())
        {
            self.stats.replies_dropped += 1;
            return false;
        }
        let mut body = Vec::with_capacity(total);
        body.extend_from_slice(b"52;");
        body.extend_from_slice(pc.as_bytes());
        body.push(b';');
        base64_encode(data, &mut body);
        let before = self.replies.len();
        self.reply_seq(ReplyIntro::Osc(request.terminator), &body);
        self.replies.len() != before
    }

    // ------------------------------------------------------------ OSC 133

    /// `OSC 6133 ; payload` (a private number; background-tasks spec 7.1):
    /// the shell's job table from our integration scripts. Passed on raw
    /// as [`Event::ShellJobs`] when the primary screen is active and the
    /// payload is at most [`JOBS_REPORT_MAX`](crate::event::JOBS_REPORT_MAX)
    /// bytes; otherwise ignored. A shell at its prompt is never on the
    /// alternate screen, so a report from there comes from a full-screen
    /// program.
    fn osc_shell_jobs(&mut self, payload: &[u8]) {
        if self.active != Screen::Primary || payload.len() > crate::event::JOBS_REPORT_MAX {
            return;
        }
        self.emit_latest(Event::ShellJobs(payload.to_vec()));
    }

    /// OSC 133 (freedesktop semantic-prompts proposal): `A` prompt start,
    /// `B` command start, `C` output start, `D [; exit]` command end. Of the
    /// further options only `k=<key>` is read: the mark is signed when the
    /// terminal has a key and an option carries exactly it
    /// ([`Terminal::set_mark_key`](crate::Terminal::set_mark_key)); every
    /// other option is ignored. The mark goes on the cursor row of the
    /// primary grid; while the alternate screen is active there is no
    /// primary cursor row, so the mark is ignored (shells do not emit marks
    /// from a full-screen program).
    fn osc_prompt(&mut self, args: &[u8]) {
        let mut it = args.split(|&b| b == b';');
        let kind = match it.next() {
            Some(b"A") => PromptKind::PromptStart,
            Some(b"B") => PromptKind::CommandStart,
            Some(b"C") => PromptKind::OutputStart,
            Some(b"D") => PromptKind::CommandEnd,
            _ => return,
        };
        if self.active != Screen::Primary {
            return;
        }
        let mut options = it.peekable();
        let exit_code = if kind == PromptKind::CommandEnd {
            options
                .next_if(|v| !v.starts_with(MARK_KEY_OPTION))
                .and_then(|v| std::str::from_utf8(v).ok())
                .and_then(|v| v.parse::<i32>().ok())
        } else {
            None
        };
        let signed = self.mark_key.as_deref().is_some_and(|key| {
            options
                .take(MAX_MARK_OPTIONS)
                .filter_map(|o| o.strip_prefix(MARK_KEY_OPTION))
                .any(|v| same_key(v, key))
        });
        let (row, col) = (self.cursor.row, self.cursor.col);
        self.primary.add_prompt_mark(
            row,
            PromptMark {
                kind,
                col,
                exit_code,
            },
        );
        let row = self.primary.active_row_id(row);
        self.emit(Event::PromptMark {
            kind,
            row,
            exit_code,
            signed,
        });
        self.capture.prompt(kind, row, exit_code, signed);
    }
}

/// The option of an OSC 133 mark that carries the terminal's key
/// (`k=<key>`; the proposal lets a mark carry `key=value` options after its
/// letter, and programs that do not know one ignore it).
const MARK_KEY_OPTION: &[u8] = b"k=";

/// Options of one mark looked at for the key.
const MAX_MARK_OPTIONS: usize = 16;

/// Whether `got` is `key`, looking at every byte whatever the first
/// difference (the time taken says nothing about the key).
fn same_key(got: &[u8], key: &[u8]) -> bool {
    if got.len() != key.len() {
        return false;
    }
    got.iter().zip(key).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

// ---------------------------------------------------------------- helpers

/// The OSC 8 acceptance rules of vt-core spec section 4 ("OSC 8") and
/// section 7: the URI is at most `hyperlink_uri_max_bytes`, every byte is in
/// 0x21..=0x7E, its RFC 3986 section 3.1 scheme is in
/// `Config::hyperlink_schemes` (case-insensitive), and the `id` is at most
/// `hyperlink_id_max_bytes`. Shared with snapshot restore, which must
/// re-apply the rules to links from an untrusted snapshot.
pub(crate) fn link_acceptable(
    config: &crate::config::Config,
    id: Option<&[u8]>,
    uri: &[u8],
) -> bool {
    let limits = &config.limits;
    if uri.len() > limits.hyperlink_uri_max_bytes
        || !uri.iter().all(|b| (0x21..=0x7e).contains(b))
        || id.is_some_and(|v| v.len() > limits.hyperlink_id_max_bytes)
    {
        return false;
    }
    uri_scheme(uri).is_some_and(|scheme| {
        config
            .hyperlink_schemes
            .iter()
            .any(|s| s.as_bytes().eq_ignore_ascii_case(scheme))
    })
}

/// The OSC 22 allow-list: CSS cursor names (daily-driver spec 13; names
/// from kitty "Mouse pointer shapes" and CSS Basic User Interface `cursor`).
pub(crate) const POINTER_SHAPES: [&str; 23] = [
    "default",
    "text",
    "pointer",
    "crosshair",
    "move",
    "not-allowed",
    "wait",
    "progress",
    "help",
    "col-resize",
    "row-resize",
    "ew-resize",
    "ns-resize",
    "grab",
    "grabbing",
    "cell",
    "vertical-text",
    "context-menu",
    "alias",
    "copy",
    "no-drop",
    "zoom-in",
    "zoom-out",
];

/// OSC 99 notifications assembled at once (our choice).
pub(crate) const OSC99_PENDING_MAX: usize = 8;

/// Longest OSC 99 identifier accepted (our choice; kitty recommends
/// UUID-like ids, 36 bytes).
pub(crate) const OSC99_ID_MAX: usize = 64;

/// OSC 99 notifications in assembly (`d=0` chunks), oldest first. At most
/// [`OSC99_PENDING_MAX`] entries of at most `notification_max_bytes` text
/// each. Not snapshot state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Osc99Pending {
    entries: Vec<Osc99Entry>,
}

/// Which part a chunk adds to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Title,
    Body,
}

/// One notification in assembly. The carries hold up to three base64
/// symbols of an incomplete group, for payloads chunked after encoding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Osc99Entry {
    id: Vec<u8>,
    /// `u`, from the latest chunk that named one.
    urgency: Option<u8>,
    title: Vec<u8>,
    body: Vec<u8>,
    title_carry: Vec<u8>,
    body_carry: Vec<u8>,
}

impl Osc99Entry {
    /// Adds one chunk's payload to `part`, decoding base64 when `base64`.
    /// An invalid base64 group drops the whole chunk (and any carry).
    fn add(&mut self, part: Part, payload: &[u8], base64: bool, cap: usize) {
        if !base64 {
            self.flush(part, cap);
            self.append(part, payload, cap);
            return;
        }
        let room = self.room(cap);
        let carry = match part {
            Part::Title => &mut self.title_carry,
            Part::Body => &mut self.body_carry,
        };
        let mut buf = std::mem::take(carry);
        if room == 0 {
            return;
        }
        buf.extend_from_slice(payload);
        let full = buf.len() / 4 * 4;
        let mut out = Vec::new();
        for group in buf[..full].chunks(4) {
            if out.len() >= room {
                break;
            }
            match base64_decode(group) {
                Some(d) => out.extend_from_slice(&d),
                None => return,
            }
        }
        if out.len() < room {
            *carry = buf[full..].to_vec();
        }
        self.append(part, &out, cap);
    }

    /// Decodes a left-over carry of `part` (an unpadded final group).
    fn flush(&mut self, part: Part, cap: usize) {
        let carry = match part {
            Part::Title => std::mem::take(&mut self.title_carry),
            Part::Body => std::mem::take(&mut self.body_carry),
        };
        if let Some(d) = base64_decode(&carry) {
            self.append(part, &d, cap);
        }
    }

    /// Flushes both carries before the entry is emitted.
    fn finish(&mut self, cap: usize) {
        self.flush(Part::Title, cap);
        self.flush(Part::Body, cap);
    }

    /// Bytes left under `cap` for title plus body.
    fn room(&self, cap: usize) -> usize {
        cap.saturating_sub(self.title.len() + self.body.len())
    }

    /// Appends at most the remaining room, cut before a UTF-8 continuation
    /// byte so a character is never split.
    fn append(&mut self, part: Part, data: &[u8], cap: usize) {
        let mut take = data.len().min(self.room(cap));
        if take < data.len() {
            while take > 0 && data[take] & 0xC0 == 0x80 {
                take -= 1;
            }
        }
        let dst = match part {
            Part::Title => &mut self.title,
            Part::Body => &mut self.body,
        };
        dst.extend_from_slice(&data[..take]);
    }
}

/// The OSC 99 metadata keys this engine uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Osc99Meta<'a> {
    /// `i`; empty when absent.
    id: &'a [u8],
    /// `d`: `false` while more chunks follow.
    done: bool,
    /// `e=1`.
    base64: bool,
    /// `p`, default `title`.
    payload: &'a [u8],
    /// `u=0|1|2`; another value counts as absent.
    urgency: Option<u8>,
}

impl<'a> Osc99Meta<'a> {
    /// Parses `key=value:key=value…`. `None` when a used key has a bad
    /// value; unknown keys and elements without `=` are skipped. A key
    /// given twice keeps its last value.
    fn parse(meta: &'a [u8]) -> Option<Self> {
        let mut m = Self {
            id: b"",
            done: true,
            base64: false,
            payload: b"title",
            urgency: None,
        };
        for el in meta.split(|&b| b == b':') {
            let Some(eq) = el.iter().position(|&b| b == b'=') else {
                continue;
            };
            let (key, value) = (&el[..eq], &el[eq + 1..]);
            match key {
                b"i" => {
                    // kitty: identifiers are `[a-zA-Z0-9_-+.]`; terminals must
                    // reject or clean other ids before echoing them.
                    if value.len() > OSC99_ID_MAX
                        || !value.iter().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'.')
                        })
                    {
                        return None;
                    }
                    m.id = value;
                }
                b"d" => {
                    // kitty: "0" holds; any other value displays.
                    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
                        return None;
                    }
                    m.done = value != b"0";
                }
                b"e" => {
                    m.base64 = match value {
                        b"0" => false,
                        b"1" => true,
                        _ => return None,
                    };
                }
                b"p" => m.payload = value,
                b"u" => {
                    m.urgency = match value {
                        b"0" => Some(0),
                        b"1" => Some(1),
                        b"2" => Some(2),
                        _ => None,
                    };
                }
                _ => {}
            }
        }
        Some(m)
    }
}

/// Text with control characters (C0, DEL, C1) removed, truncated at a
/// character boundary to at most `max` bytes. The input is the parser's
/// re-encoded payload; any invalid UTF-8 is replaced, never trusted.
pub(super) fn clean_text(text: &[u8], max: usize) -> String {
    let s = String::from_utf8_lossy(text);
    let mut out = String::with_capacity(s.len().min(max));
    for c in s.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// A palette index in 0..=255, decimal.
fn parse_u8_index(f: &[u8]) -> Option<u8> {
    u8::try_from(parse_index(f)?).ok()
}

/// A colour number of 1 to 3 decimal digits (0..=999).
fn parse_index(f: &[u8]) -> Option<u16> {
    if f.is_empty() || f.len() > 3 || !f.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(f.iter().fold(0u16, |n, d| n * 10 + u16::from(d - b'0')))
}

/// The reply form xterm uses: `rgb:rrrr/gggg/bbbb`, 16 bits per channel.
fn rgb_spec(c: Rgb) -> String {
    let w = |v: u8| u16::from(v) * 257;
    format!("rgb:{:04x}/{:04x}/{:04x}", w(c.r), w(c.g), w(c.b))
}

/// Parses an X11 colour specification (Xlib `XParseColor`, "Color
/// Strings"): `rgb:h/h/h` with 1 to 4 hex digits per channel, each scaled
/// to the full range (`h` of n digits means h / (16^n - 1)); and the old
/// `#rgb`, `#rrggbb`, `#rrrgggbbb`, `#rrrrggggbbbb` forms, where the digits
/// are the most significant bits (not scaled). The `rgb:` prefix is matched
/// case-insensitively. Colour names and `rgbi:` are not supported.
fn parse_color(spec: &[u8]) -> Option<Rgb> {
    if spec.len() > 4 && spec[..4].eq_ignore_ascii_case(b"rgb:") {
        let mut ch = spec[4..].split(|&b| b == b'/');
        let (r, g, b) = (ch.next()?, ch.next()?, ch.next()?);
        if ch.next().is_some() {
            return None;
        }
        let scale = |h: &[u8]| -> Option<u8> {
            if h.is_empty() || h.len() > 4 {
                return None;
            }
            let v = hex_value(h)?;
            let max = (1u32 << (4 * h.len())) - 1;
            u8::try_from((v * 255 + max / 2) / max).ok()
        };
        return Some(Rgb::new(scale(r)?, scale(g)?, scale(b)?));
    }
    let hex = spec.strip_prefix(b"#")?;
    let n = hex.len() / 3;
    if hex.is_empty() || !hex.len().is_multiple_of(3) || n > 4 {
        return None;
    }
    let top = |h: &[u8]| -> Option<u8> {
        let v = hex_value(h)?;
        // Left-align the n*4 bits in 16, keep the top 8.
        u8::try_from((v << (16 - 4 * h.len())) >> 8).ok()
    };
    Some(Rgb::new(
        top(&hex[..n])?,
        top(&hex[n..2 * n])?,
        top(&hex[2 * n..])?,
    ))
}

/// The value of 1 to 8 hex digits.
fn hex_value(h: &[u8]) -> Option<u32> {
    if h.is_empty() || h.len() > 8 {
        return None;
    }
    h.iter().try_fold(0u32, |v, &d| {
        let d = char::from(d).to_digit(16)?;
        Some(v << 4 | d)
    })
}

/// The RFC 3986 section 3.1 scheme of `uri`: `ALPHA *( ALPHA / DIGIT / "+"
/// / "-" / "." )` followed by `:`.
fn uri_scheme(uri: &[u8]) -> Option<&[u8]> {
    let end = uri.iter().position(|&b| b == b':')?;
    let s = &uri[..end];
    let first = *s.first()?;
    (first.is_ascii_alphabetic()
        && s.iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then_some(s)
}

/// Parses an OSC 7 `file://host/path` URI; see [`TermState::osc_cwd`].
fn parse_file_uri(uri: &[u8], max: usize) -> Option<WorkingDirectory> {
    let scheme = uri_scheme(uri)?;
    if !scheme.eq_ignore_ascii_case(b"file") {
        return None;
    }
    let rest = uri.get(scheme.len() + 1..)?.strip_prefix(b"//")?;
    let slash = rest.iter().position(|&b| b == b'/')?;
    let (host, path) = rest.split_at(slash);
    // RFC 3986 3.2.2: a reg-name is unreserved / pct-encoded / sub-delims;
    // keep it simple and safe: printable ASCII other than '?', '#', '@'
    // only, and no longer than a DNS name (RFC 1035 2.3.4: 255 octets).
    if host.len() > 255
        || !host
            .iter()
            .all(|b| (0x21..=0x7e).contains(b) && !matches!(b, b'?' | b'#' | b'@'))
    {
        return None;
    }
    let path = &path[..path
        .iter()
        .position(|&b| b == b'?' || b == b'#')
        .unwrap_or(path.len())];
    let decoded = percent_decode(path, max)?;
    let path = String::from_utf8(decoded).ok()?;
    if path.chars().any(char::is_control) {
        return None;
    }
    let host = (!host.is_empty()).then(|| String::from_utf8_lossy(host).into_owned());
    Some(WorkingDirectory { host, path })
}

/// RFC 3986 2.1 percent-decoding. `None` on a malformed escape or when the
/// result would exceed `max` bytes (checked before it grows).
fn percent_decode(s: &[u8], max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len().min(max));
    let mut i = 0;
    while let Some(&b) = s.get(i) {
        let v = if b == b'%' {
            let h = s.get(i + 1..i + 3)?;
            i += 3;
            u8::try_from(hex_value(h)?).ok()?
        } else {
            i += 1;
            b
        };
        if out.len() >= max {
            return None;
        }
        out.push(v);
    }
    Some(out)
}

/// OSC 52 `Pc`: characters from `c p q s 0-7` (xterm ctlseqs). Empty means
/// `s 0`. Unknown characters are ignored; a non-empty `Pc` naming no valid
/// target is refused.
fn parse_targets(pc: &[u8]) -> Option<ClipboardTargets> {
    let mut t = ClipboardTargets::default();
    if pc.is_empty() {
        t.select = true;
        t.cut_buffers = 1;
        return Some(t);
    }
    let mut any = false;
    for &b in pc {
        match b {
            b'c' => t.clipboard = true,
            b'p' => t.primary = true,
            b'q' => t.secondary = true,
            b's' => t.select = true,
            b'0'..=b'7' => t.cut_buffers |= 1 << (b - b'0'),
            _ => continue,
        }
        any = true;
    }
    any.then_some(t)
}

/// `Pc` for a reply, in the canonical order `c p q s 0-7`.
fn targets_string(t: ClipboardTargets) -> String {
    let mut s = String::new();
    for (on, c) in [
        (t.clipboard, 'c'),
        (t.primary, 'p'),
        (t.secondary, 'q'),
        (t.select, 's'),
    ] {
        if on {
            s.push(c);
        }
    }
    for i in 0..8u8 {
        if t.cut_buffers & (1 << i) != 0 {
            s.push(char::from(b'0' + i));
        }
    }
    s
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// RFC 4648 section 4 base64, with padding.
pub(super) fn base64_encode(data: &[u8], out: &mut Vec<u8>) {
    for chunk in data.chunks(3) {
        let b = [
            chunk.first().copied().unwrap_or(0),
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        let sym = |shift: u32| B64[((n >> shift) & 63) as usize];
        out.push(sym(18));
        out.push(sym(12));
        out.push(if chunk.len() > 1 { sym(6) } else { b'=' });
        out.push(if chunk.len() > 2 { sym(0) } else { b'=' });
    }
}

/// RFC 4648 section 4 base64 decoding. Padding is optional (an unpadded
/// final group of 2 or 3 symbols is accepted), but when present it must be
/// correct and final. Any byte outside the alphabet, including whitespace,
/// makes the input invalid. Empty input decodes to empty data.
pub(super) fn base64_decode(s: &[u8]) -> Option<Vec<u8>> {
    let body = s
        .strip_suffix(b"==")
        .or_else(|| s.strip_suffix(b"="))
        .unwrap_or(s);
    if body.len() != s.len() && !s.len().is_multiple_of(4) {
        return None;
    }
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() / 4 * 3 + 2);
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    for chunk in body.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        let take = chunk.len() - 1;
        out.extend_from_slice(bytes.get(..take)?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::grid::Grid;

    #[test]
    fn base64_round_trip_and_rfc4648_vectors() {
        // RFC 4648 section 10 test vectors.
        for (plain, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut out = Vec::new();
            base64_encode(plain.as_bytes(), &mut out);
            assert_eq!(out, enc.as_bytes());
            assert_eq!(base64_decode(enc.as_bytes()).unwrap(), plain.as_bytes());
        }
        let all: Vec<u8> = (0..=255).collect();
        let mut out = Vec::new();
        base64_encode(&all, &mut out);
        assert_eq!(base64_decode(&out).unwrap(), all);
    }

    #[test]
    fn percent_decode_cap_checked_before_growth() {
        assert_eq!(percent_decode(b"/a%41", 3).unwrap(), b"/aA");
        assert!(percent_decode(b"/a%41b", 3).is_none());
        assert!(percent_decode(b"%4", 9).is_none());
    }

    #[test]
    fn prompt_mark_ignored_while_alternate_active() {
        let mut t = TermState::new(Config::default());
        t.alternate = Some(Grid::new(Screen::Alternate, t.config.size));
        t.active = Screen::Alternate;
        t.osc_prompt(b"A");
        assert!(t.events.is_empty());
        let row = t.primary.active_row(0).unwrap();
        assert!(row.row().prompt_marks().is_empty());
    }

    #[test]
    fn pen_link_is_a_gc_root() {
        let mut t = TermState::new(Config::default());
        t.config.limits.hyperlinks_max = 1;
        let id = t.accept_link(b"", b"http://a/").unwrap();
        // Referenced from the pen only: survives the sweep the next intern
        // forces, so the table stays full and the new link is rejected.
        t.cursor.pen.hyperlink = Some(id);
        assert!(t.accept_link(b"", b"http://b/").is_none());
        assert_eq!(t.hyperlinks.get(id).unwrap().uri(), "http://a/");
    }
}
