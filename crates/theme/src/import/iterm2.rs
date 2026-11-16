//! iTerm2 `.itermcolors`.
//!
//! Source: the file is an XML property list (Apple's `PropertyList-1.0`
//! DTD) whose top-level `dict` maps iTerm2's colour preset key names to
//! colour dictionaries. Key names as iTerm2 documents and writes them
//! (iTerm2 documentation, "Colors" preferences and colour presets;
//! spec section 9.4): `Ansi 0 Color` .. `Ansi 15 Color`, `Background
//! Color`, `Foreground Color`, `Cursor Color`, `Cursor Text Color`,
//! `Selection Color`, `Selected Text Color`; each colour dictionary has
//! `Red Component`, `Green Component`, `Blue Component` (0 to 1),
//! optional `Alpha Component` and `Color Space`. Presets that differ
//! between light and dark mode suffix the key with ` (Dark)` or
//! ` (Light)`.
//!
//! Choices (ours): components outside 0..1 are clamped, and colour
//! spaces other than sRGB (`Calibrated`, `P3`, ...) are read as if they
//! were sRGB and noted in the unmapped list (spec section 9.4). A plain
//! key wins over its ` (Dark)` form; ` (Dark)` is used when the plain key
//! is absent; ` (Light)` keys are listed as not mapped.

use super::Builder;
use super::plist::{self, Value};
use crate::{Rgb, ThemeError};

pub(super) fn import(text: &str) -> Result<Builder, ThemeError> {
    let doc = plist::parse(text).map_err(ThemeError::Invalid)?;
    let Value::Dict(entries) = doc else {
        return Err(ThemeError::Invalid(
            "the property list does not hold a dictionary".into(),
        ));
    };
    let mut b = Builder::default();
    // Plain keys first, then `(Dark)` ones only where no plain key set the
    // slot.
    let mut set: Vec<String> = Vec::new();
    for pass in 0..2 {
        for (key, value) in &entries {
            let (base, suffix) = match key.strip_suffix(" (Dark)") {
                Some(base) => (base, "dark"),
                None => match key.strip_suffix(" (Light)") {
                    Some(base) => (base, "light"),
                    None => (key.as_str(), ""),
                },
            };
            let wanted = if pass == 0 { "" } else { "dark" };
            if suffix != wanted {
                if pass == 0 && suffix == "light" {
                    b.unmapped(format!("`{key}`: light-mode colours are not imported"));
                }
                continue;
            }
            let mapped = slot(base);
            if mapped.is_none() {
                if pass == 0 || !set.iter().any(|s| s == base) {
                    b.unmapped(format!("`{key}` is not a theme colour"));
                }
                continue;
            }
            if pass == 1 && set.iter().any(|s| s == base) {
                continue;
            }
            let Some(rgb) = color(value, key, &mut b) else {
                continue;
            };
            match mapped {
                Some(Slot::Palette(i)) => b.palette(i, rgb),
                Some(Slot::Key(k)) => {
                    if let Some(s) = b.colors.slot(k) {
                        *s = Some(rgb);
                    }
                }
                None => {}
            }
            set.push(base.to_owned());
        }
    }
    b.check()
}

enum Slot {
    Palette(usize),
    Key(&'static str),
}

fn slot(key: &str) -> Option<Slot> {
    if let Some(n) = key
        .strip_prefix("Ansi ")
        .and_then(|r| r.strip_suffix(" Color"))
    {
        return n
            .parse::<usize>()
            .ok()
            .filter(|&i| i < 16 && n.bytes().all(|b| b.is_ascii_digit()))
            .map(Slot::Palette);
    }
    Some(Slot::Key(match key {
        "Background Color" => "background",
        "Foreground Color" => "foreground",
        "Cursor Color" => "cursor",
        "Cursor Text Color" => "cursor_text",
        "Selection Color" => "selection_background",
        "Selected Text Color" => "selection_foreground",
        _ => return None,
    }))
}

fn color(v: &Value, key: &str, b: &mut Builder) -> Option<Rgb> {
    let Value::Dict(d) = v else {
        b.unmapped(format!("`{key}` is not a colour dictionary"));
        return None;
    };
    let comp = |name: &str| {
        d.iter()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| match v {
                Value::Real(f) => Some(*f),
                Value::Integer(i) => Some(*i as f64),
                _ => None,
            })
    };
    let (Some(r), Some(g), Some(bl)) = (
        comp("Red Component"),
        comp("Green Component"),
        comp("Blue Component"),
    ) else {
        b.unmapped(format!("`{key}` lacks a red, green or blue component"));
        return None;
    };
    if let Some((_, Value::String(space))) = d.iter().find(|(k, _)| k == "Color Space")
        && !space.eq_ignore_ascii_case("sRGB")
    {
        b.unmapped(format!("`{key}`: colour space \"{space}\" read as sRGB"));
    }
    let to8 = |f: f64| {
        if f.is_nan() {
            0
        } else {
            // Clamped to 0..=255 before the cast.
            (f.clamp(0.0, 1.0) * 255.0).round() as u8
        }
    };
    Some(Rgb(to8(r), to8(g), to8(bl)))
}
