//! What a terminal driver echoes for the bytes written to it: the bytes a
//! person typed or pasted, turned into the pieces of echo the driver
//! writes back, from the terminal's flags and special characters.
//!
//! The shapes follow what the Linux and BSD (macOS) terminal drivers do
//! with echo on: a typed character is echoed as itself; a control
//! character as `^X` with `ECHOCTL`; a newline as carriage return and
//! newline with `OPOST` and `ONLCR`; erase as backspace, space, backspace
//! with `ECHOE`, else as the erase character; kill as one such rub per
//! character or as the kill character and a newline; reprint as `^R`, a
//! newline and the line again; `ECHOPRT` prints erased characters again
//! between `\` and `/`; the start and stop characters of `IXON` are never
//! echoed; a signal character flushes what was not read yet (unless
//! `NOFLSH`) and is echoed. A model of the line being typed (at most
//! [`LINE_MAX`] bytes) tells what erase, kill and reprint act on.
//!
//! Typed text is a piece that must match. Everything else (`^X`, newlines,
//! rubs, tabs, which a driver writes as a tab or as spaces up to the next
//! tab stop, and text printed again) is optional: dropped where it
//! appears, skipped where it does not, because the driver's column and
//! what it held of the line before we saw it are not known.

use crabitty_pty::EchoModes;

/// Which terminal driver shapes the echo: they differ in a few places
/// (kill with `ECHOKE` but without `ECHOK`, end of file, literal next
/// outside canonical mode, word erase).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flavour {
    /// The Linux terminal driver.
    Linux,
    /// The BSD terminal driver (macOS).
    Bsd,
}

impl Flavour {
    /// The driver of the system this is built for.
    pub(crate) const HOST: Self = if cfg!(target_vendor = "apple") {
        Self::Bsd
    } else {
        Self::Linux
    };

    /// Whether the driver counts `c` as a control character (Linux's
    /// character table also counts `0x80` to `0x9f`).
    fn is_cntrl(self, c: u8) -> bool {
        c < 0x20 || c == 0x7f || (self == Self::Linux && (0x80..=0x9f).contains(&c))
    }
}

impl Default for Flavour {
    fn default() -> Self {
        Self::HOST
    }
}

/// The most of the line being typed the model keeps (the size of a
/// terminal's canonical line).
pub(crate) const LINE_MAX: usize = 4096;

/// What a piece of echo looks like.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// Exactly these bytes.
    Exact(Vec<u8>),
    /// A tab: a tab byte, or one to eight spaces (the column is unknown).
    Tab,
    /// One to eight backspaces (a tab rubbed out).
    Backspaces,
    /// A byte from `0x80` to `0x9f`: the byte itself, or `^` and the
    /// byte with bit 6 flipped (Linux counts these as control
    /// characters; a UTF-8 character can hold them).
    Either(u8),
}

/// One piece of expected echo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    pub(crate) shape: Shape,
    /// Skipped when it does not appear (formatting, text printed again,
    /// and everything a signal character may have flushed).
    pub(crate) optional: bool,
    /// Typed text (merged with the text before it when both are text of
    /// the same kind).
    pub(crate) text: bool,
}

/// What one byte of output does to a piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Accept {
    /// Taken; the piece goes on at this offset.
    More(usize),
    /// Taken; the piece is complete.
    Complete,
    /// Not this piece.
    Reject,
}

impl Piece {
    /// Its share of the expected-echo budget.
    pub(crate) fn size(&self) -> usize {
        match &self.shape {
            Shape::Exact(b) => b.len(),
            Shape::Tab | Shape::Backspaces | Shape::Either(_) => 1,
        }
    }

    /// Output byte `b` at offset `off` of this piece.
    pub(crate) fn accept(&self, off: usize, b: u8) -> Accept {
        let more = |n: usize, max: usize| {
            if n >= max {
                Accept::Complete
            } else {
                Accept::More(n)
            }
        };
        match &self.shape {
            Shape::Exact(x) => match x.get(off) {
                Some(&e) if e == b => more(off + 1, x.len()),
                _ => Accept::Reject,
            },
            Shape::Tab => match b {
                b'\t' if off == 0 => Accept::Complete,
                b' ' if off < 8 => more(off + 1, 8),
                _ => Accept::Reject,
            },
            Shape::Backspaces => match b {
                0x08 if off < 8 => more(off + 1, 8),
                _ => Accept::Reject,
            },
            Shape::Either(c) => match off {
                0 if b == *c => Accept::Complete,
                0 if b == b'^' => Accept::More(1),
                1 if b == *c ^ 0x40 => Accept::Complete,
                _ => Accept::Reject,
            },
        }
    }

    /// Whether the piece may be left at `off` and the next one tried.
    pub(crate) fn skippable(&self, off: usize) -> bool {
        self.optional || (off > 0 && matches!(self.shape, Shape::Tab | Shape::Backspaces))
    }
}

