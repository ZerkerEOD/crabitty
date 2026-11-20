//! The tray band: layout, hit testing and drawing
//! (`docs/specs/background-tasks.md` section 4.1).
//!
//! A band at the bottom of the window, full width, taking its height from
//! the panes' content area, drawn by the renderer as chrome items on both
//! platforms. It is separate from the tab strip ([`crate::chrome`]): the
//! strip, the plugin status segments and the high-risk indicator are not
//! touched. Metrics are logical pixels (our choice):
//!
//! - a 1 px top border in the divider colour;
//! - each card: a title line [`metrics::TITLE`] high (markers, title,
//!   status, close button) and, expanded, `preview_rows` lines of the
//!   window's cell height plus [`metrics::PREVIEW_PAD`] above and below;
//! - cards `band width / tasks` wide, at least [`metrics::CARD_MIN`] and
//!   at most [`metrics::CARD_MAX`]; cards that do not fit are summarised by
//!   a "+N more" chip;
//! - the collapse/expand button at the right end of the title line.

use crabitty_render::{ChromeIcon, ChromeItem, ChromeText, RectKind, TextAlign};

use crate::chrome::{ChromeColors, icon_box, px, solid};
use crate::layout::{PaneId, Rect};

/// Tray metrics, logical pixels.
pub mod metrics {
    /// Title line of a card.
    pub const TITLE: u16 = 24;
    /// Space above and below the preview lines.
    pub const PREVIEW_PAD: u16 = 3;
    /// Narrowest card.
    pub const CARD_MIN: u16 = 200;
    /// Widest card.
    pub const CARD_MAX: u16 = 480;
    /// The collapse/expand button.
    pub const TOGGLE: u16 = 28;
    /// The "+N more" chip.
    pub const MORE: u16 = 84;
    /// Horizontal padding inside a card.
    pub const PAD: u16 = 8;
    /// The close button.
    pub const CLOSE: u16 = 16;
    /// A marker slot (bell, activity).
    pub const MARKER: u16 = 14;
    /// The unseen bar on a card's left edge.
    pub const UNSEEN_BAR: u16 = 2;
    /// The space between a card's cell and the pane drawn in it under
    /// the glass window style.
    pub const CARD_GAP: u16 = 2;
}

/// What one card shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskView {
    /// The parked pane.
    pub id: PaneId,
    /// Title.
    pub title: String,
    /// Right-hand status ("running 2:14", "done · exit 0").
    pub status: String,
    /// It rang the bell.
    pub bell: bool,
    /// It printed since the user last looked.
    pub activity: bool,
    /// Finished and not yet seen.
    pub unseen: bool,
    /// Finished with a failure (status drawn in the error colour).
    pub failed: bool,
    /// Preview lines, oldest first.
    pub preview: Vec<String>,
}

/// What the band shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayView {
    /// Cards in tray order.
    pub tasks: Vec<TaskView>,
    /// Previews shown.
    pub expanded: bool,
    /// Preview lines per card when expanded.
    pub preview_rows: u16,
    /// The window has keyboard focus (unfocused: text at 60% alpha, as the
    /// strip).
    pub focused: bool,
}

/// The band's height for a state, physical pixels: border, title line
/// and, expanded, the preview lines.
pub fn band_height(expanded: bool, preview_rows: u16, cell_height: u32, scale: f32) -> u32 {
    let border = px(1, scale).max(1);
    let title = px(metrics::TITLE, scale);
    if expanded {
        border + title + u32::from(preview_rows) * cell_height + 2 * px(metrics::PREVIEW_PAD, scale)
    } else {
        border + title
    }
}

/// What is under a point of the band.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayHit {
    /// Not on the band.
    None,
    /// The band, between items.
    Band,
    /// The collapse/expand button.
    Toggle,
    /// The "+N more" chip.
    More,
    /// A card (restore).
    Card(PaneId),
    /// A card's close button (dismiss).
    Close(PaneId),
}

/// Where everything of the band is, physical pixels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayLayout {
    /// The whole band.
    pub band: Rect,
    /// Each shown card: pane, card rectangle, close button.
    pub cards: Vec<(PaneId, Rect, Rect)>,
    /// The collapse/expand button.
    pub toggle: Rect,
    /// The "+N more" chip and N.
    pub more: Option<(Rect, usize)>,
    /// Title line height.
    pub title: u32,
}

