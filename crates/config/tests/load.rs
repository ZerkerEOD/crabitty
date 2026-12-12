//! Parsing, validation diagnostics with positions, and layering (renderer
//! spec section 11.3).

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;

use common::TempDir;
use crabitty_config::model::{CursorShape, Hinting, OnExit, WindowStyle};
use crabitty_config::{
    Action, ColorValue, Config, Diagnostic, Layer, Rejected, SETTINGS, Severity, Sources, load,
    parse_str,
};

/// The single error of a rejected parse.
fn only_error(r: Result<crabitty_config::Loaded, Rejected>) -> Diagnostic {
    let rejected = r.expect_err("expected the parse to be rejected");
    let errors: Vec<_> = rejected
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{:#?}", rejected.diagnostics);
    errors[0].clone()
}

fn at(d: &Diagnostic) -> (u32, u32) {
    (d.line, d.column)
}

// ---- one test per error class, each with its position ----

#[test]
fn syntax_error_has_position() {
    let d = only_error(parse_str(
        "font.size = 12\nwindow.rows = = 3\n",
        Layer::User,
    ));
    assert_eq!(d.line, 2, "{d}");
    assert!(d.column >= 1, "{d}");
    assert_eq!(d.layer, Layer::User);
    assert_eq!(d.file, None);
}

#[test]
fn duplicate_key_is_a_syntax_error_with_position() {
    let d = only_error(parse_str("[font]\nsize = 12\nsize = 13\n", Layer::User));
    assert_eq!(d.line, 3, "{d}");
    assert!(d.column >= 1);
}

#[test]
fn wrong_type_points_at_the_value() {
    let d = only_error(parse_str("[font]\nsize = \"big\"\n", Layer::User));
    assert_eq!(at(&d), (2, 8), "{d}");
    assert!(d.message.contains("font.size"), "{d}");
    assert!(d.message.contains("string"), "{d}");
}

#[test]
fn the_scrolling_keys_refuse_values_outside_their_ranges() {
    // Broken, this shows a wheel or touchpad setting that a file can set
    // to nothing, to a negative or unbounded speed, or to NaN, which the
    // window would then multiply every scroll by.
    for (key, bad) in [
        ("program_scroll_steps", "0"),
        ("program_scroll_steps", "21"),
        ("program_scroll_steps", "2.5"),
        ("touchpad_scroll_speed", "0.05"),
        ("touchpad_scroll_speed", "10.5"),
        ("touchpad_scroll_speed", "-1"),
        ("touchpad_scroll_speed", "nan"),
        ("touchpad_scroll_speed", "inf"),
        ("scroll_acceleration", "0.5"),
        ("scroll_acceleration", "10.01"),
        ("scroll_acceleration", "nan"),
        ("scroll_acceleration", "-inf"),
    ] {
        let r = parse_str(&format!("[mouse]\n{key} = {bad}\n"), Layer::User);
        assert!(r.is_err(), "mouse.{key} = {bad} accepted");
    }
    // Both ends of each range are accepted.
    for (key, good) in [
        ("program_scroll_steps", "1"),
        ("program_scroll_steps", "20"),
        ("touchpad_scroll_speed", "0.1"),
        ("touchpad_scroll_speed", "10"),
        ("scroll_acceleration", "1.0"),
        ("scroll_acceleration", "10.0"),
    ] {
        let l = parse_str(&format!("[mouse]\n{key} = {good}\n"), Layer::User)
            .unwrap_or_else(|r| panic!("mouse.{key} = {good}: {:#?}", r.diagnostics));
        assert!(
            crabitty_config::validate(&l.config).is_ok(),
            "{key} = {good}"
        );
    }
}

#[test]
fn out_of_range_points_at_the_value() {
    let d = only_error(parse_str("[cursor]\nblink_interval_ms = 50\n", Layer::User));
    assert_eq!(at(&d), (2, 21), "{d}");
    assert!(
        d.message.contains("100") && d.message.contains("5000"),
        "{d}"
    );

    let d = only_error(parse_str("font.size = 3.5", Layer::User));
    assert_eq!(at(&d), (1, 13), "{d}");
    for bad in ["nan", "inf", "-inf", "1e300", "-0.0", "201"] {
        let r = parse_str(&format!("font.size = {bad}"), Layer::User);
        assert!(r.is_err(), "font.size = {bad} accepted");
    }
    // An integer is accepted where a number is expected.
    let ok = parse_str("font.size = 12", Layer::User).unwrap();
    assert_eq!(ok.config.font.size, 12.0);
    // Integers outside i64 are range errors, not panics.
    let d = only_error(parse_str(
        "scrollback.lines = 99999999999999999999",
        Layer::User,
    ));
    assert_eq!(at(&d), (1, 20), "{d}");
}

#[test]
fn bad_enum_value_lists_the_choices() {
    let d = only_error(parse_str("[cursor]\nshape = \"triangle\"\n", Layer::User));
    assert_eq!(at(&d), (2, 9), "{d}");
    assert!(
        d.message.contains("block") && d.message.contains("underline"),
        "{d}"
    );
}

#[test]
fn window_style_is_solid_or_glass() {
    assert_eq!(Config::default().window.style, WindowStyle::Solid);
    let glass = parse_str("[window]\nstyle = \"glass\"\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config;
    assert_eq!(glass.window.style, WindowStyle::Glass);
    // Nothing else of `[window]` follows the style.
    assert_eq!(glass.window.opacity, 1.0);
    assert!(!glass.window.blur);
    let solid = parse_str("window.style = \"solid\"\n", Layer::User)
        .unwrap()
        .config;
    assert_eq!(solid, Config::default());
    let d = only_error(parse_str("[window]\nstyle = \"frosted\"\n", Layer::User));
    assert_eq!(at(&d), (2, 9), "{d}");
    assert!(
        d.message.contains("solid") && d.message.contains("glass"),
        "{d}"
    );
    let d = only_error(parse_str("window.style = true\n", Layer::User));
    assert_eq!(at(&d), (1, 16), "{d}");
}

#[test]
fn window_toasts_is_on_unless_turned_off() {
    assert!(Config::default().window.toasts);
    let off = parse_str("[window]\ntoasts = false\n", Layer::User)
        .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics))
        .config;
    assert!(!off.window.toasts);
    // Nothing else of `[window]` follows it.
    assert_eq!(off.window.style, WindowStyle::Solid);
    let on = parse_str("window.toasts = true\n", Layer::User)
        .unwrap()
        .config;
    assert_eq!(on, Config::default());
    let d = only_error(parse_str("[window]\ntoasts = \"no\"\n", Layer::User));
    assert_eq!(at(&d), (2, 10), "{d}");
}

