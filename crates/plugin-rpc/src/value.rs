//! The call payload encoding: the component-model value encoding as wRPC
//! defines it (ADR 0114, amendment 2026-11-16 "payload spike"), implemented
//! here without the wRPC crates. `WIRE.md` next to this crate's manifest is
//! the normative description; the golden fixtures under
//! `tests/fixtures/` pin it byte for byte.
//!
//! | WIT type | Bytes |
//! |---|---|
//! | `bool` | one byte, `0` or `1` (anything else is an error) |
//! | `u8` | one byte |
//! | `u16`, `u32`, `u64` | unsigned LEB128, at most 3, 5, 10 bytes |
//! | `s32`, `s64` | signed LEB128, at most 5, 10 bytes |
//! | `string` | `u32` byte length (LEB128), then UTF-8 |
//! | `list<T>` | `u32` element count (LEB128), then the elements |
//! | record, tuple | the fields in declaration order, nothing between |
//! | variant, enum | `u32` case index (LEB128), then the case payload if any |
//! | `option<T>` | byte `0` (none) or `1` then `T` |
//! | `result<T, E>` | byte `0` then `T` (if any) or `1` then `E` (if any) |
//!
//! Decoding never panics and never allocates more than the remaining input
//! justifies, so a hostile length cannot reserve memory.

use std::fmt;

/// A payload that does not decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueError(pub &'static str);

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad payload: {}", self.0)
    }
}

impl std::error::Error for ValueError {}

/// Reads values from a payload.
#[derive(Debug)]
pub struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Over `bytes`.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    /// Bytes not consumed yet.
    pub fn remaining(&self) -> usize {
        self.rest.len()
    }

    /// Fails unless everything was consumed.
    pub fn finish(&self) -> Result<(), ValueError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(ValueError("trailing bytes"))
        }
    }

    /// The next `n` bytes.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], ValueError> {
        let (a, b) = self
            .rest
            .split_at_checked(n)
            .ok_or(ValueError("truncated"))?;
        self.rest = b;
        Ok(a)
    }

    /// One raw byte.
    pub fn byte(&mut self) -> Result<u8, ValueError> {
        Ok(self.take(1)?[0])
    }

    /// Unsigned LEB128 of at most `max_bytes` bytes and `bits` bits.
    fn uleb(&mut self, bits: u32, max_bytes: usize) -> Result<u64, ValueError> {
        // At most 10 bytes of 7 bits: 70 bits fit a u128.
        let mut v: u128 = 0;
        for i in 0..max_bytes {
            let b = self.byte()?;
            v |= u128::from(b & 0x7f) << (7 * i as u32);
            if b & 0x80 == 0 {
                if v >> bits != 0 {
                    return Err(ValueError("integer overflow"));
                }
                return Ok(v as u64);
            }
        }
        Err(ValueError("integer too long"))
    }

    /// Signed LEB128 of at most `max_bytes` bytes and `bits` bits.
    fn sleb(&mut self, bits: u32, max_bytes: usize) -> Result<i64, ValueError> {
        let mut v: i128 = 0;
        for i in 0..max_bytes {
            let b = self.byte()?;
            let shift = 7 * i as u32;
            v |= i128::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                // Two's complement of the `used` bits read.
                let used = shift + 7;
                if b & 0x40 != 0 {
                    v -= 1i128 << used;
                }
                let min = -(1i128 << (bits - 1));
                let max = (1i128 << (bits - 1)) - 1;
                if v < min || v > max {
                    return Err(ValueError("integer overflow"));
                }
                return Ok(v as i64);
            }
        }
        Err(ValueError("integer too long"))
    }

    /// A `u16`.
    pub fn u16(&mut self) -> Result<u16, ValueError> {
        Ok(self.uleb(16, 3)? as u16)
    }

    /// A `u32`.
    pub fn u32(&mut self) -> Result<u32, ValueError> {
        Ok(self.uleb(32, 5)? as u32)
    }

    /// A `u64`.
    pub fn u64(&mut self) -> Result<u64, ValueError> {
        self.uleb(64, 10)
    }

    /// An `s32`.
    pub fn s32(&mut self) -> Result<i32, ValueError> {
        Ok(self.sleb(32, 5)? as i32)
    }

    /// An `s64`.
    pub fn s64(&mut self) -> Result<i64, ValueError> {
        self.sleb(64, 10)
    }

    /// A `bool`.
    pub fn bool(&mut self) -> Result<bool, ValueError> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ValueError("bool must be 0 or 1")),
        }
    }

    /// A list or string length, checked against the bytes left (each
    /// element takes at least `min_size` bytes).
    pub fn len(&mut self, min_size: usize) -> Result<usize, ValueError> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min_size.max(1)) > self.rest.len() && min_size > 0 {
            return Err(ValueError("length beyond the payload"));
        }
        Ok(n)
    }

    /// A `string`.
    pub fn string(&mut self) -> Result<String, ValueError> {
        let n = self.len(1)?;
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).map_err(|_| ValueError("string is not UTF-8"))
    }

    /// A `list<u8>`.
    pub fn bytes(&mut self) -> Result<Vec<u8>, ValueError> {
        let n = self.len(1)?;
        Ok(self.take(n)?.to_vec())
    }

    /// An `option` tag: `false` for none.
    pub fn option_tag(&mut self) -> Result<bool, ValueError> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ValueError("option tag must be 0 or 1")),
        }
    }

    /// A `result` tag: `true` for ok.
    pub fn result_tag(&mut self) -> Result<bool, ValueError> {
        match self.byte()? {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(ValueError("result tag must be 0 or 1")),
        }
    }

    /// A variant or enum case index, below `cases`.
    pub fn case(&mut self, cases: u32) -> Result<u32, ValueError> {
        let c = self.u32()?;
        if c >= cases {
            return Err(ValueError("unknown case"));
        }
        Ok(c)
    }
}

