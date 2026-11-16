//! Primitive encodings of the section container (normative in `WIRE.md`):
//! unsigned LEB128 varints, zigzag for signed values, `bool` as one byte
//! 0 or 1, strings and byte strings as a varint length and the bytes, an
//! option as one byte 0 or 1 and the value.
//!
//! The reader never allocates more than the bytes it has left: every count
//! is checked against the remaining input before a vector is reserved.

use crate::ProtoError;

pub(super) type R<T> = Result<T, ProtoError>;

pub(super) fn bad<T>(what: &'static str) -> R<T> {
    Err(ProtoError::Snapshot(what))
}

#[derive(Default)]
pub(super) struct W(pub Vec<u8>);

impl W {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }

    pub fn var(&mut self, mut v: u64) {
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                self.0.push(b);
                return;
            }
            self.0.push(b | 0x80);
        }
    }

    pub fn zig(&mut self, v: i64) {
        self.var(((v << 1) ^ (v >> 63)) as u64);
    }

    pub fn usize(&mut self, v: usize) {
        self.var(v as u64);
    }

    pub fn bytes(&mut self, b: &[u8]) {
        self.usize(b.len());
        self.0.extend_from_slice(b);
    }

    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    pub fn opt<T>(&mut self, v: Option<T>, f: impl FnOnce(&mut Self, T)) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                f(self, v);
            }
        }
    }
}

pub(super) struct Rd<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Rd<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }

    pub fn left(&self) -> usize {
        self.b.len() - self.i
    }

    pub fn done(&self) -> bool {
        self.i == self.b.len()
    }

    pub fn end(&self, what: &'static str) -> R<()> {
        if self.done() { Ok(()) } else { bad(what) }
    }

    pub fn take(&mut self, n: usize) -> R<&'a [u8]> {
        if n > self.left() {
            return bad("truncated");
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }

    pub fn u8(&mut self) -> R<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn bool(&mut self) -> R<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => bad("bool"),
        }
    }

    pub fn var(&mut self) -> R<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            let part = u64::from(b & 0x7F);
            if shift == 63 && part > 1 {
                return bad("varint");
            }
            v |= part << shift;
            if b & 0x80 == 0 {
                // Canonical: no redundant trailing zero groups.
                if b == 0 && shift > 0 {
                    return bad("varint");
                }
                return Ok(v);
            }
        }
        bad("varint")
    }

    pub fn u16(&mut self) -> R<u16> {
        u16::try_from(self.var()?).or_else(|_| bad("u16"))
    }

    pub fn u32(&mut self) -> R<u32> {
        u32::try_from(self.var()?).or_else(|_| bad("u32"))
    }

    pub fn usize(&mut self) -> R<usize> {
        usize::try_from(self.var()?).or_else(|_| bad("usize"))
    }

    pub fn zig(&mut self) -> R<i64> {
        let v = self.var()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    pub fn i32(&mut self) -> R<i32> {
        i32::try_from(self.zig()?).or_else(|_| bad("i32"))
    }

    /// A count of elements that take at least `min` bytes each.
    pub fn count(&mut self, min: usize) -> R<usize> {
        let n = self.usize()?;
        if n.saturating_mul(min.max(1)) > self.left() {
            return bad("count beyond the data");
        }
        Ok(n)
    }

    pub fn bytes(&mut self) -> R<Vec<u8>> {
        let n = self.usize()?;
        Ok(self.take(n)?.to_vec())
    }

    pub fn str(&mut self) -> R<String> {
        let n = self.usize()?;
        let b = self.take(n)?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .or_else(|_| bad("utf-8"))
    }

    pub fn opt<T>(&mut self, f: impl FnOnce(&mut Self) -> R<T>) -> R<Option<T>> {
        match self.u8()? {
            0 => Ok(None),
            1 => f(self).map(Some),
            _ => bad("option"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_and_zigzag() {
        for v in [0u64, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            let mut w = W::default();
            w.var(v);
            let mut r = Rd::new(&w.0);
            assert_eq!(r.var().unwrap(), v);
            assert!(r.done());
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX] {
            let mut w = W::default();
            w.zig(v);
            assert_eq!(Rd::new(&w.0).zig().unwrap(), v);
        }
        // Non-canonical and overlong forms are refused.
        assert!(Rd::new(&[0x80, 0x00]).var().is_err());
        assert!(Rd::new(&[0xFF; 11]).var().is_err());
        assert!(
            Rd::new(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x02])
                .var()
                .is_err()
        );
        assert!(Rd::new(&[5, 0]).count(1).is_err());
    }
}
