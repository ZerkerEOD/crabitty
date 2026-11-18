//! Value types of the Phase 5 tables (`docs/specs/remote-sessions.md`
//! section 21): durations (`"15s"`), byte sizes (`"4MiB"`) and the
//! three-state capability override (`"auto" | true | false`); and the
//! scrollback limits, a line count or a size that may also be
//! `"unlimited"` ([`LineLimit`], [`MemoryLimit`]).
//!
//! In TOML (and every human-readable format) a duration and a size are
//! strings in one canonical spelling; in the startup snapshot (postcard)
//! they are plain integers.

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Longest duration or size string accepted, in bytes.
const MAX_TEXT: usize = 32;
/// Most digits in a duration or size.
const MAX_DIGITS: usize = 12;

/// Splits `"15s"` into `(15, "s")`.
fn number_and_unit(s: &str) -> Option<(u64, &str)> {
    if s.is_empty() || s.len() > MAX_TEXT {
        return None;
    }
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > MAX_DIGITS {
        return None;
    }
    let n = s[..digits].parse::<u64>().ok()?;
    Some((n, &s[digits..]))
}

// ------------------------------------------------------------ duration

/// A duration: a whole number and one unit, `ms`, `s`, `m` or `h`, with no
/// space (`"500ms"`, `"15s"`, `"2m"`, `"1h"`). Written back as seconds when
/// whole (`"120s"`), else milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Duration {
    ms: u64,
}

impl Duration {
    /// Zero.
    pub const ZERO: Self = Self { ms: 0 };

    /// `ms` milliseconds.
    pub const fn from_millis(ms: u64) -> Self {
        Self { ms }
    }

    /// `s` seconds (saturating).
    pub const fn from_secs(s: u64) -> Self {
        Self {
            ms: s.saturating_mul(1000),
        }
    }

    /// In milliseconds.
    pub const fn as_millis(self) -> u64 {
        self.ms
    }

    /// In whole seconds (rounded down).
    pub const fn as_secs(self) -> u64 {
        self.ms / 1000
    }

    /// Whether it is zero (several keys use `"0s"` for "never" or "off").
    pub const fn is_zero(self) -> bool {
        self.ms == 0
    }

    /// As a standard duration.
    pub const fn as_std(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.ms)
    }

    /// Parses the syntax above.
    pub fn parse(s: &str) -> Result<Self, String> {
        let bad = || {
            format!(
                "expected a duration like \"500ms\", \"15s\", \"2m\" or \"1h\", found \"{}\"",
                clip(s)
            )
        };
        let (n, unit) = number_and_unit(s).ok_or_else(bad)?;
        let factor = match unit {
            "ms" => 1,
            "s" => 1000,
            "m" => 60_000,
            "h" => 3_600_000,
            _ => return Err(bad()),
        };
        n.checked_mul(factor).map(Self::from_millis).ok_or_else(bad)
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ms.is_multiple_of(1000) {
            write!(f, "{}s", self.ms / 1000)
        } else {
            write!(f, "{}ms", self.ms)
        }
    }
}

impl Serialize for Duration {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            s.collect_str(self)
        } else {
            s.serialize_u64(self.ms)
        }
    }
}

impl<'de> Deserialize<'de> for Duration {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if d.is_human_readable() {
            let s = Cow::<str>::deserialize(d)?;
            Self::parse(&s).map_err(D::Error::custom)
        } else {
            u64::deserialize(d).map(Self::from_millis)
        }
    }
}

impl JsonSchema for Duration {
    fn schema_name() -> Cow<'static, str> {
        "Duration".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "A duration: a whole number and a unit, ms, s, m or h (\"500ms\", \"15s\", \"2m\", \"1h\").",
            "pattern": "^[0-9]{1,12}(ms|s|m|h)$"
        })
    }
}

// ------------------------------------------------------------ byte size

/// A size in bytes: a whole number and one unit, `B`, `KiB`, `MiB` or
/// `GiB`, with no space (`"4MiB"`). Written back in the largest unit that
/// divides it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize {
    bytes: u64,
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

impl ByteSize {
    /// `bytes` bytes.
    pub const fn from_bytes(bytes: u64) -> Self {
        Self { bytes }
    }