#[test]
fn minimum_contrast_is_three_unless_set_from_one_to_twenty_one() {
    assert_eq!(Config::default().colors.minimum_contrast, 4.5);
    for (text, want) in [("1", 1.0), ("1.0", 1.0), ("4.5", 4.5), ("21", 21.0)] {
        let c = parse_str(
            &format!("[colors]\nminimum_contrast = {text}\n"),
            Layer::User,
        )
        .unwrap_or_else(|r| panic!("{text}: {:#?}", r.diagnostics))
        .config;
        assert_eq!(c.colors.minimum_contrast, want, "{text}");
        // No colour follows it.
        assert_eq!(c.colors.palette, Config::default().colors.palette);
    }
    for bad in ["0.9", "21.5", "-3", "\"high\"", "true", "nan", "inf"] {
        let d = only_error(parse_str(
            &format!("[colors]\nminimum_contrast = {bad}\n"),
            Layer::User,
        ));
        assert_eq!(at(&d), (2, 20), "{bad}: {d}");
        let mut c = Config::default();
        c.colors.minimum_contrast = bad.parse().unwrap_or(0.0);
        assert!(crabitty_config::validate(&c).is_err(), "{bad}");
    }
}

#[test]
fn bad_colour_points_at_the_value() {
    let d = only_error(parse_str("colors.foreground = \"red\"\n", Layer::User));
    assert_eq!(at(&d), (1, 21), "{d}");
}

#[test]
fn palette_longer_than_256_is_an_error() {
    let entries = vec!["\"#000000\""; 257].join(", ");
    let d = only_error(parse_str(
        &format!("[colors]\npalette = [{entries}]\n"),
        Layer::User,
    ));
    assert_eq!(at(&d), (2, 11), "{d}");
    let ok = vec!["\"#010203\""; 256].join(", ");
    let c = parse_str(&format!("colors.palette = [{ok}]"), Layer::User).unwrap();
    assert_eq!(c.config.colors.palette.len(), 256);
}

