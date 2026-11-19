//! Every importer against fixtures written for this repository from the
//! format's published description (sources in each importer's module
//! documentation). The fixtures are not copies of any published colour
//! scheme: they all use the same invented colours, so the expectations
//! below are easy to check by hand:
//!
//! - foreground `#c0c1c2`, background `#101112`
//! - cursor `#c0ffee`, cursor text `#101112`
//! - selection background `#334455`, selection text `#ffeedd`
//! - palette entry *i* (0 to 15) is `#a0b0` followed by *i* in hex
//!
//! Base16 and Base24 map their slots onto ANSI colours (tinted-theming
//! styling guidelines), so their fixtures put values where they land on
//! the indices above. `fixtures/expected/` holds the theme files written
//! (`BLESS=1` rewrites them after a reviewed change).

use std::path::PathBuf;

use crabitty_theme::import::{Format, Imported, detect, import, import_report, sniff};
use crabitty_theme::{MAX_THEME_BYTES, Rgb, ThemeError, Variant, parse};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(dir().join(name)).unwrap()
}

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn one(name: &str, format: Format) -> Imported {
    let mut v = import_report(&fixture(name), format, "fallback").unwrap();
    assert_eq!(v.len(), 1, "{name}");
    v.remove(0)
}

const FG: Rgb = Rgb(0xc0, 0xc1, 0xc2);
const BG: Rgb = Rgb(0x10, 0x11, 0x12);

fn kelp(i: u8) -> Rgb {
    Rgb(0xa0, 0xb0, i)
}

fn kelp16() -> Vec<Rgb> {
    (0..16).map(kelp).collect()
}

