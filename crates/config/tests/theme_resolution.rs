//! Theme resolution in the loader (daily-driver spec section 9.2): after
//! the layers merge, every `[colors]` key absent from the merged table is
//! filled from the theme, so explicit keys in any layer win.
//!
//! Precedence, lowest first: built-in defaults < theme < explicit
//! `[colors]` keys (system file < user file < `-o`). The theme itself is
//! chosen by the usual layering of the `theme` key, and for
//! `{ dark, light }` by `Sources::prefers_dark`.

mod common;

use std::path::Path;

use common::TempDir;
use crabitty_config::model::ThemeSetting;
use crabitty_config::{ColorValue, Config, Layer, Severity, Sources, load, parse_str};

fn rgb(hex: &str) -> ColorValue {
    let h = hex.trim_start_matches('#');
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).unwrap();
    ColorValue::new(p(0), p(2), p(4))
}

struct Rig {
    dir: TempDir,
}

impl Rig {
    fn new(tag: &str) -> Self {
        Self {
            dir: TempDir::new(tag),
        }
    }

    fn system(&self, text: &str) -> &Self {
        std::fs::write(self.dir.join("system.toml"), text).unwrap();
        self
    }

    fn user(&self, text: &str) -> &Self {
        std::fs::create_dir_all(self.dir.join("user")).unwrap();
        std::fs::write(self.dir.join("user/config.toml"), text).unwrap();
        self
    }

    fn theme(&self, name: &str, text: &str) -> &Self {
        let d = self.dir.join("user/themes");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(format!("{name}.toml")), text).unwrap();
        self
    }

    fn sources(&self, overrides: &[&str], prefers_dark: Option<bool>) -> Sources {
        Sources {
            system: Some(self.dir.join("system.toml")),
            user: Some(self.dir.join("user/config.toml")),
            overrides: overrides.iter().map(|s| (*s).to_owned()).collect(),
            prefers_dark,
        }
    }

    fn load(&self, overrides: &[&str]) -> Config {
        load(&self.sources(overrides, None))
            .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
            .config
    }
}

const KELP: &str = r##"
name = "kelp"
variant = "dark"
[colors]
foreground = "#c0c1c2"
background = "#101112"
accent = "#00ff00"
palette = ["#a0b000", "#a0b001"]
"##;

#[test]
fn defaults_resolve_to_crab_crimson_and_equal_config_default() {
    let c = load(&Sources::default()).unwrap().config;
    assert_eq!(c.theme, ThemeSetting::Name("crab-crimson".into()));
    assert_eq!(c.colors.foreground, rgb("#ededed"));
    assert_eq!(c.colors.background, rgb("#000000"));
    assert_eq!(c.colors.accent, Some(rgb("#b3001b")));
    assert_eq!(c.colors.cursor, Some(rgb("#e5243b")));
    assert_eq!(c.colors.palette.len(), 16);
    assert_eq!(
        c,
        Config::default(),
        "Config::default() is the resolved default theme"
    );
    // The bundled source and the model default agree key by key.
    let t = crabitty_theme::find_bundled("crab-crimson")
        .unwrap()
        .theme()
        .unwrap();
    for (k, v) in t.colors.entries() {
        let toml = toml::Value::try_from(&Config::default().colors).unwrap();
        assert_eq!(toml[k].as_str(), Some(v.to_hex().as_str()), "{k}");
    }
}

