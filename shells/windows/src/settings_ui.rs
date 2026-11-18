//! The settings window's view of the core's settings model (daily-driver
//! spec 12): which rows a page or a search shows, which Win32 control each
//! row gets, how typed text becomes a TOML value, and where every control
//! goes at a DPI. Pure code; `win::settings` creates the common controls
//! from it.
//!
//! Our choices (spec 23): two columns (title and hints left, control and
//! "Reset" right), help text wrapped below; string lists are typed as one
//! line with entries separated by commas; the key-binding and profile
//! editors and the environment map are shown read-only with "Open config
//! file" in this window (the palette and the file edit them; recorded as
//! open in the report); a `theme = { dark, light }` table is shown
//! read-only the same way.

use hermitty_config::ApplyScope;
use hermitty_config::edit::Value;
use hermitty_core::settings::{SettingRow, SettingsModel, ValueKind, ValueSource, Widget};

/// The control a row gets.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Control {
    /// A check box (`BS_AUTOCHECKBOX`).
    Toggle(bool),
    /// A drop-down list (`CBS_DROPDOWNLIST`): options and the selected one.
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
    /// A row without an editor in this version (key bindings, profiles,
    /// `shell.env`, `theme = { dark, light }`, `version`): an "Open config
    /// file" button; the help text says why.
    OpenConfig,
}

/// One row as the window shows it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RowView {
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
    /// "Reset" is offered (the user file sets the key).
    pub can_reset: bool,
}

/// The source as shown next to the control.
pub(crate) fn source_label(s: ValueSource) -> &'static str {
    match s {
        ValueSource::Default => "Default",
        ValueSource::System => "System file",
        ValueSource::User => "Your config file",
        ValueSource::CommandLine => "Command line (-o)",
        ValueSource::Session => "This session",
        ValueSource::Theme => "Theme",
    }
}

