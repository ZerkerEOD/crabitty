//! `[profile.NAME]` tables (daily-driver spec sections 8.1 and 8.2): each
//! key is checked like the key it overrides; names are 1 to 64 bytes
//! without control characters and not starting with `auto:`.

use hermitty_config::model::{CursorShape, Profile, ThemeSetting};
use hermitty_config::{Config, Diagnostic, Layer, Rejected, Severity, parse_str, validate};

fn errors(r: Result<hermitty_config::Loaded, Rejected>) -> Vec<Diagnostic> {
    let rejected = r.expect_err("expected the parse to be rejected");
    rejected
        .diagnostics
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

fn only_error(text: &str) -> Diagnostic {
    let e = errors(parse_str(text, Layer::User));
    assert_eq!(e.len(), 1, "{text}: {e:#?}");
    e[0].clone()
}

#[test]
fn a_full_profile_loads() {
    let text = r##"
default_profile = "work"

[profile.work]
title = "Work"
hidden = true
program = "/usr/bin/zsh"
args = ["-l"]
login = true
working_directory = "~/src"
env = { EDITOR = "vim" }
term = "xterm-256color"
theme = { dark = "a", light = "b" }
font_family = ["Iosevka", "Noto Sans Mono"]
font_size = 13
opacity = 0.9
cursor_shape = "bar"
scrollback_lines = 50000
shell_integration = false
persistent = true
monitor = { activity = true, silence = 300 }

[profile."WSL: Ubuntu"]
theme = "hermit-crimson"
"##;
    let loaded = parse_str(text, Layer::User).unwrap();
    assert!(loaded.warnings.is_empty(), "{:#?}", loaded.warnings);
    let c = loaded.config;
    assert_eq!(c.default_profile.as_deref(), Some("work"));
    let p = &c.profile["work"];
    let want = Profile {
        title: Some("Work".into()),
        hidden: true,
        program: Some("/usr/bin/zsh".into()),
        args: Some(vec!["-l".into()]),
        login: Some(true),
        working_directory: Some("~/src".into()),
        env: Some([("EDITOR".to_owned(), "vim".to_owned())].into()),
        term: Some("xterm-256color".into()),
        theme: Some(ThemeSetting::FollowSystem {
            dark: "a".into(),
            light: "b".into(),
        }),
        font_family: Some(vec!["Iosevka".into(), "Noto Sans Mono".into()]),
        font_size: Some(13.0),
        opacity: Some(0.9),
        cursor_shape: Some(CursorShape::Bar),
        scrollback_lines: Some(50_000.into()),
        shell_integration: Some(false),
        persistent: true,
        monitor: hermitty_config::remote::ProfileMonitor {
            activity: true,
            silence: 300,
        },
    };
    assert_eq!(*p, want);
    assert_eq!(
        c.profile["WSL: Ubuntu"].theme,
        Some(ThemeSetting::Name("hermit-crimson".into()))
    );
    assert_eq!(validate(&c), Ok(()));
    // Resolution through the config crate's `resolve`.
    let r = hermitty_config::profile::resolve(&c, "work").unwrap();
    assert_eq!(r.font.size, 13.0);
    assert!(!r.shell_integration.enabled);
    assert_eq!(r.scrollback.lines.get(), Some(50_000));
}

/// A profile's `scrollback_lines` takes any number of lines, or
/// "unlimited", like `scrollback.lines`.
#[test]
fn a_profile_may_keep_unlimited_or_many_lines() {
    let c = parse_str(
        "[profile.big]\nscrollback_lines = \"unlimited\"\n[profile.huge]\nscrollback_lines = 3000000\n",
        Layer::User,
    )
    .unwrap()
    .config;
    assert_eq!(validate(&c), Ok(()));
    let big = hermitty_config::profile::resolve(&c, "big").unwrap();
    assert!(big.scrollback.lines.is_unlimited());
    let huge = hermitty_config::profile::resolve(&c, "huge").unwrap();
    assert_eq!(huge.scrollback.lines.get(), Some(3_000_000));
    let d = only_error("[profile.w]\nscrollback_lines = \"lots\"\n");
    assert!(d.message.contains("unlimited"), "{d}");
}

#[test]
fn values_are_checked_like_the_keys_they_override() {
    let cases: &[(&str, &str, (u32, u32))] = &[
        (
            "[profile.w]\nfont_size = \"big\"\n",
            "profile.w.font_size",
            (2, 13),
        ),
        ("[profile.w]\nfont_size = 3\n", "between 4 and 200", (2, 13)),
        ("[profile.w]\nopacity = 2.0\n", "profile.w.opacity", (2, 11)),
        (
            "[profile.w]\ncursor_shape = \"box\"\n",
            "\"block\"",
            (2, 16),
        ),
        (
            "[profile.w]\nscrollback_lines = -1\n",
            "profile.w.scrollback_lines",
            (2, 20),
        ),
        ("[profile.w]\nargs = \"-l\"\n", "array of strings", (2, 8)),
        ("[profile.w]\nlogin = 1\n", "true or false", (2, 9)),
        (
            "[profile.w]\nhidden = \"yes\"\n",
            "profile.w.hidden",
            (2, 10),
        ),
        ("[profile.w]\ntitle = 1\n", "profile.w.title", (2, 9)),
        ("[profile.w]\nprogram = \"a\\u0000b\"\n", "NUL", (2, 11)),
        (
            "[profile.w]\nenv = { \"A=B\" = \"x\" }\n",
            "variable name",
            (2, 9),
        ),
        ("[profile.w]\ntheme = { dark = \"a\" }\n", "both", (2, 9)),
        (
            "[profile.w]\nshell_integration = \"no\"\n",
            "true or false",
            (2, 21),
        ),
        ("profile.w = 3\n", "must be a table", (1, 13)),
        ("profile = 3\n", "table of profile tables", (1, 11)),
    ];
    for (text, needle, pos) in cases {
        let d = only_error(text);
        assert!(d.message.contains(needle), "{text}: {d}");
        assert_eq!((d.line, d.column), *pos, "{text}: {d}");
    }
}

#[test]
fn names_follow_the_rules() {
    let long = "n".repeat(65);
    let ok64 = "n".repeat(64);
    for bad in [
        "[profile.\"auto:pwsh\"]\ntitle = \"x\"\n".to_owned(),
        "[profile.\"\"]\ntitle = \"x\"\n".to_owned(),
        format!("[profile.{long}]\ntitle = \"x\"\n"),
        "[profile.\"a\\u0007b\"]\ntitle = \"x\"\n".to_owned(),
        "[profile.\"a\\nb\"]\ntitle = \"x\"\n".to_owned(),
    ] {
        let d = only_error(&bad);
        assert!(d.message.contains("profile name"), "{bad}: {d}");
        assert_eq!(d.line, 1, "{bad}: {d}");
    }
    let loaded = parse_str(&format!("[profile.{ok64}]\n"), Layer::User).unwrap();
    assert!(loaded.config.profile.contains_key(&ok64));
    // `auto` alone, and `auto:` later in a name, are fine.
    assert!(parse_str("[profile.auto]\n[profile.\"my auto:x\"]\n", Layer::User).is_ok());
}

#[test]
fn unknown_profile_keys_warn_with_a_suggestion() {
    let loaded = parse_str(
        "[profile.w]\nfont_szie = 12\nprogram = \"x\"\n",
        Layer::User,
    )
    .unwrap();
    assert_eq!(loaded.warnings.len(), 1, "{:#?}", loaded.warnings);
    let w = &loaded.warnings[0];
    assert!(w.message.contains("profile.w.font_szie"), "{w}");
    assert!(w.message.contains("font_size"), "{w}");
    assert_eq!(loaded.config.profile["w"].program.as_deref(), Some("x"));
    assert_eq!(loaded.config.profile["w"].font_size, None);
}

#[test]
fn profiles_merge_across_layers_key_by_key() {
    let dir = std::env::temp_dir().join(format!("config-profile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let system = dir.join("system.toml");
    let user = dir.join("user.toml");
    std::fs::write(
        &system,
        "[profile.w]\nprogram = \"/bin/bash\"\nfont_size = 10\n",
    )
    .unwrap();
    std::fs::write(&user, "[profile.w]\nfont_size = 14\n").unwrap();
    let loaded = hermitty_config::load(&hermitty_config::Sources {
        system: Some(system),
        user: Some(user),
        overrides: vec!["profile.w.title=\"T\"".into()],
        prefers_dark: None,
    })
    .unwrap();
    let p = &loaded.config.profile["w"];
    assert_eq!(p.program.as_deref(), Some("/bin/bash"));
    assert_eq!(p.font_size, Some(14.0));
    assert_eq!(p.title.as_deref(), Some("T"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn validate_checks_profiles_of_a_decoded_snapshot() {
    let good = || {
        let mut c = Config::default();
        c.profile.insert("w".into(), Profile::default());
        c
    };
    assert_eq!(validate(&good()), Ok(()));
    type Mutation = Box<dyn Fn(&mut Config)>;
    let cases: Vec<Mutation> = vec![
        Box::new(|c| {
            c.profile.insert("auto:x".into(), Profile::default());
        }),
        Box::new(|c| {
            c.profile.insert(String::new(), Profile::default());
        }),
        Box::new(|c| {
            c.profile.insert("n".repeat(65), Profile::default());
        }),
        Box::new(|c| {
            c.profile.insert("a\u{1b}".into(), Profile::default());
        }),
        Box::new(|c| c.profile.get_mut("w").unwrap().font_size = Some(3.0)),
        Box::new(|c| c.profile.get_mut("w").unwrap().font_size = Some(f32::NAN)),
        Box::new(|c| c.profile.get_mut("w").unwrap().opacity = Some(0.0)),
        Box::new(|c| c.profile.get_mut("w").unwrap().program = Some("a\0".into())),
        Box::new(|c| c.profile.get_mut("w").unwrap().title = Some("a\0".into())),
        Box::new(|c| c.profile.get_mut("w").unwrap().args = Some(vec!["a\0".into()])),
        Box::new(|c| {
            c.profile.get_mut("w").unwrap().env = Some([("A=B".to_owned(), "x".to_owned())].into())
        }),
        Box::new(|c| {
            c.profile.get_mut("w").unwrap().env = Some([("A".to_owned(), "x\0".to_owned())].into())
        }),
        Box::new(|c| {
            c.profile.get_mut("w").unwrap().theme = Some(ThemeSetting::Name("a\0".into()))
        }),
        Box::new(|c| c.profile.get_mut("w").unwrap().font_family = Some(vec!["a\0".into()])),
    ];
    for (i, f) in cases.iter().enumerate() {
        let mut c = good();
        f(&mut c);
        assert!(validate(&c).is_err(), "case {i}");
    }
}