#[test]
fn bad_palette_entry_points_at_the_entry() {
    let d = only_error(parse_str(
        "colors.palette = [\"#000000\", \"#zzzzzz\"]",
        Layer::User,
    ));
    assert_eq!(at(&d), (1, 30), "{d}");
}

#[test]
fn newer_schema_version_is_rejected_alone() {
    let rejected = parse_str("version = 2\nfont.size = \"x\"\n", Layer::User).unwrap_err();
    assert_eq!(rejected.diagnostics.len(), 1, "{:#?}", rejected.diagnostics);
    let d = &rejected.diagnostics[0];
    assert_eq!(at(d), (1, 11), "{d}");
    assert!(d.message.contains('2') && d.message.contains('1'), "{d}");
    assert!(parse_str("version = 0", Layer::User).is_err());
    assert!(parse_str("version = 1", Layer::User).is_ok());
}

#[test]
fn section_that_is_not_a_table_is_an_error() {
    let d = only_error(parse_str("font = 3\n", Layer::User));
    assert_eq!(at(&d), (1, 8), "{d}");
    let d = only_error(parse_str("[[font]]\nsize = 12\n", Layer::User));
    assert_eq!(d.line, 1, "{d}");
}

#[test]
fn datetime_and_nul_are_rejected() {
    let d = only_error(parse_str("shell.term = 1979-05-27", Layer::User));
    assert_eq!(at(&d), (1, 14), "{d}");
    let d = only_error(parse_str(
        "shell.program = \"/bin/sh\\u0000x\"",
        Layer::User,
    ));
    assert_eq!(at(&d), (1, 17), "{d}");
    let d = only_error(parse_str("shell.env = { \"A=B\" = \"1\" }", Layer::User));
    assert_eq!(at(&d), (1, 15), "{d}");
    let d = only_error(parse_str(
        "keybinds = { \"ctrl+c\" = \"explode\" }",
        Layer::User,
    ));
    assert_eq!(at(&d), (1, 25), "{d}");
}

#[test]
fn columns_count_characters_not_bytes() {
    // `é` is two bytes in UTF-8 and one column.
    let d = only_error(parse_str(
        "font = { family = [\"é\"], size = \"x\" }",
        Layer::User,
    ));
    assert_eq!(at(&d), (1, 33), "{d}");
}

#[test]
fn crlf_line_endings_give_the_same_positions() {
    let d = only_error(parse_str(
        "# c\r\n[font]\r\nsize = \"big\"\r\n",
        Layer::User,
    ));
    assert_eq!(at(&d), (3, 8), "{d}");
}

#[test]
fn every_error_is_reported_and_errors_come_first() {
    let r = parse_str(
        "[font]\nsize = 1\nzzz = 1\n[cursor]\nshape = \"x\"\n",
        Layer::User,
    )
    .unwrap_err();
    let sev: Vec<_> = r.diagnostics.iter().map(|d| d.severity).collect();
    assert_eq!(
        sev,
        [Severity::Error, Severity::Error, Severity::Warning],
        "{:#?}",
        r.diagnostics
    );
    assert_eq!(r.diagnostics[0].line, 2);
    assert_eq!(r.diagnostics[1].line, 5);
}

// ---- unknown keys ----

#[test]
fn unknown_keys_are_warnings_with_position_and_a_suggestion() {
    let l = parse_str("[font]\nszie = 12\n\n[future]\nx = 1\n", Layer::User).unwrap();
    assert_eq!(l.config, Config::default());
    assert_eq!(l.warnings.len(), 2, "{:#?}", l.warnings);
    let w = &l.warnings[0];
    assert_eq!(w.severity, Severity::Warning);
    assert_eq!(at(w), (2, 1), "{w}");
    assert!(w.message.contains("font.szie"), "{w}");
    assert!(w.message.contains("font.size"), "{w}");
    assert_eq!(at(&l.warnings[1]), (4, 2), "{}", l.warnings[1]);
}

