//! The settings window's view of the settings model, for every shell
//! that builds the window from native controls (daily-driver spec 12):
//! which rows a page or a search shows, which kind of control each row
//! gets, how typed text becomes a TOML value, and the wrapping of help
//! text. Pure code; the Windows and macOS shells create their controls
//! from it and lay them out themselves.
//!
//! Choices (spec 23): string lists are typed as one line with entries
//! separated by commas, and so are ordered lists in a shell that does not
//! draw [`Control::Ordered`] yet ([`row_view`] gives every shell that
//! text field; [`row_view_ordered`] gives the list); the key-binding
//! editors ([`Control::Keys`]) come only from [`row_view_keys`], and
//! [`row_view`] shows the keys in force as text with "Open config file";
//! the profile editor and the
//! environment map are shown read-only with "Open config file" (the
//! palette and the file edit them); a `theme = { dark, light }` table is
//! shown read-only the same way.

use super::keys::{KEYS_IN_FORCE, KeyList, KeysModel, KeysView};
use super::{SettingRow, SettingsModel, ValueKind, ValueSource, Widget};
use crabitty_config::ApplyScope;
use crabitty_config::edit::Value;

/// The control a row gets.
#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// A check box.
    Toggle(bool),
    /// A drop-down list: options and the selected one.
    Choice {
        /// Values written to the file.
        options: Vec<String>,
        /// What the list shows for each value, in the same order.
        labels: Vec<String>,
        /// Index of the value in force.
        selected: Option<usize>,
    },
    /// A one-line edit; the text is parsed with [`parse_input`] when the
    /// control loses focus or Enter is pressed.
    Edit(String),
    /// Text that cannot be edited here.
    ReadOnly(String),
    /// An ordered list ([`Widget::OrderedList`]): the items in force and
    /// the values that may be added. Add, remove, up and down are
    /// [`OrderedOp`](super::OrderedOp)s, written with
    /// [`SettingRow::ordered_edit`]. Only [`row_view_ordered`] gives it.
    Ordered {
        /// The items, in order.
        items: Vec<String>,
        /// What may be added; an option such as `disk:PATH` takes an
        /// argument in place of its capitals.
        options: Vec<String>,
    },
    /// A row without an editor in this version (key bindings where the
    /// shell draws no [`Control::Keys`], profiles, `shell.env`,
    /// `theme = { dark, light }`, `version`): an "Open config file"
    /// button; the help text says why (and, for key bindings, lists the
    /// keys in force).
    OpenConfig,
    /// The key-binding editor of a `keybinds` or `client.prefix_keys` row:
    /// the list of actions and their keys, with record, remove and reset
    /// ([`KeysModel`]). Only [`row_view_keys`] gives it.
    Keys(KeysView),
}

/// One row as the window shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct RowView {
    /// Dotted key.
    pub path: &'static str,
    /// Title.
    pub title: String,
    /// Where the value comes from and when a change applies.
    pub hint: String,
    /// Help text.
    pub help: String,
    /// The control.
    pub control: Control,
    /// "Reset" is offered (the user file sets the key, and nothing above
    /// it does).
    pub can_reset: bool,
    /// Why the setting has no effect now, or what limits it, in plain
    /// sentences ([`SettingRow::note`]); shown under the help text.
    pub note: Option<String>,
    /// The value in force where it differs from the stored one, as the
    /// control would show it ([`SettingRow::in_force`]): a glass window's
    /// opacity of 1 is in force as 0.72. A shell shows this value in the
    /// control and keeps the stored one for writing.
    pub in_force: Option<String>,
    /// Why "Reset" is off, for a row that has a control and "Reset"
    /// (shown as the disabled button's tooltip or beside it); `None` when
    /// Reset is offered or the row has no Reset.
    pub reset_reason: Option<String>,
}

/// The source as shown next to the control.
pub fn source_label(s: ValueSource) -> &'static str {
    match s {
        ValueSource::Default => "Default",
        ValueSource::System => "System file",
        ValueSource::User => "Your config file",
        ValueSource::CommandLine => "Command line (-o)",
        ValueSource::Session => "This session",
        ValueSource::Theme => "Theme",
    }
}

/// Where a value of `local.toml` comes from, in the hint line.
pub const LOCAL_FILE_LABEL: &str = "local.toml (this device only)";