    /// `n` KiB (saturating).
    pub const fn kib(n: u64) -> Self {
        Self::from_bytes(n.saturating_mul(KIB))
    }

    /// `n` MiB (saturating).
    pub const fn mib(n: u64) -> Self {
        Self::from_bytes(n.saturating_mul(MIB))
    }

    /// `n` GiB (saturating).
    pub const fn gib(n: u64) -> Self {
        Self::from_bytes(n.saturating_mul(GIB))
    }

    /// In bytes.
    pub const fn as_bytes(self) -> u64 {
        self.bytes
    }

    /// In bytes, as `usize` (saturating on 32-bit targets).
    pub fn as_usize(self) -> usize {
        usize::try_from(self.bytes).unwrap_or(usize::MAX)
    }

    /// Parses the syntax above.
    pub fn parse(s: &str) -> Result<Self, String> {
        let bad = || {
            format!(
                "expected a size like \"512KiB\", \"4MiB\" or \"1GiB\", found \"{}\"",
                clip(s)
            )
        };
        let (n, unit) = number_and_unit(s).ok_or_else(bad)?;
        let factor = match unit {
            "B" => 1,
            "KiB" => KIB,
            "MiB" => MIB,
            "GiB" => GIB,
            _ => return Err(bad()),
        };
        n.checked_mul(factor).map(Self::from_bytes).ok_or_else(bad)
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.bytes;
        for (unit, factor) in [("GiB", GIB), ("MiB", MIB), ("KiB", KIB)] {
            if b != 0 && b.is_multiple_of(factor) {
                return write!(f, "{}{unit}", b / factor);
            }
        }
        write!(f, "{b}B")
    }
}

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            s.collect_str(self)
        } else {
            s.serialize_u64(self.bytes)
        }
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if d.is_human_readable() {
            let s = Cow::<str>::deserialize(d)?;
            Self::parse(&s).map_err(D::Error::custom)
        } else {
            u64::deserialize(d).map(Self::from_bytes)
        }
    }
}

impl JsonSchema for ByteSize {
    fn schema_name() -> Cow<'static, str> {
        "ByteSize".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "A size: a whole number and a unit, B, KiB, MiB or GiB (\"512KiB\", \"4MiB\", \"1GiB\").",
            "pattern": "^[0-9]{1,12}(B|KiB|MiB|GiB)$"
        })
    }
}

// ------------------------------------------------------------ capability

/// A capability override of the in-terminal client (`[client.caps]`,
/// spec 9.2): `"auto"` detects, `true` forces it on, `false` off. The
/// strings `"true"` and `"false"` are accepted too (the settings screen
/// writes them), and are what is written back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Cap {
    /// Detected from the outer terminal's answers.
    #[default]
    Auto,
    /// Forced on.
    On,
    /// Forced off.
    Off,
}

impl Cap {
    /// The written form: `"auto"`, `"true"` or `"false"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "true",
            Self::Off => "false",
        }
    }

    /// The value, or `None` for `Auto` (detect).
    pub const fn forced(self) -> Option<bool> {
        match self {
            Self::Auto => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }

    /// From the written form (`"auto"`, `"true"`, `"false"`).
    pub fn from_str_value(s: &str) -> Option<Self> {
        Some(match s {
            "auto" => Self::Auto,
            "true" => Self::On,
            "false" => Self::Off,
            _ => return None,
        })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CapText<'a> {
    Bool(bool),
    #[serde(borrow)]
    Text(Cow<'a, str>),
}

impl Serialize for Cap {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            s.serialize_str(self.as_str())
        } else {
            s.serialize_u8(match self {
                Self::Auto => 0,
                Self::On => 1,
                Self::Off => 2,
            })
        }
    }
}

impl<'de> Deserialize<'de> for Cap {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if d.is_human_readable() {
            match CapText::deserialize(d)? {
                CapText::Bool(true) => Ok(Self::On),
                CapText::Bool(false) => Ok(Self::Off),
                CapText::Text(t) => Self::from_str_value(&t)
                    .ok_or_else(|| D::Error::custom("expected \"auto\", true or false")),
            }
        } else {
            match u8::deserialize(d)? {
                0 => Ok(Self::Auto),
                1 => Ok(Self::On),
                2 => Ok(Self::Off),
                _ => Err(D::Error::custom("invalid capability value")),
            }
        }
    }
}