/// The pieces one write produces.
#[derive(Debug, Default)]
pub(crate) struct Out {
    pub(crate) pieces: Vec<Piece>,
    /// A signal character flushed what the program had not read: echo
    /// of earlier writes may never come.
    pub(crate) flushed: bool,
}

impl Out {
    /// Typed text (`optional` for text printed again).
    fn text(&mut self, b: u8, optional: bool) {
        if let Some(Piece {
            shape: Shape::Exact(v),
            optional: o,
            text: true,
        }) = self.pieces.last_mut()
            && *o == optional
        {
            v.push(b);
            return;
        }
        self.pieces.push(Piece {
            shape: Shape::Exact(vec![b]),
            optional,
            text: true,
        });
    }

    /// Formatting: exactly these bytes, optional.
    fn format(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.pieces.push(Piece {
            shape: Shape::Exact(bytes.to_vec()),
            optional: true,
            text: false,
        });
    }

    fn shape(&mut self, shape: Shape, optional: bool, text: bool) {
        self.pieces.push(Piece {
            shape,
            optional,
            text,
        });
    }

    /// Everything before a flushing signal character may or may not have
    /// been echoed.
    fn flush(&mut self) {
        for p in &mut self.pieces {
            p.optional = true;
        }
        self.flushed = true;
    }
}

/// Which erase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Erase {
    Char,
    Word,
    Kill,
}

/// The terminal's line as the model sees it, and the state the driver
/// keeps between characters.
#[derive(Clone, Debug, Default)]
pub(crate) struct LineModel {
    line: Vec<u8>,
    /// The literal-next character came: the next byte is plain text.
    lnext: bool,
    /// Inside `ECHOPRT`'s `\ … /`.
    erasing: bool,
    flavour: Flavour,
}

impl LineModel {
    #[cfg(test)]
    pub(crate) fn new(flavour: Flavour) -> Self {
        Self {
            flavour,
            ..Self::default()
        }
    }

    /// The line typed so far (tests).
    #[cfg(test)]
    pub(crate) fn line(&self) -> &[u8] {
        &self.line
    }

    /// One byte written to the terminal, with its flags `m`: updates the
    /// line and adds the echo it produces to `out`.
    pub(crate) fn feed(&mut self, c: u8, m: &EchoModes, out: &mut Out) {
        if self.lnext {
            self.lnext = false;
            self.plain(c, m, out);
            return;
        }
        let is = |x: Option<u8>, c: u8| x == Some(c);
        // Start and stop are taken by the driver and never echoed.
        if m.ixon && (is(m.vstart, c) || is(m.vstop, c)) {
            return;
        }
        if m.isig && (is(m.vintr, c) || is(m.vquit, c) || is(m.vsusp, c)) {
            if !m.noflsh {
                self.line.clear();
                self.erasing = false;
                out.flush();
            }
            if m.echo {
                out.format(&self.ctl(c, m));
            }
            return;
        }
        let c = match c {
            b'\r' if m.igncr => return,
            b'\r' if m.icrnl => b'\n',
            b'\n' if m.inlcr => b'\r',
            c => c,
        };
        if m.iexten && is(m.vlnext, c) && (m.icanon || self.flavour == Flavour::Bsd) {
            self.lnext = true;
            if m.echo {
                self.finish_erasing(out);
                let shown = match self.flavour {
                    Flavour::Linux => m.echoctl,
                    Flavour::Bsd => m.echoe,
                };
                if shown {
                    out.format(b"^\x08");
                } else if self.flavour == Flavour::Bsd {
                    out.format(&self.ctl(c, m));
                }
            }
            return;
        }
        if m.icanon {
            if is(m.verase, c) {
                self.erase(Erase::Char, c, m, out);
                return;
            }
            if is(m.vkill, c) {
                self.erase(Erase::Kill, c, m, out);
                return;
            }
            if m.iexten && is(m.vwerase, c) {
                self.erase(Erase::Word, c, m, out);
                return;
            }
            // Linux takes reprint as a special character only with echo.
            if m.iexten && is(m.vreprint, c) && (m.echo || self.flavour == Flavour::Bsd) {
                if m.echo {
                    self.finish_erasing(out);
                    out.format(&self.ctl(c, m));
                    Self::newline(m, out);
                    let line = std::mem::take(&mut self.line);
                    for &b in &line {
                        self.char_echo(b, m, out, true);
                    }
                    self.line = line;
                }
                return;
            }
            if c == b'\n' {
                if m.echo || m.echonl {
                    self.finish_erasing(out);
                    Self::newline(m, out);
                }
                self.line.clear();
                return;
            }
            if is(m.veof, c) {
                // Linux echoes nothing; BSD shows `^D` and moves back over it.
                if m.echo && self.flavour == Flavour::Bsd {
                    out.format(&self.ctl(c, m));
                    out.shape(Shape::Backspaces, true, false);
                }
                self.line.clear();
                return;
            }
        }
        self.plain(c, m, out);
    }

