//! The theme format, the bundled themes and the catalogue.

use hermitty_theme::{
    MAX_THEME_BYTES, ProblemSeverity, Rgb, Theme, ThemeColors, ThemeError, Variant, bundled,
    catalog, contrast_ratio, find_bundled, parse, parse_checked, to_toml, to_toml_with_comments,
};

/// Spec section 9.3: "Every bundled theme meets WCAG 2.x contrast 4.5:1
/// for foreground on background and 3:1 for each of palette 1 to 6 and 9
/// to 14 on the background."
///
/// One exception, recorded in `classic.toml` and reported to the owner:
/// `classic` reproduces the Phase 2 colours, whose xterm palette 4
/// (`#0000ee`) is 2.2:1 on black.
#[test]
fn every_bundled_theme_meets_the_contrast_rule() {
    let mut failures = Vec::new();
    for b in bundled() {
        let t = b.theme().unwrap_or_else(|| panic!("{} parses", b.name));
        let c = &t.colors;
        let (fg, bg) = (c.foreground.unwrap(), c.background.unwrap());
        let r = contrast_ratio(fg, bg);
        if r < 4.5 {
            failures.push(format!("{}: foreground {r:.2}", b.name));
        }
        assert!(c.palette.len() >= 16, "{}: sixteen ANSI colours", b.name);
        for i in (1..=6).chain(9..=14) {
            let r = contrast_ratio(c.palette[i], bg);
            let exempt = b.name == "classic" && i == 4;
            if r < 3.0 && !exempt {
                failures.push(format!("{}: palette {i} {r:.2}", b.name));
            }
            if exempt {
                assert!(r < 3.0, "the classic exception is no longer needed");
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn the_spec_list_is_bundled_with_the_right_variants() {
    let want = [
        ("hermit-crimson", Variant::Dark),
        ("tidepool", Variant::Dark),
        ("abyssal", Variant::Dark),
        ("moon-snail", Variant::Dark),
        ("coral-reef", Variant::Light),
        ("sand-dollar", Variant::Light),
        ("classic", Variant::Dark),
    ];
    let got: Vec<(&str, Variant)> = bundled()
        .iter()
        .map(|b| (b.name, b.theme().unwrap().variant))
        .collect();
    assert_eq!(got, want);
    for b in bundled() {
        let (t, warnings) = parse_checked(b.source).unwrap();
        assert!(warnings.is_empty(), "{}: {warnings:?}", b.name);
        assert_eq!(t.name, b.name);
        assert_eq!(t.license.as_deref(), Some("Apache-2.0"), "{}", b.name);
        // The variant agrees with the background.
        assert_eq!(
            Variant::of_background(t.colors.background.unwrap()),
            t.variant,
            "{}",
            b.name
        );
    }
}

#[test]
fn hermit_crimson_uses_the_owner_palette() {
    let t = find_bundled("hermit-crimson").unwrap().theme().unwrap();
    let c = &t.colors;
    // Owner palette (ADR 0001): crimson #b3001b, bright #e5243b, deep
    // #7a0012, ink #000000..#222222, chalk #ededed and #a3a3a3.
    assert_eq!(c.background, Some(Rgb(0, 0, 0)));
    assert_eq!(c.foreground, Some(Rgb(0xed, 0xed, 0xed)));
    assert_eq!(c.accent, Some(Rgb(0xb3, 0x00, 0x1b)));
    assert_eq!(c.cursor, Some(Rgb(0xe5, 0x24, 0x3b)));
    assert_eq!(c.selection_background, Some(Rgb(0x7a, 0x00, 0x12)));
    assert_eq!(c.tab_inactive_foreground, Some(Rgb(0xa3, 0xa3, 0xa3)));
}

#[test]
fn classic_is_the_phase_2_look() {
    let t = find_bundled("classic").unwrap().theme().unwrap();
    let c = &t.colors;
    assert_eq!(c.foreground, Some(Rgb(0xe5, 0xe5, 0xe5)));
    assert_eq!(c.background, Some(Rgb(0, 0, 0)));
    assert_eq!(c.selection_background, Some(Rgb(0x44, 0x44, 0x66)));
    assert_eq!(c.palette, hermitty_theme::XTERM_16);
    assert_eq!(c.cursor, None);
    assert_eq!(c.accent, None);
}

fn sample() -> Theme {
    Theme {
        name: "kelp".into(),
        title: "Kelp \"Forest\" \\ 2".into(),
        variant: Variant::Light,
        author: Some("Ann Author".into()),
        license: Some("MIT OR Apache-2.0".into()),
        colors: ThemeColors {
            foreground: Some(Rgb(1, 2, 3)),
            background: Some(Rgb(250, 250, 250)),
            cursor_text: Some(Rgb(9, 9, 9)),
            palette: (0..=255).map(|i| Rgb(i, 255 - i, i / 2)).collect(),
            search_current_foreground: Some(Rgb(7, 7, 7)),
            ..ThemeColors::default()
        },
    }
}

#[test]
fn writer_round_trips() {
    let t = sample();
    assert_eq!(parse(&to_toml(&t)), Ok(t.clone()));
    let with = to_toml_with_comments(&t, &["line one\nline two".into(), "\u{7}bell".into()]);
    assert!(
        with.starts_with("# line one\n# line two\n#  bell\n"),
        "{with}"
    );
    assert_eq!(parse(&with), Ok(t));
    for b in bundled() {
        let t = b.theme().unwrap();
        assert_eq!(parse(&to_toml(&t)).as_ref(), Ok(&t), "{}", b.name);
    }
}

fn problems(text: &str) -> Vec<(ProblemSeverity, u32, u32, String)> {
    let p = match parse_checked(text) {
        Ok((_, w)) => w,
        Err(e) => e,
    };
    p.into_iter()
        .map(|p| (p.severity, p.line, p.column, p.message))
        .collect()
}

#[test]
fn diagnostics_have_line_and_column() {
    let text = "name = \"x\"\nvariant = \"dark\"\nwat = 1\n[colors]\nforeground = \"#12345\"\nbold_is_bright = true\nfoo = \"#000000\"\n";
    let p = problems(text);
    assert_eq!(p[0].0, ProblemSeverity::Error);
    assert_eq!((p[0].1, p[0].2), (5, 14), "{p:?}");
    assert!(p[0].3.contains("colors.foreground"), "{p:?}");
    let warnings: Vec<(u32, u32)> = p[1..].iter().map(|w| (w.1, w.2)).collect();
    assert_eq!(warnings, [(3, 1), (6, 1), (7, 1)], "{p:?}");
    assert!(p[1..].iter().all(|w| w.0 == ProblemSeverity::Warning));

    let p =
        problems("name = \"x\"\nvariant = \"dark\"\n[colors]\nforeground = \"#ffffff\"\nwat = 1\n");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].0, ProblemSeverity::Warning);

    let p = problems("name = \"x\"\nvariant = \"dark\"\n[colors\n");
    assert_eq!((p[0].0, p[0].1), (ProblemSeverity::Error, 3), "{p:?}");
    assert!(p[0].3.starts_with("invalid TOML"), "{p:?}");
}

#[test]
fn invalid_files() {
    let bad = [
        ("variant = \"dark\"\n", "no `name`"),
        ("name = \"x\"\n", "no `variant`"),
        ("name = \"X Y\"\nvariant = \"dark\"\n", "lower-case"),
        ("name = \"../evil\"\nvariant = \"dark\"\n", "lower-case"),
        ("name = \"x\"\nvariant = \"dim\"\n", "\"dark\" or \"light\""),
        ("name = 5\nvariant = \"dark\"\n", "must be a string"),
        (
            "name = \"x\"\nvariant = \"dark\"\ncolors = 3\n",
            "must be a table",
        ),
        (
            "name = \"x\"\nvariant = \"dark\"\n[colors]\npalette = \"#000000\"\n",
            "array",
        ),
        (
            "name = \"x\"\nvariant = \"dark\"\n[colors]\npalette = [1]\n",
            "palette[0]",
        ),
        (
            "name = \"x\"\nvariant = \"dark\"\n[colors]\ncursor = \"red\"\n",
            "#rrggbb",
        ),
        (
            "name = \"x\"\nvariant = \"dark\"\ntitle = \"a\\u0007b\"\n",
            "control",
        ),
    ];
    for (text, want) in bad {
        match parse(text) {
            Err(ThemeError::Invalid(m)) => assert!(m.contains(want), "{text:?}: {m}"),
            other => panic!("{text:?}: {other:?}"),
        }
    }
    let palette = format!(
        "name = \"x\"\nvariant = \"dark\"\n[colors]\npalette = [{}]\n",
        vec!["\"#000000\""; 257].join(",")
    );
    assert!(matches!(parse(&palette), Err(ThemeError::Invalid(m)) if m.contains("256")));
    let big = format!(
        "name = \"x\"\nvariant = \"dark\"\n#{}",
        "a".repeat(MAX_THEME_BYTES)
    );
    assert_eq!(parse(&big), Err(ThemeError::TooLarge));
}

#[test]
fn title_defaults_from_the_name_and_bom_is_accepted() {
    let t = parse("\u{feff}name = \"moon-snail-2\"\nvariant = \"light\"\n").unwrap();
    assert_eq!(t.title, "Moon Snail 2");
    assert_eq!(t.colors, ThemeColors::default());
}

#[test]
fn many_problems_are_capped() {
    let mut text = String::from("name = \"x\"\nvariant = \"dark\"\n");
    for i in 0..5000 {
        text.push_str(&format!("k{i} = 1\n"));
    }
    let (_, w) = parse_checked(&text).unwrap();
    assert!(w.len() <= 50, "{}", w.len());
}

#[test]
fn catalogue_previews_every_bundled_theme() {
    let list = catalog(Vec::new());
    assert_eq!(list.len(), bundled().len());
    for l in &list {
        let t = find_bundled(&l.name).unwrap().theme().unwrap();
        assert_eq!(l.preview.background, t.colors.background.unwrap());
        assert_eq!(l.title, t.title);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

/// Arbitrary text and mutated bundled themes: the parser never panics,
/// and what it accepts it writes back to an equal theme.
#[test]
fn arbitrary_text_never_panics() {
    let mut rng = Rng(0x0dd_ba11_c0ff_ee00);
    let alphabet = "[]=\"'#.,-_ \n\t\\{}abcdefnamevriatlgkcolrs0123456789é\u{0}";
    let chars: Vec<char> = alphabet.chars().collect();
    for round in 0..4000 {
        let text: String = if round % 2 == 0 {
            (0..rng.next() % 300)
                .map(|_| chars[(rng.next() as usize) % chars.len()])
                .collect()
        } else {
            let src = bundled()[(rng.next() as usize) % bundled().len()].source;
            let mut c: Vec<char> = src.chars().collect();
            for _ in 0..1 + rng.next() % 6 {
                let i = (rng.next() as usize) % c.len();
                c[i] = chars[(rng.next() as usize) % chars.len()];
            }
            c.into_iter().collect()
        };
        if let Ok(t) = parse(&text) {
            assert_eq!(parse(&to_toml(&t)), Ok(t));
        }
    }
}