#[test]
fn precedence_table() {
    // (system, user, overrides) → expected (foreground, background, accent)
    /// (foreground, background, accent) expected.
    type Want = (&'static str, &'static str, Option<&'static str>);
    let cases: &[(&str, &str, &[&str], Want)] = &[
        // Defaults: crab-crimson.
        ("", "", &[], ("#ededed", "#000000", Some("#b3001b"))),
        // Theme from the user file.
        (
            "",
            "theme = \"kelp\"",
            &[],
            ("#c0c1c2", "#101112", Some("#00ff00")),
        ),
        // Theme from the system file.
        (
            "theme = \"kelp\"",
            "",
            &[],
            ("#c0c1c2", "#101112", Some("#00ff00")),
        ),
        // User theme key beats system theme key.
        (
            "theme = \"kelp\"",
            "theme = \"classic\"",
            &[],
            ("#e5e5e5", "#000000", None),
        ),
        // -o theme beats both.
        (
            "theme = \"kelp\"",
            "theme = \"classic\"",
            &["theme=\"kelp\""],
            ("#c0c1c2", "#101112", Some("#00ff00")),
        ),
        // Explicit keys beat the theme, whichever layer sets them.
        (
            "colors.foreground = \"#111111\"",
            "theme = \"kelp\"",
            &[],
            ("#111111", "#101112", Some("#00ff00")),
        ),
        (
            "theme = \"kelp\"",
            "colors.background = \"#222222\"",
            &[],
            ("#c0c1c2", "#222222", Some("#00ff00")),
        ),
        (
            "",
            "theme = \"kelp\"",
            &["colors.accent=\"#333333\""],
            ("#c0c1c2", "#101112", Some("#333333")),
        ),
        // An explicit key in a lower layer still beats a theme chosen in a
        // higher one (resolution is after the merge).
        (
            "colors.accent = \"#444444\"",
            "",
            &["theme=\"kelp\""],
            ("#c0c1c2", "#101112", Some("#444444")),
        ),
    ];
    for (i, (system, user, overrides, (fg, bg, accent))) in cases.iter().enumerate() {
        let rig = Rig::new(&format!("precedence-{i}"));
        rig.system(system).user(user).theme("kelp", KELP);
        let c = rig.load(overrides);
        assert_eq!(c.colors.foreground, rgb(fg), "case {i}");
        assert_eq!(c.colors.background, rgb(bg), "case {i}");
        assert_eq!(c.colors.accent, accent.map(rgb), "case {i}");
    }
}

#[test]
fn theme_keys_it_leaves_unset_stay_unset() {
    let rig = Rig::new("unset");
    rig.user("theme = \"kelp\"").theme("kelp", KELP);
    let c = rig.load(&[]);
    // Not in kelp: no crimson leaks in from the defaults.
    assert_eq!(c.colors.cursor, None);
    assert_eq!(c.colors.cursor_text, None);
    assert_eq!(c.colors.selection_foreground, None);
    assert_eq!(c.colors.divider, None);
    assert_eq!(c.colors.search_current_background, None);
    // Not Option in the model: the built-in default.
    assert_eq!(
        c.colors.selection_background,
        Config::default().colors.selection_background
    );
    // Palette: the theme's entries only (the rest keep xterm's).
    assert_eq!(c.colors.palette, [rgb("#a0b000"), rgb("#a0b001")]);
    // An explicit palette replaces the theme's whole palette.
    let rig = Rig::new("palette");
    rig.user("theme = \"kelp\"\ncolors.palette = [\"#ffffff\"]")
        .theme("kelp", KELP);
    assert_eq!(rig.load(&[]).colors.palette, [rgb("#ffffff")]);
}

#[test]
fn classic_is_phase_2() {
    let c = parse_str("theme = \"classic\"", Layer::User)
        .unwrap()
        .config;
    assert_eq!(c.colors.foreground, rgb("#e5e5e5"));
    assert_eq!(c.colors.selection_background, rgb("#444466"));
    assert_eq!(c.colors.cursor, None);
    assert_eq!(c.colors.accent, None);
    assert_eq!(c.colors.palette.len(), 16);
    assert_eq!(c.colors.palette[4], rgb("#0000ee"));
}

#[test]
fn user_theme_replaces_a_bundled_one_of_the_same_name() {
    let rig = Rig::new("shadow");
    rig.user("theme = \"tidepool\"")
        .theme("tidepool", &KELP.replace("\"kelp\"", "\"tidepool\""));
    assert_eq!(rig.load(&[]).colors.background, rgb("#101112"));
    // Without the user file, the bundled one.
    let rig = Rig::new("bundled");
    rig.user("theme = \"tidepool\"");
    assert_eq!(rig.load(&[]).colors.background, rgb("#0b1a1e"));
}

#[test]
fn light_and_dark_follow_prefers_dark() {
    let rig = Rig::new("follow");
    rig.user("theme = { dark = \"abyssal\", light = \"sand-dollar\" }");
    let bg = |pd: Option<bool>| {
        load(&rig.sources(&[], pd))
            .unwrap()
            .config
            .colors
            .background
    };
    assert_eq!(bg(Some(true)), rgb("#000000"));
    assert_eq!(bg(None), rgb("#000000"), "no preference means dark");
    assert_eq!(bg(Some(false)), rgb("#f6f2e8"));
    // A single name ignores the preference.
    let rig = Rig::new("single");
    rig.user("theme = \"coral-reef\"");
    assert_eq!(
        load(&rig.sources(&[], Some(true)))
            .unwrap()
            .config
            .colors
            .background,
        rgb("#fff4ec")
    );
}

#[test]
fn unknown_theme_warns_and_uses_the_default() {
    let rig = Rig::new("unknown");
    rig.user("theme = \"no-such-theme\"\n");
    let l = load(&rig.sources(&[], None)).unwrap();
    assert_eq!(l.config.colors.background, rgb("#000000"));
    assert_eq!(l.config.colors.accent, Some(rgb("#b3001b")));
    assert_eq!(l.warnings.len(), 1, "{:#?}", l.warnings);
    let w = &l.warnings[0];
    assert_eq!(w.severity, Severity::Warning);
    assert_eq!(w.layer, Layer::User);
    assert!(w.message.contains("no-such-theme"), "{w}");
    // The theme key keeps what the user wrote.
    assert_eq!(l.config.theme, ThemeSetting::Name("no-such-theme".into()));
}

#[test]
fn names_that_are_not_file_names_are_refused_without_touching_files() {
    let rig = Rig::new("traversal");
    // A valid theme file reachable only through `..` must not be used.
    rig.user("theme = \"../evil\"\n");
    std::fs::write(
        rig.dir.join("user/evil.toml"),
        KELP.replace("\"kelp\"", "\"evil\""),
    )
    .unwrap();
    std::fs::create_dir_all(rig.dir.join("user/themes")).unwrap();
    for bad in ["../evil", "/etc/passwd", "Evil", "a/b", "a\\\\b", "x.y", ""] {
        rig.user(&format!("theme = \"{bad}\"\n"));
        let l = load(&rig.sources(&[], None)).unwrap();
        assert_eq!(l.config.colors.background, rgb("#000000"), "{bad}");
        assert!(
            l.warnings
                .iter()
                .any(|w| w.message.contains("not a valid theme name")),
            "{bad}: {:#?}",
            l.warnings
        );
    }
}

#[test]
fn an_invalid_user_theme_rejects_the_load_with_its_position() {
    let rig = Rig::new("invalid");
    rig.user("theme = \"kelp\"\n").theme(
        "kelp",
        "name = \"kelp\"\nvariant = \"dark\"\n[colors]\nforeground = \"red\"\n",
    );
    let r = load(&rig.sources(&[], None)).unwrap_err();
    let e = &r.diagnostics[0];
    assert_eq!(e.severity, Severity::Error);
    assert_eq!(
        e.file.as_deref(),
        Some(rig.dir.join("user/themes/kelp.toml").as_path())
    );
    assert_eq!((e.line, e.column), (4, 14), "{e}");
    assert!(e.message.contains("colors.foreground"), "{e}");
}

#[test]
fn theme_file_warnings_are_reported_and_applied() {
    let rig = Rig::new("warn");
    rig.user("theme = \"kelp\"\n")
        .theme("kelp", &format!("{KELP}wat = 1\n"));
    let l = load(&rig.sources(&[], None)).unwrap();
    assert_eq!(l.config.colors.background, rgb("#101112"));
    assert_eq!(l.warnings.len(), 1);
    assert_eq!(
        l.warnings[0].file.as_deref(),
        Some(rig.dir.join("user/themes/kelp.toml").as_path())
    );
    assert!(l.warnings[0].line > 0);
}

#[test]
fn oversized_and_binary_theme_files_are_errors() {
    let rig = Rig::new("big");
    rig.user("theme = \"kelp\"\n")
        .theme("kelp", &format!("{KELP}#{}\n", "x".repeat(70_000)));
    assert!(load(&rig.sources(&[], None)).is_err());
    let d = rig.dir.join("user/themes/kelp.toml");
    std::fs::write(&d, b"name = \"kelp\"\xff\xfe").unwrap();
    assert!(load(&rig.sources(&[], None)).is_err());
}

#[test]
fn listing_combines_bundled_and_user_themes() {
    let rig = Rig::new("list");
    rig.user("")
        .theme("kelp", KELP)
        .theme("broken", "name = 1")
        .theme("tidepool", &KELP.replace("\"kelp\"", "\"tidepool\""));
    std::fs::write(rig.dir.join("user/themes/notes.txt"), "x").unwrap();
    std::fs::write(rig.dir.join("user/themes/Bad Name.toml"), KELP).unwrap();
    let list = rig.sources(&[], None).list_themes();
    let names: Vec<&str> = list.iter().map(|l| l.name.as_str()).collect();
    // Every bundled theme in its order (our own, then the themes of
    // other projects), then the user themes that are not replacements.
    let bundled = crabitty_theme::bundled();
    let mut want: Vec<&str> = bundled.iter().map(|b| b.name).collect();
    assert_eq!(
        want[..crabitty_theme::OWN_THEMES],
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
    assert_eq!(want.len(), 34);
    want.push("kelp");
    assert_eq!(names, want);
    assert_eq!(list[1].origin, crabitty_theme::Origin::User);
    assert!(
        list.iter()
            .enumerate()
            .all(|(i, l)| i == 1 || i == 34 || l.origin == crabitty_theme::Origin::Bundled)
    );
    assert_eq!(list[34].origin, crabitty_theme::Origin::User);
    assert_eq!(
        list[34].preview.background,
        crabitty_theme::Rgb(0x10, 0x11, 0x12)
    );
    assert_eq!(list[34].family, None);
    assert_eq!(list[7].name, "ayu-dark");
    assert_eq!(list[7].family.as_deref(), Some("Ayu"));
    // No user directory: the bundled list.
    assert_eq!(
        Sources::default().list_themes().len(),
        crabitty_theme::bundled().len()
    );
}

#[test]
fn write_theme_never_overwrites_without_permission() {
    let rig = Rig::new("write");
    let sources = rig.sources(&[], None);
    let path = sources.write_theme("kelp", KELP, false).unwrap();
    assert_eq!(path, rig.dir.join("user/themes/kelp.toml"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), KELP);
    let other = KELP.replace("#101112", "#202122");
    assert!(sources.write_theme("kelp", &other, false).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), KELP);
    sources.write_theme("kelp", &other, true).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), other);
    // Refused: invalid names, invalid themes, a name the file disagrees with.
    assert!(sources.write_theme("../x", KELP, true).is_err());
    assert!(sources.write_theme("kelp", "name = 1", true).is_err());
    assert!(sources.write_theme("other", KELP, true).is_err());
    assert!(!rig.dir.join("user/x.toml").exists());
    // Imported output is accepted as written.
    let imported = crabitty_theme::import::import_report(
        b"background #000000\nforeground #ffffff\n",
        crabitty_theme::import::Format::Kitty,
        "my-import",
    )
    .unwrap();
    let text = imported[0].to_toml();
    sources.write_theme("my-import", &text, false).unwrap();
    let c = load(&Sources {
        overrides: vec!["theme=\"my-import\"".into()],
        ..sources
    })
    .unwrap()
    .config;
    assert_eq!(c.colors.foreground, rgb("#ffffff"));
}

