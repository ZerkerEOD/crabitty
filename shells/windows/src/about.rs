//! The About dialog's content and layout (daily-driver spec 17). Pure
//! code; `win::about` draws it with GDI and decodes the animation with WIC.
//!
//! The animation asset (`assets/about/avatar.gif`, spec 17) is not in the
//! repository until the owner approves it. `build.rs` sets the
//! `about_avatar` cfg only when the file exists at that path, and the
//! bytes are then embedded with `include_bytes!` (untouched pages until
//! About opens, so no start-up or memory cost); without it the dialog
//! shows the text only. Nothing is loaded before the dialog opens.

/// The embedded animation, when the approved asset was present at build
/// time.
#[cfg(about_avatar)]
pub(crate) const AVATAR: Option<&[u8]> = Some(include_bytes!(env!("ABOUT_AVATAR_PATH")));
/// The embedded animation, when the approved asset was present at build
/// time.
#[cfg(not(about_avatar))]
pub(crate) const AVATAR: Option<&[u8]> = None;

/// The dialog's fixed palette (spec 17: crimson on black regardless of
/// the terminal theme), as `0x00bbggrr` `COLORREF`s.
pub(crate) mod colors {
    /// `#000000`.
    pub(crate) const BACKGROUND: u32 = 0x0000_0000;
    /// `#ededed`.
    pub(crate) const TEXT: u32 = 0x00ed_eded;
    /// `#b3001b`.
    pub(crate) const ACCENT: u32 = 0x001b_00b3;
}

/// A link on the dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Link {
    /// Shown text.
    pub text: String,
    /// Target (opened on click through the shell's URI check, spec 14.2).
    pub uri: String,
}

/// What the dialog says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Content {
    /// Product name.
    pub name: String,
    /// `Version x.y.z`.
    pub version: String,
    /// The credit line (brand constant).
    pub credit: String,
    /// Licence line.
    pub licence: String,
    /// Links: licence text, repository.
    pub links: Vec<Link>,
}

/// The repository URL from the workspace manifest.
pub(crate) fn repository() -> &'static str {
    env!("CARGO_PKG_REPOSITORY")
}

/// The dialog's text.
pub(crate) fn content(version: &str) -> Content {
    let repo = repository().trim_end_matches('/');
    Content {
        name: hermitty_brand::PRODUCT_NAME.to_owned(),
        version: format!("Version {version}"),
        credit: hermitty_brand::CREDIT_LINE.to_owned(),
        licence: format!("Licensed under {}", env!("CARGO_PKG_LICENSE")),
        links: vec![
            Link {
                text: "Licence and notices".into(),
                uri: format!("{repo}/blob/main/LICENSE"),
            },
            Link {
                text: "Source code".into(),
                uri: repo.to_owned(),
            },
        ],
    }
}

/// Logical size of the avatar (spec 17: 128 logical px, circular crop).
pub(crate) const AVATAR_SIZE: i32 = 128;

/// Layout at `scale`: the client size and the rectangles (`x, y, w, h`)
/// of the avatar (when shown), the text block lines and the links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    /// Client width and height.
    pub size: (i32, i32),
    /// Avatar.
    pub avatar: Option<[i32; 4]>,
    /// Name, version, credit, licence lines.
    pub lines: [[i32; 4]; 4],
    /// One per link.
    pub links: Vec<[i32; 4]>,
}

/// Lays the dialog out; `line` is the text height in physical pixels.
pub(crate) fn layout(scale: f32, line: i32, avatar: bool, links: usize) -> Layout {
    let s = |v: i32| (v as f32 * scale).round() as i32;
    let width = s(360);
    let margin = s(20);
    let mut y = margin;
    let avatar_rect = avatar.then(|| {
        let a = s(AVATAR_SIZE);
        let r = [(width - a) / 2, y, a, a];
        y += a + margin;
        r
    });
    let big = line * 2;
    let mut lines = [[0; 4]; 4];
    for (i, l) in lines.iter_mut().enumerate() {
        let h = if i == 0 { big } else { line };
        *l = [margin, y, width - 2 * margin, h];
        y += h + s(4);
    }
    y += s(8);
    let mut link_rects = Vec::with_capacity(links);
    for _ in 0..links {
        link_rects.push([margin, y, width - 2 * margin, line]);
        y += line + s(4);
    }
    Layout {
        size: (width, y + margin),
        avatar: avatar_rect,
        lines,
        links: link_rects,
    }
}

/// The link under a client point.
pub(crate) fn link_at(layout: &Layout, x: i32, y: i32) -> Option<usize> {
    layout
        .links
        .iter()
        .position(|r| x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3])
}

/// A GIF frame delay in hundredths of a second as milliseconds; 0 and 1
/// (which browsers treat as "as fast as possible") become 100 ms (our
/// choice, as common decoders do).
pub(crate) fn frame_delay_ms(centiseconds: u16) -> u32 {
    if centiseconds <= 1 {
        100
    } else {
        u32::from(centiseconds) * 10
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_uses_brand_constants_and_safe_links() {
        let c = content("1.2.3");
        assert_eq!(c.name, hermitty_brand::PRODUCT_NAME);
        assert_eq!(c.credit, hermitty_brand::CREDIT_LINE);
        assert_eq!(c.version, "Version 1.2.3");
        assert!(c.licence.contains("Apache-2.0"));
        for l in &c.links {
            assert!(crate::shellexec::uri_allowed(&l.uri), "{}", l.uri);
        }
    }

    #[test]
    fn layout_with_and_without_avatar() {
        let a = layout(1.0, 16, true, 2);
        let b = layout(1.0, 16, false, 2);
        assert!(a.avatar.is_some() && b.avatar.is_none());
        assert_eq!(a.size.1 - b.size.1, 128 + 20);
        assert_eq!(a.avatar.unwrap()[2], 128);
        assert_eq!(layout(2.0, 32, true, 2).avatar.unwrap()[2], 256);
        let l = &b.links[1];
        assert_eq!(link_at(&b, l[0] + 1, l[1] + 1), Some(1));
        assert_eq!(link_at(&b, 0, 0), None);
    }

    #[test]
    fn delays() {
        assert_eq!(frame_delay_ms(0), 100);
        assert_eq!(frame_delay_ms(1), 100);
        assert_eq!(frame_delay_ms(4), 40);
    }
}