/// Compares with `expected/<name>.toml`; `BLESS=1` writes it.
fn golden(name: &str, imported: &Imported) {
    let text = imported.to_toml();
    // The output must be our format, read back to the same theme.
    assert_eq!(parse(&text).as_ref(), Ok(&imported.theme), "{text}");
    let path = dir().join("expected").join(format!("{name}.toml"));
    if std::env::var_os("BLESS").is_some() {
        std::fs::write(&path, &text).unwrap();
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (run with BLESS=1)", path.display()));
    assert_eq!(text, want, "{name}");
}

#[test]
fn iterm2() {
    let i = one("kelp.itermcolors", Format::Iterm2);
    let c = &i.theme.colors;
    assert_eq!(i.theme.name, "fallback");
    assert_eq!(i.theme.variant, Variant::Dark);
    assert_eq!(c.foreground, Some(FG));
    assert_eq!(c.background, Some(BG));
    assert_eq!(c.cursor, Some(Rgb(0xc0, 0xff, 0xee)));
    assert_eq!(c.cursor_text, Some(BG));
    assert_eq!(c.selection_background, Some(Rgb(0x33, 0x44, 0x55)));
    assert_eq!(c.selection_foreground, Some(Rgb(0xff, 0xee, 0xdd)));
    assert_eq!(c.palette, kelp16());
    let u = i.unmapped.join("\n");
    assert!(u.contains("Bold Color"), "{u}");
    assert!(u.contains("Link Color"), "{u}");
    assert!(u.contains("P3"), "the colour space note: {u}");
    assert!(!u.contains("Ansi 0 Color"), "{u}");
    golden("kelp-iterm2", &i);
}

#[test]
fn base16_current_form() {
    let i = one("kelp-base16.yaml", Format::Base16);
    let c = &i.theme.colors;
    assert_eq!(i.theme.name, "kelp-forest");
    assert_eq!(i.theme.title, "Kelp Forest");
    assert_eq!(i.theme.author.as_deref(), Some("Fixture Author"));
    assert_eq!(c.foreground, Some(FG));
    assert_eq!(c.background, Some(BG));
    assert_eq!(c.cursor, Some(FG));
    assert_eq!(c.cursor_text, Some(BG));
    assert_eq!(c.selection_background, Some(Rgb(0x33, 0x44, 0x55)));
    // 0 = base00, 7 = base05, 8 = base03, 15 = base07; 1-6 and 9-14 are
    // base08, 0B, 0A, 0D, 0E, 0C.
    let mut want: Vec<Rgb> = (0..16).map(|i| kelp(i % 8)).collect();
    want[0] = BG;
    want[7] = FG;
    want[8] = kelp(8);
    want[15] = kelp(15);
    assert_eq!(c.palette, want);
    let u = i.unmapped.join("\n");
    for slot in ["base01", "base04", "base06", "base09", "base0F"] {
        assert!(u.contains(slot), "{slot}: {u}");
    }
    golden("kelp-base16", &i);
}

#[test]
fn base16_legacy_form_matches_the_current_form() {
    let legacy = one("kelp-base16-legacy.yaml", Format::Base16);
    let current = one("kelp-base16.yaml", Format::Base16);
    assert_eq!(legacy.theme.name, "kelp-forest-legacy");
    assert_eq!(legacy.theme.colors, current.theme.colors);
}

#[test]
fn base24() {
    // Named as Base16 by its extension; the content says Base24.
    for format in [Format::Base24, Format::Base16] {
        let i = one("kelp-base24.yaml", format);
        let c = &i.theme.colors;
        let mut want = kelp16();
        want[0] = BG;
        want[7] = FG;
        assert_eq!(c.palette, want, "{format:?}");
        assert_eq!(c.foreground, Some(FG));
        let u = i.unmapped.join("\n");
        assert!(u.contains("base10") && u.contains("base11"), "{u}");
        if format == Format::Base24 {
            golden("kelp-base24", &i);
        }
    }
}

#[test]
fn ghostty() {
    let i = one("kelp.ghostty", Format::Ghostty);
    let c = &i.theme.colors;
    assert_eq!(c.foreground, Some(FG));
    assert_eq!(c.background, Some(BG), "hex without #");
    assert_eq!(c.cursor, Some(Rgb(0xc0, 0xff, 0xee)));
    assert_eq!(c.cursor_text, Some(BG));
    assert_eq!(c.selection_background, Some(Rgb(0x33, 0x44, 0x55)));
    assert_eq!(c.selection_foreground, Some(Rgb(0xff, 0xee, 0xdd)));
    assert_eq!(c.palette, kelp16());
    let u = i.unmapped.join("\n");
    assert!(u.contains("font-size") && u.contains("cursor-style"), "{u}");
    golden("kelp-ghostty", &i);
}

#[test]
fn windows_terminal_settings_with_two_schemes() {
    let v = import_report(&fixture("kelp-wt.json"), Format::WindowsTerminal, "x").unwrap();
    assert_eq!(v.len(), 2);
    let i = &v[0];
    let c = &i.theme.colors;
    assert_eq!(i.theme.name, "kelp-forest");
    assert_eq!(c.foreground, Some(FG));
    assert_eq!(c.background, Some(BG));
    assert_eq!(c.cursor, Some(Rgb(0xc0, 0xff, 0xee)));
    assert_eq!(
        c.cursor_text, None,
        "Windows Terminal has no cursor text colour"
    );
    assert_eq!(c.selection_background, Some(Rgb(0x33, 0x44, 0x55)));
    assert_eq!(c.palette, kelp16());
    assert!(i.unmapped.is_empty(), "{:?}", i.unmapped);
    golden("kelp-windows-terminal", i);

    let light = &v[1];
    assert_eq!(light.theme.name, "kelp-light");
    assert_eq!(light.theme.variant, Variant::Light);
    // Only palette 1 is set; 0 keeps xterm's so the indices stay right.
    assert_eq!(
        light.theme.colors.palette,
        [Rgb(0, 0, 0), Rgb(0xa0, 0x11, 0x11)]
    );
}

#[test]
fn windows_terminal_single_scheme_and_array() {
    let one_scheme = br##"{"name": "Solo", "background": "#000000", "foreground": "#fff"}"##;
    let v = import(one_scheme, Format::WindowsTerminal, "x").unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].colors.foreground, Some(Rgb(255, 255, 255)));
    let array =
        br##"[{"name": "A", "background": "#000000"}, {"name": "A", "background": "#ffffff"}]"##;
    let v = import(array, Format::WindowsTerminal, "x").unwrap();
    let names: Vec<&str> = v.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["a", "a-2"], "duplicate names are made unique");
}

#[test]
fn kitty() {
    let i = one("kelp-kitty.conf", Format::Kitty);
    let c = &i.theme.colors;
    assert_eq!(i.theme.name, "kelp-forest");
    assert_eq!(i.theme.author.as_deref(), Some("Fixture Author"));
    assert_eq!(i.theme.license.as_deref(), Some("CC0-1.0"));
    assert_eq!(c.foreground, Some(FG));
    assert_eq!(c.background, Some(BG));
    assert_eq!(c.cursor, Some(Rgb(0xc0, 0xff, 0xee)));
    assert_eq!(c.cursor_text, Some(BG));
    assert_eq!(c.selection_foreground, Some(Rgb(0xff, 0xee, 0xdd)), "#rgb");
    assert_eq!(c.selection_background, Some(Rgb(0x33, 0x44, 0x55)));
    assert_eq!(c.palette, kelp16());
    let u = i.unmapped.join("\n");
    assert!(
        u.contains("url_color") && u.contains("active_tab_foreground"),
        "{u}"
    );
    assert!(
        u.contains("include"),
        "include is reported, never followed: {u}"
    );
    golden("kelp-kitty", &i);
}