#[test]
fn diagnostics_per_layer_are_capped() {
    let text: String = (0..5000).map(|i| format!("k{i} = 1\n")).collect();
    let l = parse_str(&text, Layer::User).unwrap();
    assert_eq!(l.warnings.len(), 101);
    assert!(
        l.warnings[100].message.contains("4900 more"),
        "{}",
        l.warnings[100]
    );
    // An error past the cap still rejects the file.
    let text = format!("{text}font.size = \"x\"\n");
    let r = parse_str(&text, Layer::User).unwrap_err();
    assert!(r.diagnostics.iter().any(|d| d.severity == Severity::Error));
}

// ---- values ----

#[test]
fn values_are_parsed_into_the_model() {
    let text = r##"
version = 1
keybinds = { "ctrl+shift+c" = "copy", "ctrl+v" = "none" }
[font]
family = ["Iosevka", "Noto Sans Mono"]
size = 13.5
hinting = "full"
[colors]
foreground = "#FFFFFF"
cursor = "#ff0000"
palette = ["#000000", "#800000"]
[cursor]
shape = "underline"
[shell]
program = "/usr/bin/fish"
args = ["-l"]
env = { EDITOR = "vim" }
on_exit = "hold_on_error"
"##;
    let c = parse_str(text, Layer::User).unwrap();
    assert!(c.warnings.is_empty(), "{:#?}", c.warnings);
    let c = c.config;
    assert_eq!(c.font.family, ["Iosevka", "Noto Sans Mono"]);
    assert_eq!(c.font.size, 13.5);
    assert_eq!(c.font.hinting, Hinting::Full);
    assert_eq!(c.colors.foreground, ColorValue::new(255, 255, 255));
    assert_eq!(c.colors.cursor, Some(ColorValue::new(255, 0, 0)));
    assert_eq!(c.colors.palette.len(), 2);
    assert_eq!(c.cursor.shape, CursorShape::Underline);
    assert_eq!(c.shell.program.as_deref(), Some("/usr/bin/fish"));
    assert_eq!(c.shell.env.get("EDITOR").map(String::as_str), Some("vim"));
    assert_eq!(c.shell.on_exit, OnExit::HoldOnError);
    assert_eq!(
        c.keybinds
            .get("ctrl+shift+c")
            .and_then(|a| a.builtin_phase2()),
        Some(Action::Copy)
    );
    assert_eq!(
        c.keybinds.get("ctrl+v").and_then(|a| a.builtin_phase2()),
        Some(Action::None)
    );
    // Untouched keys keep their defaults.
    assert_eq!(c.window, Config::default().window);
}

#[test]
fn paths_are_kept_verbatim_never_expanded() {
    let c = parse_str(
        "shell.working_directory = \"~/$HOME/`id`\"\nshell.program = \"$(rm -rf /)\"",
        Layer::User,
    )
    .unwrap()
    .config;
    assert_eq!(c.shell.working_directory.as_deref(), Some("~/$HOME/`id`"));
    assert_eq!(c.shell.program.as_deref(), Some("$(rm -rf /)"));
}

// ---- scrollback limits ----

/// `scrollback.lines` takes any number of lines or "unlimited";
/// `scrollback.max_memory` a size or "unlimited". Both forms survive the
/// lossless editor, and a file written before `max_memory` existed still
/// loads, with the memory limit at its default.
#[test]
fn scrollback_limits_accept_unlimited_and_large_values() {
    use crabitty_config::edit::{Edit, apply_edits};
    use crabitty_config::model::{ByteSize, LineLimit, MemoryLimit};
    let old = "[scrollback]\nlines = 5000\n";
    let c = parse_str(old, Layer::User).unwrap().config;
    assert_eq!(c.scrollback.lines, LineLimit::lines(5000));
    assert_eq!(
        c.scrollback.max_memory,
        MemoryLimit::size(ByteSize::mib(128))
    );

    let c = parse_str("scrollback.lines = 2500000", Layer::User)
        .unwrap()
        .config;
    assert_eq!(c.scrollback.lines.get(), Some(2_500_000));

    let text = apply_edits(
        old,
        &[
            Edit::set("scrollback.lines", "unlimited"),
            Edit::set("scrollback.max_memory", "unlimited"),
        ],
    )
    .unwrap();
    assert_eq!(
        text,
        "[scrollback]\nlines = \"unlimited\"\nmax_memory = \"unlimited\"\n"
    );
    let c = parse_str(&text, Layer::User).unwrap().config;
    assert!(c.scrollback.lines.is_unlimited());
    assert!(c.scrollback.max_memory.is_unlimited());
    assert_eq!(crabitty_config::validate(&c), Ok(()));
    let back = apply_edits(
        &text,
        &[
            Edit::set("scrollback.lines", 20_000),
            Edit::set("scrollback.max_memory", "3GiB"),
        ],
    )
    .unwrap();
    let c = parse_str(&back, Layer::User).unwrap().config;
    assert_eq!(c.scrollback.lines.get(), Some(20_000));
    assert_eq!(c.scrollback.max_memory.get(), Some(ByteSize::gib(3)));

    // Wrong forms are refused with the position and what is expected.
    for (bad, col) in [
        ("scrollback.lines = \"lots\"", 20),
        ("scrollback.lines = -5", 20),
        ("scrollback.lines = 4294967296", 20),
        ("scrollback.max_memory = \"huge\"", 25),
        ("scrollback.max_memory = 1024", 25),
    ] {
        let d = only_error(parse_str(bad, Layer::User));
        assert_eq!(at(&d), (1, col), "{bad}: {d}");
    }
    assert!(apply_edits(old, &[Edit::set("scrollback.lines", "lots")]).is_err());
}