impl JsonSchema for Cap {
    fn schema_name() -> Cow<'static, str> {
        "Capability".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "\"auto\" detects the capability; true forces it on, false off.",
            "oneOf": [
                { "const": "auto", "description": "Detect it from the outer terminal." },
                { "const": "true", "description": "Forced on." },
                { "const": "false", "description": "Forced off." },
                { "type": "boolean", "description": "Forced on (true) or off (false)." }
            ]
        })
    }
}

// ------------------------------------------------------------ limits

/// The word that sets no limit, in [`LineLimit`] and [`MemoryLimit`].
pub const UNLIMITED: &str = "unlimited";

/// A number of lines, or no limit: in TOML a whole number from 0 to
/// 4294967295, or the string `"unlimited"` (written back as such). The
/// largest number means no limit too (it is the engine's own "no limit"
/// value), so every integer of the type has one meaning. In the startup
/// snapshot it is a plain `u32`, the layout the earlier `u32` field had.
///
/// Why a string beside integers rather than a sentinel such as `-1` or
/// `0`: `0` already means "no scrollback", a negative number reads as an
/// error, and a word says what it does; files that hold a number stay
/// valid unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineLimit(u32);

impl LineLimit {
    /// No limit.
    pub const UNLIMITED: Self = Self(u32::MAX);

    /// At most `n` lines (`u32::MAX` is no limit).
    pub const fn lines(n: u32) -> Self {
        Self(n)
    }

    /// The limit, or `None` for no limit.
    pub const fn get(self) -> Option<u32> {
        if self.is_unlimited() {
            None
        } else {
            Some(self.0)
        }
    }

    /// Whether there is no limit.
    pub const fn is_unlimited(self) -> bool {
        self.0 == u32::MAX
    }

    /// The engine's form: the count, `u32::MAX` for no limit (the engine's
    /// `UNLIMITED_SCROLLBACK_ROWS`).
    pub const fn as_engine_rows(self) -> u32 {
        self.0
    }
}

impl From<u32> for LineLimit {
    fn from(n: u32) -> Self {
        Self(n)
    }
}

impl fmt::Display for LineLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.get() {
            Some(n) => write!(f, "{n}"),
            None => f.write_str(UNLIMITED),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CountText<'a> {
    Count(i64),
    #[serde(borrow)]
    Text(Cow<'a, str>),
}

impl Serialize for LineLimit {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if !s.is_human_readable() {
            return s.serialize_u32(self.0);
        }
        match self.get() {
            Some(n) => s.serialize_u32(n),
            None => s.serialize_str(UNLIMITED),
        }
    }
}

impl<'de> Deserialize<'de> for LineLimit {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if !d.is_human_readable() {
            return u32::deserialize(d).map(Self);
        }
        match CountText::deserialize(d)? {
            CountText::Count(n) => u32::try_from(n)
                .map(Self)
                .map_err(|_| D::Error::custom("expected 0 to 4294967295 lines, or \"unlimited\"")),
            CountText::Text(t) if t == UNLIMITED => Ok(Self::UNLIMITED),
            CountText::Text(t) => Err(D::Error::custom(format!(
                "expected a number of lines or \"unlimited\", found \"{}\"",
                clip(&t)
            ))),
        }
    }
}

impl JsonSchema for LineLimit {
    fn schema_name() -> Cow<'static, str> {
        "LineLimit".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A number of lines, or \"unlimited\".",
            "anyOf": [
                { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                { "const": UNLIMITED }
            ]
        })
    }
}

/// A memory size, or no limit: in TOML a size string (`"128MiB"`, as
/// [`ByteSize`]) or `"unlimited"`. In the startup snapshot it is a plain
/// `u64` with `u64::MAX` for no limit (a size string cannot reach that
/// value: at most 12 digits).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MemoryLimit(u64);

impl MemoryLimit {
    /// No limit.
    pub const UNLIMITED: Self = Self(u64::MAX);

    /// At most `size`.
    pub const fn size(size: ByteSize) -> Self {
        Self(size.as_bytes())
    }

    /// The limit, or `None` for no limit.
    pub const fn get(self) -> Option<ByteSize> {
        if self.is_unlimited() {
            None
        } else {
            Some(ByteSize::from_bytes(self.0))
        }
    }

