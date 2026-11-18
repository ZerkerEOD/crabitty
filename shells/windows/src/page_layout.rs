//! The Phase 6 pages laid out as Win32 standard controls
//! (`docs/specs/supporter-services.md` 15, 18; WP-GUI6): a page's
//! [`PageView`] becomes a column of positioned controls (static text,
//! edits, drop-down lists, buttons, a painted QR square). Platform-
//! independent, so it is unit-tested on Linux; `win::pages` creates the
//! controls and routes their notifications back to the model.

use crate::models::pairing_ui::{Item, ItemId, PageView, QrModules, Tone};

/// The first control id (lower ids are the window's own).
pub(crate) const FIRST_ID: u16 = 100;

/// What a control is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CtlKind {
    /// Static text.
    Label,
    /// Bold static text.
    Heading,
    /// Read-only edit (selectable, fixed-width font): a fingerprint or a
    /// revealed secret.
    Value,
    /// Static text the shell colours as an error.
    Error,
    /// A one-line edit.
    Edit {
        /// Hides what is typed.
        secret: bool,
    },
    /// A drop-down list.
    Combo {
        /// Options.
        options: Vec<String>,
        /// Selected.
        selected: usize,
    },
    /// A push button.
    Button {
        /// It can be pressed.
        enabled: bool,
        /// The default button.
        default: bool,
    },
    /// The copy button of the revealed secret in control `of`.
    Copy {
        /// The value control's index.
        of: usize,
    },
    /// The QR square (painted by the window).
    Qr(QrModules),
}

/// One control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ctl {
    /// Kind.
    pub kind: CtlKind,
    /// Control id.
    pub id: u16,
    /// The model's item it reports to.
    pub item: Option<ItemId>,
    /// Text (a revealed secret's value for [`CtlKind::Value`]).
    pub text: String,
    /// `[x, y, w, h]` in client pixels.
    pub rect: [i32; 4],
}

/// Font metrics and the column's width, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Metrics {
    /// Client width.
    pub width: i32,
    /// Line height.
    pub line: i32,
    /// Average character width.
    pub char_w: i32,
}

impl Metrics {
    fn margin(&self) -> i32 {
        self.line
    }
    fn gap(&self) -> i32 {
        (self.line / 2).max(2)
    }
    fn control_h(&self) -> i32 {
        self.line + self.line / 2
    }
}

struct Builder<'a> {
    m: &'a Metrics,
    out: Vec<Ctl>,
    y: i32,
}

impl Builder<'_> {
    fn push(&mut self, kind: CtlKind, item: Option<ItemId>, text: &str, rect: [i32; 4]) -> usize {
        let id =
            FIRST_ID.saturating_add(u16::try_from(self.out.len()).unwrap_or(u16::MAX - FIRST_ID));
        self.out.push(Ctl {
            kind,
            id,
            item,
            text: text.to_owned(),
            rect,
        });
        self.out.len() - 1
    }

    /// Wrapped text of `text` at `x`: its height in lines.
    fn text_h(&self, text: &str, x: i32) -> i32 {
        let avail = (self.m.width - x - self.m.margin()).max(self.m.char_w);
        let per_line = u32::try_from((avail / self.m.char_w.max(1)).max(1)).unwrap_or(1);
        let chars = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
        let lines = i32::try_from(chars.div_ceil(per_line)).unwrap_or(1000);
        lines.clamp(1, 1000) * self.m.line
    }

    fn text(&mut self, kind: CtlKind, text: &str, x: i32) {
        let h = self.text_h(text, x);
        let w = self.m.width - x - self.m.margin();
        self.push(kind, None, text, [x, self.y, w, h]);
        self.y += h + self.m.gap();
    }

    fn item(&mut self, item: &Item, x: i32) {
        let m = *self.m;
        let w = m.width - x - m.margin();
        let ch = m.control_h();
        match item {
            Item::Heading(t) => self.text(CtlKind::Heading, t, x),
            Item::Text(t) => self.text(CtlKind::Label, t, x),
            Item::Error(t) => self.text(CtlKind::Error, t, x),
            Item::Mono(t) => {
                self.push(CtlKind::Value, None, t, [x, self.y, w, ch]);
                self.y += ch + m.gap();
            }
            Item::Reveal { id, label, value } => {
                self.text(CtlKind::Label, label, x);
                let copy_w = 8 * m.char_w;
                let v = self.push(
                    CtlKind::Value,
                    None,
                    value.expose(),
                    [x, self.y, (w - copy_w - m.gap()).max(m.char_w), ch],
                );
                self.push(
                    CtlKind::Copy { of: v },
                    Some(*id),
                    "Copy",
                    [x + w - copy_w, self.y, copy_w, ch],
                );
                self.y += ch + m.gap();
            }
            Item::Qr(q) => {
                let px = q.module_px(u32::try_from(w.min(360)).unwrap_or(0)).max(2);
                let side = i32::try_from(u32::try_from(q.side()).unwrap_or(0) * px).unwrap_or(0);
                self.push(CtlKind::Qr(q.clone()), None, "", [x, self.y, side, side]);
                self.y += side + m.gap();
            }
            Item::Field {
                id,
                label,
                value,
                secret,
            } => {
                self.text(CtlKind::Label, label, x);
                self.push(
                    CtlKind::Edit { secret: *secret },
                    Some(*id),
                    value.expose(),
                    [x, self.y, w, ch],
                );
                self.y += ch + m.gap();
            }
            Item::Choice {
                id,
                label,
                options,
                selected,
            } => {
                self.text(CtlKind::Label, label, x);
                self.push(
                    CtlKind::Combo {
                        options: options.clone(),
                        selected: *selected,
                    },
                    Some(*id),
                    "",
                    [x, self.y, w.min(40 * m.char_w), ch],
                );
                self.y += ch + m.gap();
            }
            Item::Buttons(bs) => {
                let mut bx = x;
                for b in bs {
                    let chars = i32::try_from(b.label.chars().count()).unwrap_or(40);
                    let bw = (chars + 4) * m.char_w;
                    if bx > x && bx + bw > x + w {
                        bx = x;
                        self.y += ch + m.gap();
                    }
                    self.push(
                        CtlKind::Button {
                            enabled: b.enabled,
                            default: b.tone == Tone::Suggested,
                        },
                        Some(b.id),
                        &b.label,
                        [bx, self.y, bw, ch],
                    );
                    bx += bw + m.gap();
                }
                self.y += ch + m.gap();
            }
            Item::Row {
                title,
                detail,
                controls,
            } => {
                self.text(CtlKind::Heading, title, x);
                self.text(CtlKind::Label, detail, x);
                for c in controls {
                    self.item(c, x + m.margin());
                }
                self.y += m.gap();
            }
        }
    }
}

