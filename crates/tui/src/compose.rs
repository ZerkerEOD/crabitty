//! The compositor (spec 9.1, 9.3; WP-TUIR): builds the outer screen as a
//! grid of cells from a [`TuiScene`], diffs it against the last frame and
//! hands the changes to [`crate::encode`].
//!
//! Drawing order (later wins): letterbox, dividers, panes (with selection,
//! reverse video and image placeholders), tray band, status line. Every
//! cell's text comes from the mirror's cell data through
//! [`encode::sanitize_char`](crate::encode::sanitize_char); colours are
//! reduced to the outer terminal's depth here, so the diff compares what is
//! actually written.
//!
//! Choices where the spec is silent (ours): dividers use the light box
//! drawing set (U+2500 block); a divider cell with no divider neighbour
//! takes `│` between panes side by side and `─` between panes above and
//! below; the focused pane's adjoining divider cells (its four sides and
//! corners) use the accent colour; the status line is black on green with
//! highlighted segments inverted and bold; image placeholders are `░` in a
//! dim colour with `[image W×H]` centred.

use std::time::Instant;

use crabitty_vt_core::graphics::ImageState;
use crabitty_vt_core::grid::{CellFlags, RowRef};
use crabitty_vt_core::{Color, Mode, Style, Terminal, Underline};

use crate::encode::{
    CellWidth, Frame, LINK_SCHEMES, OuterCell, OuterColor, OuterStyle, attr, index_at, rgb_at,
    sanitize_char, sanitize_uri, write_frame,
};
use crate::image::{OuterImages, visible_part_at};
use crate::{CellRect, CursorSpot, OuterCaps, PaneView, StatusSegment, TuiScene};

/// Colours of the client's own chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Divider lines.
    pub border: OuterStyle,
    /// Divider cells adjoining the focused pane (`colors.accent`).
    pub accent: OuterStyle,
    /// The status line's base.
    pub status: OuterStyle,
    /// Highlighted status segments (active tab, armed prefix) and banners.
    pub status_highlight: OuterStyle,
    /// Tray band rows.
    pub tray: OuterStyle,
    /// The selected tray row.
    pub tray_selected: OuterStyle,
    /// Letterbox fill.
    pub letterbox: OuterStyle,
    /// Image placeholders.
    pub placeholder: OuterStyle,
}

const fn fg(c: OuterColor) -> OuterStyle {
    OuterStyle {
        fg: c,
        ..OuterStyle::DEFAULT
    }
}

impl Default for Theme {
    fn default() -> Self {
        let status = OuterStyle {
            fg: OuterColor::Index(0),
            bg: OuterColor::Index(2),
            ..OuterStyle::DEFAULT
        };
        Self {
            border: OuterStyle::DEFAULT,
            accent: fg(OuterColor::Index(2)),
            status,
            status_highlight: OuterStyle {
                attrs: attr::BOLD | attr::INVERSE,
                ..status
            },
            tray: OuterStyle::DEFAULT,
            tray_selected: OuterStyle {
                attrs: attr::INVERSE,
                ..OuterStyle::DEFAULT
            },
            letterbox: fg(OuterColor::Index(8)),
            placeholder: fg(OuterColor::Index(8)),
        }
    }
}

/// The letterbox fill character (spec 9.3).
pub const LETTERBOX_CHAR: char = '·';

/// The image placeholder's shade (spec 9.7).
pub const PLACEHOLDER_CHAR: char = '░';

/// The compositor and its previous frame.
#[derive(Debug, Default)]
pub struct Compositor {
    prev: Option<Frame>,
    prev_cursor: Option<CursorSpot>,
    theme: Theme,
    images: OuterImages,
    clear_images: bool,
    /// The session is another account's: no `OSC 8` link is drawn.
    foreign: bool,
}

impl Compositor {
    /// A compositor with `theme`.
    #[must_use]
    pub fn with_theme(theme: Theme) -> Self {
        Self {
            theme,
            ..Self::default()
        }
    }

    /// Whether the session drawn is another account's. Its links are not
    /// passed to the outer terminal: a link's text need not be its target,
    /// and the target would open as this account.
    pub fn set_foreign(&mut self, foreign: bool) {
        self.foreign = foreign;
    }

