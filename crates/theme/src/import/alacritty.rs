//! Alacritty colour schemes (TOML).
//!
//! Source: Alacritty configuration reference, `alacritty(5)`
//! (<https://alacritty.org/config-alacritty.html>), section "colors":
//! `[colors.primary]` `foreground`, `background`; `[colors.cursor]`
//! `text`, `cursor`; `[colors.selection]` `text`, `background`;
//! `[colors.normal]` and `[colors.bright]` with `black`, `red`, `green`,
//! `yellow`, `blue`, `magenta`, `cyan`, `white`. Colours are `"#RRGGBB"`
//! or `"0xRRGGBB"`; the cursor and selection colours may also be
//! `CellForeground` / `CellBackground`, which we list as not mapped
//! (our unset is close, but not the same for the cursor). Everything
//! else (`dim`, `indexed_colors`, `vi_mode_cursor`, `search`, hints,
//! and every non-colour section of a full config) is listed as not mapped;
//! `general.import` is never followed. The retired YAML form is not read.

use super::Builder;
use crate::{Rgb, ThemeError};

const NAMES: [&str; 8] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
];

pub(super) fn import(text: &str) -> Result<Builder, ThemeError> {
    let doc: toml::Table = toml::from_str(text).map_err(|e| {
        let at = e
            .span()
            .map(|s| crate::format::line_col(text, s.start))
            .map_or_else(String::new, |(l, c)| format!("{l}:{c}: "));
        ThemeError::Invalid(format!(
            "{at}invalid TOML: {}",
            crate::format::clip(e.message().trim_end())
        ))
    })?;
    let mut b = Builder::default();
    for (key, value) in &doc {
        if key != "colors" {
            b.unmapped(format!("`{key}` is not a colour setting"));
            continue;
        }
        let Some(colors) = value.as_table() else {
            b.unmapped("`colors` is not a table");
            continue;
        };
        for (section, v) in colors {
            let Some(t) = v.as_table() else {
                b.unmapped(format!("`colors.{section}` is not a theme colour"));
                continue;
            };
            match section.as_str() {
                "primary" => pairs(
                    &mut b,
                    section,
                    t,
                    &[("foreground", "foreground"), ("background", "background")],
                ),
                "cursor" => pairs(
                    &mut b,
                    section,
                    t,
                    &[("text", "cursor_text"), ("cursor", "cursor")],
                ),
                "selection" => pairs(
                    &mut b,
                    section,
                    t,
                    &[
                        ("text", "selection_foreground"),
                        ("background", "selection_background"),
                    ],
                ),
                "normal" | "bright" => {
                    let base = if section == "normal" { 0 } else { 8 };
                    for (k, v) in t {
                        match NAMES.iter().position(|n| n == k) {
                            Some(i) => {
                                if let Some(c) = color(&mut b, section, k, v) {
                                    b.palette(base + i, c);
                                }
                            }
                            None => {
                                b.unmapped(format!("`colors.{section}.{k}` is not a theme colour"))
                            }
                        }
                    }
                }
                other => b.unmapped(format!("`colors.{other}` is not a theme colour")),
            }
        }
    }
    b.check()
}

fn pairs(b: &mut Builder, section: &str, t: &toml::Table, map: &[(&str, &'static str)]) {
    for (k, v) in t {
        match map.iter().find(|(name, _)| name == k) {
            Some((_, slot)) => {
                if let Some(c) = color(b, section, k, v)
                    && let Some(s) = b.colors.slot(slot)
                {
                    *s = Some(c);
                }
            }
            None => b.unmapped(format!("`colors.{section}.{k}` is not a theme colour")),
        }
    }
}

fn color(b: &mut Builder, section: &str, key: &str, v: &toml::Value) -> Option<Rgb> {
    let Some(s) = v.as_str() else {
        b.unmapped(format!("`colors.{section}.{key}` is not a string"));
        return None;
    };
    let hex = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix("0x"))
        .or_else(|| s.strip_prefix("0X"));
    let c = hex.filter(|h| h.len() == 6).and_then(Rgb::from_hex_digits);
    if c.is_none() {
        b.unmapped(format!("`colors.{section}.{key} = \"{s}\"` is not mapped"));
    }
    c
}
