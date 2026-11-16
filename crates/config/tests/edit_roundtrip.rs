//! The lossless editor (daily-driver spec section 12.4): every corpus file
//! is unchanged by an empty edit list, and each edit changes exactly the
//! bytes it should (asserted on the whole output).

use hermitty_config::edit::{self, Edit, EditError, Table, Value};
use hermitty_config::{Layer, parse_str};

const CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/edit-corpus");

/// A corpus file with LF line endings (Windows checkouts may convert them).
fn corpus(name: &str) -> String {
    let path = format!("{CORPUS}/{name}");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .replace("\r\n", "\n")
}

const NO_FINAL_NEWLINE: &str = "[mouse]\nscroll_lines=5\n[clipboard]\ncopy_on_select = true";

fn all_corpus() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(CORPUS)
        .expect("corpus dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".toml"))
        .map(|n| {
            let text = corpus(&n);
            (n, text)
        })
        .collect();
    out.sort();
    out.push(("no-final-newline".into(), NO_FINAL_NEWLINE.into()));
    out.push(("empty".into(), String::new()));
    out
}

/// `original` with the single occurrence of `from` replaced by `to`.
fn replaced(original: &str, from: &str, to: &str) -> String {
    assert_eq!(
        original.matches(from).count(),
        1,
        "test bug: {from:?} must occur exactly once"
    );
    original.replacen(from, to, 1)
}

fn apply(original: &str, edits: &[Edit]) -> String {
    match edit::apply_edits(original, edits) {
        Ok(s) => s,
        Err(e) => panic!("{edits:?} on\n{original}\nfailed: {e}"),
    }
}

fn set(path: &str, v: impl Into<Value>) -> Edit {
    Edit::set(path, v)
}

fn unset(path: &str) -> Edit {
    Edit::unset(path)
}

fn loads(text: &str) -> hermitty_config::Config {
    match parse_str(text, Layer::User) {
        Ok(l) => l.config,
        Err(r) => panic!("{text}\nrejected: {:?}", r.diagnostics),
    }
}

fn crlf(s: &str) -> String {
    s.replace('\n', "\r\n")
}

const BOM: &str = "\u{feff}";

// ------------------------------------------------------------ round trips

#[test]
fn every_corpus_file_is_valid_and_unchanged_by_no_edits() {
    for (name, text) in all_corpus() {
        for variant in [text.clone(), crlf(&text), format!("{BOM}{text}")] {
            loads(&variant);
            assert_eq!(apply(&variant, &[]), variant, "{name}");
        }
    }
}

#[test]
fn setting_a_key_to_its_current_text_changes_nothing() {
    let c = corpus("comments.toml");
    assert_eq!(apply(&c, &[set("font.size", 12.5)]), c);
    assert_eq!(apply(&c, &[set("cursor.shape", "bar")]), c);
}

// ------------------------------------------------------------ set

#[test]
fn set_existing_value_keeps_its_line_comment() {
    let c = corpus("comments.toml");
    assert_eq!(
        apply(&c, &[set("font.size", 13.5)]),
        replaced(&c, "size = 12.5 # points", "size = 13.5 # points")
    );
    assert_eq!(
        apply(&c, &[set("theme", "sand-dollar")]),
        replaced(
            &c,
            "theme = \"hermit-crimson\" # the default",
            "theme = \"sand-dollar\" # the default"
        )
    );
}

#[test]
fn set_keeps_literal_quoting_and_unusual_spacing() {
    let u = corpus("unusual.toml");
    assert_eq!(
        apply(&u, &[set("cursor.shape", "bar")]),
        replaced(&u, "'shape' = 'block'", "'shape' = 'bar'")
    );
    assert_eq!(
        apply(&u, &[set("font.size", 16.0)]),
        replaced(&u, "size   =   15.0\t# tabs", "size   =   16.0\t# tabs")
    );
    assert_eq!(
        apply(&u, &[set("cursor.blink_interval_ms", 2000)]),
        replaced(&u, "blink_interval_ms = 1_000", "blink_interval_ms = 2000")
    );
    // Literal strings stay literal.
    assert_eq!(
        apply(
            &u,
            &[Edit::set_in(
                &["keybinds", "ctrl+shift+v"],
                "paste_selection"
            )]
        ),
        replaced(
            &u,
            "'ctrl+shift+v' = 'paste'",
            "'ctrl+shift+v' = 'paste_selection'"
        )
    );
}