// ---- tab titles ----

/// `tabs.title` takes "auto", "program", an empty string and templates
/// whose fields are known.
#[test]
fn tab_title_accepts_its_modes_and_templates() {
    for ok in [
        "auto",
        "program",
        "",
        "{program} {dir}",
        "[{title}] {shell} {cwd} {host}",
        "no braces at all",
    ] {
        let c = parse_str(&format!("tabs.title = {ok:?}"), Layer::User)
            .unwrap_or_else(|r| panic!("{ok:?}: {:#?}", r.diagnostics))
            .config;
        assert_eq!(c.tabs.title, ok);
        assert_eq!(crabitty_config::validate(&c), Ok(()), "{ok:?}");
    }
    assert_eq!(Config::default().tabs.title, "auto");
}

/// A template with a field that does not exist is refused, naming the
/// field and the ones there are.
#[test]
fn tab_title_with_an_unknown_field_is_refused() {
    let d = only_error(parse_str(
        "[tabs]\ntitle = \"{program} {folder}\"\n",
        Layer::User,
    ));
    assert_eq!(at(&d), (2, 9), "{d}");
    assert_eq!(
        d.message,
        "`tabs.title`: {folder} is not a field; the fields are {title}, {program}, \
         {shell}, {dir}, {cwd}, {host}"
    );
    let d = only_error(parse_str("tabs.title = \"{}\"", Layer::User));
    assert!(d.message.contains("{} is not a field"), "{d}");
    let mut c = Config::default();
    c.tabs.title = "{folder}".into();
    assert!(crabitty_config::validate(&c).is_err());
}

/// A template whose braces do not pair up is refused.
#[test]
fn tab_title_with_unbalanced_braces_is_refused() {
    for (bad, message) in [
        ("{dir", "`tabs.title`: a \"{\" is not closed with \"}\""),
        (
            "{program {dir}",
            "`tabs.title`: a \"{\" is not closed with \"}\"",
        ),
        ("dir}", "`tabs.title`: a \"}\" has no \"{\" before it"),
        ("{dir}} x", "`tabs.title`: a \"}\" has no \"{\" before it"),
    ] {
        let d = only_error(parse_str(&format!("tabs.title = {bad:?}"), Layer::User));
        assert_eq!(at(&d), (1, 14), "{bad}: {d}");
        assert_eq!(d.message, message, "{bad}");
        let mut c = Config::default();
        c.tabs.title = bad.into();
        assert!(crabitty_config::validate(&c).is_err(), "{bad}");
    }
}

// ---- the documented example ----

const EXAMPLE: &str = include_str!("../example-config.toml");

#[test]
fn example_config_parses_with_zero_diagnostics_and_documents_the_defaults() {
    let l = parse_str(EXAMPLE, Layer::User).unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
    assert_eq!(l.config, Config::default());
}