/// The hint line: source, and the scope when a change does not apply at
/// once.
pub(crate) fn hint(row: &SettingRow) -> String {
    let mut h = source_label(row.source).to_owned();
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
pub(crate) fn format_value(v: Option<&Value>) -> String {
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
pub(crate) fn parse_input(kind: &ValueKind, text: &str) -> Result<Option<Value>, String> {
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
        ValueKind::StringList | ValueKind::FontFamilies => {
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

/// The view of `row`; `themes` lists the theme names for the picker.
pub(crate) fn row_view(row: &SettingRow, themes: &[String]) -> RowView {
    let current = row.current.as_ref();
    let reason = row.read_only_reason();
    let control = if reason.is_some() {
        Control::OpenConfig
    } else if !row.editable {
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
    RowView {
        path: row.path,
        title: row.title.clone(),
        hint: hint(row),
        help,
        can_reset: row.editable && row.source == ValueSource::User && reason.is_none(),
        control,
    }
}

/// The rows to show: the search's results when `query` is not empty,
/// otherwise the rows of `page`.
pub(crate) fn visible_rows<'a>(
    model: &'a SettingsModel,
    page: &str,
    query: &str,
) -> Vec<&'a SettingRow> {
    if query.trim().is_empty() {
        model.rows.iter().filter(|r| r.page == page).collect()
    } else {
        model.search(query.trim())
    }
}

/// Splits `text` into lines of at most `max` characters at spaces (a word
/// longer than a line is cut).
pub(crate) fn wrap(text: &str, max: usize) -> Vec<String> {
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

/// A rectangle `x, y, width, height` in physical client pixels.
pub(crate) type Rect = [i32; 4];

/// Where one row's controls go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowRects {
    /// Title (one line).
    pub title: Rect,
    /// Hint (one line, below the title).
    pub hint: Rect,
    /// The control.
    pub control: Rect,
    /// The "Reset" button.
    pub reset: Rect,
    /// Help text (its lines), below.
    pub help: Rect,
}

/// Fixed metrics at 96 DPI (our choice; Microsoft's layout guidance uses
/// 23 px buttons and 7 px margins at 96 DPI).
pub(crate) mod metrics {
    /// Outer margin.
    pub(crate) const MARGIN: i32 = 12;
    /// Space between rows.
    pub(crate) const ROW_GAP: i32 = 14;
    /// Height of edits, drop-downs and buttons.
    pub(crate) const CONTROL_HEIGHT: i32 = 24;
    /// Width of the page list.
    pub(crate) const PAGES_WIDTH: i32 = 160;
    /// Height of the search field row.
    pub(crate) const SEARCH_HEIGHT: i32 = 26;
    /// "Reset" button width.
    pub(crate) const RESET_WIDTH: i32 = 64;
    /// Height of the button row at the bottom ("Open config file").
    pub(crate) const FOOTER_HEIGHT: i32 = 40;
}

fn s(v: i32, scale: f32) -> i32 {
    (v as f32 * scale).round() as i32
}

/// The window's fixed parts: search field, page list, row panel, footer
/// button, for a client area of `w` × `h` at `scale`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    /// The search edit.
    pub search: Rect,
    /// The page list box.
    pub pages: Rect,
    /// The scrolling panel holding the rows.
    pub panel: Rect,
    /// "Open config file".
    pub open_file: Rect,
    /// The status line (errors of the last edit).
    pub status: Rect,
}

/// Lays out the window's fixed parts.
pub(crate) fn frame(w: i32, h: i32, scale: f32) -> Frame {
    use metrics::*;
    let m = s(MARGIN, scale);
    let pages_w = s(PAGES_WIDTH, scale);
    let search_h = s(SEARCH_HEIGHT, scale);
    let footer = s(FOOTER_HEIGHT, scale);
    let ctl = s(CONTROL_HEIGHT, scale);
    let body_top = m + search_h + m;
    let body_h = (h - body_top - footer).max(0);
    let open_w = s(140, scale);
    Frame {
        search: [m, m, (w - 2 * m).max(0), search_h],
        pages: [m, body_top, pages_w, body_h],
        panel: [
            m + pages_w + m,
            body_top,
            (w - pages_w - 3 * m).max(0),
            body_h,
        ],
        open_file: [
            (w - m - open_w).max(0),
            h - footer + (footer - ctl) / 2,
            open_w,
            ctl,
        ],
        status: [
            m,
            h - footer + (footer - ctl) / 2,
            (w - 3 * m - open_w).max(0),
            ctl,
        ],
    }
}

/// Lays out rows in a panel `width` wide, from `y` (already scrolled),
/// with a text line `line` pixels high and `help_lines[i]` lines of help
/// for row `i`. Returns each row's rectangles and the total height.
pub(crate) fn rows(
    width: i32,
    line: i32,
    help_lines: &[usize],
    scale: f32,
) -> (Vec<RowRects>, i32) {
    use metrics::*;
    let m = s(MARGIN, scale);
    let gap = s(ROW_GAP, scale);
    let ctl = s(CONTROL_HEIGHT, scale);
    let reset_w = s(RESET_WIDTH, scale);
    let inner = (width - 2 * m).max(0);
    let left_w = inner * 45 / 100;
    let right_x = m + left_w + m;
    let control_w = (inner - left_w - m - reset_w - m).max(0);
    let mut y = m;
    let mut out = Vec::with_capacity(help_lines.len());
    for &n in help_lines {
        let head = (2 * line).max(ctl);
        let help_h = line * n as i32;
        out.push(RowRects {
            title: [m, y, left_w, line],
            hint: [m, y + line, left_w, line],
            control: [right_x, y, control_w, ctl],
            reset: [right_x + control_w + m, y, reset_w, ctl],
            help: [m, y + head, inner, help_h],
        });
        y += head + help_h + gap;
    }
    (out, y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermitty_config::Config;

    #[test]
    fn every_editable_row_gets_a_control_and_parses_its_own_value() {
        let model = SettingsModel::build(&Config::default());
        assert!(!model.rows.is_empty());
        for row in &model.rows {
            let v = row_view(row, &["hermit-crimson".into(), "classic".into()]);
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
    fn wrapping() {
        assert_eq!(wrap("one two three four", 9), ["one two", "three", "four"]);
        assert_eq!(wrap("abcdefghijkl", 8), ["abcdefgh", "ijkl"]);
        assert_eq!(wrap("a\nb", 20), ["a", "b"]);
        assert!(wrap("", 10).is_empty());
    }

    #[test]
    fn layout_scales_and_stacks() {
        let f1 = frame(800, 600, 1.0);
        let f2 = frame(1600, 1200, 2.0);
        assert_eq!(f2.search.map(|v| v / 2), f1.search);
        assert!(f1.panel[0] > f1.pages[0] + f1.pages[2]);
        let (r, total) = rows(600, 16, &[0, 2, 1], 1.0);
        assert_eq!(r.len(), 3);
        assert!(r[1].title[1] > r[0].title[1]);
        assert!(r[2].title[1] >= r[1].help[1] + r[1].help[3]);
        assert!(total >= r[2].help[1] + r[2].help[3]);
        for x in &r {
            assert!(x.reset[0] + x.reset[2] <= 600, "{x:?}");
            assert!(x.control[0] >= x.title[0] + x.title[2]);
        }
    }
}
