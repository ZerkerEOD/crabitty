//! A scripted fake tmux server speaking control mode, for tests.
//!
//! Written from the tmux manual page alone (CONTROL MODE, FORMATS and the
//! command descriptions), never from tmux's source, and following the
//! unverified facts of `facts.rs` exactly: it is what the integration
//! believes tmux does, not a recording of tmux. It understands the
//! command lines `tmux_cc::Commands` builds (single-quoted words, no
//! escapes) and answers each with one `%begin`/`%end` (or `%error`) block,
//! then writes the notifications the command caused.
//!
//! [`FakeConn`] serves it over an in-process pipe pair (`Read`/`Write`),
//! as the placements read and write a `tmux -C` process or an ssh pipe.
//! Tests reach the server through [`FakeConn::with`] to make panes print,
//! inject raw bytes (a hostile server) or look at what was received.
//!
//! This file is shared by both placements' tests.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A layout cell of the fake (geometry is computed from the window size).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FakeCell {
    /// A pane.
    Pane(u32),
    /// Children left to right.
    Row(Vec<FakeCell>),
    /// Children top to bottom.
    Column(Vec<FakeCell>),
}

/// A session.
#[derive(Clone, Debug)]
pub struct FakeSession {
    /// `$id`.
    pub id: u32,
    /// Name.
    pub name: String,
    /// Current window.
    pub current: u32,
}

/// A window.
#[derive(Clone, Debug)]
pub struct FakeWindow {
    /// `@id`.
    pub id: u32,
    /// Session.
    pub session: u32,
    /// Index.
    pub index: u32,
    /// Name.
    pub name: String,
    /// Layout.
    pub layout: FakeCell,
    /// Active pane.
    pub active: u32,
    /// Zoomed.
    pub zoomed: bool,
    /// Size.
    pub cols: u16,
    /// Size.
    pub rows: u16,
}

/// A pane.
#[derive(Clone, Debug, Default)]
pub struct FakePane {
    /// History lines then screen lines (as `capture-pane -e` prints them).
    pub lines: Vec<String>,
    /// History lines in `lines`.
    pub history: u32,
    /// In a tmux mode.
    pub in_mode: bool,
    /// Alternate screen on.
    pub alternate: bool,
    /// Cursor.
    pub cursor: (u16, u16),
    /// `pane_pid` (empty when `None`).
    pub pid: Option<u32>,
}

/// The fake server.
#[derive(Debug)]
pub struct FakeTmux {
    /// `#{version}`.
    pub version: String,
    time: u64,
    number: u64,
    /// Sessions by id.
    pub sessions: BTreeMap<u32, FakeSession>,
    /// Windows by id.
    pub windows: BTreeMap<u32, FakeWindow>,
    /// Panes by id.
    pub panes: BTreeMap<u32, FakePane>,
    next: (u32, u32, u32),
    /// The session the control client is attached to.
    pub attached: Option<u32>,
    /// Every command line received, in order.
    pub received: Vec<String>,
    /// Bytes `send-keys -H` delivered, per pane, in order.
    pub keys: Vec<(u32, Vec<u8>)>,
    /// Echo `send-keys` bytes as `%output` (a shell echoing its input).
    pub echo: bool,
    /// Send a startup block on attach (fact 1); tests turn it off.
    pub startup_block: bool,
    /// Every captured line is replaced by the capture block's own
    /// terminator (pane text forging the end of the reply, ADR 0107).
    pub forge_terminators: bool,
    /// Panes that close just before their next `capture-pane` runs (the
    /// race between a pane listing and its capture): tmux reports the
    /// layout change, then the capture fails.
    pub vanish_on_capture: BTreeSet<u32>,
    /// Panes paused by flow control.
    pub paused: BTreeSet<u32>,
    /// `pause-after` value set.
    pub pause_after: Option<String>,
    /// `refresh-client -C` sizes received.
    pub client_sizes: Vec<String>,
    partial: Vec<u8>,
    out: Vec<u8>,
    exited: bool,
}

/// `%output` escaping (fact 3): bytes below 0x20 and the backslash as a
/// backslash and three octal digits.
#[must_use]
pub fn escape_output(b: &[u8]) -> String {
    let mut s = String::new();
    for &c in b {
        if c < 0x20 || c == b'\\' {
            s.push_str(&format!("\\{c:03o}"));
        } else {
            s.push(c as char);
        }
    }
    s
}