#[test]
fn example_config_mentions_every_key() {
    // Sections appear as `[font]` headers; leaf keys as `key =` or `# key =`,
    // or as a table of their own (`[client.prefix_keys]`).
    for s in SETTINGS {
        let (section, key) = s.path.rsplit_once('.').unwrap_or(("", s.path));
        if !section.is_empty() {
            assert!(EXAMPLE.contains(&format!("[{section}]")), "[{section}]");
        }
        assert!(
            EXAMPLE.lines().any(|l| {
                let l = l.trim_start_matches('#').trim_start();
                l.starts_with(&format!("{key} ="))
                    || l.starts_with(&format!("[{key}]"))
                    || l.starts_with(&format!("[{}]", s.path))
            }),
            "{} is not documented in the example",
            s.path
        );
    }
}

/// Where the body of the example's `[client.prefix_keys]` table is: the
/// lines after its header, up to the next table.
fn example_prefix_keys_body() -> std::ops::Range<usize> {
    let head = "\n[client.prefix_keys]\n";
    let start = EXAMPLE.find(head).expect("a [client.prefix_keys] table") + head.len();
    let len = EXAMPLE[start..].find("\n[").expect("a table after it") + 1;
    start..start + len
}

/// The example lists every built-in prefix key of the terminal client, in
/// order, under a real `[client.prefix_keys]` header, and uncommented they
/// load to exactly the keys in force by default. Broken, this shows the
/// list a person edits gone stale against the built-in keys, a line that
/// fails to load when its # is removed, or one that means something else.
#[test]
fn the_example_lists_every_prefix_key() {
    use crabitty_config::remote::DEFAULT_PREFIX_KEYS;
    let body = example_prefix_keys_body();
    // Each `# "key" = "action"` line, read as TOML without its `# `.
    let mut uncommented = String::new();
    let mut listed: Vec<(String, String)> = Vec::new();
    for line in EXAMPLE[body.clone()].lines() {
        match line.strip_prefix("# ").filter(|r| r.starts_with('"')) {
            Some(rest) => {
                let t: toml::Table = toml::from_str(rest).expect(rest);
                let (k, v) = t.into_iter().next().expect("one key");
                listed.push((k, v.as_str().expect("an action").to_owned()));
                uncommented.push_str(rest);
            }
            None => uncommented.push_str(line),
        }
        uncommented.push('\n');
    }
    let want: Vec<(String, String)> = DEFAULT_PREFIX_KEYS
        .iter()
        .map(|(k, a)| ((*k).to_owned(), (*a).to_owned()))
        .collect();
    assert_eq!(listed, want);
    let text = format!(
        "{}{uncommented}{}",
        &EXAMPLE[..body.start],
        &EXAMPLE[body.end..]
    );
    let l = parse_str(&text, Layer::User).unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
    assert_eq!(l.config.client.prefix_keys.len(), want.len());
    assert_eq!(
        l.config.client.effective_prefix_keys(),
        Config::default().client.effective_prefix_keys()
    );
}

/// The run of comment lines that starts at each line equal to one of
/// `headers` (a commented table header such as `# [[status_bar.command]]`),
/// uncommented while its lines are TOML (a header, or a key and a value).
fn uncomment_runs(text: &str, headers: &[&str]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for line in text.lines() {
        if headers.contains(&line) {
            in_run = true;
        }
        let toml = line
            .strip_prefix("# ")
            .filter(|rest| rest.starts_with('[') || rest.contains(" = "));
        match toml {
            Some(rest) if in_run => out.push_str(rest),
            _ => {
                in_run = false;
                out.push_str(line);
            }
        }
        out.push('\n');
    }
    out
}

/// The commented examples of the status bar's commands and the daemon's
/// command table are real: uncommented, they load without a word and pass
/// the checks. Broken, this shows an example that a person who copies it
/// gets an error for.
#[test]
fn the_commented_command_examples_load_when_uncommented() {
    let text = uncomment_runs(
        EXAMPLE,
        &[
            "# [[status_bar.command]]",
            "# [sessiond.status_command.builds]",
        ],
    );
    assert_ne!(text, EXAMPLE, "nothing was uncommented");
    let l = parse_str(&text, Layer::User).unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
    let c = l.config;
    let names: Vec<&str> = c
        .status_bar
        .command
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, ["branch", "users", "builds"]);
    assert!(c.sessiond.status_command.contains_key("builds"));
    assert_eq!(crabitty_config::validate(&c), Ok(()));
    // The rest is still the default.
    let mut want = Config::default();
    want.status_bar.command = c.status_bar.command.clone();
    want.sessiond.status_command = c.sessiond.status_command.clone();
    assert_eq!(c, want);
}