/// Appends values to a payload.
pub trait Writer {
    /// One raw byte.
    fn byte(&mut self, b: u8);
    /// Raw bytes.
    fn raw(&mut self, b: &[u8]);

    /// Unsigned LEB128.
    fn uleb(&mut self, mut v: u64) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.byte(b);
                return;
            }
            self.byte(b | 0x80);
        }
    }

    /// Signed LEB128.
    fn sleb(&mut self, mut v: i64) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
            if done {
                self.byte(b);
                return;
            }
            self.byte(b | 0x80);
        }
    }

    /// A `bool`.
    fn bool(&mut self, v: bool) {
        self.byte(u8::from(v));
    }

    /// A length (`u32` LEB128). Lengths over `u32::MAX` are a caller bug:
    /// every list the protocol carries is bounded far below.
    fn len(&mut self, n: usize) {
        self.uleb(n as u64);
    }

    /// A `string`.
    fn string(&mut self, s: &str) {
        self.len(s.len());
        self.raw(s.as_bytes());
    }

    /// A `list<u8>`.
    fn bytes(&mut self, b: &[u8]) {
        self.len(b.len());
        self.raw(b);
    }
}

impl Writer for Vec<u8> {
    fn byte(&mut self, b: u8) {
        self.push(b);
    }
    fn raw(&mut self, b: &[u8]) {
        self.extend_from_slice(b);
    }
}

/// A type with a WIT encoding.
pub trait Value: Sized {
    /// Appends the encoding.
    fn encode(&self, w: &mut Vec<u8>);
    /// Reads one value.
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError>;

    /// The encoding alone.
    fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.encode(&mut v);
        v
    }

    /// Decodes a whole payload (no trailing bytes).
    fn from_bytes(b: &[u8]) -> Result<Self, ValueError> {
        let mut r = Reader::new(b);
        let v = Self::decode(&mut r)?;
        r.finish()?;
        Ok(v)
    }
}

impl Value for () {
    fn encode(&self, _: &mut Vec<u8>) {}
    fn decode(_: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(())
    }
}

impl Value for bool {
    fn encode(&self, w: &mut Vec<u8>) {
        w.bool(*self);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.bool()
    }
}

impl Value for u8 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.byte(*self);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.byte()
    }
}

impl Value for u16 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(u64::from(*self));
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.u16()
    }
}

impl Value for u32 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(u64::from(*self));
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.u32()
    }
}

impl Value for u64 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(*self);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.u64()
    }
}

impl Value for i32 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.sleb(i64::from(*self));
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.s32()
    }
}

impl Value for i64 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.sleb(*self);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.s64()
    }
}

impl Value for String {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(self);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.string()
    }
}

/// `list<u8>`, kept apart from `Vec<T>` so it decodes in one copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl Value for Bytes {
    fn encode(&self, w: &mut Vec<u8>) {
        w.bytes(&self.0);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        r.bytes().map(Bytes)
    }
}