    /// Sets the theme; the next frame redraws what changes.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// Appends the bytes that bring the outer terminal from the last frame
    /// to `scene`; nothing when nothing changed.
    pub fn frame(&mut self, scene: &TuiScene<'_>, caps: &OuterCaps, out: &mut Vec<u8>) {
        self.frame_at(scene, caps, Instant::now(), out);
    }

    /// [`frame`](Self::frame) at a given time (the image upload budget).
    pub fn frame_at(
        &mut self,
        scene: &TuiScene<'_>,
        caps: &OuterCaps,
        now: Instant,
        out: &mut Vec<u8>,
    ) {
        let (cols, rows) = scene.size;
        let mut f = Frame::new(cols, rows);
        let full = self.prev.as_ref().is_none_or(|p| p.size() != (cols, rows));
        let mut img = Vec::new();
        if self.clear_images {
            self.images.clear(&mut img);
            self.clear_images = false;
        } else if full {
            self.images.replace_all(&mut img);
        }
        self.images.begin(now);
        let screen = CellRect {
            x: 0,
            y: 0,
            cols,
            rows,
        };
        for r in &scene.letterbox {
            fill(
                &mut f,
                clip(*r, screen),
                LETTERBOX_CHAR,
                self.theme.letterbox,
            );
        }
        self.dividers(&mut f, scene, screen);
        for p in &scene.panes {
            self.pane(&mut f, p, caps, screen);
        }
        if let Some(t) = &scene.tray {
            for (i, line) in t.lines.iter().enumerate() {
                let Ok(row) = u16::try_from(usize::from(t.top) + i) else {
                    break;
                };
                if row >= rows {
                    break;
                }
                let style = if t.selected == Some(i) {
                    self.theme.tray_selected
                } else {
                    self.theme.tray
                };
                fill(
                    &mut f,
                    CellRect {
                        x: 0,
                        y: row,
                        cols,
                        rows: 1,
                    },
                    ' ',
                    style,
                );
                draw_text(&mut f, row, 0, cols, line, style);
            }
        }
        self.status(&mut f, scene);
        f.fix_wide();
        self.images.finish(&mut img);
        write_frame(
            self.prev.as_ref(),
            self.prev_cursor,
            &f,
            scene.cursor,
            caps,
            &img,
            out,
        );
        self.prev = Some(f);
        self.prev_cursor = scene.cursor;
    }

    /// Forgets the last frame (`prefix r`, a resize): the next frame is a
    /// full repaint, and images are uploaded again.
    pub fn invalidate(&mut self) {
        self.prev = None;
        self.prev_cursor = None;
        self.clear_images = true;
    }

    /// The commands that remove the client's images from the outer terminal
    /// (before [`encode::leave`](crate::encode::leave) on detach).
    pub fn release(&mut self, out: &mut Vec<u8>) {
        self.images.clear(out);
        self.prev = None;
        self.prev_cursor = None;
    }

    /// The last frame drawn (tests, hit testing).
    #[must_use]
    pub fn last_frame(&self) -> Option<&Frame> {
        self.prev.as_ref()
    }