#[test]
fn integer_style_is_kept_for_whole_floats() {
    let text = "[font]\nsize = 12\n";
    assert_eq!(
        apply(text, &[set("font.size", 14.0)]),
        "[font]\nsize = 14\n"
    );
    assert_eq!(
        apply(text, &[set("font.size", 14.5)]),
        "[font]\nsize = 14.5\n"
    );
    assert_eq!(
        apply("", &[set("font.size", 14.0)]),
        "[font]\nsize = 14.0\n"
    );
}

#[test]
fn strings_are_escaped() {
    let out = apply("", &[set("selection.word_separators", "\"'\\\t|")]);
    assert_eq!(out, "[selection]\nword_separators = \"\\\"'\\\\\\t|\"\n");
    assert_eq!(
        loads(&out).selection.word_separators,
        "\"'\\\t|",
        "round trip"
    );
}

#[test]
fn new_key_goes_after_the_last_key_of_its_table() {
    let c = corpus("comments.toml");
    assert_eq!(
        apply(&c, &[set("cursor.blink", false)]),
        replaced(&c, "shape = \"bar\"\n", "shape = \"bar\"\nblink = false\n")
    );
    assert_eq!(
        apply(&c, &[set("font.hinting", "full")]),
        replaced(
            &c,
            "ligatures = false\n",
            "ligatures = false\nhinting = \"full\"\n"
        )
    );
    // Indentation of the table's last key is reused.
    let u = corpus("unusual.toml");
    assert_eq!(
        apply(&u, &[set("font.hinting", "full")]),
        replaced(
            &u,
            "\t\"ligatures\" = false\n",
            "\t\"ligatures\" = false\n\thinting = \"full\"\n"
        )
    );
}

#[test]
fn new_key_in_a_table_without_keys_follows_the_header() {
    let text = "# x\n[font] # empty for now\n\n[cursor]\nblink = true\n";
    assert_eq!(
        apply(text, &[set("font.size", 9.0)]),
        "# x\n[font] # empty for now\nsize = 9.0\n\n[cursor]\nblink = true\n"
    );
}

#[test]
fn missing_table_is_created_at_the_end() {
    let c = corpus("comments.toml");
    assert_eq!(
        apply(&c, &[set("mouse.scroll_lines", 5)]),
        format!("{c}\n[mouse]\nscroll_lines = 5\n")
    );
    assert_eq!(
        apply(NO_FINAL_NEWLINE, &[set("cursor.blink", false)]),
        format!("{NO_FINAL_NEWLINE}\n\n[cursor]\nblink = false\n")
    );
    let co = corpus("comments-only.toml");
    assert_eq!(
        apply(&co, &[set("font.size", 12.0)]),
        format!("{co}\n[font]\nsize = 12.0\n")
    );
    // Two keys of the same new table share it.
    assert_eq!(
        apply("", &[set("font.size", 12.0), set("font.ligatures", false)]),
        "[font]\nsize = 12.0\nligatures = false\n"
    );
}

#[test]
fn root_keys_go_before_the_first_table() {
    let c = corpus("comments.toml");
    assert_eq!(
        apply(&c, &[set("version", 1)]),
        replaced(
            &c,
            "# the default, for now\n",
            "# the default, for now\nversion = 1\n"
        )
    );
    let a = corpus("arrays.toml");
    assert_eq!(
        apply(&a, &[set("theme", "x")]),
        format!("theme = \"x\"\n\n{a}")
    );
    let text = "# head\n\n# about fonts\n[font]\nsize = 12.0\n";
    assert_eq!(
        apply(text, &[set("default_profile", "work")]),
        "# head\n\ndefault_profile = \"work\"\n\n# about fonts\n[font]\nsize = 12.0\n"
    );
    let co = corpus("comments-only.toml");
    assert_eq!(
        apply(&co, &[set("theme", "x")]),
        format!("{co}\ntheme = \"x\"\n")
    );
    assert_eq!(apply("", &[set("theme", "x")]), "theme = \"x\"\n");
}