/// The hint line, the same in every shell: where the value comes from, and
/// when a change applies when that is not at once ([`When::hint`]).
///
/// [`When::hint`]: super::When::hint
pub fn hint(row: &SettingRow) -> String {
    let mut h = if row.in_local_file && row.source == ValueSource::User {
        LOCAL_FILE_LABEL.to_owned()
    } else {
        source_label(row.source).to_owned()
    };
    if let Some(s) = row.scope_hint() {
        h.push_str(" · ");
        h.push_str(s);
    }
    if row.scope == ApplyScope::Live && row.source == ValueSource::CommandLine {
        h.push_str(" · overridden on the command line");
    }
    h
}

/// A value as edit text.
pub fn format_value(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Integer(i)) => i.to_string(),
        Some(Value::Float(f)) => {
            let s = format!("{f}");
            if s.contains('.') || s.contains('e') || s.contains("inf") || s.contains("NaN") {
                s
            } else {
                format!("{s}.0")
            }
        }
        Some(Value::Boolean(b)) => b.to_string(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| format_value(Some(v)))
            .collect::<Vec<_>>()
            .join(", "),
        Some(Value::Table(t)) => t
            .iter()
            .map(|(k, v)| format!("{k} = {}", format_value(Some(v))))
            .collect::<Vec<_>>()
            .join(", "),
        Some(Value::Datetime(d)) => d.to_string(),
    }
}

/// Typed text as the value for `kind`. `Ok(None)` means "unset" (an empty
/// optional value: the caller resets the key).
pub fn parse_input(kind: &ValueKind, text: &str) -> Result<Option<Value>, String> {
    let t = text.trim();
    match kind {
        ValueKind::Integer { min, max, .. } => {
            let v: i64 = t
                .parse()
                .map_err(|_| format!("enter a whole number from {min} to {max}"))?;
            if v < *min || v > *max {
                return Err(format!("enter a whole number from {min} to {max}"));
            }
            Ok(Some(Value::Integer(v)))
        }
        ValueKind::Float { min, max, .. } => {
            let v: f64 = t
                .parse()
                .ok()
                .filter(|v: &f64| v.is_finite())
                .ok_or_else(|| format!("enter a number from {min} to {max}"))?;
            if v < *min || v > *max {
                return Err(format!("enter a number from {min} to {max}"));
            }
            Ok(Some(Value::Float(v)))
        }
        ValueKind::String { optional } => {
            if text.is_empty() && *optional {
                Ok(None)
            } else if text.chars().any(|c| c.is_control()) {
                Err("control characters are not allowed".into())
            } else {
                Ok(Some(Value::String(text.to_owned())))
            }
        }
        ValueKind::Color { optional } => {
            if t.is_empty() && *optional {
                return Ok(None);
            }
            let ok =
                t.len() == 7 && t.starts_with('#') && t[1..].bytes().all(|b| b.is_ascii_hexdigit());
            if ok {
                Ok(Some(Value::String(t.to_ascii_lowercase())))
            } else {
                Err("enter a colour as #rrggbb".into())
            }
        }
        ValueKind::StringList | ValueKind::FontFamilies | ValueKind::OrderedList { .. } => {
            let items: Vec<Value> = t
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_owned()))
                .collect();
            if items
                .iter()
                .any(|v| v.as_str().is_some_and(|s| s.chars().any(char::is_control)))
            {
                return Err("control characters are not allowed".into());
            }
            Ok(Some(Value::Array(items)))
        }
        ValueKind::ColorList { max_len } => {
            let mut items = Vec::new();
            for s in t.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                match parse_input(&ValueKind::Color { optional: false }, s)? {
                    Some(v) => items.push(v),
                    None => unreachable!("non-optional colour"),
                }
            }
            if items.len() > *max_len {
                return Err(format!("at most {max_len} colours"));
            }
            Ok(Some(Value::Array(items)))
        }
        ValueKind::Bool => match t {
            "true" => Ok(Some(Value::Boolean(true))),
            "false" => Ok(Some(Value::Boolean(false))),
            _ => Err("true or false".into()),
        },
        ValueKind::Enum(choices) => choices
            .iter()
            .find(|c| c.value == t)
            .map(|c| Some(Value::String(c.value.clone())))
            .ok_or_else(|| "choose one of the listed values".into()),
        ValueKind::Theme => {
            if t.is_empty() {
                Err("choose a theme".into())
            } else {
                Ok(Some(Value::String(t.to_owned())))
            }
        }
        ValueKind::LineLimit | ValueKind::MemoryLimit => {
            if t.is_empty() {
                Err("enter a number or unlimited".into())
            } else {
                Ok(Some(kind.value_from_text(t)))
            }
        }
        ValueKind::KeyChordMap | ValueKind::StringMap | ValueKind::Profiles => {
            Err("edit this in the config file".into())
        }
    }
}