    fn dividers(&self, f: &mut Frame, scene: &TuiScene<'_>, screen: CellRect) {
        let area = clip(scene.session_area, screen);
        if area.cols == 0 || area.rows == 0 {
            return;
        }
        let (w, h) = (usize::from(area.cols), usize::from(area.rows));
        // 0 divider, 1 pane, 2 focused pane.
        let mut cover = vec![0u8; w * h];
        for p in &scene.panes {
            let r = clip(p.rect, area);
            for y in r.y..r.y + r.rows {
                for x in r.x..r.x + r.cols {
                    let i = usize::from(y - area.y) * w + usize::from(x - area.x);
                    cover[i] = if p.focused { 2 } else { cover[i].max(1) };
                }
            }
        }
        let at = |x: i32, y: i32| -> Option<u8> {
            if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                None
            } else {
                Some(cover[y as usize * w + x as usize])
            }
        };
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                if at(x, y) != Some(0) {
                    continue;
                }
                let line = |dx: i32, dy: i32| at(x + dx, y + dy) == Some(0);
                let (l, r, u, d) = (line(-1, 0), line(1, 0), line(0, -1), line(0, 1));
                let ch = match (l, r, u, d) {
                    (true, true, true, true) => '┼',
                    (true, true, true, false) => '┴',
                    (true, true, false, true) => '┬',
                    (true, false, true, true) => '┤',
                    (false, true, true, true) => '├',
                    (true, true, false, false)
                    | (true, false, false, false)
                    | (false, true, false, false) => '─',
                    (false, false, true, true)
                    | (false, false, true, false)
                    | (false, false, false, true) => '│',
                    (true, false, true, false) => '┘',
                    (false, true, true, false) => '└',
                    (true, false, false, true) => '┐',
                    (false, true, false, true) => '┌',
                    (false, false, false, false) => {
                        let pane = |dx: i32, dy: i32| at(x + dx, y + dy).is_some_and(|c| c > 0);
                        if pane(0, -1) || pane(0, 1) {
                            '─'
                        } else {
                            '│'
                        }
                    }
                };
                let focused = (-1..=1).any(|dy| (-1..=1).any(|dx| at(x + dx, y + dy) == Some(2)));
                let style = if focused {
                    self.theme.accent
                } else {
                    self.theme.border
                };
                if let Some(c) = f.cell_mut(area.x + x as u16, area.y + y as u16) {
                    *c = OuterCell {
                        ch,
                        tail: None,
                        width: CellWidth::Narrow,
                        style,
                        link: 0,
                    };
                }
            }
        }
    }

    fn pane(&mut self, f: &mut Frame, p: &PaneView<'_>, caps: &OuterCaps, screen: CellRect) {
        let rect = clip(p.rect, screen);
        if rect.cols == 0 || rect.rows == 0 {
            return;
        }
        // The grid cell shown at the rectangle's top left: the pane's own
        // origin plus what the screen clipped off.
        let (ox, oy) = (
            p.origin.0.saturating_add(rect.x - p.rect.x),
            p.origin.1.saturating_add(rect.y - p.rect.y),
        );
        let term = p.terminal;
        let grid = term.grid();
        let hist = grid.history_len();
        let scroll = p.scroll.min(hist);
        let conv = ColorConv::new(term, caps);
        let reverse = term.mode(Mode::Dec(5)) == crabitty_vt_core::term::ModeState::Set;
        let sel = p.selection.map(|(r0, c0, r1, c1)| {
            if (r0, c0) <= (r1, c1) {
                (r0, c0, r1, c1)
            } else {
                (r1, c1, r0, c0)
            }
        });
        for r in 0..rect.rows {
            let gr = oy.saturating_add(r);
            let row = shown_row(term, gr, scroll, hist);
            let y = rect.y + r;
            let Some(row) = row else {
                fill(
                    f,
                    CellRect {
                        x: rect.x,
                        y,
                        cols: rect.cols,
                        rows: 1,
                    },
                    ' ',
                    OuterStyle::DEFAULT,
                );
                continue;
            };
            let n = rect.cols.min(row.cols().saturating_sub(ox));
            let mut c = 0u16;
            while c < rect.cols {
                let x = rect.x + c;
                // The grid column shown at `c`.
                let gc = ox.saturating_add(c);
                let selected = sel.is_some_and(|(r0, c0, r1, c1)| {
                    (gr > r0 || (gr == r0 && gc >= c0)) && (gr < r1 || (gr == r1 && gc <= c1))
                });
                if c >= n {
                    let mut s = OuterStyle::DEFAULT;
                    if reverse ^ selected {
                        s.attrs |= attr::INVERSE;
                    }
                    if let Some(cell) = f.cell_mut(x, y) {
                        *cell = OuterCell::blank(s);
                    }
                    c += 1;
                    continue;
                }
                let Some(cr) = row.cell(gc) else { break };
                let mut style = conv.style(cr.style(), caps);
                if reverse ^ selected {
                    style.attrs ^= attr::INVERSE;
                }
                let flags = cr.flags();
                if flags.contains(CellFlags::SPACER) {
                    // Drawn with its head; a lone spacer is a blank.
                    if let Some(cell) = f.cell_mut(x, y) {
                        *cell = OuterCell {
                            width: CellWidth::Spacer,
                            ..OuterCell::blank(style)
                        };
                    }
                    c += 1;
                    continue;
                }
                let raw = cr.cell();
                let ch = raw.ch().map_or(' ', sanitize_char);
                // A cell starting with a zero-width character (a lone
                // combining mark or variation selector) would join the
                // previous cell in the outer terminal: drawn as U+FFFD.
                let lone_mark = crabitty_vt_core::unicode::width(ch, false) == 0;
                let ch = if lone_mark { '\u{fffd}' } else { ch };
                let tail = if flags.contains(CellFlags::GRAPHEME) && !lone_mark {
                    row.row().grapheme_tail(gc).and_then(|t| {
                        let s: String = t.chars().filter(|c| !c.is_control()).take(32).collect();
                        (!s.is_empty()).then(|| s.into_boxed_str())
                    })
                } else {
                    None
                };
                let link = if caps.hyperlinks && !self.foreign {
                    cr.hyperlink()
                        .and_then(|id| term.hyperlink_by_id(id))
                        .and_then(|h| sanitize_uri(h.uri(), LINK_SCHEMES))
                        .map_or(0, |u| f.intern_link(&u))
                } else {
                    0
                };
                let wide = flags.contains(CellFlags::WIDE) && c + 1 < rect.cols;
                if flags.contains(CellFlags::WIDE) && !wide {
                    // A wide character cut by the rectangle's edge.
                    if let Some(cell) = f.cell_mut(x, y) {
                        *cell = OuterCell::blank(style);
                    }
                    c += 1;
                    continue;
                }
                if let Some(cell) = f.cell_mut(x, y) {
                    *cell = OuterCell {
                        ch,
                        tail,
                        width: if wide {
                            CellWidth::Wide
                        } else {
                            CellWidth::Narrow
                        },
                        style,
                        link,
                    };
                }
                if wide {
                    if let Some(cell) = f.cell_mut(x + 1, y) {
                        *cell = OuterCell {
                            width: CellWidth::Spacer,
                            link,
                            ..OuterCell::blank(style)
                        };
                    }
                    c += 2;
                } else {
                    c += 1;
                }
            }
        }
        if term.has_image_placements() {
            self.placements(f, p, rect, scroll, (ox, oy), caps);
        }
    }

    fn placements(
        &mut self,
        f: &mut Frame,
        p: &PaneView<'_>,
        rect: CellRect,
        scroll: usize,
        origin: (u16, u16),
        caps: &OuterCaps,
    ) {
        let term = p.terminal;
        let mut list: Vec<_> = term.image_placements().collect();
        list.sort_by_key(|pl| (pl.z, pl.image_id, pl.seq));
        for pl in list {
            let Some(vis) = visible_part_at(&pl, rect, scroll, origin) else {
                continue;
            };
            let shown = caps.kitty_graphics
                && !p.placeholders
                && self.images.want(p.pane, term, &pl, rect, scroll, origin);
            if shown {
                continue;
            }
            let info = term.images().find(|i| i.key == pl.image);
            if info.is_some_and(|i| i.state == ImageState::Failed) {
                continue;
            }
            let area = CellRect {
                x: rect.x + vis.col,
                y: rect.y + vis.row,
                cols: vis.cols,
                rows: vis.rows,
            };
            fill(f, area, PLACEHOLDER_CHAR, self.theme.placeholder);
            if let Some(i) = info {
                let label = format!("[image {}×{}]", i.width, i.height);
                let w = text_width(&label);
                if w <= usize::from(area.cols) {
                    let col = area.x + ((usize::from(area.cols) - w) / 2) as u16;
                    let row = area.y + area.rows / 2;
                    draw_text(
                        f,
                        row,
                        col,
                        area.x + area.cols,
                        &label,
                        self.theme.placeholder,
                    );
                }
            }
        }
    }

    fn status(&self, f: &mut Frame, scene: &TuiScene<'_>) {
        let s = &scene.status;
        let (cols, rows) = f.size();
        let Some(row) = s.row.filter(|r| *r < rows) else {
            return;
        };
        let line = CellRect {
            x: 0,
            y: row,
            cols,
            rows: 1,
        };
        fill(f, line, ' ', self.theme.status);
        if let Some(b) = &s.banner {
            let st = if b.highlight {
                self.theme.status_highlight
            } else {
                self.theme.status
            };
            fill(f, line, ' ', st);
            draw_text(f, row, 0, cols, &b.text, st);
            return;
        }
        let seg_style = |seg: &StatusSegment| {
            if seg.highlight {
                self.theme.status_highlight
            } else {
                self.theme.status
            }
        };
        // A line the status bar's model laid out: every segment where the
        // model put it (a centred middle group included), the separator in
        // the gap between two segments of one group. The model keeps the
        // line within the width; the clip at `cols` is a second guard.
        let all = || s.left.iter().chain(&s.middle).chain(&s.right);
        if all().next().is_some() && all().all(|seg| seg.col.is_some()) {
            for group in [&s.left, &s.middle, &s.right] {
                let mut end: Option<u16> = None;
                for seg in group.iter().filter(|g| !g.text.is_empty()) {
                    let col = seg.col.unwrap_or(0);
                    if let Some(e) = end
                        && e < col
                        && !s.separator.is_empty()
                    {
                        draw_text(f, row, e, col, &s.separator, self.theme.status);
                    }
                    end = Some(draw_text(f, row, col, cols, &seg.text, seg_style(seg)));
                }
            }
            return;
        }
        let width = |segs: &[StatusSegment]| -> usize {
            segs.iter().map(|s| text_width(&s.text)).sum::<usize>() + segs.len().saturating_sub(1)
        };
        let right_w = width(&s.right).min(usize::from(cols));
        let right_start = cols - right_w as u16;
        let mut col = 0u16;
        for (i, seg) in s.left.iter().enumerate() {
            if i > 0 {
                col = col.saturating_add(1);
            }
            col = draw_text(f, row, col, right_start, &seg.text, seg_style(seg));
        }
        if !s.middle.is_empty() {
            if col > 0 {
                col = col.saturating_add(1);
            }
            let end = right_start.saturating_sub(1).max(col);
            for (i, seg) in s.middle.iter().enumerate() {
                if i > 0 {
                    col = col.saturating_add(1);
                }
                col = draw_text(f, row, col, end, &seg.text, seg_style(seg));
            }
        }
        let mut col = right_start;
        for (i, seg) in s.right.iter().enumerate() {
            if i > 0 {
                col = col.saturating_add(1);
            }
            col = draw_text(f, row, col, cols, &seg.text, seg_style(seg));
        }
    }
}