#[test]
fn dotted_keys_are_edited_in_place_and_extended_dotted() {
    let d = corpus("dotted.toml");
    assert_eq!(
        apply(&d, &[set("font.size", 16.0)]),
        replaced(&d, "font.size = 14.0 #", "font.size = 16.0 #")
    );
    assert_eq!(
        apply(&d, &[set("font.hinting", "none")]),
        replaced(
            &d,
            "font.ligatures = true\n",
            "font.ligatures = true\nfont.hinting = \"none\"\n"
        )
    );
    assert_eq!(
        apply(&d, &[set("colors.background", "#101010")]),
        replaced(
            &d,
            "colors.foreground = \"#d0d0d0\"\n",
            "colors.foreground = \"#d0d0d0\"\ncolors.background = \"#101010\"\n"
        )
    );
    assert_eq!(
        apply(&d, &[set("shell.env.PAGER", "less")]),
        replaced(
            &d,
            "env.\"MY VAR\" = \"1\"\n",
            "env.\"MY VAR\" = \"1\"\nenv.PAGER = \"less\"\n"
        )
    );
    assert_eq!(
        apply(&d, &[Edit::unset_in(&["shell", "env", "MY VAR"])]),
        replaced(&d, "env.\"MY VAR\" = \"1\"\n", "")
    );
    assert_eq!(
        apply(&d, &[unset("font.ligatures")]),
        replaced(&d, "font.ligatures = true\n", "")
    );
}

#[test]
fn inline_tables_are_edited_in_place() {
    let i = corpus("inline.toml");
    assert_eq!(
        apply(&i, &[set("font.size", 14.5)]),
        replaced(&i, "size = 13.0,", "size = 14.5,")
    );
    assert_eq!(
        apply(&i, &[set("font.ligatures", false)]),
        replaced(
            &i,
            "family = [\"Iosevka\"] }",
            "family = [\"Iosevka\"], ligatures = false }"
        )
    );
    assert_eq!(
        apply(&i, &[set("cursor.blink", false)]),
        replaced(
            &i,
            "{shape=\"underline\"}",
            "{shape=\"underline\", blink = false}"
        )
    );
    assert_eq!(
        apply(&i, &[set("shell.env.EDITOR", "vi")]),
        replaced(&i, "EDITOR = \"nvim\"", "EDITOR = \"vi\"")
    );
    assert_eq!(
        apply(&i, &[unset("font.family")]),
        replaced(&i, "size = 13.0, family = [\"Iosevka\"] }", "size = 13.0 }")
    );
    assert_eq!(
        apply(&i, &[unset("font.size")]),
        replaced(&i, "{ size = 13.0, family", "{ family")
    );
    // Emptied inline tables go, with their key.
    assert_eq!(
        apply(&i, &[unset("cursor.shape")]),
        replaced(&i, "cursor = {shape=\"underline\"}\n", "")
    );
    assert_eq!(
        apply(&i, &[unset("shell.env.EDITOR")]),
        replaced(&i, "env = { EDITOR = \"nvim\" }, login", "login")
    );
}

#[test]
fn theme_switches_between_name_and_pair() {
    let c = corpus("comments.toml");
    let mut pair = Table::new();
    pair.insert("dark".into(), "a".into());
    pair.insert("light".into(), "b".into());
    let out = apply(&c, &[set("theme", Value::Table(pair))]);
    assert_eq!(
        out,
        replaced(
            &c,
            "theme = \"hermit-crimson\" #",
            "theme = { dark = \"a\", light = \"b\" } #"
        )
    );
    let i = corpus("inline.toml");
    assert_eq!(
        apply(&i, &[set("theme", "x")]),
        replaced(
            &i,
            "{ dark = \"hermit-crimson\", light = \"sand-dollar\" }",
            "\"x\""
        )
    );
    assert_eq!(
        apply(&i, &[set("theme.light", "y")]),
        replaced(&i, "light = \"sand-dollar\"", "light = \"y\"")
    );
}

// ------------------------------------------------------------ unset

#[test]
fn unset_removes_the_line_and_keeps_comments_above() {
    let c = corpus("comments.toml");
    assert_eq!(
        apply(&c, &[unset("font.ligatures")]),
        replaced(&c, "ligatures = false\n", "")
    );
    assert_eq!(
        apply(&c, &[unset("font.family")]),
        replaced(
            &c,
            "family = [\"JetBrains Mono\", \"Noto Color Emoji\"]   # two families\n",
            ""
        )
    );
    assert_eq!(
        apply(&c, &[unset("theme")]),
        replaced(
            &c,
            "theme = \"hermit-crimson\" # the default, for now\n",
            ""
        )
    );
}

#[test]
fn unset_of_a_missing_key_changes_nothing() {
    for (name, text) in all_corpus() {
        assert_eq!(apply(&text, &[unset("search.max_matches")]), text, "{name}");
    }
}

