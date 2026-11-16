//! `#rrggbb` colour values.

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

/// An sRGB colour written as `"#rrggbb"` in TOML.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ColorValue {
    /// Red.
    pub r: u8,
    /// Green.
    pub g: u8,
    /// Blue.
    pub b: u8,
}

impl ColorValue {
    /// Builds a colour.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// A string that is not `#rrggbb`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidColor(pub String);

impl fmt::Display for InvalidColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected a colour like \"#1e1e2e\", found {:?}", self.0)
    }
}

impl std::error::Error for InvalidColor {}

impl TryFrom<String> for ColorValue {
    type Error = InvalidColor;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        let hex = s.strip_prefix('#').filter(|h| h.len() == 6 && h.is_ascii());
        let Some(hex) = hex else {
            return Err(InvalidColor(s));
        };
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16);
        match (byte(0), byte(2), byte(4)) {
            (Ok(r), Ok(g), Ok(b)) => Ok(Self { r, g, b }),
            _ => Err(InvalidColor(s)),
        }
    }
}

impl From<ColorValue> for String {
    fn from(c: ColorValue) -> Self {
        format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
    }
}

impl JsonSchema for ColorValue {
    fn schema_name() -> Cow<'static, str> {
        "Color".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^#[0-9a-fA-F]{6}$",
            "description": "An sRGB colour, #rrggbb."
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_print() {
        let c = ColorValue::try_from("#1E1e2f".to_string()).unwrap();
        assert_eq!(c, ColorValue::new(0x1e, 0x1e, 0x2f));
        assert_eq!(String::from(c), "#1e1e2f");
        for bad in ["1e1e2e", "#1e1e2", "#1e1e2ez", "#ééé", ""] {
            assert!(ColorValue::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }
}