/// The row shown at `r` of a pane scrolled `scroll` rows back.
fn shown_row(term: &Terminal, r: u16, scroll: usize, hist: usize) -> Option<RowRef<'_>> {
    let grid = term.grid();
    if scroll == 0 {
        return grid.active_row(r);
    }
    let idx = (hist + usize::from(r)).checked_sub(scroll)?;
    if idx < hist {
        grid.history_row(idx)
    } else {
        grid.active_row(u16::try_from(idx - hist).ok()?)
    }
}

/// Colour reduction for one pane: palette indices stay indices unless the
/// pane overrode them with OSC 4, in which case the overriding RGB is sent
/// (reduced to the outer depth).
struct ColorConv {
    overridden: [bool; 256],
    resolved: [(u8, u8, u8); 256],
}

impl ColorConv {
    fn new(term: &Terminal, _caps: &OuterCaps) -> Self {
        let theme = &term.config().colors.palette;
        let mut overridden = [false; 256];
        let mut resolved = [(0, 0, 0); 256];
        for i in 0..=255u8 {
            let c = term.palette_color(i);
            resolved[usize::from(i)] = (c.r, c.g, c.b);
            overridden[usize::from(i)] = c != theme[usize::from(i)];
        }
        Self {
            overridden,
            resolved,
        }
    }

