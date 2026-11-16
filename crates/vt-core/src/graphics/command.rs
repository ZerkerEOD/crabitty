//! Control data of a graphics command (`ESC _ G <control> ; <payload> ESC \`),
//! inline-images spec section 3.
//!
//! The control data is a comma-separated list of `key=value` pairs; keys are
//! one ASCII character, values are 32-bit integers or one character
//! (protocol page, "Control data reference"). Unknown keys are ignored; a
//! pair without `=` or a value that does not parse makes the command
//! invalid (the ids that did parse are kept so the error can be answered).

/// Largest control data accepted, in bytes (our choice; every documented
/// key with its largest value fits in about 330 bytes).
pub(crate) const MAX_CONTROL_BYTES: usize = 1024;

/// A parsed command. Field names follow the protocol's key letters.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Command {
    /// `a`: action (default `t`).
    pub action: u8,
    /// `q`: quiet level (0, 1, 2).
    pub quiet: u32,
    /// `f`: format (default 32).
    pub format: u32,
    /// `t`: transmission medium (default `d`).
    pub medium: u8,
    /// `s`, `v`: width and height of raw pixel data.
    pub width: u32,
    pub height: u32,
    /// `i`, `I`, `p`.
    pub id: u32,
    pub number: u32,
    pub placement: u32,
    /// `o`: compression (`z`), 0 when absent.
    pub compression: u8,
    /// `m`: more chunks follow.
    pub more: bool,
    /// `x`, `y`, `w`, `h`: source rectangle (put), or deletion coordinates.
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// `X`, `Y`: pixel offset inside the first cell.
    pub cell_x: u32,
    pub cell_y: u32,
    /// `c`, `r`: columns and rows to scale to.
    pub cols: u32,
    pub rows: u32,
    /// `C`: cursor movement policy (1: do not move).
    pub cursor_policy: u32,
    /// `U`: virtual placement for Unicode placeholders.
    pub unicode: u32,
    /// `z`: z-index.
    pub z: i32,
    /// `P`, `Q`: parent image and placement (relative placements).
    pub parent_image: u32,
    pub parent_placement: u32,
    /// `d`: what to delete (default `a`).
    pub delete: u8,
    /// `e`: feature query action, 0 when absent.
    pub feature: u8,
    /// Keys present, one bit per key letter ([`key_bit`]).
    pub present: u64,
    /// A pair failed to parse.
    pub invalid: bool,
}

impl Default for Command {
    fn default() -> Self {
        Self {
            action: b't',
            quiet: 0,
            format: 32,
            medium: b'd',
            width: 0,
            height: 0,
            id: 0,
            number: 0,
            placement: 0,
            compression: 0,
            more: false,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            cell_x: 0,
            cell_y: 0,
            cols: 0,
            rows: 0,
            cursor_policy: 0,
            unicode: 0,
            z: 0,
            parent_image: 0,
            parent_placement: 0,
            delete: b'a',
            feature: 0,
            present: 0,
            invalid: false,
        }
    }
}

/// The presence bit of key letter `k` (`a`..`z` bits 0..26, `A`..`Z` bits
/// 26..52); 0 for anything else.
pub(crate) const fn key_bit(k: u8) -> u64 {
    match k {
        b'a'..=b'z' => 1 << (k - b'a'),
        b'A'..=b'Z' => 1 << (26 + (k - b'A')),
        _ => 0,
    }
}

/// How a key's value is written.
enum Kind {
    Char,
    Unsigned,
    Signed,
    Unknown,
}

fn kind(k: u8) -> Kind {
    match k {
        b'a' | b't' | b'o' | b'd' | b'e' => Kind::Char,
        b'z' | b'H' | b'V' => Kind::Signed,
        b'q' | b'f' | b's' | b'v' | b'S' | b'O' | b'i' | b'I' | b'p' | b'm' | b'N' | b'x'
        | b'y' | b'w' | b'h' | b'X' | b'Y' | b'c' | b'r' | b'C' | b'U' | b'P' | b'Q' => {
            Kind::Unsigned
        }
        _ => Kind::Unknown,
    }
}

fn parse_unsigned(v: &[u8]) -> Option<u32> {
    if v.is_empty() || v.len() > 10 {
        return None;
    }
    let mut n: u64 = 0;
    for &b in v {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n * 10 + u64::from(b - b'0');
    }
    u32::try_from(n).ok()
}

fn parse_signed(v: &[u8]) -> Option<i32> {
    let (neg, digits) = match v.first() {
        Some(b'-') => (true, &v[1..]),
        Some(b'+') => (false, &v[1..]),
        _ => (false, v),
    };
    if digits.is_empty() || digits.len() > 10 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut n: i64 = 0;
    for &b in digits {
        n = n * 10 + i64::from(b - b'0');
    }
    i32::try_from(if neg { -n } else { n }).ok()
}

