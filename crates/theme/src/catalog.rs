//! The theme list for the palette and the settings screen: bundled and
//! user themes with a small preview palette (spec section 9; the
//! `themes_listed` trace mark is the caller's, after the first frame).

use crate::{BUNDLED, Rgb, Theme, Variant, XTERM_16};

/// Where a listed theme comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// Compiled in.
    Bundled,
    /// `<config dir>/themes/<name>.toml` (replaces a bundled theme of the
    /// same name).
    User,
}

/// The colours a theme picker shows: background, foreground, cursor,
/// accent, selection, and the sixteen ANSI colours. Colours the theme
/// leaves unset are filled for display only: the foreground for the
/// cursor, palette 4 for the accent, a foreground/background mix for the
/// selection, and xterm's for missing palette entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preview {
    /// Default foreground.
    pub foreground: Rgb,
    /// Default background.
    pub background: Rgb,
    /// Cursor.
    pub cursor: Rgb,
    /// Accent.
    pub accent: Rgb,
    /// Selection background.
    pub selection_background: Rgb,
    /// Palette 0 to 15.
    pub palette: [Rgb; 16],
}

impl Theme {
    /// The preview colours.
    pub fn preview(&self) -> Preview {
        let c = &self.colors;
        let foreground = c.foreground.unwrap_or(Rgb(0xed, 0xed, 0xed));
        let background = c.background.unwrap_or(Rgb(0, 0, 0));
        let mut palette = XTERM_16;
        for (dst, src) in palette.iter_mut().zip(&c.palette) {
            *dst = *src;
        }
        Preview {
            foreground,
            background,
            cursor: c.cursor.unwrap_or(foreground),
            accent: c.accent.unwrap_or(palette[4]),
            selection_background: c
                .selection_background
                .unwrap_or_else(|| background.mix(foreground, 0.3)),
            palette,
        }
    }
}

/// One entry of [`catalog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// The name for `theme = "..."`.
    pub name: String,
    /// The menu title.
    pub title: String,
    /// Light or dark.
    pub variant: Variant,
    /// Bundled or user.
    pub origin: Origin,
    /// The family, if the file names one ("Catppuccin"). Our own themes
    /// have none.
    pub family: Option<String>,
    /// Author, if the file names one.
    pub author: Option<String>,
    /// Licence, if the file names one.
    pub license: Option<String>,
    /// Preview colours.
    pub preview: Preview,
}

impl Listed {
    fn of(theme: &Theme, origin: Origin) -> Self {
        Self {
            name: theme.name.clone(),
            title: theme.title.clone(),
            variant: theme.variant,
            origin,
            family: theme.family.clone(),
            author: theme.author.clone(),
            license: theme.license.clone(),
            preview: theme.preview(),
        }
    }
}

/// Every available theme: the bundled ones in their order (the default,
/// our own, then the themes of other projects by family, dark before
/// light, then by title; a user theme of the same name replaces the
/// bundled one in place), then the other user themes by name. `user`
/// holds the valid user themes; the config crate's `Sources::list_themes`
/// reads them from the theme directory.
pub fn catalog(user: impl IntoIterator<Item = Theme>) -> Vec<Listed> {
    let mut user: Vec<Theme> = user.into_iter().collect();
    user.sort_by(|a, b| a.name.cmp(&b.name));
    user.dedup_by(|a, b| a.name == b.name);
    let mut out = Vec::with_capacity(BUNDLED.len() + user.len());
    for b in &BUNDLED {
        if let Some(i) = user.iter().position(|t| t.name == b.name) {
            let t = user.remove(i);
            out.push(Listed::of(&t, Origin::User));
        } else if let Some(t) = b.theme() {
            out.push(Listed::of(&t, Origin::Bundled));
        }
    }
    out.extend(user.iter().map(|t| Listed::of(t, Origin::User)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_first_user_replaces_by_name_then_user_by_name() {
        let mut mine = crate::find_bundled("tidepool").unwrap().theme().unwrap();
        mine.title = "My Tidepool".into();
        let extra = |n: &str| Theme {
            name: n.into(),
            title: n.into(),
            ..Theme::default()
        };
        let list = catalog([extra("zz"), mine, extra("aa")]);
        let names: Vec<&str> = list.iter().map(|l| l.name.as_str()).collect();
        let bundled: Vec<&str> = BUNDLED.iter().map(|b| b.name).collect();
        assert_eq!(names[..bundled.len()], bundled[..]);
        assert_eq!(names[bundled.len()..], ["aa", "zz"]);
        assert_eq!(
            names[..crate::OWN_THEMES],
            [
                "crab-crimson",
                "tidepool",
                "abyssal",
                "moon-snail",
                "coral-reef",
                "sand-dollar",
                "classic",
            ]
        );
        assert_eq!(list[1].title, "My Tidepool");
        assert_eq!(list[1].origin, Origin::User);
        assert_eq!(list[0].origin, Origin::Bundled);
    }

    /// Our own themes have no family; the others follow them sorted by
    /// family, dark before light, then title.
    #[test]
    fn themes_of_other_projects_are_listed_by_family() {
        let list = catalog(Vec::new());
        let (own, others) = list.split_at(crate::OWN_THEMES);
        assert!(own.iter().all(|l| l.family.is_none()));
        let key = |l: &Listed| {
            (
                l.family.clone().expect("a family").to_lowercase(),
                l.variant == Variant::Light,
                l.title.to_lowercase(),
            )
        };
        for pair in others.windows(2) {
            assert!(
                key(&pair[0]) < key(&pair[1]),
                "{} is listed before {}",
                pair[0].name,
                pair[1].name
            );
        }
        let mocha = list.iter().find(|l| l.name == "catppuccin-mocha").unwrap();
        assert_eq!(mocha.family.as_deref(), Some("Catppuccin"));
        assert_eq!(mocha.author.as_deref(), Some("Catppuccin"));
        assert_eq!(mocha.license.as_deref(), Some("MIT"));
        assert_eq!(mocha.origin, Origin::Bundled);
    }

    #[test]
    fn preview_fills_gaps() {
        let t = Theme::default();
        let p = t.preview();
        assert_eq!(p.palette, XTERM_16);
        assert_eq!(p.cursor, p.foreground);
        assert_eq!(p.accent, XTERM_16[4]);
        let crimson = crate::find_bundled("crab-crimson")
            .unwrap()
            .theme()
            .unwrap();
        let p = crimson.preview();
        assert_eq!(p.accent, Rgb(0xb3, 0x00, 0x1b));
        assert_eq!(p.background, Rgb(0, 0, 0));
    }
}