#[test]
fn emptied_table_goes_unless_it_has_a_comment() {
    let c = corpus("comments.toml");
    // `[window]` holds a comment: the header stays.
    assert_eq!(
        apply(&c, &[unset("window.padding")]),
        replaced(&c, "padding = 4\n", "")
    );
    // `[cursor]` has a comment line in its body: stays.
    assert_eq!(
        apply(&c, &[unset("cursor.shape")]),
        replaced(&c, "shape = \"bar\"\n", "")
    );
    // No comments: the header goes, with the blank lines before it.
    let text = "[font]\nsize = 12.0\n\n[cursor]\nblink = false\n\n[window]\npadding = 3\n";
    assert_eq!(
        apply(text, &[unset("cursor.blink")]),
        "[font]\nsize = 12.0\n\n[window]\npadding = 3\n"
    );
    assert_eq!(
        apply(text, &[unset("window.padding")]),
        "[font]\nsize = 12.0\n\n[cursor]\nblink = false\n"
    );
    assert_eq!(
        apply(text, &[unset("font.size")]),
        "[cursor]\nblink = false\n\n[window]\npadding = 3\n"
    );
    assert_eq!(
        apply(NO_FINAL_NEWLINE, &[unset("mouse.scroll_lines")]),
        "[clipboard]\ncopy_on_select = true"
    );
    assert_eq!(
        apply(NO_FINAL_NEWLINE, &[unset("clipboard.copy_on_select")]),
        "[mouse]\nscroll_lines=5\n"
    );
    // A comment above the header counts.
    let text = "# my fonts\n[font]\nsize = 12.0\n";
    assert_eq!(apply(text, &[unset("font.size")]), "# my fonts\n[font]\n");
}

#[test]
fn unset_whole_table() {
    let u = corpus("unusual.toml");
    let out = apply(&u, &[unset("keybinds")]);
    assert_eq!(
        out,
        replaced(
            &u,
            "\n\n\n\n[keybinds]\n\"ctrl+shift+c\" = \"copy\"\n'ctrl+shift+v' = 'paste'\n\"ctrl+.\" = \"none\"\n",
            "\n"
        )
    );
    let d = corpus("dotted.toml");
    assert_eq!(
        apply(&d, &[unset("font")]),
        replaced(
            &d,
            "font.size = 14.0 # dotted at the root\nfont.ligatures = true\n",
            ""
        )
    );
}

// ------------------------------------------------------------ lists

#[test]
fn list_edits_keep_one_element_per_line_and_comments() {
    let a = corpus("arrays.toml");
    let fam = |v: &[&str]| Value::Array(v.iter().map(|s| Value::from(*s)).collect());
    assert_eq!(
        apply(
            &a,
            &[set(
                "font.family",
                fam(&[
                    "JetBrains Mono",
                    "Symbols Nerd Font",
                    "Noto Color Emoji",
                    "Twemoji"
                ])
            )]
        ),
        replaced(
            &a,
            "  \"Noto Color Emoji\",\n]",
            "  \"Noto Color Emoji\",\n  \"Twemoji\",\n]"
        )
    );
    assert_eq!(
        apply(
            &a,
            &[set(
                "font.family",
                fam(&["Iosevka", "Symbols Nerd Font", "Noto Color Emoji"])
            )]
        ),
        replaced(&a, "\"JetBrains Mono\", # main", "\"Iosevka\", # main")
    );
    assert_eq!(
        apply(
            &a,
            &[set(
                "font.family",
                fam(&["JetBrains Mono", "Noto Color Emoji"])
            )]
        ),
        replaced(&a, "  \"Symbols Nerd Font\",\n", "")
    );
    assert_eq!(
        apply(
            &a,
            &[set(
                "font.family",
                fam(&[
                    "Hack",
                    "JetBrains Mono",
                    "Symbols Nerd Font",
                    "Noto Color Emoji"
                ])
            )]
        ),
        replaced(&a, "family = [\n", "family = [\n  \"Hack\",\n")
    );
}

