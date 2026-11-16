//! Ghostty theme files.
//!
//! Source: Ghostty configuration reference
//! (<https://ghostty.org/docs/config/reference>) and its syntax page
//! (<https://ghostty.org/docs/config>): one `key = value` per line, lines
//! starting with `#` are comments, values may be quoted, a later line
//! replaces an earlier one. Colour keys used here: `background`,
//! `foreground`, `cursor-color`, `cursor-text`, `selection-background`,
//! `selection-foreground`, and `palette = N=COLOR` (N 0 to 255). Colours
//! are hex with or without `#` (or an X11 colour name, which we do not
//! map and list as not mapped). Every other key is listed as not mapped;
//! `config-file` is never followed.

use super::{Builder, hex_color};
use crate::ThemeError;

/// Most lines read.
const MAX_LINES: usize = 10_000;

pub(super) fn import(text: &str) -> Result<Builder, ThemeError> {
    let mut b = Builder::default();
    for (n, raw) in text.lines().take(MAX_LINES).enumerate() {
        let line = n + 1;
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((key, value)) = l.split_once('=') else {
            b.unmapped(format!("line {line}: not `key = value`"));
            continue;
        };
        let key = key.trim();
        let value = unquote(value.trim());
        if key == "palette" {
            let parsed = value.split_once('=').and_then(|(i, c)| {
                let i = i.trim();
                let idx = i
                    .parse::<usize>()
                    .ok()
                    .filter(|_| i.bytes().all(|b| b.is_ascii_digit()))?;
                Some((idx, c.trim()))
            });
            match parsed {
                Some((i, c)) if i <= 255 => match hex_color(c, true) {
                    Some(rgb) => b.palette(i, rgb),
                    None => b.unmapped(format!(
                        "line {line}: palette {i} = `{c}` is not a hex colour"
                    )),
                },
                _ => b.unmapped(format!(
                    "line {line}: `palette = {value}` is not N=COLOR with N 0 to 255"
                )),
            }
            continue;
        }
        let slot = match key {
            "background" => "background",
            "foreground" => "foreground",
            "cursor-color" => "cursor",
            "cursor-text" => "cursor_text",
            "selection-background" => "selection_background",
            "selection-foreground" => "selection_foreground",
            other => {
                b.unmapped(format!("line {line}: `{other}` is not a theme colour"));
                continue;
            }
        };
        match hex_color(value, true) {
            Some(rgb) => {
                if let Some(s) = b.colors.slot(slot) {
                    *s = Some(rgb);
                }
            }
            None => b.unmapped(format!(
                "line {line}: `{key} = {value}` is not a hex colour"
            )),
        }
    }
    b.check()
}

fn unquote(v: &str) -> &str {
    v.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(v)
}
