//! A pane's screen as JSON, the one form `capture --json` and `stream`
//! share: the rows (with `ansi` when colours were asked for), the rows of
//! history, the cursor, the size, whether the alternate screen shows, and
//! the modes the pane's program set. Both commands print a
//! [`ScreenPart`] through [`part_fields`], so their keys cannot drift
//! apart.
//!
//! Everything in the rows is terminal text, which a program in the pane
//! controls: the caller lists [`UNTRUSTED`] in its `untrusted` array and
//! writes the line with `control::print_json`, which keeps the value whole
//! for a JSON reader and harmless on a terminal.

use crabitty_session_proto::automation::{PaneModes, ScreenPart, StyledRow};

/// The paths of terminal text among the keys of [`part_fields`].
#[allow(dead_code)] // `capture` and `stream` use it
pub(crate) const UNTRUSTED: &[&str] = &["rows", "history"];

/// Rows as an array of `{"text", "wrapped"}`, each with `"ansi"` when the
/// row carries it.
#[allow(dead_code)] // `capture` and `stream` use it
pub(crate) fn rows_json(rows: &[StyledRow]) -> serde_json::Value {
    serde_json::Value::Array(
        rows.iter()
            .map(|r| {
                let mut o = serde_json::Map::new();
                o.insert("text".into(), r.text.as_str().into());
                o.insert("wrapped".into(), r.wrapped.into());
                if let Some(a) = &r.ansi {
                    o.insert("ansi".into(), a.as_str().into());
                }
                serde_json::Value::Object(o)
            })
            .collect(),
    )
}

/// The modes as an object with one key for each mode.
#[allow(dead_code)] // `capture` and `stream` use it
pub(crate) fn modes_json(m: &PaneModes) -> serde_json::Value {
    serde_json::json!({
        "app_cursor": m.app_cursor,
        "app_keypad": m.app_keypad,
        "bracketed_paste": m.bracketed_paste,
        "cursor_visible": m.cursor_visible,
        "kitty_flags": m.kitty_flags,
        "modify_other_keys": m.modify_other_keys,
        "mouse": m.mouse.name(),
        "focus_reporting": m.focus_reporting,
    })
}

/// The keys of a screen: `rows`, `cursor` (`screen_row`, counted from the
/// top of the active screen, and `col`), `size`, `alt_screen`, `modes`,
/// and `history` when `history` is set (also when it holds no row, so a
/// reader that asked for history always finds the key).
#[allow(dead_code)] // `capture` and `stream` use it
pub(crate) fn part_fields(
    part: &ScreenPart,
    history: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut o = serde_json::Map::new();
    o.insert("rows".into(), rows_json(&part.rows));
    if history {
        o.insert("history".into(), rows_json(&part.history));
    }
    o.insert(
        "cursor".into(),
        serde_json::json!({ "screen_row": part.cursor.0, "col": part.cursor.1 }),
    );
    o.insert(
        "size".into(),
        serde_json::json!({ "cols": part.size.0, "rows": part.size.1 }),
    );
    o.insert("alt_screen".into(), part.alt_screen.into());
    o.insert("modes".into(), modes_json(&part.modes));
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_session_proto::automation::MouseMode;

    fn row(text: &str, ansi: Option<&str>) -> StyledRow {
        StyledRow {
            text: text.into(),
            wrapped: false,
            ansi: ansi.map(str::to_owned),
        }
    }

    #[test]
    fn a_screen_has_the_keys_of_a_capture_and_history_only_when_asked() {
        let part = ScreenPart {
            rows: vec![row("a", Some("\u{1b}[0;31ma\u{1b}[m")), row("", None)],
            history: vec![row("old", None)],
            cursor: (1, 2),
            size: (80, 24),
            alt_screen: true,
            modes: PaneModes {
                app_cursor: true,
                mouse: MouseMode::Button,
                ..PaneModes::default()
            },
        };
        let with = serde_json::Value::Object(part_fields(&part, true));
        assert_eq!(
            with,
            serde_json::json!({
                "rows": [
                    {"text": "a", "wrapped": false, "ansi": "\u{1b}[0;31ma\u{1b}[m"},
                    {"text": "", "wrapped": false},
                ],
                "history": [{"text": "old", "wrapped": false}],
                "cursor": {"screen_row": 1, "col": 2},
                "size": {"cols": 80, "rows": 24},
                "alt_screen": true,
                "modes": {
                    "app_cursor": true,
                    "app_keypad": false,
                    "bracketed_paste": false,
                    "cursor_visible": false,
                    "kitty_flags": 0,
                    "modify_other_keys": 0,
                    "mouse": "button",
                    "focus_reporting": false,
                },
            })
        );
        let without = part_fields(&part, false);
        assert!(!without.contains_key("history"));
        assert_eq!(UNTRUSTED, ["rows", "history"]);
    }
}