impl<T: Value> Value for Vec<T> {
    fn encode(&self, w: &mut Vec<u8>) {
        w.len(self.len());
        for v in self {
            v.encode(w);
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        // Every element takes at least one byte except `()`, which no
        // protocol list carries.
        let n = r.len(1)?;
        let mut v = Vec::with_capacity(n.min(r.remaining()));
        for _ in 0..n {
            v.push(T::decode(r)?);
        }
        Ok(v)
    }
}

impl<T: Value> Value for Option<T> {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            None => w.byte(0),
            Some(v) => {
                w.byte(1);
                v.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(if r.option_tag()? {
            Some(T::decode(r)?)
        } else {
            None
        })
    }
}

impl<T: Value, E: Value> Value for Result<T, E> {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Ok(v) => {
                w.byte(0);
                v.encode(w);
            }
            Err(e) => {
                w.byte(1);
                e.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(if r.result_tag()? {
            Ok(T::decode(r)?)
        } else {
            Err(E::decode(r)?)
        })
    }
}

macro_rules! tuple {
    ($($t:ident $i:tt),+) => {
        impl<$($t: Value),+> Value for ($($t,)+) {
            fn encode(&self, w: &mut Vec<u8>) {
                $(self.$i.encode(w);)+
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
                Ok(($($t::decode(r)?,)+))
            }
        }
    };
}
tuple!(A 0);
tuple!(A 0, B 1);
tuple!(A 0, B 1, C 2);
tuple!(A 0, B 1, C 2, D 3);
tuple!(A 0, B 1, C 2, D 3, E 4);
tuple!(A 0, B 1, C 2, D 3, E 4, F 5);

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes wrpc-transport 0.30.0 `pack_ready` produced for these
    /// values (ADR 0114 amendment, spike probe, 2026-11-16).
    #[test]
    fn matches_the_wrpc_codec() {
        assert_eq!(true.to_bytes(), [1]);
        assert_eq!(200u8.to_bytes(), [0xc8]);
        assert_eq!(300u32.to_bytes(), [0xac, 0x02]);
        assert_eq!((-1i32).to_bytes(), [0x7f]);
        assert_eq!((-129i32).to_bytes(), [0xff, 0x7e]);
        assert_eq!(64i32.to_bytes(), [0xc0, 0x00]);
        assert_eq!(
            u64::MAX.to_bytes(),
            [0xff; 9].iter().copied().chain([1]).collect::<Vec<_>>()
        );
        assert_eq!(String::from("ab").to_bytes(), [2, b'a', b'b']);
        assert_eq!(Bytes(vec![1, 2, 3]).to_bytes(), [3, 1, 2, 3]);
        assert_eq!(
            vec![String::from("a"), String::from("bc")].to_bytes(),
            [2, 1, b'a', 2, b'b', b'c']
        );
        assert_eq!(Some(-2i32).to_bytes(), [1, 0x7e]);
        assert_eq!(None::<i32>.to_bytes(), [0]);
        assert_eq!(Ok::<u32, String>(5).to_bytes(), [0, 5]);
        assert_eq!(Err::<u32, String>("x".into()).to_bytes(), [1, 1, b'x']);
        assert_eq!((1u64, 2u64, true).to_bytes(), [1, 2, 1]);
    }

    #[test]
    fn integers_round_trip_at_the_edges() {
        for v in [0, 1, 63, 64, -64, -65, i32::MIN, i32::MAX, -1, 127, -128] {
            assert_eq!(i32::from_bytes(&v.to_bytes()), Ok(v), "{v}");
        }
        for v in [0, 1, i64::MIN, i64::MAX, -1, 1 << 40, -(1 << 40)] {
            assert_eq!(i64::from_bytes(&v.to_bytes()), Ok(v), "{v}");
        }
        for v in [0, 127, 128, u32::MAX] {
            assert_eq!(u32::from_bytes(&v.to_bytes()), Ok(v));
        }
        for v in [0, u64::MAX, 1 << 63] {
            assert_eq!(u64::from_bytes(&v.to_bytes()), Ok(v));
        }
    }

    #[test]
    fn rejects_overflow_and_garbage() {
        // u32::MAX + 1.
        assert!(u32::from_bytes(&[0x80, 0x80, 0x80, 0x80, 0x10]).is_err());
        // Six bytes for a u32.
        assert!(u32::from_bytes(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x00]).is_err());
        // i32::MAX + 1 and i32::MIN - 1.
        assert!(i32::from_bytes(&(i64::from(i32::MAX) + 1).to_bytes()).is_err());
        assert!(i32::from_bytes(&(i64::from(i32::MIN) - 1).to_bytes()).is_err());
        assert!(bool::from_bytes(&[2]).is_err());
        assert!(String::from_bytes(&[2, 0xff, 0xfe]).is_err());
        assert!(String::from_bytes(&[5, b'a']).is_err());
        assert!(Vec::<u32>::from_bytes(&[0xff, 0xff, 0xff, 0xff, 0x0f]).is_err());
        assert!(Option::<u8>::from_bytes(&[2, 0]).is_err());
        assert!(u8::from_bytes(&[1, 2]).is_err());
    }
}