    fn color(&self, c: Color, caps: &OuterCaps) -> OuterColor {
        match c {
            Color::Default => OuterColor::Default,
            Color::Palette(i) if self.overridden[usize::from(i)] => {
                rgb_at(caps.color, self.resolved[usize::from(i)])
            }
            Color::Palette(i) => index_at(caps.color, i),
            Color::Rgb(r, g, b) => rgb_at(caps.color, (r, g, b)),
        }
    }

    fn style(&self, s: &Style, caps: &OuterCaps) -> OuterStyle {
        let a = s.attributes;
        let mut attrs = 0;
        for (on, bit) in [
            (a.bold, attr::BOLD),
            (a.faint, attr::FAINT),
            (a.italic, attr::ITALIC),
            (a.blink, attr::BLINK),
            (a.inverse, attr::INVERSE),
            (a.invisible, attr::INVISIBLE),
            (a.strikethrough, attr::STRIKE),
            (a.overline, attr::OVERLINE),
        ] {
            if on {
                attrs |= bit;
            }
        }
        let (underline, ul_color) = if caps.styled_underline {
            (s.underline, self.color(s.underline_color, caps))
        } else if s.underline == Underline::None {
            (Underline::None, OuterColor::Default)
        } else {
            (Underline::Single, OuterColor::Default)
        };
        OuterStyle {
            fg: self.color(s.fg, caps),
            bg: self.color(s.bg, caps),
            ul_color,
            attrs,
            underline,
        }
    }
}