/// Every commented key line of the new tables, uncommented on its own,
/// loads to the default. Broken, this shows a commented line whose value
/// is not the default it claims to be.
#[test]
fn the_commented_empty_tables_are_the_defaults() {
    for (line, header) in [
        ("# command = []", "[status_bar]"),
        ("# status_command = {}", "[sessiond]"),
    ] {
        assert!(EXAMPLE.contains(line), "{line}");
        let text = EXAMPLE.replacen(line, &line[2..], 1);
        let l = parse_str(&text, Layer::User)
            .unwrap_or_else(|r| panic!("{line} in {header}: {:#?}", r.diagnostics));
        assert_eq!(l.config, Config::default(), "{line}");
    }
}

/// The text the program writes when a person opens a configuration file
/// that does not exist yet is this example. Broken, this shows the two
/// drifting apart.
#[test]
fn the_shipped_example_is_this_file() {
    assert_eq!(crabitty_config::EXAMPLE_CONFIG, EXAMPLE);
    assert!(crabitty_config::EXAMPLE_CONFIG.contains("\n[keybinds]\n"));
}

// ---- files and layers ----

fn sources(system: Option<PathBuf>, user: Option<PathBuf>, overrides: &[&str]) -> Sources {
    Sources {
        system,
        user,
        overrides: overrides.iter().map(|s| (*s).to_owned()).collect(),
        prefers_dark: None,
    }
}

#[test]
fn layers_apply_in_order_tables_merge_arrays_replace() {
    let dir = TempDir::new("layers");
    let system = dir.join("system.toml");
    let user = dir.join("user.toml");
    std::fs::write(
        &system,
        r##"
[font]
size = 12
family = ["A", "B"]
[colors]
background = "#101010"
[window]
columns = 100
[shell]
env = { A = "1", B = "2" }
[keybinds]
"ctrl+a" = "copy"
"ctrl+b" = "paste"
"##,
    )
    .unwrap();
    std::fs::write(
        &user,
        r##"
[font]
size = 13
family = ["C"]
[shell.env]
B = "3"
[keybinds]
"ctrl+b" = "none"
"##,
    )
    .unwrap();
    let l = load(&sources(
        Some(system),
        Some(user),
        &["font.size=14", "window.rows = 30"],
    ))
    .unwrap_or_else(|r| panic!("{:#?}", r.diagnostics));
    assert!(l.warnings.is_empty(), "{:#?}", l.warnings);
    let c = l.config;
    assert_eq!(c.font.size, 14.0, "command line beats user beats system");
    assert_eq!(c.font.family, ["C"], "arrays replace");
    assert_eq!(c.colors.background, ColorValue::new(0x10, 0x10, 0x10));
    assert_eq!(c.window.columns, 100);
    assert_eq!(c.window.rows, 30);
    let env: BTreeMap<_, _> = c
        .shell
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        env,
        BTreeMap::from([("A", "1"), ("B", "3")]),
        "tables merge"
    );
    assert_eq!(
        c.keybinds.get("ctrl+a").and_then(|a| a.builtin_phase2()),
        Some(Action::Copy)
    );
    assert_eq!(
        c.keybinds.get("ctrl+b").and_then(|a| a.builtin_phase2()),
        Some(Action::None)
    );
    assert_eq!(c.version, crabitty_config::SCHEMA_VERSION);
}

#[test]
fn missing_files_are_not_errors() {
    let dir = TempDir::new("missing");
    let l = load(&sources(
        Some(dir.join("nope/system.toml")),
        Some(dir.join("user.toml")),
        &[],
    ))
    .unwrap();
    assert_eq!(l.config, Config::default());
    assert!(l.warnings.is_empty());
    assert_eq!(load(&Sources::default()).unwrap().config, Config::default());
}

#[test]
fn file_errors_carry_layer_and_file() {
    let dir = TempDir::new("fileerr");
    let system = dir.join("system.toml");
    let user = dir.join("user.toml");
    std::fs::write(&system, "font.size = 12\n").unwrap();
    std::fs::write(&user, "\n[window]\nrows = 0\n").unwrap();
    let r = load(&sources(Some(system), Some(user.clone()), &[])).unwrap_err();
    let d = &r.diagnostics[0];
    assert_eq!(d.layer, Layer::User);
    assert_eq!(d.file.as_deref(), Some(user.as_path()));
    assert_eq!(at(d), (3, 8));
    let shown = d.to_string();
    assert!(shown.starts_with(&user.display().to_string()), "{shown}");
    assert!(shown.contains(":3:8:"), "{shown}");
}

