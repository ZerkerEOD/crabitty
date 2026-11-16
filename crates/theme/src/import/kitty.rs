//! kitty colour schemes and `.conf` files.
//!
//! Source: kitty documentation, "kitty.conf" (<https://sw.kovidgoyal.net/kitty/conf/>):
//! one `name value` per line separated by white space, `#` starts a
//! comment line, colour options `foreground`, `background`, `cursor`,
//! `cursor_text_color`, `selection_foreground`, `selection_background`
//! and `color0` .. `color255`; colours as `#rgb`, `#rrggbb` (also
//! `rgb:` forms and X11 names, which we list as not mapped); `none` for
//! the cursor text and selection colours means "use the cell's colours",
//! which is our unset. Theme metadata comes from the kitty-themes
//! convention of `## name:`, `## author:`, `## license:` comment lines
//! (kitty documentation, "kitten themes", "Contributing new themes").
//! `include` and every other directive are listed as not mapped and never
//! followed.

use super::{Builder, hex_color};
use crate::ThemeError;

/// Most lines read.
const MAX_LINES: usize = 10_000;

pub(super) fn import(text: &str) -> Result<Builder, ThemeError> {
    let mut b = Builder::default();
    for (n, raw) in text.lines().take(MAX_LINES).enumerate() {
        let line = n + 1;
        let l = raw.trim();
        if let Some(meta) = l.strip_prefix("##") {
            if let Some((k, v)) = meta.split_once(':') {
                let v = v.trim().to_owned();
                match k.trim() {
                    "name" => b.name = Some(v),
                    "author" => b.author = Some(v),
                    "license" => b.license = Some(v),
                    _ => {}
                }
            }
            continue;
        }
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (key, value) = match l.split_once(char::is_whitespace) {
            Some((k, v)) => (k, v.trim()),
            None => (l, ""),
        };
        if let Some(i) = key.strip_prefix("color") {
            match i.parse::<usize>() {
                Ok(i) if i <= 255 && i.to_string() == key[5..] => match hex_color(value, false) {
                    Some(c) => b.palette(i, c),
                    None => b.unmapped(format!("line {line}: `{key} {value}` is not a hex colour")),
                },
                _ => b.unmapped(format!("line {line}: `{key}` is not a colour of ours")),
            }
            continue;
        }
        let slot = match key {
            "foreground" => "foreground",
            "background" => "background",
            "cursor" => "cursor",
            "cursor_text_color" => "cursor_text",
            "selection_foreground" => "selection_foreground",
            "selection_background" => "selection_background",
            "include" | "globinclude" | "envinclude" | "geninclude" => {
                b.unmapped(format!("line {line}: `{key}` is not followed"));
                continue;
            }
            other => {
                b.unmapped(format!("line {line}: `{other}` is not a theme colour"));
                continue;
            }
        };
        if value == "none" {
            continue;
        }
        match hex_color(value, false) {
            Some(c) => {
                if let Some(s) = b.colors.slot(slot) {
                    *s = Some(c);
                }
            }
            None => b.unmapped(format!("line {line}: `{key} {value}` is not a hex colour")),
        }
    }
    b.check()
}