#[test]
fn theme_dir_is_next_to_the_user_file() {
    let s = Sources {
        user: Some(Path::new("/x/y/config.toml").to_path_buf()),
        ..Sources::default()
    };
    assert_eq!(s.theme_dir().as_deref(), Some(Path::new("/x/y/themes")));
    assert_eq!(Sources::default().theme_dir(), None);
}

/// The warning for text that is hard to read on the background, with the
/// contrast it names.
fn hard_to_read(contrast: &str) -> String {
    format!(
        "The text colour is hard to read on the background colour (contrast {contrast} to 1). \
         Change `colors.foreground` or `colors.background`, or choose another theme."
    )
}

#[test]
fn text_close_to_the_background_warns_once() {
    // On the default theme's black.
    let l = parse_str("[colors]\nforeground = \"#333333\"\n", Layer::User).unwrap();
    assert_eq!(l.warnings.len(), 1, "{:#?}", l.warnings);
    let w = &l.warnings[0];
    assert_eq!(w.severity, Severity::Warning);
    assert_eq!(w.message, hard_to_read("1.6"));
    assert_eq!((w.file.as_deref(), w.line), (None, 0));
    // The colours in force are judged: a theme's background with a text
    // colour from another layer.
    let rig = Rig::new("contrast");
    rig.user("theme = \"sand-dollar\"\n");
    let l = load(&rig.sources(&["colors.foreground=\"#eeeeee\""], None)).unwrap();
    let messages: Vec<&str> = l.warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(messages.len(), 1, "{messages:#?}");
    assert!(
        messages[0].starts_with("The text colour is hard to read"),
        "{messages:#?}"
    );
    // The same colour twice is 1 to 1.
    let same = "[colors]\nforeground = \"#101010\"\nbackground = \"#101010\"\n";
    let l = parse_str(same, Layer::User).unwrap();
    assert_eq!(l.warnings.len(), 1, "{:#?}", l.warnings);
    assert_eq!(l.warnings[0].message, hard_to_read("1.0"));
    // Just under 3 to 1 is not shown as 3.0; at 3 to 1 nothing is said.
    let l = parse_str("[colors]\nforeground = \"#595959\"\n", Layer::User).unwrap();
    assert_eq!(l.warnings.len(), 1, "{:#?}", l.warnings);
    assert_eq!(l.warnings[0].message, hard_to_read("2.9"));
    let l = parse_str("[colors]\nforeground = \"#5a5a5a\"\n", Layer::User).unwrap();
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
    // Palette colours close to the background do not warn.
    let weak = "[colors]\npalette = [\"#000000\", \"#010101\", \"#020202\"]\n";
    let l = parse_str(weak, Layer::User).unwrap();
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
}

#[test]
fn the_default_config_and_every_bundled_theme_do_not_warn() {
    let l = load(&Sources::default()).unwrap();
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
    for b in crabitty_theme::bundled() {
        let l = parse_str(&format!("theme = \"{}\"\n", b.name), Layer::User).unwrap();
        assert_eq!(l.config.theme, ThemeSetting::Name(b.name.into()));
        assert!(l.warnings.is_empty(), "{}: {:#?}", b.name, l.warnings);
    }
}