    /// A byte that is plain text to the driver.
    fn plain(&mut self, c: u8, m: &EchoModes, out: &mut Out) {
        if m.icanon {
            if self.line.len() < LINE_MAX {
                self.line.push(c);
            }
        } else {
            self.line.clear();
        }
        if m.echo {
            self.finish_erasing(out);
            if c == b'\n' {
                Self::newline(m, out);
            } else {
                self.char_echo(c, m, out, false);
            }
        }
    }

    /// The echo of one character (`again`: printed again, optional).
    fn char_echo(&self, c: u8, m: &EchoModes, out: &mut Out, again: bool) {
        if c == b'\t' {
            out.shape(Shape::Tab, true, false);
        } else if (0x80..=0x9f).contains(&c) {
            out.shape(Shape::Either(c), again, true);
        } else if c == b'\n' {
            Self::newline(m, out);
        } else if self.flavour.is_cntrl(c) {
            out.format(&self.ctl(c, m));
        } else {
            out.text(c, again);
        }
    }

    /// A special or control character as the driver shows it: `^X` with
    /// `ECHOCTL`, else itself.
    fn ctl(&self, c: u8, m: &EchoModes) -> Vec<u8> {
        if m.echoctl && c != b'\t' && c != b'\n' && self.flavour.is_cntrl(c) {
            vec![b'^', c ^ 0x40]
        } else {
            vec![c]
        }
    }

    fn newline(m: &EchoModes, out: &mut Out) {
        out.format(if m.opost && m.onlcr { b"\r\n" } else { b"\n" });
    }

    fn finish_erasing(&mut self, out: &mut Out) {
        if self.erasing {
            out.format(b"/");
            self.erasing = false;
        }
    }

    /// Where the last character of the line starts, or `None` when there
    /// is nothing whole to erase (with `IUTF8`, a character is its lead
    /// byte and its continuation bytes).
    fn last_char(&self, m: &EchoModes) -> Option<usize> {
        let n = self.line.len();
        if n == 0 {
            return None;
        }
        if !m.iutf8 {
            return Some(n - 1);
        }
        self.line.iter().rposition(|&b| b & 0xc0 != 0x80)
    }

    fn erase(&mut self, kind: Erase, c: u8, m: &EchoModes, out: &mut Out) {
        if self.line.is_empty() {
            // The terminal's line may hold what was typed before we saw
            // it: the rub may come.
            if kind == Erase::Char && m.echo && m.echoe && !m.echoprt {
                out.format(b"\x08 \x08");
            }
            return;
        }
        if kind == Erase::Kill {
            let rub_all = match self.flavour {
                Flavour::Linux => m.echo && m.echok && m.echoke && m.echoe,
                Flavour::Bsd => m.echoke && !m.echoprt,
            };
            if !rub_all {
                self.line.clear();
                if m.echo {
                    self.finish_erasing(out);
                    out.format(&self.ctl(c, m));
                    if m.echok || (self.flavour == Flavour::Bsd && m.echoke) {
                        Self::newline(m, out);
                    }
                }
                return;
            }
        }
        let mut in_word = false;
        while let Some(at) = self.last_char(m) {
            if kind == Erase::Word {
                let lead = self.line[at];
                match self.flavour {
                    // Letters, digits and `_` make a word.
                    Flavour::Linux => {
                        let word = lead.is_ascii_alphanumeric()
                            || lead == b'_'
                            || (lead >= 0xc0 && lead != 0xd7 && lead != 0xf7);
                        if word {
                            in_word = true;
                        } else if in_word {
                            break;
                        }
                    }
                    // Blanks end a word.
                    Flavour::Bsd => {
                        if lead == b' ' || lead == b'\t' {
                            if in_word {
                                break;
                            }
                        } else {
                            in_word = true;
                        }
                    }
                }
            }
            let gone = self.line.split_off(at);
            if m.echo {
                self.rub(&gone, kind, c, m, out);
            }
            if kind == Erase::Char {
                break;
            }
        }
        if self.line.is_empty() && m.echo && self.flavour == Flavour::Linux {
            self.finish_erasing(out);
        }
    }

    /// The echo of erasing the character `gone`.
    fn rub(&mut self, gone: &[u8], kind: Erase, c: u8, m: &EchoModes, out: &mut Out) {
        let lead = gone[0];
        if m.echoprt {
            if !self.erasing {
                out.format(b"\\");
                self.erasing = true;
            }
            for &b in gone {
                self.char_echo(b, m, out, true);
            }
        } else if kind == Erase::Char && !m.echoe {
            out.format(&self.ctl(c, m));
        } else if lead == b'\t' {
            out.shape(Shape::Backspaces, true, false);
        } else if self.flavour.is_cntrl(lead) {
            // `^X` took two columns; without `ECHOCTL` it took none.
            if m.echoctl {
                out.format(b"\x08 \x08");
                out.format(b"\x08 \x08");
            }
        } else {
            out.format(b"\x08 \x08");
        }
    }
}