#[test]
fn alacritty() {
    let i = one("kelp-alacritty.toml", Format::Alacritty);
    let c = &i.theme.colors;
    assert_eq!(c.foreground, Some(FG));
    assert_eq!(c.background, Some(BG), "0x form");
    assert_eq!(c.cursor, Some(Rgb(0xc0, 0xff, 0xee)));
    assert_eq!(c.cursor_text, Some(BG));
    assert_eq!(c.selection_background, Some(Rgb(0x33, 0x44, 0x55)));
    assert_eq!(c.selection_foreground, Some(Rgb(0xff, 0xee, 0xdd)));
    assert_eq!(c.palette, kelp16());
    let u = i.unmapped.join("\n");
    assert!(u.contains("dim_foreground"), "{u}");
    assert!(u.contains("vi_mode_cursor"), "{u}");
    assert!(u.contains("font"), "{u}");
    golden("kelp-alacritty", &i);
}

#[test]
fn alacritty_cell_colours_are_reported() {
    let t = b"[colors.primary]\nbackground = \"#000000\"\n[colors.cursor]\ntext = \"CellBackground\"\ncursor = \"CellForeground\"\n";
    let v = import_report(t, Format::Alacritty, "x").unwrap();
    assert_eq!(v[0].theme.colors.cursor, None);
    assert!(v[0].unmapped.iter().any(|u| u.contains("CellForeground")));
}

#[test]
fn detection_by_name_and_content() {
    assert_eq!(detect("Kelp.itermcolors"), Some(Format::Iterm2));
    assert_eq!(detect("kelp.yaml"), Some(Format::Base16));
    assert_eq!(detect("kelp.yml"), Some(Format::Base16));
    assert_eq!(detect("settings.json"), Some(Format::WindowsTerminal));
    assert_eq!(detect("kitty.conf"), Some(Format::Kitty));
    assert_eq!(detect("alacritty.toml"), Some(Format::Alacritty));
    assert_eq!(detect("kelp"), None);
    let cases = [
        ("kelp.itermcolors", Format::Iterm2),
        ("kelp-base16.yaml", Format::Base16),
        ("kelp-base16-legacy.yaml", Format::Base16),
        ("kelp-base24.yaml", Format::Base24),
        ("kelp.ghostty", Format::Ghostty),
        ("kelp-wt.json", Format::WindowsTerminal),
        ("kelp-kitty.conf", Format::Kitty),
        ("kelp-alacritty.toml", Format::Alacritty),
    ];
    for (file, want) in cases {
        assert_eq!(sniff(&fixture(file)), Some(want), "{file}");
    }
    assert_eq!(sniff(b""), None);
    assert_eq!(sniff(b"\x00\x01\x02"), None);
}

#[test]
fn every_format_rejects_oversized_input() {
    let big = vec![b' '; MAX_THEME_BYTES + 1];
    for f in ALL {
        assert_eq!(import(&big, f, "x"), Err(ThemeError::TooLarge), "{f:?}");
    }
}

#[test]
fn no_colours_is_an_error_not_an_empty_theme() {
    for (f, text) in [
        (Format::Iterm2, &b"<plist><dict></dict></plist>"[..]),
        (Format::Base16, b"name: x\n"),
        (Format::Ghostty, b"font-size = 3\n"),
        (Format::WindowsTerminal, b"{}"),
        (Format::Kitty, b"font_size 3\n"),
        (Format::Alacritty, b"[font]\nsize = 3\n"),
    ] {
        let r = import(text, f, "x");
        assert!(matches!(r, Err(ThemeError::Invalid(_))), "{f:?}: {r:?}");
    }
}

const ALL: [Format; 7] = [
    Format::Iterm2,
    Format::Base16,
    Format::Base24,
    Format::Ghostty,
    Format::WindowsTerminal,
    Format::Kitty,
    Format::Alacritty,
];