/// The controls of `view` for a client `m.width` wide, and the height
/// they need.
pub(crate) fn layout(view: &PageView, m: &Metrics) -> (Vec<Ctl>, i32) {
    let mut b = Builder {
        m,
        out: Vec::new(),
        y: m.margin(),
    };
    for item in &view.items {
        b.item(item, m.margin());
    }
    let h = b.y + m.margin();
    (b.out, h)
}

/// The dark rectangles of a QR control, in client pixels.
pub(crate) fn qr_rects(q: &QrModules, rect: [i32; 4]) -> Vec<[i32; 4]> {
    let side = u32::try_from(rect[2].max(0)).unwrap_or(0);
    let px = side / u32::try_from(q.side()).unwrap_or(1).max(1);
    q.dark_rects(px.max(1))
        .into_iter()
        .map(|[x, y, w, h]| {
            let c = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
            [rect[0] + c(x), rect[1] + c(y), c(w), c(h)]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::pairing_ui::{Button, SecretString};

    const M: Metrics = Metrics {
        width: 400,
        line: 16,
        char_w: 8,
    };

    #[test]
    fn a_column_of_controls() {
        let mut dark = vec![false; 21 * 21];
        dark[0] = true;
        let q = QrModules::new(21, dark).expect("qr");
        let v = PageView {
            title: "t".into(),
            items: vec![
                Item::Heading("Pair".into()),
                Item::Qr(q.clone()),
                Item::Reveal {
                    id: ItemId(5),
                    label: "Link".into(),
                    value: SecretString::new("secret-uri".into()),
                },
                Item::Buttons(vec![
                    Button::new(ItemId(3), "Show", Tone::Suggested),
                    Button::new(ItemId(4), "Cancel", Tone::Normal).enabled(false),
                ]),
            ],
            confirm: None,
        };
        let (ctls, h) = layout(&v, &M);
        let kinds: Vec<_> = ctls
            .iter()
            .map(|c| std::mem::discriminant(&c.kind))
            .collect();
        assert_eq!(kinds.len(), 7);
        let qr = &ctls[1];
        // 29 modules of 12 px (360 / 29), placed below the heading.
        assert_eq!(qr.rect[2], 29 * 12);
        assert!(qr.rect[1] > ctls[0].rect[1]);
        let copy = ctls
            .iter()
            .find(|c| matches!(c.kind, CtlKind::Copy { .. }))
            .expect("copy");
        let CtlKind::Copy { of } = copy.kind else {
            unreachable!()
        };
        assert_eq!(ctls[of].text, "secret-uri");
        assert_eq!(copy.item, Some(ItemId(5)));
        let ids: Vec<u16> = ctls.iter().map(|c| c.id).collect();
        assert_eq!(ids, (FIRST_ID..FIRST_ID + 7).collect::<Vec<_>>());
        assert!(matches!(
            ctls[6].kind,
            CtlKind::Button {
                enabled: false,
                default: false
            }
        ));
        assert!(h > qr.rect[1] + qr.rect[3]);
        let r = qr_rects(&q, qr.rect);
        assert_eq!(r, vec![[qr.rect[0] + 48, qr.rect[1] + 48, 12, 12]]);
    }

    #[test]
    fn long_text_wraps_and_rows_indent() {
        let v = PageView {
            title: "t".into(),
            items: vec![
                Item::Text("x".repeat(100)),
                Item::Row {
                    title: "phone".into(),
                    detail: "Android".into(),
                    controls: vec![Item::Buttons(vec![Button::new(
                        ItemId(3000),
                        "Revoke",
                        Tone::Destructive,
                    )])],
                },
            ],
            confirm: None,
        };
        let (ctls, _) = layout(&v, &M);
        // 368 px / 8 = 46 characters a line: 3 lines.
        assert_eq!(ctls[0].rect[3], 3 * 16);
        let revoke = ctls.last().expect("button");
        assert_eq!(revoke.rect[0], 32);
        assert_eq!(revoke.item, Some(ItemId(3000)));
    }
}
