//! Colour arithmetic: hex parsing and printing, WCAG 2.x relative luminance
//! and contrast ratio, and the mixing used to derive chrome colours.
//!
//! Luminance and contrast follow WCAG 2.2, "relative luminance" and
//! "contrast ratio" (<https://www.w3.org/TR/WCAG22/#dfn-relative-luminance>):
//! sRGB channels linearised with the 0.04045 threshold, weights 0.2126,
//! 0.7152 and 0.0722, ratio `(L1 + 0.05) / (L2 + 0.05)`.

use crate::Rgb;

impl Rgb {
    /// Parses `#rrggbb` (the only form our theme format accepts).
    pub fn from_hex(s: &str) -> Option<Self> {
        let hex = s.strip_prefix('#')?;
        Self::from_hex_digits(hex)
    }

    /// Parses six hex digits without a prefix, or three (`abc` = `aabbcc`).
    /// Importers use this for formats that write colours without `#` or
    /// with another prefix.
    pub fn from_hex_digits(hex: &str) -> Option<Self> {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let digit = |i: usize| u8::from_str_radix(&hex[i..=i], 16).ok();
        let pair = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        match hex.len() {
            6 => Some(Self(pair(0)?, pair(2)?, pair(4)?)),
            3 => Some(Self(digit(0)? * 17, digit(1)? * 17, digit(2)? * 17)),
            _ => None,
        }
    }

    /// `#rrggbb`, lower case.
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }

    /// WCAG 2.x relative luminance, 0 (black) to 1 (white).
    pub fn relative_luminance(self) -> f64 {
        fn lin(c: u8) -> f64 {
            let s = f64::from(c) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * lin(self.0) + 0.7152 * lin(self.1) + 0.0722 * lin(self.2)
    }

    /// `self` moved towards `other` by `t` (0 = self, 1 = other), per
    /// channel in sRGB.
    pub fn mix(self, other: Rgb, t: f64) -> Rgb {
        let t = t.clamp(0.0, 1.0);
        let m = |a: u8, b: u8| {
            let v = f64::from(a) + (f64::from(b) - f64::from(a)) * t;
            // In 0..=255 by construction.
            v.round().clamp(0.0, 255.0) as u8
        };
        Rgb(m(self.0, other.0), m(self.1, other.1), m(self.2, other.2))
    }
}

/// WCAG 2.x contrast ratio between two colours, 1 to 21.
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (a.relative_luminance(), b.relative_luminance());
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// The xterm system colours 0 to 15 (the Phase 2 defaults; also the
/// fallback for palette entries a theme does not set, in previews).
pub const XTERM_16: [Rgb; 16] = [
    Rgb(0x00, 0x00, 0x00),
    Rgb(0xcd, 0x00, 0x00),
    Rgb(0x00, 0xcd, 0x00),
    Rgb(0xcd, 0xcd, 0x00),
    Rgb(0x00, 0x00, 0xee),
    Rgb(0xcd, 0x00, 0xcd),
    Rgb(0x00, 0xcd, 0xcd),
    Rgb(0xe5, 0xe5, 0xe5),
    Rgb(0x7f, 0x7f, 0x7f),
    Rgb(0xff, 0x00, 0x00),
    Rgb(0x00, 0xff, 0x00),
    Rgb(0xff, 0xff, 0x00),
    Rgb(0x5c, 0x5c, 0xff),
    Rgb(0xff, 0x00, 0xff),
    Rgb(0x00, 0xff, 0xff),
    Rgb(0xff, 0xff, 0xff),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_forms() {
        assert_eq!(Rgb::from_hex("#b3001B"), Some(Rgb(0xb3, 0, 0x1b)));
        assert_eq!(Rgb::from_hex("b3001b"), None);
        assert_eq!(Rgb::from_hex("#b3001"), None);
        assert_eq!(Rgb::from_hex("#gg0000"), None);
        assert_eq!(Rgb::from_hex("#+10000"), None, "sign is not a digit");
        assert_eq!(Rgb::from_hex("#é0000"), None);
        assert_eq!(Rgb::from_hex_digits("fa0"), Some(Rgb(0xff, 0xaa, 0)));
        assert_eq!(Rgb(0xb3, 0, 0x1b).to_hex(), "#b3001b");
    }

    #[test]
    fn wcag_reference_values() {
        assert!((contrast_ratio(Rgb(0, 0, 0), Rgb(255, 255, 255)) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio(Rgb(9, 9, 9), Rgb(9, 9, 9)) - 1.0).abs() < 1e-9);
        // #767676 on white is the well-known 4.54:1 grey.
        let r = contrast_ratio(Rgb(0x76, 0x76, 0x76), Rgb(255, 255, 255));
        assert!((r - 4.54).abs() < 0.01, "{r}");
    }

    #[test]
    fn mix_ends() {
        let a = Rgb(0, 100, 200);
        let b = Rgb(200, 100, 0);
        assert_eq!(a.mix(b, 0.0), a);
        assert_eq!(a.mix(b, 1.0), b);
        assert_eq!(a.mix(b, 0.5), Rgb(100, 100, 100));
    }
}