/// Hostile and malformed inputs: errors, never panics, never huge output.
#[test]
fn hostile_inputs() {
    let deep_xml = format!(
        "<plist>{}{}</plist>",
        "<array>".repeat(10_000),
        "</array>".repeat(10_000)
    );
    let deep_json = format!("{}{}", "[".repeat(20_000), "]".repeat(20_000));
    let entity = r#"<?xml version="1.0"?>
<!DOCTYPE plist [ <!ENTITY a "aaaaaaaaaa"> <!ENTITY b "&a;&a;&a;&a;&a;&a;"> ]>
<plist><dict><key>&b;</key><string>x</string></dict></plist>"#;
    let external = r#"<!DOCTYPE plist [ <!ENTITY x SYSTEM "file:///etc/passwd"> ]>
<plist><dict><key>Ansi 0 Color</key><dict><key>Red Component</key><real>&x;</real></dict></dict></plist>"#;
    let cases: Vec<(Format, Vec<u8>)> = vec![
        (Format::Iterm2, deep_xml.into_bytes()),
        (Format::Iterm2, entity.as_bytes().to_vec()),
        (Format::Iterm2, external.as_bytes().to_vec()),
        (Format::Iterm2, b"<plist><dict><key>Ansi 0 Color</key><dict><key>Red Component</key><real>NaN</real></dict></dict></plist>".to_vec()),
        (Format::Iterm2, b"<plist><dict><key>Ansi 0 Color</key><dict><key>Red Component</key><real>1e308</real><key>Green Component</key><real>-5</real></dict></dict></plist>".to_vec()),
        (Format::Iterm2, b"<plist><dict><key>a</key>".to_vec()),
        (Format::Iterm2, b"\xff\xfe<\x00p\x00".to_vec()),
        (Format::WindowsTerminal, deep_json.into_bytes()),
        (Format::WindowsTerminal, b"{\"schemes\": 5}".to_vec()),
        (Format::WindowsTerminal, b"/* unterminated".to_vec()),
        (Format::WindowsTerminal, b"\"just a string\"".to_vec()),
        (Format::Base16, b"palette:\n  palette:\n    palette:\n      base00: \"000000\"\n".to_vec()),
        (Format::Base16, b"base00: [1, 2]\nbase01: {a: b}\n".to_vec()),
        (Format::Base16, b"\tbase00: \"000000\"\n".to_vec()),
        (Format::Base16, b"base00: \"unterminated\n".to_vec()),
        (Format::Ghostty, b"palette = 999=#000000\npalette = -1=#000000\npalette = x\n".to_vec()),
        (Format::Ghostty, b"config-file = /etc/passwd\n".to_vec()),
        (Format::Kitty, b"color256 #000000\ncolor-1 #000000\ncolor99999999999999999999 #000\n".to_vec()),
        (Format::Alacritty, b"colors = 5\n".to_vec()),
        (Format::Alacritty, b"[colors.normal]\nred = 5\nblack = \"#zzzzzz\"\n".to_vec()),
        (Format::Alacritty, b"[[colors.indexed_colors]]\nindex = 300\ncolor = \"#000000\"\n".to_vec()),
    ];
    for (f, bytes) in cases {
        let r = import_report(&bytes, f, "x");
        if let Ok(v) = &r {
            for i in v {
                assert!(i.theme.colors.palette.len() <= 256);
                assert!(parse(&i.to_toml()).is_ok(), "{f:?}");
            }
        }
    }
}

/// Cheap deterministic generator (no new dependency).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

/// Arbitrary bytes, and mutations of each fixture, through every importer
/// and through `sniff`: no panic, and anything accepted writes a theme
/// file our parser reads back.
#[test]
fn arbitrary_bytes_never_panic() {
    let mut rng = Rng(0x7e3a_11ce_5eed_0001);
    let fixtures: Vec<Vec<u8>> = [
        "kelp.itermcolors",
        "kelp-base16.yaml",
        "kelp-base24.yaml",
        "kelp.ghostty",
        "kelp-wt.json",
        "kelp-kitty.conf",
        "kelp-alacritty.toml",
    ]
    .iter()
    .map(|f| fixture(f))
    .collect();
    let alphabet = b"<>/=:#\"'{}[],.-_ \n\t\\&;!?0123456789abcdefABCDEFxX";
    for round in 0..3000 {
        let bytes: Vec<u8> = match round % 3 {
            0 => (0..rng.next() % 400).map(|_| rng.next() as u8).collect(),
            1 => (0..rng.next() % 400)
                .map(|_| alphabet[(rng.next() as usize) % alphabet.len()])
                .collect(),
            _ => {
                let mut b = fixtures[(rng.next() as usize) % fixtures.len()].clone();
                for _ in 0..1 + rng.next() % 8 {
                    let i = (rng.next() as usize) % b.len();
                    match rng.next() % 3 {
                        0 => b[i] = rng.next() as u8,
                        1 => {
                            b.remove(i);
                        }
                        _ => b.insert(i, alphabet[(rng.next() as usize) % alphabet.len()]),
                    }
                }
                b
            }
        };
        let _ = sniff(&bytes);
        for f in ALL {
            if let Ok(v) = import_report(&bytes, f, "fuzz") {
                for i in v {
                    let text = i.to_toml();
                    assert!(
                        parse(&text).is_ok(),
                        "{f:?} wrote an unreadable theme:\n{text}"
                    );
                }
            }
        }
    }
}