/// The view of `row` for a shell that draws [`Control::Ordered`]: an
/// ordered-list row gets the list and its options; every other row is as
/// [`row_view`] gives it.
pub fn row_view_ordered(row: &SettingRow, themes: &[String]) -> RowView {
    let mut view = row_view(row, themes);
    // Only where `row_view` gives the editable text field: a read-only
    // row stays read-only.
    let edited = matches!(view.control, Control::Edit(_));
    if let Widget::OrderedList { options } = &row.widget
        && edited
    {
        view.control = Control::Ordered {
            items: row.ordered_items(),
            options: options.clone(),
        };
    }
    view
}

/// The view of `row` for a shell that draws [`Control::Keys`]: a
/// `keybinds` row gets the window's list and a `client.prefix_keys` row the
/// terminal client's, from `keys` (built once for the window, with
/// [`KeysModel::for_process`]); every other row is as
/// [`row_view_ordered`] gives it. The row's own "Reset" is not offered:
/// the list has "Reset" per action and "Reset all".
pub fn row_view_keys(row: &SettingRow, keys: &KeysModel, themes: &[String]) -> RowView {
    let mut view = row_view_ordered(row, themes);
    if row.widget == Widget::Keybinds
        && let Some(list) = KeyList::of_path(row.path)
    {
        view.control = Control::Keys(KeysView {
            list,
            model: keys.clone(),
        });
        view.help = row.help.clone();
        view.can_reset = false;
        view.reset_reason = None;
    }
    view
}

/// The view of `row`; `themes` lists the theme names for the picker. An
/// ordered list is the comma-separated text field of the other string
/// lists here, so that a shell without the list control keeps working.
pub fn row_view(row: &SettingRow, themes: &[String]) -> RowView {
    let current = row.current.as_ref();
    let reason = row.read_only_reason();
    // A value the command line or local.toml sets wins over what the
    // settings window writes: shown, not edited (the note says why).
    let locked = row.source == ValueSource::CommandLine
        || (row.in_local_file && row.source == ValueSource::User);
    let control = if reason.is_some() {
        Control::OpenConfig
    } else if !row.editable || locked {
        Control::ReadOnly(format_value(current))
    } else {
        match (&row.widget, &row.kind) {
            (Widget::Toggle, _) => {
                Control::Toggle(current.and_then(Value::as_bool).unwrap_or(false))
            }
            (Widget::Choice(_), ValueKind::Enum(choices)) => {
                let options: Vec<String> = choices.iter().map(|c| c.value.clone()).collect();
                let labels: Vec<String> = choices.iter().map(|c| c.label.clone()).collect();
                let cur = current.and_then(Value::as_str);
                Control::Choice {
                    selected: cur.and_then(|c| options.iter().position(|o| o == c)),
                    options,
                    labels,
                }
            }
            (Widget::Theme, _) => match current {
                Some(Value::String(_)) | None if !themes.is_empty() => {
                    let mut options = themes.to_vec();
                    let name = current.and_then(Value::as_str);
                    if let Some(n) = name
                        && !options.iter().any(|o| o == n)
                    {
                        options.insert(0, n.to_owned());
                    }
                    Control::Choice {
                        selected: name.and_then(|n| options.iter().position(|o| o == n)),
                        labels: options.clone(),
                        options,
                    }
                }
                Some(Value::String(name)) => Control::Edit(name.clone()),
                _ => Control::ReadOnly(format_value(current)),
            },
            (Widget::Keybinds | Widget::Profiles | Widget::EnvMap | Widget::Unsupported, _) => {
                Control::ReadOnly(format_value(current))
            }
            _ => Control::Edit(format_value(current)),
        }
    };
    // The reason, and what the file says now (a `{ dark, light }` theme).
    let help = match reason {
        // Key bindings: the keys in force (defaults and the person's), not
        // only the person's lines.
        Some(r) if row.widget == Widget::Keybinds => {
            let keys = super::keys::fallback_text(row).unwrap_or_default();
            format!("{} {r}\n{KEYS_IN_FORCE}\n{keys}", row.help)
                .trim()
                .to_owned()
        }
        Some(r) => {
            let now = format_value(current);
            let now = if now.is_empty() || matches!(row.widget, Widget::Unsupported) {
                String::new()
            } else {
                format!(" Now: {now}.")
            };
            format!("{} {r}{now}", row.help).trim().to_owned()
        }
        None => row.help.clone(),
    };
    let can_reset = row.resettable();
    RowView {
        path: row.path,
        title: row.title.clone(),
        hint: hint(row),
        help,
        can_reset,
        note: row.note.clone(),
        in_force: row.in_force.clone(),
        reset_reason: if can_reset || reason.is_some() {
            None
        } else {
            row.reset_reason.clone()
        },
        control,
    }
}

