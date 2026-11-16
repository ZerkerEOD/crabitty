//! The SSH bridge preamble (spec 4.2 item 3). Complete (WP-0): the bridge
//! (WP-TRANSPORT) writes it, the daemon's connection reader (WP-STREAM)
//! parses it.
//!
//! Fixed 64 bytes: magic [`hermitty_brand::BRIDGE_PREAMBLE_MAGIC`] (8),
//! `version: u8 = 1`, `kind: u8` (1 = ssh), `addr_len: u8` (at most 53),
//! the address bytes, zero padding to 64. The address is the client
//! address of `SSH_CONNECTION` (its first word), informational only: kept
//! only when every byte is printable ASCII (`0x21..=0x7E`), clipped to 53
//! bytes, else sent empty.
//!
//! The daemon reads the first 8 bytes of every connection: the magic means
//! a preamble follows; anything else is the first frame header (a frame
//! header can never equal the magic, whose `len` field would exceed every
//! `max_frame`). A malformed preamble closes the connection.

/// Length of the preamble.
pub const PREAMBLE_LEN: usize = 64;
/// Preamble version.
pub const PREAMBLE_VERSION: u8 = 1;
/// `kind` of an SSH bridge.
pub const KIND_SSH: u8 = 1;
/// Longest address carried.
pub const ADDR_MAX: usize = 53;

/// A parsed preamble.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preamble {
    /// The SSH client address (may be empty).
    pub addr: String,
}

fn printable(b: u8) -> bool {
    (0x21..=0x7e).contains(&b)
}

/// The preamble for a bridge whose `SSH_CONNECTION` is `ssh_connection`.
#[must_use]
pub fn encode(ssh_connection: Option<&str>) -> [u8; PREAMBLE_LEN] {
    let addr = ssh_connection
        .and_then(|s| s.split_ascii_whitespace().next())
        .filter(|a| a.bytes().all(printable))
        .map(|a| &a.as_bytes()[..a.len().min(ADDR_MAX)])
        .unwrap_or_default();
    let mut out = [0u8; PREAMBLE_LEN];
    out[..8].copy_from_slice(&hermitty_brand::BRIDGE_PREAMBLE_MAGIC);
    out[8] = PREAMBLE_VERSION;
    out[9] = KIND_SSH;
    out[10] = addr.len() as u8;
    out[11..11 + addr.len()].copy_from_slice(addr);
    out
}

/// Whether the first 8 bytes of a connection announce a preamble.
#[must_use]
pub fn is_preamble_magic(first8: &[u8; 8]) -> bool {
    *first8 == hermitty_brand::BRIDGE_PREAMBLE_MAGIC
}

/// Parses a whole preamble; `None` when malformed (the connection is then
/// closed).
#[must_use]
pub fn parse(b: &[u8; PREAMBLE_LEN]) -> Option<Preamble> {
    if b[..8] != hermitty_brand::BRIDGE_PREAMBLE_MAGIC
        || b[8] != PREAMBLE_VERSION
        || b[9] != KIND_SSH
    {
        return None;
    }
    let n = usize::from(b[10]);
    if n > ADDR_MAX {
        return None;
    }
    let addr = &b[11..11 + n];
    if !addr.iter().copied().all(printable) || b[11 + n..].iter().any(|&z| z != 0) {
        return None;
    }
    Some(Preamble {
        addr: String::from_utf8(addr.to_vec()).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_round_trip() {
        let p = encode(Some("192.0.2.7 50022 198.51.100.1 22"));
        assert_eq!(&p[..8], &hermitty_brand::BRIDGE_PREAMBLE_MAGIC);
        assert_eq!(p[8..11], [1, 1, 9]);
        assert_eq!(&p[11..20], b"192.0.2.7");
        assert!(p[20..].iter().all(|&z| z == 0));
        assert_eq!(parse(&p).unwrap().addr, "192.0.2.7");
        assert_eq!(parse(&encode(None)).unwrap().addr, "");
        assert_eq!(parse(&encode(Some("a\u{7f}b 1 2 3"))).unwrap().addr, "");
        let long = "1".repeat(80);
        assert_eq!(parse(&encode(Some(&long))).unwrap().addr.len(), ADDR_MAX);
        let mut first = [0u8; 8];
        first.copy_from_slice(&p[..8]);
        assert!(is_preamble_magic(&first));
    }

    #[test]
    fn malformed_preambles_are_refused() {
        let good = encode(Some("::1 1 ::1 22"));
        let bad: [(usize, u8); 6] = [(0, b'X'), (8, 2), (9, 0), (10, 54), (11, b' '), (63, 1)];
        for (i, v) in bad {
            let mut b = good;
            b[i] = v;
            assert_eq!(parse(&b), None, "byte {i} = {v}");
        }
    }
}