#[test]
fn an_error_in_any_layer_rejects_the_whole_load() {
    let dir = TempDir::new("reject");
    let system = dir.join("system.toml");
    let user = dir.join("user.toml");
    std::fs::write(&system, "font.size = \"x\"\n").unwrap();
    std::fs::write(&user, "font.size = 12\n").unwrap();
    let r = load(&sources(Some(system.clone()), Some(user), &[])).unwrap_err();
    assert_eq!(r.diagnostics[0].layer, Layer::System);
    assert_eq!(r.diagnostics[0].file.as_deref(), Some(system.as_path()));
}

#[test]
fn invalid_utf8_is_an_error_at_the_first_bad_byte() {
    let dir = TempDir::new("utf8");
    let user = dir.join("config.toml");
    std::fs::write(&user, b"# ok\nfont.size = \xff\n").unwrap();
    let r = load(&sources(None, Some(user), &[])).unwrap_err();
    assert_eq!(at(&r.diagnostics[0]), (2, 13), "{}", r.diagnostics[0]);
}

#[test]
fn a_leading_bom_is_accepted() {
    let dir = TempDir::new("bom");
    let user = dir.join("config.toml");
    std::fs::write(&user, b"\xef\xbb\xbffont.size = 15\r\n").unwrap();
    let l = load(&sources(None, Some(user), &[])).unwrap();
    assert_eq!(l.config.font.size, 15.0);
}

#[test]
fn files_over_one_mebibyte_are_rejected() {
    let dir = TempDir::new("big");
    let user = dir.join("config.toml");
    let mut text = String::from("font.size = 12\n");
    while text.len() <= 1 << 20 {
        text.push_str("# padding padding padding padding padding padding padding\n");
    }
    std::fs::write(&user, &text).unwrap();
    let r = load(&sources(None, Some(user.clone()), &[])).unwrap_err();
    assert!(
        r.diagnostics[0].message.contains("MiB"),
        "{}",
        r.diagnostics[0]
    );
    assert_eq!(r.diagnostics[0].file.as_deref(), Some(user.as_path()));
}

#[test]
fn an_unreadable_file_is_an_error() {
    let dir = TempDir::new("unreadable");
    // A directory where the file should be.
    let user = dir.join("config.toml");
    std::fs::create_dir(&user).unwrap();
    let r = load(&sources(None, Some(user.clone()), &[])).unwrap_err();
    assert_eq!(r.diagnostics[0].layer, Layer::User);
    assert_eq!(r.diagnostics[0].file.as_deref(), Some(user.as_path()));
}

// ---- command-line overrides ----

#[test]
fn override_errors_point_into_the_override() {
    let r = load(&sources(None, None, &["window.rows=30", "font.size=abc"])).unwrap_err();
    let d = &r.diagnostics[0];
    assert_eq!(d.layer, Layer::CommandLine);
    assert_eq!(d.file, None);
    assert_eq!(d.line, 1);
    assert!(d.column >= 11, "{d}");
    assert!(d.message.contains("font.size=abc"), "{d}");

    let d = &load(&sources(None, None, &["font.size=\"x\""]))
        .unwrap_err()
        .diagnostics[0];
    assert_eq!(at(d), (1, 11), "{d}");
}

#[test]
fn overrides_are_single_key_values() {
    for bad in [
        "",
        "font.size",
        "font.size=12\nwindow.rows=3",
        "[font]",
        "# c",
    ] {
        let r = load(&sources(None, None, &[bad]));
        assert!(r.is_err(), "{bad:?} accepted");
    }
    let l = load(&sources(
        None,
        None,
        &["font.family=[\"X\"]", "font={size=20}", "font.size=21"],
    ))
    .unwrap();
    assert_eq!(l.config.font.family, ["X"]);
    assert_eq!(l.config.font.size, 21.0, "later overrides win");
    let l = load(&sources(None, None, &["fnot.size=1"])).unwrap();
    assert_eq!(l.warnings.len(), 1);
    assert_eq!(l.warnings[0].layer, Layer::CommandLine);
}