#[test]
fn list_edits_on_one_line() {
    let a = corpus("arrays.toml");
    let list = |v: &[&str]| Value::Array(v.iter().map(|s| Value::from(*s)).collect());
    assert_eq!(
        apply(&a, &[set("font.features", list(&["ss01"]))]),
        replaced(&a, "[\"ss01\", \"-calt\"]", "[\"ss01\"]")
    );
    assert_eq!(
        apply(&a, &[set("font.features", list(&["-calt"]))]),
        replaced(&a, "[\"ss01\", \"-calt\"]", "[\"-calt\"]")
    );
    assert_eq!(
        apply(
            &a,
            &[set("font.features", list(&["ss01", "-calt", "zero"]))]
        ),
        replaced(&a, "\"-calt\"]", "\"-calt\", \"zero\"]")
    );
    assert_eq!(
        apply(&a, &[set("font.features", list(&[]))]),
        replaced(&a, "[\"ss01\", \"-calt\"]", "[]")
    );
    assert_eq!(
        apply(&a, &[set("shell.args", list(&["-l", "-i"]))]),
        replaced(&a, "[ \"-l\" ]", "[ \"-l\", \"-i\" ]")
    );
    // New elements follow the array's quoting style.
    assert_eq!(
        apply(
            &a,
            &[set(
                "colors.palette",
                list(&["#000000", "#cd0000", "#00cd00", "#cdcd00"])
            )]
        ),
        replaced(&a, "'#00cd00']", "'#00cd00', '#cdcd00']")
    );
    let empty = "[font]\nfeatures = []\n";
    assert_eq!(
        apply(empty, &[set("font.features", list(&["ss02"]))]),
        "[font]\nfeatures = [\"ss02\"]\n"
    );
}

// ------------------------------------------------------------ tables

#[test]
fn keybind_edits() {
    let u = corpus("unusual.toml");
    assert_eq!(
        apply(&u, &[Edit::set_in(&["keybinds", "ctrl+shift+x"], "paste")]),
        format!("{u}\"ctrl+shift+x\" = \"paste\"\n")
    );
    assert_eq!(
        apply(&u, &[Edit::unset_in(&["keybinds", "ctrl+."])]),
        replaced(&u, "\"ctrl+.\" = \"none\"\n", "")
    );
    let mut t = Table::new();
    t.insert("ctrl+a".into(), "copy".into());
    assert_eq!(
        apply(&u, &[set("keybinds", Value::Table(t))]),
        replaced(
            &u,
            "\"ctrl+shift+c\" = \"copy\"\n'ctrl+shift+v' = 'paste'\n\"ctrl+.\" = \"none\"\n",
            "\"ctrl+a\" = \"copy\"\n"
        )
    );
    let out = apply(
        "",
        &[Edit::set_in(&["keybinds", "ctrl+shift+t"], "new_tab")],
    );
    assert_eq!(out, "[keybinds]\n\"ctrl+shift+t\" = \"new_tab\"\n");
    assert_eq!(loads(&out).keybinds.len(), 1);
}

#[test]
fn env_table_edits() {
    let c = corpus("comments.toml");
    let mut env = Table::new();
    env.insert("A".into(), "1".into());
    env.insert("B C".into(), "2".into());
    let out = apply(&c, &[set("shell.env", Value::Table(env))]);
    assert_eq!(
        out,
        format!("{c}\n[shell.env]\nA = \"1\"\n\"B C\" = \"2\"\n")
    );
    let cfg = loads(&out);
    assert_eq!(cfg.shell.env.get("B C").map(String::as_str), Some("2"));
}

// ------------------------------------------------------------ line endings, BOM

#[test]
fn crlf_and_bom_are_kept() {
    let c = crlf(&corpus("comments.toml"));
    let out = apply(
        &c,
        &[set("cursor.blink", false), set("mouse.scroll_lines", 4)],
    );
    assert_eq!(
        out,
        format!(
            "{}\r\n[mouse]\r\nscroll_lines = 4\r\n",
            replaced(
                &c,
                "shape = \"bar\"\r\n",
                "shape = \"bar\"\r\nblink = false\r\n"
            )
        )
    );
    let b = format!("{BOM}{}", corpus("comments.toml"));
    let out = apply(&b, &[set("font.size", 10.0), unset("font.ligatures")]);
    assert!(out.starts_with(BOM));
    assert_eq!(
        out,
        replaced(
            &replaced(&b, "size = 12.5", "size = 10.0"),
            "ligatures = false\n",
            ""
        )
    );
    let u = crlf(&corpus("unusual.toml"));
    let out = apply(&u, &[unset("keybinds")]);
    assert!(out.ends_with("blink_interval_ms = 1_000\r\n"), "{out:?}");
}