impl TrayLayout {
    /// Lays `view` out in `band` (from [`band_height`]).
    pub fn compute(view: &TrayView, band: Rect, scale: f32) -> Self {
        use metrics::*;
        let [x, y, w, h] = band;
        let border = px(1, scale).max(1).min(h);
        let top = y + border;
        let area_h = h - border;
        let title = px(TITLE, scale).min(area_h);
        let toggle_w = px(TOGGLE, scale).min(w);
        let toggle = [x + w - toggle_w, top, toggle_w, title];
        let avail = w - toggle_w;
        let n = view.tasks.len();
        let (min_w, max_w) = (px(CARD_MIN, scale).max(1), px(CARD_MAX, scale));
        let more_w = px(MORE, scale).min(avail);
        let (shown, card_w, more) = if n == 0 {
            (0, 0, None)
        } else if (n as u32).saturating_mul(min_w) <= avail {
            (n, (avail / n as u32).min(max_w), None)
        } else {
            let k = ((avail - more_w) / min_w) as usize;
            let k = k.min(n);
            let cw = if k == 0 {
                0
            } else {
                ((avail - more_w) / k as u32).min(max_w)
            };
            (k, cw, Some(n - k))
        };
        let close_side = px(CLOSE, scale).min(title);
        let pad = px(PAD, scale);
        let mut cards = Vec::with_capacity(shown);
        for (i, t) in view.tasks.iter().take(shown).enumerate() {
            let cx = x + i as u32 * card_w;
            let card = [cx, top, card_w, area_h];
            let close = [
                (cx + card_w).saturating_sub(pad / 2 + close_side),
                top + (title - close_side) / 2,
                close_side,
                close_side,
            ];
            cards.push((t.id, card, close));
        }
        let more = more.map(|m| {
            let mx = x + shown as u32 * card_w;
            ([mx, top, more_w, title], m)
        });
        Self {
            band,
            cards,
            toggle,
            more,
            title,
        }
    }

    /// What is at `(x, y)`.
    pub fn hit(&self, x: f64, y: f64) -> TrayHit {
        let inside = |r: Rect| {
            let [rx, ry, rw, rh] = r.map(f64::from);
            x >= rx && x < rx + rw && y >= ry && y < ry + rh
        };
        if !inside(self.band) {
            return TrayHit::None;
        }
        if inside(self.toggle) {
            return TrayHit::Toggle;
        }
        if let Some((r, _)) = self.more
            && inside(r)
        {
            return TrayHit::More;
        }
        for (id, card, close) in &self.cards {
            if inside(*close) {
                return TrayHit::Close(*id);
            }
            if inside(*card) {
                return TrayHit::Card(*id);
            }
        }
        TrayHit::Band
    }
}

fn rectf(r: Rect) -> [f32; 4] {
    r.map(|v| v as f32)
}

fn alpha(mut c: [u8; 4], a: f32) -> [u8; 4] {
    c[3] = (f32::from(c[3]) * a).round() as u8;
    c
}