impl Command {
    /// Parses control data. Never fails: problems set `invalid`.
    pub(crate) fn parse(control: &[u8]) -> Self {
        let mut c = Self::default();
        if control.len() > MAX_CONTROL_BYTES {
            c.invalid = true;
            return c;
        }
        for item in control.split(|&b| b == b',') {
            if item.is_empty() {
                continue;
            }
            let Some(eq) = item.iter().position(|&b| b == b'=') else {
                c.invalid = true;
                continue;
            };
            let (key, value) = (&item[..eq], &item[eq + 1..]);
            let [k] = key else {
                c.invalid = true;
                continue;
            };
            let k = *k;
            let ok = match kind(k) {
                Kind::Unknown => true,
                Kind::Char => match value {
                    [v] if v.is_ascii_graphic() => {
                        match k {
                            b'a' => c.action = *v,
                            b't' => c.medium = *v,
                            b'o' => c.compression = *v,
                            b'd' => c.delete = *v,
                            _ => c.feature = *v,
                        }
                        true
                    }
                    _ => false,
                },
                Kind::Signed => match parse_signed(value) {
                    Some(n) => {
                        if k == b'z' {
                            c.z = n;
                        }
                        // H and V (relative placement offsets) are parsed
                        // for validity only: relative placements are not
                        // implemented (spec section 13).
                        true
                    }
                    None => false,
                },
                Kind::Unsigned => match parse_unsigned(value) {
                    Some(n) => {
                        c.set_unsigned(k, n);
                        true
                    }
                    None => false,
                },
            };
            if ok {
                c.present |= key_bit(k);
            } else {
                c.invalid = true;
            }
        }
        c
    }

    fn set_unsigned(&mut self, k: u8, n: u32) {
        match k {
            b'q' => self.quiet = n,
            b'f' => self.format = n,
            b's' => self.width = n,
            b'v' => self.height = n,
            b'i' => self.id = n,
            b'I' => self.number = n,
            b'p' => self.placement = n,
            b'm' => self.more = n != 0,
            b'x' => self.x = n,
            b'y' => self.y = n,
            b'w' => self.w = n,
            b'h' => self.h = n,
            b'X' => self.cell_x = n,
            b'Y' => self.cell_y = n,
            b'c' => self.cols = n,
            b'r' => self.rows = n,
            b'C' => self.cursor_policy = n,
            b'U' => self.unicode = n,
            b'P' => self.parent_image = n,
            b'Q' => self.parent_placement = n,
            // S, O (file size and offset) and N (usage hint) have no
            // effect: no file media, and the hint may be ignored.
            _ => {}
        }
    }

    /// Whether `k` was given.
    pub(crate) fn has(&self, k: u8) -> bool {
        self.present & key_bit(k) != 0
    }

    /// A continuation chunk carries only `m` and optionally `q` (protocol
    /// page, "Remote client").
    pub(crate) fn is_continuation(&self) -> bool {
        !self.invalid && self.present & !(key_bit(b'm') | key_bit(b'q')) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_values() {
        let c = Command::parse(b"a=T,f=100,i=7,p=3,z=-5,q=2,m=1,X=4,c=10");
        assert_eq!(c.action, b'T');
        assert_eq!(c.format, 100);
        assert_eq!((c.id, c.placement, c.z, c.quiet), (7, 3, -5, 2));
        assert!(c.more);
        assert_eq!((c.cell_x, c.cols), (4, 10));
        assert!(!c.invalid);
        let d = Command::parse(b"");
        assert_eq!(d.action, b't');
        assert_eq!(d.format, 32);
        assert_eq!(d.delete, b'a');
    }

    #[test]
    fn malformed_pairs_mark_invalid_but_keep_ids() {
        let c = Command::parse(b"i=5,s=abc");
        assert!(c.invalid);
        assert_eq!(c.id, 5);
        assert!(Command::parse(b"i").invalid);
        assert!(Command::parse(b"ab=1").invalid);
        assert!(Command::parse(b"i=4294967296").invalid);
        assert!(Command::parse(b"z=2147483648").invalid);
        assert_eq!(Command::parse(b"z=-2147483648").z, i32::MIN);
        assert!(Command::parse(b"a=TT").invalid);
        assert!(!Command::parse(b",,i=1,").invalid);
        assert!(!Command::parse(b"K=whatever").invalid);
        assert!(Command::parse(&[b'i'; MAX_CONTROL_BYTES + 1]).invalid);
    }

    #[test]
    fn continuation_detection() {
        assert!(Command::parse(b"m=1").is_continuation());
        assert!(Command::parse(b"m=0,q=1").is_continuation());
        assert!(Command::parse(b"").is_continuation());
        assert!(!Command::parse(b"m=1,a=t").is_continuation());
        assert!(!Command::parse(b"m=1,q=x").is_continuation());
    }
}