fn escape_raw(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    for &c in b {
        if c < 0x20 || c == b'\\' {
            v.extend_from_slice(format!("\\{c:03o}").as_bytes());
        } else {
            v.push(c);
        }
    }
    v
}

/// Words of a command line: spaces separate, single quotes group (no
/// escapes inside), as tmux's parser treats the lines `Commands` builds.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in line.chars() {
        match c {
            '\'' => {
                quoted = !quoted;
                any = true;
            }
            ' ' if !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn sigil(s: &str, c: char) -> Option<u32> {
    s.strip_prefix(c)?.parse().ok()
}

impl Default for FakeTmux {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeTmux {
    /// A server of version 3.4 with no sessions.
    #[must_use]
    pub fn new() -> Self {
        Self {
            version: "3.4".into(),
            time: 1_700_000_000,
            number: 100,
            sessions: BTreeMap::new(),
            windows: BTreeMap::new(),
            panes: BTreeMap::new(),
            next: (0, 1, 1),
            attached: None,
            received: Vec::new(),
            keys: Vec::new(),
            echo: true,
            startup_block: true,
            forge_terminators: false,
            vanish_on_capture: BTreeSet::new(),
            paused: BTreeSet::new(),
            pause_after: None,
            client_sizes: Vec::new(),
            partial: Vec::new(),
            out: Vec::new(),
            exited: false,
        }
    }

    /// Adds a session with one window of one pane (`cols`×`rows`); returns
    /// `($S, @W, %P)`.
    pub fn add_session(&mut self, name: &str, cols: u16, rows: u16) -> (u32, u32, u32) {
        let s = self.next.0;
        self.next.0 += 1;
        let (w, p) = self.new_window_raw(s, name, cols, rows);
        self.sessions.insert(
            s,
            FakeSession {
                id: s,
                name: name.into(),
                current: w,
            },
        );
        (s, w, p)
    }

    fn new_window_raw(&mut self, session: u32, name: &str, cols: u16, rows: u16) -> (u32, u32) {
        let w = self.next.1;
        self.next.1 += 1;
        let p = self.new_pane_raw();
        let index = self
            .windows
            .values()
            .filter(|x| x.session == session)
            .map(|x| x.index + 1)
            .max()
            .unwrap_or(0);
        self.windows.insert(
            w,
            FakeWindow {
                id: w,
                session,
                index,
                name: name.into(),
                layout: FakeCell::Pane(p),
                active: p,
                zoomed: false,
                cols,
                rows,
            },
        );
        (w, p)
    }

    fn new_pane_raw(&mut self) -> u32 {
        let p = self.next.2;
        self.next.2 += 1;
        self.panes.insert(p, FakePane::default());
        p
    }

    /// The bytes tmux writes when a control client attaches to `session`
    /// (or the first session): the startup block (fact 1) and
    /// `%session-changed` (fact 2), or an error block and `%exit`.
    pub fn attach(&mut self, session: Option<&str>) {
        let found = match session {
            Some(n) => self.sessions.values().find(|s| s.name == n).map(|s| s.id),
            None => self.sessions.keys().next().copied(),
        };
        match found {
            Some(s) => {
                if self.startup_block {
                    self.block(&[], false);
                }
                self.attached = Some(s);
                let name = self.sessions[&s].name.clone();
                self.note(&format!("%session-changed ${s} {name}"));
            }
            None => {
                self.block(&["can't find session".into()], true);
                self.note("%exit");
                self.exited = true;
            }
        }
    }

    /// Takes what the server wrote.
    pub fn take_out(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// Writes raw bytes as if tmux sent them (hostile-server tests).
    pub fn inject(&mut self, raw: &[u8]) {
        self.out.extend_from_slice(raw);
    }

    /// A pane prints `bytes` (`%output`, fact 3); paused panes print
    /// nothing.
    pub fn print(&mut self, pane: u32, bytes: &[u8]) {
        if self.paused.contains(&pane) || self.exited {
            return;
        }
        self.out
            .extend_from_slice(format!("%output %{pane} ").as_bytes());
        self.out.extend_from_slice(&escape_raw(bytes));
        self.out.push(b'\n');
    }

    /// Pauses a pane (flow control, fact 11).
    pub fn pause(&mut self, pane: u32) {
        self.paused.insert(pane);
        self.note(&format!("%pause %{pane}"));
    }

    /// Ends the server (`%exit`).
    pub fn exit(&mut self, reason: Option<&str>) {
        match reason {
            Some(r) => self.note(&format!("%exit {r}")),
            None => self.note("%exit"),
        }
        self.exited = true;
    }

    /// Whether `%exit` was sent.
    #[must_use]
    pub fn has_exited(&self) -> bool {
        self.exited
    }

    fn note(&mut self, line: &str) {
        self.out.extend_from_slice(line.as_bytes());
        self.out.push(b'\n');
    }

    fn block(&mut self, body: &[String], error: bool) {
        self.number += 1;
        let (t, n) = (self.time, self.number);
        self.note(&format!("%begin {t} {n} 1"));
        for l in body {
            self.note(l);
        }
        let end = if error { "%error" } else { "%end" };
        self.note(&format!("{end} {t} {n} 1"));
    }

    /// Bytes on tmux's standard input (command lines).
    pub fn input(&mut self, bytes: &[u8]) {
        self.partial.extend_from_slice(bytes);
        while let Some(i) = self.partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
            if self.exited {
                continue;
            }
            self.received.push(line.clone());
            self.command(&line);
        }
    }

    // ------------------------------------------------------------ layouts

    fn geometry(
        cell: &FakeCell,
        (x, y, cols, rows): (u16, u16, u16, u16),
        out: &mut String,
        sizes: &mut BTreeMap<u32, (u16, u16)>,
    ) {
        out.push_str(&format!("{cols}x{rows},{x},{y}"));
        match cell {
            FakeCell::Pane(p) => {
                out.push_str(&format!(",{p}"));
                sizes.insert(*p, (cols, rows));
            }
            FakeCell::Row(kids) | FakeCell::Column(kids) => {
                let row = matches!(cell, FakeCell::Row(_));
                let n = u16::try_from(kids.len()).unwrap_or(1).max(1);
                let len = if row { cols } else { rows };
                let avail = len.saturating_sub(n - 1);
                let each = avail / n;
                let extra = avail % n;
                out.push(if row { '{' } else { '[' });
                let mut pos = if row { x } else { y };
                for (i, k) in kids.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let l = each + u16::from(u16::try_from(i).unwrap_or(u16::MAX) < extra);
                    let g = if row {
                        (pos, y, l, rows)
                    } else {
                        (x, pos, cols, l)
                    };
                    Self::geometry(k, g, out, sizes);
                    pos += l + 1;
                }
                out.push(if row { '}' } else { ']' });
            }
        }
    }

    /// The window's layout string (fact 6). The checksum is a stand-in
    /// (tmux's algorithm is not in the manual; the client ignores it).
    #[must_use]
    pub fn layout(&self, w: u32) -> String {
        let win = &self.windows[&w];
        let mut body = String::new();
        let mut sizes = BTreeMap::new();
        Self::geometry(
            &win.layout,
            (0, 0, win.cols, win.rows),
            &mut body,
            &mut sizes,
        );
        let sum = body
            .bytes()
            .fold(0u16, |a, b| a.wrapping_mul(31).wrapping_add(u16::from(b)));
        format!("{sum:04x},{body}")
    }

    /// Pane sizes of a window.
    #[must_use]
    pub fn pane_sizes(&self, w: u32) -> BTreeMap<u32, (u16, u16)> {
        let win = &self.windows[&w];
        let mut sizes = BTreeMap::new();
        Self::geometry(
            &win.layout,
            (0, 0, win.cols, win.rows),
            &mut String::new(),
            &mut sizes,
        );
        sizes
    }

    fn layout_note(&mut self, w: u32) {
        let l = self.layout(w);
        let flags = if self.windows[&w].zoomed { "*Z" } else { "*" };
        self.note(&format!("%layout-change @{w} {l} {l} {flags}"));
    }

    fn split(cell: &mut FakeCell, target: u32, new: u32, row: bool) -> bool {
        if *cell == FakeCell::Pane(target) {
            let kids = vec![FakeCell::Pane(target), FakeCell::Pane(new)];
            *cell = if row {
                FakeCell::Row(kids)
            } else {
                FakeCell::Column(kids)
            };
            return true;
        }
        let is_row = matches!(cell, FakeCell::Row(_));
        let (FakeCell::Row(kids) | FakeCell::Column(kids)) = cell else {
            return false;
        };
        if is_row == row
            && let Some(i) = kids.iter().position(|k| *k == FakeCell::Pane(target))
        {
            kids.insert(i + 1, FakeCell::Pane(new));
            return true;
        }
        kids.iter_mut().any(|k| Self::split(k, target, new, row))
    }

    fn remove(cell: &mut FakeCell, target: u32) -> bool {
        let (FakeCell::Row(kids) | FakeCell::Column(kids)) = cell else {
            return false;
        };
        if let Some(i) = kids.iter().position(|k| *k == FakeCell::Pane(target)) {
            kids.remove(i);
        } else if !kids.iter_mut().any(|k| Self::remove(k, target)) {
            return false;
        }
        if kids.len() == 1 {
            let only = kids.remove(0);
            *cell = only;
        }
        true
    }

    fn cell_panes(cell: &FakeCell, out: &mut Vec<u32>) {
        match cell {
            FakeCell::Pane(p) => out.push(*p),
            FakeCell::Row(k) | FakeCell::Column(k) => {
                k.iter().for_each(|c| Self::cell_panes(c, out))
            }
        }
    }

    fn window_of(&self, pane: u32) -> Option<u32> {
        self.windows.values().find_map(|w| {
            let mut v = Vec::new();
            Self::cell_panes(&w.layout, &mut v);
            v.contains(&pane).then_some(w.id)
        })
    }

    // ------------------------------------------------------------ formats

    fn expand(&self, fmt: &str, s: Option<u32>, w: Option<u32>, p: Option<u32>) -> String {
        let mut out = String::new();
        let mut rest = fmt;
        while let Some(i) = rest.find("#{") {
            out.push_str(&rest[..i]);
            let after = &rest[i + 2..];
            let Some(j) = after.find('}') else {
                out.push_str(&rest[i..]);
                return out;
            };
            out.push_str(&self.var(&after[..j], s, w, p));
            rest = &after[j + 1..];
        }
        out.push_str(rest);
        out
    }

    fn var(&self, name: &str, s: Option<u32>, w: Option<u32>, p: Option<u32>) -> String {
        let flag = |b: bool| if b { "1" } else { "0" }.to_string();
        let win = w.and_then(|w| self.windows.get(&w));
        let pane = p.and_then(|p| self.panes.get(&p));
        let size = match (w, p) {
            (Some(w), Some(p)) => self.pane_sizes(w).get(&p).copied(),
            _ => None,
        };
        match name {
            "version" => self.version.clone(),
            "session_id" => s.map(|s| format!("${s}")).unwrap_or_default(),
            "session_name" => s
                .and_then(|s| self.sessions.get(&s))
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            "window_id" => w.map(|w| format!("@{w}")).unwrap_or_default(),
            "window_index" => win.map(|w| w.index.to_string()).unwrap_or_default(),
            "window_active" => flag(win.is_some_and(|w| {
                self.sessions
                    .get(&w.session)
                    .is_some_and(|s| s.current == w.id)
            })),
            "window_zoomed_flag" => flag(win.is_some_and(|w| w.zoomed)),
            "window_layout" => w.map(|w| self.layout(w)).unwrap_or_default(),
            "window_name" => win.map(|w| w.name.clone()).unwrap_or_default(),
            "pane_id" => p.map(|p| format!("%{p}")).unwrap_or_default(),
            "pane_active" => flag(win.is_some_and(|w| Some(w.active) == p)),
            "pane_width" => size.map(|s| s.0.to_string()).unwrap_or_default(),
            "pane_height" => size.map(|s| s.1.to_string()).unwrap_or_default(),
            "pane_in_mode" => flag(pane.is_some_and(|x| x.in_mode)),
            "alternate_on" => flag(pane.is_some_and(|x| x.alternate)),
            "cursor_x" => pane.map(|x| x.cursor.0.to_string()).unwrap_or_default(),
            "cursor_y" => pane.map(|x| x.cursor.1.to_string()).unwrap_or_default(),
            "history_size" => pane.map(|x| x.history.to_string()).unwrap_or_default(),
            "pane_pid" => pane
                .and_then(|x| x.pid)
                .map(|v| v.to_string())
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    fn flag_value<'a>(w: &'a [String], flag: &str) -> Option<&'a str> {
        w.iter()
            .position(|x| x == flag)
            .and_then(|i| w.get(i + 1))
            .map(String::as_str)
    }

    // ------------------------------------------------------------ commands

    #[allow(clippy::too_many_lines)]
    fn command(&mut self, line: &str) {
        let w = words(line);
        let Some(cmd) = w.first().cloned() else {
            return self.block(&[], false);
        };
        let target = Self::flag_value(&w, "-t").map(str::to_owned);
        let err = |me: &mut Self, m: &str| me.block(&[m.to_owned()], true);
        match cmd.as_str() {
            "display-message" => {
                let fmt = w.last().cloned().unwrap_or_default();
                let s = self.attached;
                let body = self.expand(&fmt, s, None, None);
                self.block(&[body], false);
            }
            "list-sessions" => {
                let fmt = Self::flag_value(&w, "-F").unwrap_or("").to_owned();
                let body: Vec<String> = self
                    .sessions
                    .keys()
                    .map(|s| self.expand(&fmt, Some(*s), None, None))
                    .collect();
                self.block(&body, false);
            }
            "list-windows" => {
                let fmt = Self::flag_value(&w, "-F").unwrap_or("").to_owned();
                let Some(s) = target.as_deref().and_then(|t| sigil(t, '$')) else {
                    return err(self, "can't find session");
                };
                let mut ws: Vec<&FakeWindow> =
                    self.windows.values().filter(|x| x.session == s).collect();
                ws.sort_by_key(|x| x.index);
                let body: Vec<String> = ws
                    .iter()
                    .map(|x| self.expand(&fmt, Some(s), Some(x.id), None))
                    .collect();
                self.block(&body, false);
            }
            "list-panes" => {
                let fmt = Self::flag_value(&w, "-F").unwrap_or("").to_owned();
                let Some(s) = target.as_deref().and_then(|t| sigil(t, '$')) else {
                    return err(self, "can't find session");
                };
                let mut body = Vec::new();
                for win in self.windows.values().filter(|x| x.session == s) {
                    let mut ps = Vec::new();
                    Self::cell_panes(&win.layout, &mut ps);
                    for p in ps {
                        body.push(self.expand(&fmt, Some(s), Some(win.id), Some(p)));
                    }
                }
                self.block(&body, false);
            }
            "capture-pane" => {
                let Some(p) = target.as_deref().and_then(|t| sigil(t, '%')) else {
                    return err(self, "can't find pane");
                };
                if self.vanish_on_capture.remove(&p) {
                    self.close_pane(p);
                }
                let (Some(start), Some(end)) = (
                    Self::flag_value(&w, "-S").and_then(|v| v.parse::<i64>().ok()),
                    Self::flag_value(&w, "-E").and_then(|v| v.parse::<i64>().ok()),
                ) else {
                    return err(self, "bad bounds");
                };
                let Some(pane) = self.panes.get(&p) else {
                    return err(self, "can't find pane");
                };
                // Fact 8: exactly end - start + 1 lines; line 0 is the
                // first screen line, negative lines are history.
                let h = i64::from(pane.history);
                let mut body: Vec<String> = (start..=end)
                    .map(|i| {
                        usize::try_from(h + i)
                            .ok()
                            .and_then(|k| pane.lines.get(k).cloned())
                            .unwrap_or_default()
                    })
                    .collect();
                if self.forge_terminators {
                    // Pane text equal to this very block's terminator
                    // (`block` numbers the block `number + 1`).
                    let forged = format!("%end {} {} 1", self.time, self.number + 1);
                    for l in &mut body {
                        l.clone_from(&forged);
                    }
                }
                self.block(&body, false);
            }
            "send-keys" => {
                let Some(p) = target.as_deref().and_then(|t| sigil(t, '%')) else {
                    return err(self, "can't find pane");
                };
                if !w.iter().any(|x| x == "-H") {
                    return err(self, "only -H is expected");
                }
                let start = w.iter().position(|x| x == "-H").map_or(w.len(), |i| i + 1);
                let mut bytes = Vec::new();
                for h in &w[start..] {
                    match u8::from_str_radix(h, 16) {
                        Ok(b) if h.len() == 2 => bytes.push(b),
                        _ => return err(self, "bad hex"),
                    }
                }
                self.block(&[], false);
                self.keys.push((p, bytes.clone()));
                if self.echo {
                    self.print(p, &bytes);
                }
            }
            "refresh-client" => {
                if let Some(v) = Self::flag_value(&w, "-C") {
                    self.client_sizes.push(v.to_owned());
                    let size = v.rsplit(':').next().unwrap_or("");
                    let Some((c, r)) = size.split_once('x') else {
                        return err(self, "bad size");
                    };
                    let (Ok(c), Ok(r)) = (c.parse::<u16>(), r.parse::<u16>()) else {
                        return err(self, "bad size");
                    };
                    self.block(&[], false);
                    let ids: Vec<u32> = self
                        .windows
                        .values()
                        .filter(|x| Some(x.session) == self.attached)
                        .map(|x| x.id)
                        .collect();
                    for id in ids {
                        let win = self.windows.get_mut(&id).expect("window");
                        if (win.cols, win.rows) != (c, r) {
                            win.cols = c;
                            win.rows = r;
                            self.layout_note(id);
                        }
                    }
                } else if let Some(v) = Self::flag_value(&w, "-f") {
                    self.pause_after = Some(v.to_owned());
                    self.block(&[], false);
                } else if let Some(v) = Self::flag_value(&w, "-A") {
                    self.block(&[], false);
                    if let Some((p, state)) = v.split_once(':')
                        && let Some(p) = sigil(p, '%')
                        && state == "continue"
                        && self.paused.remove(&p)
                    {
                        self.note(&format!("%continue %{p}"));
                    }
                } else {
                    err(self, "unexpected refresh-client");
                }
            }
            "switch-client" => {
                let Some(s) = target.as_deref().and_then(|t| sigil(t, '$')) else {
                    return err(self, "can't find session");
                };
                let Some(name) = self.sessions.get(&s).map(|x| x.name.clone()) else {
                    return err(self, "can't find session");
                };
                self.block(&[], false);
                self.attached = Some(s);
                self.note(&format!("%session-changed ${s} {name}"));
            }
            "split-window" => {
                let Some(p) = target.as_deref().and_then(|t| sigil(t, '%')) else {
                    return err(self, "can't find pane");
                };
                let Some(win) = self.window_of(p) else {
                    return err(self, "can't find pane");
                };
                let row = w.iter().any(|x| x == "-h");
                let new = self.new_pane_raw();
                let ok = Self::split(
                    &mut self.windows.get_mut(&win).expect("window").layout,
                    p,
                    new,
                    row,
                );
                if !ok {
                    return err(self, "split failed");
                }
                self.block(&[], false);
                let wi = self.windows.get_mut(&win).expect("window");
                wi.active = new;
                wi.zoomed = false;
                self.layout_note(win);
                self.note(&format!("%window-pane-changed @{win} %{new}"));
            }
            "kill-pane" => {
                let Some(p) = target.as_deref().and_then(|t| sigil(t, '%')) else {
                    return err(self, "can't find pane");
                };
                if self.window_of(p).is_none() {
                    return err(self, "can't find pane");
                }
                self.block(&[], false);
                self.close_pane(p);
            }
            "select-pane" => {
                let Some(p) = target.as_deref().and_then(|t| sigil(t, '%')) else {
                    return err(self, "can't find pane");
                };
                let Some(win) = self.window_of(p) else {
                    return err(self, "can't find pane");
                };
                self.block(&[], false);
                let wi = self.windows.get_mut(&win).expect("window");
                if wi.active != p {
                    wi.active = p;
                    self.note(&format!("%window-pane-changed @{win} %{p}"));
                }
            }
            "select-window" => {
                let Some(win) = target.as_deref().and_then(|t| sigil(t, '@')) else {
                    return err(self, "can't find window");
                };
                let Some(s) = self.windows.get(&win).map(|x| x.session) else {
                    return err(self, "can't find window");
                };
                self.block(&[], false);
                self.sessions.get_mut(&s).expect("session").current = win;
                self.note(&format!("%session-window-changed ${s} @{win}"));
            }
            "resize-pane" => {
                let Some(p) = target.as_deref().and_then(|t| sigil(t, '%')) else {
                    return err(self, "can't find pane");
                };
                let Some(win) = self.window_of(p) else {
                    return err(self, "can't find pane");
                };
                if w.iter().any(|x| x == "-Z") {
                    self.block(&[], false);
                    let wi = self.windows.get_mut(&win).expect("window");
                    wi.zoomed = !wi.zoomed;
                    wi.active = p;
                    self.layout_note(win);
                } else {
                    // Accepted; the fake's geometry is even and does not move.
                    self.block(&[], false);
                }
            }
            "new-window" => {
                let Some(s) = target.as_deref().and_then(|t| sigil(t, '$')) else {
                    return err(self, "can't find session");
                };
                let (cols, rows) = self
                    .windows
                    .values()
                    .find(|x| x.session == s)
                    .map_or((80, 24), |x| (x.cols, x.rows));
                self.block(&[], false);
                let (win, _) = self.new_window_raw(s, "shell", cols, rows);
                self.sessions.get_mut(&s).expect("session").current = win;
                self.note(&format!("%window-add @{win}"));
                self.note(&format!("%session-window-changed ${s} @{win}"));
            }
            "kill-window" => {
                let Some(win) = target.as_deref().and_then(|t| sigil(t, '@')) else {
                    return err(self, "can't find window");
                };
                if !self.windows.contains_key(&win) {
                    return err(self, "can't find window");
                }
                self.block(&[], false);
                self.close_window(win);
            }
            "rename-window" => {
                let Some(win) = target.as_deref().and_then(|t| sigil(t, '@')) else {
                    return err(self, "can't find window");
                };
                let name = w.last().cloned().unwrap_or_default();
                let Some(wi) = self.windows.get_mut(&win) else {
                    return err(self, "can't find window");
                };
                wi.name.clone_from(&name);
                self.block(&[], false);
                self.note(&format!("%window-renamed @{win} {name}"));
            }
            "move-window" => {
                let src = Self::flag_value(&w, "-s").and_then(|t| sigil(t, '@'));
                let dst = target
                    .as_deref()
                    .and_then(|t| t.split_once(':'))
                    .and_then(|(s, i)| Some((sigil(s, '$')?, i.parse::<u32>().ok()?)));
                let (Some(src), Some((s, index))) = (src, dst) else {
                    return err(self, "bad move");
                };
                if self
                    .windows
                    .values()
                    .any(|x| x.session == s && x.index == index)
                {
                    return err(self, "index in use");
                }
                let Some(wi) = self.windows.get_mut(&src) else {
                    return err(self, "can't find window");
                };
                wi.index = index;
                self.block(&[], false);
            }
            "select-layout" => {
                let Some(win) = target.as_deref().and_then(|t| sigil(t, '@')) else {
                    return err(self, "can't find window");
                };
                let Some(wi) = self.windows.get_mut(&win) else {
                    return err(self, "can't find window");
                };
                let mut ps = Vec::new();
                Self::cell_panes(&wi.layout, &mut ps);
                let kids: Vec<FakeCell> = ps.into_iter().map(FakeCell::Pane).collect();
                wi.layout = if kids.len() == 1 {
                    kids[0].clone()
                } else if w.iter().any(|x| x == "even-horizontal") {
                    FakeCell::Row(kids)
                } else {
                    FakeCell::Column(kids)
                };
                self.block(&[], false);
                self.layout_note(win);
            }
            "detach-client" => {
                self.block(&[], false);
                self.exit(Some("detached"));
            }
            "kill-server" => {
                self.block(&[], false);
                self.exit(Some("server exited"));
            }
            other => {
                let m = format!("unknown command: {other}");
                err(self, &m);
            }
        }
    }

    /// Removes pane `p` with its notifications (its window's layout, or
    /// the window when it was the last pane).
    fn close_pane(&mut self, p: u32) {
        let Some(win) = self.window_of(p) else {
            return;
        };
        self.panes.remove(&p);
        let removed = {
            let wi = self.windows.get_mut(&win).expect("window");
            if wi.layout == FakeCell::Pane(p) {
                true
            } else {
                Self::remove(&mut wi.layout, p);
                let mut ps = Vec::new();
                Self::cell_panes(&wi.layout, &mut ps);
                if wi.active == p {
                    wi.active = ps[0];
                }
                false
            }
        };
        if removed {
            self.close_window(win);
        } else {
            self.layout_note(win);
            let a = self.windows[&win].active;
            self.note(&format!("%window-pane-changed @{win} %{a}"));
        }
    }

    fn close_window(&mut self, win: u32) {
        let Some(wi) = self.windows.remove(&win) else {
            return;
        };
        let mut ps = Vec::new();
        Self::cell_panes(&wi.layout, &mut ps);
        for p in ps {
            self.panes.remove(&p);
        }
        self.note(&format!("%window-close @{win}"));
        let left: Vec<u32> = self
            .windows
            .values()
            .filter(|x| x.session == wi.session)
            .map(|x| x.id)
            .collect();
        match left.first() {
            None => {
                self.sessions.remove(&wi.session);
                if self.attached == Some(wi.session) {
                    self.exit(None);
                }
            }
            Some(&next) => {
                let s = self.sessions.get_mut(&wi.session).expect("session");
                if s.current == win {
                    s.current = next;
                    let sid = s.id;
                    self.note(&format!("%session-window-changed ${sid} @{next}"));
                }
            }
        }
    }
}

// ------------------------------------------------------------ connection

#[derive(Debug)]
struct Shared {
    tmux: Mutex<(FakeTmux, bool)>,
    cv: Condvar,
}

/// The fake served over an in-process pipe pair.
#[derive(Clone, Debug)]
pub struct FakeConn(Arc<Shared>);

/// tmux's standard output.
#[derive(Debug)]
pub struct FakeReader(Arc<Shared>);

/// tmux's standard input.
#[derive(Debug)]
pub struct FakeWriter(Arc<Shared>);

fn lock(s: &Shared) -> MutexGuard<'_, (FakeTmux, bool)> {
    s.tmux
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl FakeConn {
    /// Serves `tmux`, which has already been attached (its startup bytes
    /// are the first read).
    #[must_use]
    pub fn new(tmux: FakeTmux) -> Self {
        Self(Arc::new(Shared {
            tmux: Mutex::new((tmux, false)),
            cv: Condvar::new(),
        }))
    }

    /// Reader and writer ends.
    #[must_use]
    pub fn ends(&self) -> (FakeReader, FakeWriter) {
        (FakeReader(self.0.clone()), FakeWriter(self.0.clone()))
    }

    /// Runs `f` on the server, then wakes the reader.
    pub fn with<R>(&self, f: impl FnOnce(&mut FakeTmux) -> R) -> R {
        let r = f(&mut lock(&self.0).0);
        self.0.cv.notify_all();
        r
    }

    /// Closes the pipe: reads end, writes fail.
    pub fn close(&self) {
        lock(&self.0).1 = true;
        self.0.cv.notify_all();
    }

    /// Waits up to `d` until `f` holds on the server.
    pub fn wait_for(&self, d: Duration, f: impl Fn(&FakeTmux) -> bool) -> bool {
        let deadline = Instant::now() + d;
        let mut g = lock(&self.0);
        loop {
            if f(&g.0) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self
                .0
                .cv
                .wait_timeout(g, (deadline - now).min(Duration::from_millis(20)))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Read for FakeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut g = lock(&self.0);
        loop {
            if !g.0.out.is_empty() {
                let n = buf.len().min(g.0.out.len());
                buf[..n].copy_from_slice(&g.0.out[..n]);
                g.0.out.drain(..n);
                return Ok(n);
            }
            if g.1 {
                return Ok(0);
            }
            g = self
                .0
                .cv
                .wait_timeout(g, Duration::from_millis(50))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Write for FakeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut g = lock(&self.0);
        if g.1 {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        g.0.input(buf);
        drop(g);
        self.0.cv.notify_all();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