fn clip(r: CellRect, to: CellRect) -> CellRect {
    let x0 = r.x.max(to.x);
    let y0 = r.y.max(to.y);
    let x1 = (u32::from(r.x) + u32::from(r.cols)).min(u32::from(to.x) + u32::from(to.cols));
    let y1 = (u32::from(r.y) + u32::from(r.rows)).min(u32::from(to.y) + u32::from(to.rows));
    if u32::from(x0) >= x1 || u32::from(y0) >= y1 {
        return CellRect {
            x: x0,
            y: y0,
            cols: 0,
            rows: 0,
        };
    }
    CellRect {
        x: x0,
        y: y0,
        cols: (x1 - u32::from(x0)) as u16,
        rows: (y1 - u32::from(y0)) as u16,
    }
}

pub(crate) fn fill(f: &mut Frame, r: CellRect, ch: char, style: OuterStyle) {
    for y in r.y..r.y.saturating_add(r.rows) {
        for x in r.x..r.x.saturating_add(r.cols) {
            if let Some(c) = f.cell_mut(x, y) {
                *c = OuterCell {
                    ch,
                    ..OuterCell::blank(style)
                };
            }
        }
    }
}

/// Display width of sanitised text (grapheme clusters, the engine's width
/// tables).
fn text_width(s: &str) -> usize {
    crabitty_vt_core::unicode::graphemes(s)
        .map(|g| usize::from(cluster_w(g)))
        .sum()
}

fn cluster_w(g: &str) -> u8 {
    if g.chars().next().is_some_and(char::is_control) {
        return 1; // drawn as U+FFFD
    }
    crabitty_vt_core::unicode::cluster_width(g, false).min(2)
}

/// Draws sanitised text from `col` up to (not including) `end`; returns the
/// column after the last cell drawn. Clusters that do not fit are dropped;
/// zero-width ones are skipped.
pub(crate) fn draw_text(
    f: &mut Frame,
    row: u16,
    col: u16,
    end: u16,
    text: &str,
    style: OuterStyle,
) -> u16 {
    let mut col = col;
    for g in crabitty_vt_core::unicode::graphemes(text) {
        let w = cluster_w(g);
        if w == 0 {
            continue;
        }
        if u32::from(col) + u32::from(w) > u32::from(end) {
            break;
        }
        let mut chars = g.chars();
        let ch = chars.next().map_or(' ', sanitize_char);
        let rest: String = chars.filter(|c| !c.is_control()).take(32).collect();
        if let Some(c) = f.cell_mut(col, row) {
            *c = OuterCell {
                ch,
                tail: (!rest.is_empty() && ch != '\u{fffd}').then(|| rest.into_boxed_str()),
                width: if w == 2 {
                    CellWidth::Wide
                } else {
                    CellWidth::Narrow
                },
                style,
                link: 0,
            };
        }
        if w == 2
            && let Some(c) = f.cell_mut(col + 1, row)
        {
            *c = OuterCell {
                width: CellWidth::Spacer,
                ..OuterCell::blank(style)
            };
        }
        col += u16::from(w);
    }
    col
}