/// The band as chrome items: background, top border, cards (hover,
/// unseen bar, markers, title, status, close, preview lines, separators),
/// the "+N more" chip and the toggle. `cell_height` spaces the preview
/// lines; `text_width` measures chrome text.
pub fn tray_items(
    view: &TrayView,
    layout: &TrayLayout,
    colors: &ChromeColors,
    hover: TrayHit,
    scale: f32,
    cell_height: u32,
    text_width: &dyn Fn(&str) -> u32,
) -> Vec<ChromeItem> {
    use metrics::*;
    let mut out = Vec::new();
    let [bx, by, bw, bh] = layout.band;
    if bh == 0 || bw == 0 {
        return out;
    }
    let a = if view.focused { 1.0 } else { 0.6 };
    let border = px(1, scale).max(1).min(bh);
    let glass = colors.glass.as_ref();
    out.push(solid(layout.band, glass.map_or(colors.bar, |g| g.tray)));
    out.push(solid(
        [bx, by, bw, border],
        glass.map_or(colors.divider, |g| g.hairline),
    ));
    let hover_bg = glass.map_or(colors.hover, |g| g.button_hover);
    let pad = px(PAD, scale);
    let marker = px(MARKER, scale);
    for (i, (id, card, close)) in layout.cards.iter().enumerate() {
        let Some(t) = view.tasks.iter().find(|t| t.id == *id) else {
            continue;
        };
        let [cx, cy, cw, ch] = *card;
        let hovered = matches!(hover, TrayHit::Card(h) | TrayHit::Close(h) if h == *id);
        if let Some(g) = glass {
            // A pane of glass per card, a little inside its cell so two
            // cards do not share an edge; the one under the pointer has
            // its border in the accent colour.
            let gap = px(CARD_GAP, scale);
            if cw > 2 * gap + 2 * border && ch > 2 * gap + 2 * border {
                let pane = [cx + gap, cy + gap, cw - 2 * gap, ch - 2 * gap];
                out.push(solid(pane, g.card));
                out.push(ChromeItem::Rect {
                    rect: rectf(pane),
                    color: if hovered {
                        colors.accent
                    } else {
                        g.card_border
                    },
                    kind: RectKind::Hollow,
                    border: border as f32,
                });
            }
        } else if hovered {
            out.push(solid(*card, colors.hover));
        }
        if t.unseen {
            // On glass the bar is the left edge of the card's pane.
            let gap = if glass.is_some() {
                px(CARD_GAP, scale).min(ch / 2)
            } else {
                0
            };
            out.push(solid(
                [
                    cx + gap,
                    cy + gap,
                    px(UNSEEN_BAR, scale).min(cw),
                    ch - 2 * gap,
                ],
                colors.accent,
            ));
        }
        if glass.is_none() && (i + 1 < layout.cards.len() || layout.more.is_some()) {
            let sw = px(1, scale).max(1);
            let inset = ch / 6;
            out.push(solid(
                [(cx + cw).saturating_sub(sw), cy + inset, sw, ch - 2 * inset],
                colors.divider,
            ));
        }
        let title_row = [cx, cy, cw, layout.title];
        let mut tx = cx + pad;
        for (on, icon) in [
            (t.bell, ChromeIcon::Bell),
            (t.activity, ChromeIcon::Activity),
        ] {
            if on {
                out.push(ChromeItem::Icon {
                    icon,
                    rect: icon_box(rectf([tx, cy, marker, layout.title]), scale),
                    color: alpha(
                        if icon == ChromeIcon::Bell {
                            colors.accent
                        } else {
                            colors.inactive_fg
                        },
                        a,
                    ),
                });
                tx += marker;
            }
        }
        let status_w = (text_width(&t.status) + pad / 2).min(cw / 2);
        let status_end = close[0].saturating_sub(pad / 2);
        let status_x = status_end.saturating_sub(status_w);
        out.push(ChromeItem::Text(ChromeText {
            text: t.title.clone(),
            rect: rectf([
                tx,
                title_row[1],
                status_x.saturating_sub(tx + pad / 2),
                layout.title,
            ]),
            color: alpha(colors.active_fg, a),
            align: TextAlign::Start,
            bold: t.unseen,
        }));
        out.push(ChromeItem::Text(ChromeText {
            text: t.status.clone(),
            rect: rectf([status_x, cy, status_end - status_x, layout.title]),
            color: alpha(
                if t.failed {
                    colors.error
                } else {
                    colors.inactive_fg
                },
                a,
            ),
            align: TextAlign::End,
            bold: false,
        }));
        if hover == TrayHit::Close(*id) {
            out.push(solid(*close, hover_bg));
        }
        out.push(ChromeItem::Icon {
            icon: ChromeIcon::Close,
            rect: icon_box(rectf(*close), scale),
            color: alpha(colors.inactive_fg, a),
        });
        if view.expanded {
            let mut ly = cy + layout.title + px(PREVIEW_PAD, scale);
            let bottom = cy + ch;
            for line in &t.preview {
                if ly + cell_height > bottom {
                    break;
                }
                out.push(ChromeItem::Text(ChromeText {
                    text: line.clone(),
                    rect: rectf([cx + pad, ly, cw.saturating_sub(2 * pad), cell_height]),
                    color: alpha(colors.inactive_fg, a),
                    align: TextAlign::Start,
                    bold: false,
                }));
                ly += cell_height;
            }
        }
    }
    if let Some((r, n)) = layout.more {
        if hover == TrayHit::More {
            out.push(solid(r, hover_bg));
        }
        out.push(ChromeItem::Text(ChromeText {
            text: format!("+{n} more"),
            rect: rectf(r),
            color: alpha(colors.active_fg, a),
            align: TextAlign::Center,
            bold: false,
        }));
    }
    if hover == TrayHit::Toggle {
        out.push(solid(layout.toggle, hover_bg));
    }
    out.push(ChromeItem::Icon {
        icon: if view.expanded {
            ChromeIcon::Minimize
        } else {
            ChromeIcon::Maximize
        },
        rect: icon_box(rectf(layout.toggle), scale),
        color: alpha(colors.active_fg, a),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(n: usize, expanded: bool) -> TrayView {
        TrayView {
            tasks: (0..n)
                .map(|i| TaskView {
                    id: PaneId(100 + i as u64),
                    title: format!("task {i}"),
                    status: "running 0:01".into(),
                    bell: i == 0,
                    activity: false,
                    unseen: false,
                    failed: false,
                    preview: vec!["a".into(), "b".into(), "c".into()],
                })
                .collect(),
            expanded,
            preview_rows: 3,
            focused: true,
        }
    }

    #[test]
    fn heights() {
        assert_eq!(band_height(false, 3, 16, 1.0), 1 + 24);
        assert_eq!(band_height(true, 3, 16, 1.0), 1 + 24 + 48 + 6);
        assert_eq!(band_height(true, 3, 32, 2.0), 2 + 48 + 96 + 12);
    }

    #[test]
    fn cards_share_the_width_within_limits_and_overflow_into_more() {
        for scale in [1.0f32, 1.25, 2.0] {
            let h = band_height(true, 3, 16, scale);
            let w = (1000.0 * scale) as u32;
            let band = [0, 500, w, h];
            let l = TrayLayout::compute(&view(2, true), band, scale);
            let avail = w - px(metrics::TOGGLE, scale);
            assert_eq!(l.cards.len(), 2);
            let cw = l.cards[0].1[2];
            assert_eq!(cw, (avail / 2).min(px(metrics::CARD_MAX, scale)));
            assert!(l.more.is_none());
            // Every rectangle is inside the band.
            for (_, c, x) in &l.cards {
                assert!(c[0] + c[2] <= w && x[0] + x[2] <= c[0] + c[2]);
                assert!(c[1] >= 500 && c[1] + c[3] <= 500 + h);
            }
            // Too many for the minimum width: a "+N more" chip.
            let l = TrayLayout::compute(&view(9, true), band, scale);
            let (r, n) = l.more.unwrap();
            assert_eq!(l.cards.len() + n, 9);
            assert!(
                l.cards
                    .iter()
                    .all(|(_, c, _)| c[2] >= px(metrics::CARD_MIN, scale))
            );
            assert!(r[0] + r[2] <= l.toggle[0]);
        }
    }

    #[test]
    fn hits() {
        let band = [0, 400, 800, band_height(true, 3, 16, 1.0)];
        let l = TrayLayout::compute(&view(2, true), band, 1.0);
        let (id0, c0, x0) = l.cards[0];
        assert_eq!(
            l.hit(f64::from(c0[0] + 30), f64::from(c0[1] + 40)),
            TrayHit::Card(id0)
        );
        assert_eq!(
            l.hit(f64::from(x0[0] + 2), f64::from(x0[1] + 2)),
            TrayHit::Close(id0)
        );
        let t = l.toggle;
        assert_eq!(
            l.hit(f64::from(t[0] + 2), f64::from(t[1] + 2)),
            TrayHit::Toggle
        );
        assert_eq!(l.hit(10.0, 10.0), TrayHit::None);
        assert_eq!(l.hit(10.0, 400.0), TrayHit::Band, "the top border");
    }

    #[test]
    fn collapsed_cards_draw_no_preview() {
        let colors = ChromeColors::from_config(&crabitty_config::model::Colors::default());
        let tw = |s: &str| s.chars().count() as u32 * 8;
        for (expanded, want) in [(true, 3usize), (false, 0)] {
            let v = view(1, expanded);
            let band = [0, 300, 600, band_height(expanded, 3, 16, 1.0)];
            let l = TrayLayout::compute(&v, band, 1.0);
            let items = tray_items(&v, &l, &colors, TrayHit::None, 1.0, 16, &tw);
            let previews = items
                .iter()
                .filter(|i| matches!(i, ChromeItem::Text(t) if t.text.len() == 1))
                .count();
            assert_eq!(previews, want);
        }
    }

    /// A glass tray: the band a tint of the bar, each card a pane with a
    /// border a little inside its cell, the card under the pointer with
    /// its border in the accent, no separators, and the text opaque.
    #[test]
    fn glass_cards_are_bordered_panes_on_a_tinted_band() {
        let c = crabitty_config::model::Colors::default();
        let plain_colors = ChromeColors::from_config(&c);
        let colors = ChromeColors::glass(&c);
        let g = colors.glass.unwrap();
        let tw = |s: &str| s.chars().count() as u32 * 8;
        for scale in [1.0f32, 2.0] {
            let cell = (16.0 * scale) as u32;
            let mut v = view(2, true);
            v.tasks[1].unseen = true;
            let band = [
                0,
                300,
                (600.0 * scale) as u32,
                band_height(true, 3, cell, scale),
            ];
            let l = TrayLayout::compute(&v, band, scale);
            let line = px(1, scale).max(1);
            let gap = px(metrics::CARD_GAP, scale);
            let hovered = TrayHit::Card(v.tasks[0].id);
            let items = tray_items(&v, &l, &colors, hovered, scale, cell, &tw);
            assert_eq!(items[0], solid(band, g.tray));
            assert_eq!(items[1], solid([0, 300, band[2], line], g.hairline));
            assert!(g.tray[3] < 255 && g.card[3] < 255 && g.card_border[3] < 255);
            let mut borders = Vec::new();
            for (i, (_, card, _)) in l.cards.iter().enumerate() {
                let [cx, cy, cw, ch] = *card;
                let pane = [cx + gap, cy + gap, cw - 2 * gap, ch - 2 * gap];
                assert!(items.contains(&solid(pane, g.card)), "card {i}");
                let want = ChromeItem::Rect {
                    rect: rectf(pane),
                    color: if i == 0 { colors.accent } else { g.card_border },
                    kind: RectKind::Hollow,
                    border: line as f32,
                };
                assert!(items.contains(&want), "card {i}");
                borders.push(want);
                if i == 1 {
                    // The unseen bar is the pane's left edge.
                    let bar = [pane[0], pane[1], px(metrics::UNSEEN_BAR, scale), pane[3]];
                    assert!(items.contains(&solid(bar, colors.accent)));
                }
            }
            let mut rects = 0;
            for i in &items {
                match i {
                    ChromeItem::Rect { rect, color, .. } => {
                        rects += 1;
                        assert!(color[3] < 255 || *color == colors.accent, "{rect:?}");
                        assert_ne!(*color, plain_colors.divider, "a separator: {rect:?}");
                        assert!(rect[1] >= 300.0 && rect[1] + rect[3] <= (300 + band[3]) as f32);
                        assert!(rect[0] >= 0.0 && rect[0] + rect[2] <= band[2] as f32);
                    }
                    ChromeItem::Text(t) => assert_eq!(t.color[3], 255, "{}", t.text),
                    ChromeItem::Icon { color, .. } => assert_eq!(color[3], 255),
                }
            }
            // The same text as the opaque tray, and per card one rectangle
            // more than it draws (pane and border for hover and separator).
            let plain = tray_items(&v, &l, &plain_colors, hovered, scale, cell, &tw);
            let texts = |items: &[ChromeItem]| -> Vec<String> {
                items
                    .iter()
                    .filter_map(|i| match i {
                        ChromeItem::Text(t) => Some(t.text.clone()),
                        _ => None,
                    })
                    .collect()
            };
            assert_eq!(texts(&items), texts(&plain));
            let plain_rects = plain
                .iter()
                .filter(|i| matches!(i, ChromeItem::Rect { .. }))
                .count();
            assert_eq!(items.len() - plain.len(), rects - plain_rects);
            assert_eq!(rects - plain_rects, 2);
        }
    }
}