/// The rows to show: the search's results when `query` is not empty,
/// otherwise the rows of `page`.
pub fn visible_rows<'a>(model: &'a SettingsModel, page: &str, query: &str) -> Vec<&'a SettingRow> {
    if query.trim().is_empty() {
        model.rows.iter().filter(|r| r.page == page).collect()
    } else {
        model.search(query.trim())
    }
}

/// Splits `text` into lines of at most `max` characters at spaces (a word
/// longer than a line is cut).
pub fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(8);
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let mut word = word.to_owned();
            while word.chars().count() > max {
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                }
                let head: String = word.chars().take(max).collect();
                word = word.chars().skip(max).collect();
                out.push(head);
            }
            if line.is_empty() {
                line = word;
            } else if line.chars().count() + 1 + word.chars().count() <= max {
                line.push(' ');
                line.push_str(&word);
            } else {
                out.push(std::mem::replace(&mut line, word));
            }
        }
        if !line.is_empty() {
            out.push(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::Config;

    #[test]
    fn every_editable_row_gets_a_control_and_parses_its_own_value() {
        let model = SettingsModel::build(&Config::default());
        assert!(!model.rows.is_empty());
        for row in &model.rows {
            let v = row_view(row, &["crab-crimson".into(), "classic".into()]);
            assert_eq!(v.path, row.path);
            if row.read_only_reason().is_some() {
                assert_eq!(v.control, Control::OpenConfig, "{}", row.path);
                assert!(v.help.contains(row.read_only_reason().unwrap()));
                continue;
            }
            if !row.editable {
                assert!(matches!(v.control, Control::ReadOnly(_)), "{}", row.path);
                continue;
            }
            // The current value round-trips through the edit text.
            if let Control::Edit(text) = &v.control {
                let parsed = parse_input(&row.kind, text);
                match (&row.current, parsed) {
                    (None, Ok(None)) => {}
                    (None, Err(_)) => {} // a required value that is unset
                    (Some(cur), Ok(Some(p))) => {
                        assert_eq!(
                            format_value(Some(&p)),
                            format_value(Some(cur)),
                            "{}",
                            row.path
                        )
                    }
                    (c, p) => panic!("{}: {c:?} -> {p:?}", row.path),
                }
            }
            if let Control::Choice {
                options, selected, ..
            } = &v.control
            {
                assert!(!options.is_empty(), "{}", row.path);
                if row.current.is_some() {
                    assert!(selected.is_some(), "{}", row.path);
                }
            }
        }
        // The model's pages all have rows.
        for p in model.pages() {
            assert!(!visible_rows(&model, p.id, "").is_empty(), "{}", p.id);
        }
        assert!(!visible_rows(&model, "font", "size").is_empty());
    }

    #[test]
    fn parsing_rules() {
        let int = ValueKind::Integer {
            min: 1,
            max: 20,
            step: 1,
        };
        assert_eq!(parse_input(&int, " 7 ").unwrap(), Some(Value::Integer(7)));
        assert!(parse_input(&int, "0").is_err());
        assert!(parse_input(&int, "7.5").is_err());
        let f = ValueKind::Float {
            min: 0.05,
            max: 1.0,
            step: 0.05,
        };
        assert_eq!(parse_input(&f, "0.85").unwrap(), Some(Value::Float(0.85)));
        assert!(parse_input(&f, "NaN").is_err());
        assert!(parse_input(&f, "2").is_err());
        let c = ValueKind::Color { optional: true };
        assert_eq!(
            parse_input(&c, "#AABBCC").unwrap(),
            Some(Value::String("#aabbcc".into()))
        );
        assert_eq!(parse_input(&c, "").unwrap(), None);
        assert!(parse_input(&c, "red").is_err());
        assert!(parse_input(&ValueKind::Color { optional: false }, "").is_err());
        let l = ValueKind::StringList;
        assert_eq!(
            parse_input(&l, "a, b ,,c").unwrap(),
            Some(Value::Array(vec!["a".into(), "b".into(), "c".into()]))
        );
        let s = ValueKind::String { optional: false };
        assert!(parse_input(&s, "a\x1bb").is_err());
        assert!(parse_input(&ValueKind::StringMap, "x").is_err());
        let cl = ValueKind::ColorList { max_len: 2 };
        assert!(parse_input(&cl, "#000000,#111111,#222222").is_err());
        assert_eq!(format_value(Some(&Value::Float(1.0))), "1.0");
        assert_eq!(format_value(Some(&Value::Float(0.5))), "0.5");
    }

    #[test]
    fn ordered_lists() {
        // Broken, this shows the status bar's lists losing their order
        // control, a shell without it losing its text field, or an
        // operation writing something else than the list it shows.
        use super::super::{
            ORDERED_ALREADY_THERE, ORDERED_NO_SUCH_ITEM, ORDERED_NOT_AN_OPTION, OrderedOp,
            ordered_accepts, ordered_apply,
        };
        let model = SettingsModel::build(&Config::default());
        let row = model.row("status_bar.right").expect("the row");
        let Widget::OrderedList { options } = &row.widget else {
            panic!("{:?}", row.widget);
        };
        assert!(options.iter().any(|o| o == "disk:PATH"));
        assert_eq!(
            row.ordered_items(),
            ["mode", "tray", "jobs", "marks", "prefix"]
        );
        // The shared fall-back: a text field with commas, read back as
        // the same list.
        let plain = row_view(row, &[]);
        assert_eq!(
            plain.control,
            Control::Edit("mode, tray, jobs, marks, prefix".into())
        );
        assert_eq!(
            parse_input(&row.kind, "mode, tray, jobs, marks, prefix").unwrap(),
            row.current
        );
        // The list for a shell that draws it.
        let drawn = row_view_ordered(row, &[]);
        assert_eq!(
            drawn.control,
            Control::Ordered {
                items: row.ordered_items(),
                options: options.clone(),
            }
        );
        // Another row is the same in both views.
        let other = model.row("font.size").unwrap();
        assert_eq!(row_view_ordered(other, &[]), row_view(other, &[]));

        let items = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let list = items(&["a", "b", "c"]);
        let opts = items(&["a", "b", "c", "d", "disk:PATH"]);
        let apply = |op: OrderedOp| ordered_apply(&list, &opts, &op);
        assert_eq!(
            apply(OrderedOp::Add("d".into())),
            Ok(items(&["a", "b", "c", "d"]))
        );
        assert_eq!(
            apply(OrderedOp::Add("disk:/home".into())),
            Ok(items(&["a", "b", "c", "disk:/home"]))
        );
        assert_eq!(
            apply(OrderedOp::Add("disk:".into())),
            Err(ORDERED_NOT_AN_OPTION)
        );
        assert_eq!(
            apply(OrderedOp::Add("e".into())),
            Err(ORDERED_NOT_AN_OPTION)
        );
        assert_eq!(
            apply(OrderedOp::Add("b".into())),
            Err(ORDERED_ALREADY_THERE)
        );
        assert_eq!(apply(OrderedOp::Remove(1)), Ok(items(&["a", "c"])));
        assert_eq!(apply(OrderedOp::Remove(3)), Err(ORDERED_NO_SUCH_ITEM));
        assert_eq!(apply(OrderedOp::Up(2)), Ok(items(&["a", "c", "b"])));
        assert_eq!(apply(OrderedOp::Up(0)), Ok(list.clone()));
        assert_eq!(apply(OrderedOp::Down(0)), Ok(items(&["b", "a", "c"])));
        assert_eq!(apply(OrderedOp::Down(2)), Ok(list.clone()));
        assert_eq!(apply(OrderedOp::Down(3)), Err(ORDERED_NO_SUCH_ITEM));
        assert!(ordered_accepts(&opts, "disk:C:\\"));
        assert!(!ordered_accepts(&opts, "disk"));

        // The edit an operation makes loads as that list.
        let file = "font.size = 12\n";
        for (op, want) in [
            (
                OrderedOp::Add("time".into()),
                vec!["mode", "tray", "jobs", "marks", "prefix", "time"],
            ),
            (
                OrderedOp::Remove(0),
                vec!["tray", "jobs", "marks", "prefix"],
            ),
            (
                OrderedOp::Up(4),
                vec!["mode", "tray", "jobs", "prefix", "marks"],
            ),
            (
                OrderedOp::Down(0),
                vec!["tray", "mode", "jobs", "marks", "prefix"],
            ),
            (
                OrderedOp::Add("disk:/".into()),
                vec!["mode", "tray", "jobs", "marks", "prefix", "disk:/"],
            ),
        ] {
            let edit = row.ordered_edit(&op).expect("an edit");
            let out = crabitty_config::edit::apply_edits(file, &[edit])
                .unwrap_or_else(|e| panic!("{op:?}: {e}"));
            let c = crabitty_config::parse_str(&out, crabitty_config::Layer::User)
                .unwrap_or_else(|r| panic!("{op:?}: {:?}", r.diagnostics))
                .config;
            let got: Vec<String> = c.status_bar.right.iter().map(ToString::to_string).collect();
            assert_eq!(got, want, "{op:?}");
        }
        // A row of another kind has no ordered edit.
        assert!(other.ordered_edit(&OrderedOp::Remove(0)).is_err());
        // An argument the file refuses is refused by the editor.
        let edit = row
            .ordered_edit(&OrderedOp::Add("plugin:x".into()))
            .unwrap();
        assert!(crabitty_config::edit::apply_edits(file, &[edit]).is_err());
    }

    /// Broken, this shows a shell's row without the note, the value in
    /// force or the reason Reset is off that the model has, Reset offered
    /// for a value local.toml or the command line sets, or such a value
    /// editable although what the window writes would not show.
    #[test]
    fn the_view_carries_the_note_and_why_reset_is_off() {
        use super::super::{LayerValues, RESET_FROM_COMMAND_LINE, RESET_FROM_LOCAL_FILE};
        let layers = LayerValues {
            command_line: crabitty_config::edit::parse_table("window.padding = 9"),
            local: crabitty_config::edit::parse_table("[mouse]\nscroll_lines = 4\n"),
            user: crabitty_config::edit::parse_table("[cursor]\nshape = \"bar\"\n"),
            ..LayerValues::default()
        };
        let mut config = Config::default();
        config.window.style = crabitty_config::model::WindowStyle::Glass;
        let model = SettingsModel::build_with_layers(&config, &layers);
        let v = |p: &str| row_view(model.row(p).unwrap(), &[]);
        let pad = v("window.padding");
        assert!(matches!(pad.control, Control::ReadOnly(_)));
        assert!(!pad.can_reset);
        assert_eq!(pad.reset_reason.as_deref(), Some(RESET_FROM_COMMAND_LINE));
        assert!(pad.note.is_some());
        let local = v("mouse.scroll_lines");
        assert!(matches!(local.control, Control::ReadOnly(_)));
        assert!(local.hint.starts_with(LOCAL_FILE_LABEL), "{}", local.hint);
        assert_eq!(local.reset_reason.as_deref(), Some(RESET_FROM_LOCAL_FILE));
        let shape = v("cursor.shape");
        assert!(shape.can_reset);
        assert_eq!(shape.reset_reason, None);
        let opacity = v("window.opacity");
        assert_eq!(opacity.in_force.as_deref(), Some("0.72"));
        assert!(opacity.note.is_some());
        // A row without a control of its own explains no Reset.
        assert_eq!(v("notify.rule").reset_reason, None);
        // The hint line says when a change applies, in the same words
        // everywhere.
        assert_eq!(
            v("shell.program").hint,
            "Default \u{b7} Applies to new tabs, windows and panes."
        );
    }

    #[test]
    fn wrapping() {
        assert_eq!(wrap("one two three four", 9), ["one two", "three", "four"]);
        assert_eq!(wrap("abcdefghijkl", 8), ["abcdefgh", "ijkl"]);
        assert_eq!(wrap("a\nb", 20), ["a", "b"]);
        assert!(wrap("", 10).is_empty());
    }
}