#[test]
fn unknown_keys_and_arrays_of_tables_are_kept() {
    let k = corpus("unknown.toml");
    assert_eq!(
        apply(&k, &[set("font.size", 12.0)]),
        replaced(&k, "size = 11.0", "size = 12.0")
    );
    assert_eq!(
        apply(&k, &[set("mouse.scroll_lines", 7)]),
        format!("{k}\n[mouse]\nscroll_lines = 7\n")
    );
    assert_eq!(
        apply(&k, &[set("font.hinting", "light")]),
        replaced(
            &k,
            "# unknown key in a known section\n",
            "# unknown key in a known section\nhinting = \"light\"\n"
        )
    );
}

// ------------------------------------------------------------ several edits

#[test]
fn several_edits_apply_in_order() {
    let c = corpus("comments.toml");
    let out = apply(
        &c,
        &[
            set("font.size", 9.5),
            unset("font.size"),
            set("cursor.shape", "underline"),
            set("cursor.shape", "block"),
        ],
    );
    assert_eq!(
        out,
        replaced(
            &replaced(&c, "size = 12.5 # points\n", ""),
            "shape = \"bar\"",
            "shape = \"block\""
        )
    );
}

// ------------------------------------------------------------ reset to default

#[test]
fn reset_restores_the_default() {
    let c = corpus("comments.toml");
    let defaults = hermitty_config::Config::default();
    let before = loads(&c);
    assert_ne!(before.font.size, defaults.font.size);
    let after = loads(&apply(&c, &[unset("font.size")]));
    assert_eq!(after.font.size, defaults.font.size);
    assert_eq!(after.font.family, before.font.family, "only that key");
}

// ------------------------------------------------------------ errors

#[test]
fn errors_name_the_key_and_the_reason() {
    let c = corpus("comments.toml");
    for bad in [
        "font.sise",
        "nope",
        "font.size.x",
        "keybinds.a.b",
        "profile.a.bogus",
        "",
    ] {
        match edit::apply_edits(&c, &[set(bad, 1)]) {
            Err(EditError::UnknownKey(k)) => assert_eq!(k, bad),
            other => panic!("{bad}: {other:?}"),
        }
    }
    match edit::apply_edits(&c, &[set("font.size", 1000.0)]) {
        Err(EditError::Invalid(m)) => assert!(m.contains("font.size"), "{m}"),
        other => panic!("{other:?}"),
    }
    match edit::apply_edits(&c, &[set("font.size", "big")]) {
        Err(EditError::Invalid(m)) => assert!(m.contains("font.size"), "{m}"),
        other => panic!("{other:?}"),
    }
    match edit::apply_edits(&c, &[set("shell.program", "a\0b")]) {
        Err(EditError::Invalid(_)) => {}
        other => panic!("{other:?}"),
    }
    match edit::apply_edits("[font\nsize = 1", &[set("font.size", 12.0)]) {
        Err(EditError::Unparsable(m)) => assert!(m.contains("1:"), "{m}"),
        other => panic!("{other:?}"),
    }
    // A profile key is checked like the key it overrides.
    assert!(edit::apply_edits("", &[set("profile.work.font_size", 12.0)]).is_ok());
    assert!(matches!(
        edit::apply_edits("", &[set("profile.work.font_size", "big")]),
        Err(EditError::Invalid(_))
    ));
    let e = edit::apply_edits(&c, &[set("font.sise", 1)]).unwrap_err();
    assert_eq!(e.to_string(), "unknown key `font.sise`");
}

// ------------------------------------------------------------ dry run

#[test]
fn preview_lists_changed_lines() {
    let c = corpus("comments.toml");
    let p = edit::preview(&c, &[set("font.size", 13.5), set("cursor.blink", true)]).unwrap();
    assert_eq!(
        p.text,
        apply(&c, &[set("font.size", 13.5), set("cursor.blink", true)])
    );
    assert_eq!(p.hunks.len(), 2, "{p:?}");
    assert_eq!(p.hunks[0].old_line, 10);
    assert_eq!(p.hunks[0].removed, ["size = 12.5 # points"]);
    assert_eq!(p.hunks[0].added, ["size = 13.5 # points"]);
    assert_eq!(p.hunks[1].removed, Vec::<String>::new());
    assert_eq!(p.hunks[1].added, ["blink = true"]);
    assert_eq!(
        p.unified(),
        "@@ -10 +10 @@\n-size = 12.5 # points\n+size = 13.5 # points\n@@ -18,0 +19 @@\n+blink = true\n"
    );
    let none = edit::preview(&c, &[unset("search.regex")]).unwrap();
    assert!(none.is_empty());
    assert_eq!(none.text, c);
}