    /// Whether there is no limit.
    pub const fn is_unlimited(self) -> bool {
        self.0 == u64::MAX
    }

    /// The engine's form: bytes, `u64::MAX` for no limit (the engine's
    /// `UNLIMITED_SCROLLBACK_BYTES`).
    pub const fn as_engine_bytes(self) -> u64 {
        self.0
    }

    /// Parses a size string or `"unlimited"`.
    pub fn parse(s: &str) -> Result<Self, String> {
        if s == UNLIMITED {
            return Ok(Self::UNLIMITED);
        }
        ByteSize::parse(s).map(Self::size).map_err(|_| {
            format!(
                "expected a size like \"512MiB\" or \"2GiB\", or \"unlimited\", found \"{}\"",
                clip(s)
            )
        })
    }
}

impl fmt::Display for MemoryLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.get() {
            Some(b) => b.fmt(f),
            None => f.write_str(UNLIMITED),
        }
    }
}

impl Serialize for MemoryLimit {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            s.collect_str(self)
        } else {
            s.serialize_u64(self.0)
        }
    }
}

impl<'de> Deserialize<'de> for MemoryLimit {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if d.is_human_readable() {
            let s = Cow::<str>::deserialize(d)?;
            Self::parse(&s).map_err(D::Error::custom)
        } else {
            u64::deserialize(d).map(Self)
        }
    }
}

impl JsonSchema for MemoryLimit {
    fn schema_name() -> Cow<'static, str> {
        "MemoryLimit".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A size with a unit, B, KiB, MiB or GiB (\"512MiB\", \"2GiB\"), or \"unlimited\".",
            "anyOf": [
                { "type": "string", "pattern": "^[0-9]{1,12}(B|KiB|MiB|GiB)$" },
                { "const": UNLIMITED }
            ]
        })
    }
}

/// At most 40 characters of `s`, for messages.
fn clip(s: &str) -> String {
    let mut out: String = s.chars().take(40).collect();
    if s.chars().nth(40).is_some() {
        out.push('…');
    }
    out.escape_debug().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (text, ms) in [
            ("0s", 0),
            ("500ms", 500),
            ("15s", 15_000),
            ("2m", 120_000),
            ("1h", 3_600_000),
            ("1500ms", 1500),
        ] {
            assert_eq!(
                Duration::parse(text),
                Ok(Duration::from_millis(ms)),
                "{text}"
            );
        }
        for bad in [
            "",
            "s",
            "15",
            "15 s",
            " 15s",
            "15S",
            "1.5s",
            "-1s",
            "1d",
            "15sec",
            "1m30s",
            "9999999999999s",
            "+1s",
            "١s",
        ] {
            assert!(Duration::parse(bad).is_err(), "{bad:?}");
        }
        // Twelve digits of hours still fit (no overflow is possible).
        assert!(Duration::parse("999999999999h").is_ok());
        assert_eq!(Duration::from_millis(120_000).to_string(), "120s");
        assert_eq!(Duration::from_millis(1500).to_string(), "1500ms");
        assert_eq!(Duration::ZERO.to_string(), "0s");
    }

    #[test]
    fn sizes() {
        for (text, b) in [
            ("0B", 0),
            ("512KiB", 512 * KIB),
            ("4MiB", 4 * MIB),
            ("1GiB", GIB),
            ("100B", 100),
        ] {
            assert_eq!(ByteSize::parse(text), Ok(ByteSize::from_bytes(b)), "{text}");
        }
        for bad in [
            "", "4", "4 MiB", "4mib", "4MB", "4M", "1.5GiB", "-1B", "4TiB",
        ] {
            assert!(ByteSize::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(ByteSize::mib(4).to_string(), "4MiB");
        assert_eq!(ByteSize::from_bytes(1536 * KIB).to_string(), "1536KiB");
        assert_eq!(ByteSize::gib(1).to_string(), "1GiB");
        assert_eq!(ByteSize::from_bytes(7).to_string(), "7B");
        assert_eq!(ByteSize::from_bytes(0).to_string(), "0B");
    }

    #[test]
    fn display_parses_back() {
        for ms in [0, 1, 999, 1000, 60_000, 123_456] {
            let d = Duration::from_millis(ms);
            assert_eq!(Duration::parse(&d.to_string()), Ok(d));
        }
        for b in [0, 1, 1023, 1024, 3 * MIB, 5 * GIB + 1] {
            let s = ByteSize::from_bytes(b);
            assert_eq!(ByteSize::parse(&s.to_string()), Ok(s));
        }
    }

    #[test]
    fn snapshot_forms_round_trip() {
        let d = Duration::from_millis(1234);
        let b = postcard::to_stdvec(&d).unwrap();
        assert_eq!(postcard::from_bytes::<Duration>(&b).unwrap(), d);
        let s = ByteSize::gib(3);
        let b = postcard::to_stdvec(&s).unwrap();
        assert_eq!(postcard::from_bytes::<ByteSize>(&b).unwrap(), s);
        for c in [Cap::Auto, Cap::On, Cap::Off] {
            let b = postcard::to_stdvec(&c).unwrap();
            assert_eq!(postcard::from_bytes::<Cap>(&b).unwrap(), c);
        }
        assert!(postcard::from_bytes::<Cap>(&[3]).is_err());
    }

    #[test]
    fn limits_read_numbers_sizes_and_unlimited() {
        #[derive(Deserialize, Serialize)]
        struct T {
            lines: LineLimit,
            memory: MemoryLimit,
        }
        let t: T = toml::from_str("lines = 2500000\nmemory = \"6GiB\"").unwrap();
        assert_eq!(t.lines.get(), Some(2_500_000));
        assert_eq!(t.memory.get(), Some(ByteSize::gib(6)));
        let t: T = toml::from_str("lines = \"unlimited\"\nmemory = \"unlimited\"").unwrap();
        assert!(t.lines.is_unlimited() && t.memory.is_unlimited());
        assert_eq!(t.lines.as_engine_rows(), u32::MAX);
        assert_eq!(t.memory.as_engine_bytes(), u64::MAX);
        // Written back in the same forms.
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            r#"{"lines":"unlimited","memory":"unlimited"}"#
        );
        let t = T {
            lines: LineLimit::lines(10_000),
            memory: MemoryLimit::size(ByteSize::mib(128)),
        };
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            r#"{"lines":10000,"memory":"128MiB"}"#
        );
        // The largest count is the engine's "no limit" and reads as such.
        let t: T = toml::from_str("lines = 4294967295\nmemory = \"0B\"").unwrap();
        assert!(t.lines.is_unlimited());
        assert_eq!(t.memory.get(), Some(ByteSize::from_bytes(0)));
        for bad in [
            "lines = -1\nmemory = \"1MiB\"",
            "lines = 4294967296\nmemory = \"1MiB\"",
            "lines = \"lots\"\nmemory = \"1MiB\"",
            "lines = 1\nmemory = \"Unlimited\"",
            "lines = 1\nmemory = 1024",
        ] {
            assert!(toml::from_str::<T>(bad).is_err(), "{bad}");
        }
        // The snapshot forms are the plain integers.
        for l in [LineLimit::lines(7), LineLimit::UNLIMITED] {
            let b = postcard::to_stdvec(&l).unwrap();
            assert_eq!(b, postcard::to_stdvec(&l.as_engine_rows()).unwrap());
            assert_eq!(postcard::from_bytes::<LineLimit>(&b).unwrap(), l);
        }
        for m in [
            MemoryLimit::size(ByteSize::mib(128)),
            MemoryLimit::UNLIMITED,
        ] {
            let b = postcard::to_stdvec(&m).unwrap();
            assert_eq!(postcard::from_bytes::<MemoryLimit>(&b).unwrap(), m);
        }
    }

    #[test]
    fn caps_read_booleans_and_strings() {
        #[derive(Deserialize)]
        struct T {
            a: Cap,
            b: Cap,
            c: Cap,
            d: Cap,
        }
        let t: T = toml::from_str("a = true\nb = \"false\"\nc = \"auto\"\nd = false").unwrap();
        assert_eq!(
            (t.a, t.b, t.c, t.d),
            (Cap::On, Cap::Off, Cap::Auto, Cap::Off)
        );
        assert!(toml::from_str::<T>("a = \"yes\"\nb = 1\nc = 1\nd = 1").is_err());
        assert_eq!(Cap::On.forced(), Some(true));
        assert_eq!(Cap::Auto.forced(), None);
    }
}
