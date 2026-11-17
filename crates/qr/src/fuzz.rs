//! Fuzz target bodies (spec 23.4), shared by the cargo-fuzz project in
//! `fuzz/` and the stable replay test `tests/fuzz_replay.rs`.

use crate::{MAX_BYTES, QrError, encode, encode_with_mask, read, render_half_blocks};

/// `qr_input`: arbitrary input never panics; input up to [`MAX_BYTES`]
/// encodes, longer input is refused; a symbol's own format information
/// decodes to level M, it reads back as the input, and the first byte,
/// taken as a mask number, forces that mask on the rest of the input.
pub fn qr_input(data: &[u8]) {
    check(data, None);
    if let Some((&first, rest)) = data.split_first() {
        check(rest, Some(first & 7));
    }
}

fn check(data: &[u8], mask: Option<u8>) {
    let r = match mask {
        None => encode(data),
        Some(m) => encode_with_mask(data, m),
    };
    match r {
        Ok(m) => {
            assert!(data.len() <= MAX_BYTES);
            let f = read::format(&m).expect("own format information decodes");
            assert_eq!(f.level, 0b00, "level M");
            if let Some(want) = mask {
                assert_eq!(f.mask, want);
            }
            assert!(read::version(&m).is_some());
            assert_eq!(read::data(&m).as_deref(), Ok(data));
            let text = render_half_blocks(&m, 4);
            assert_eq!(text.lines().count(), (m.size + 8).div_ceil(2));
        }
        Err(QrError::TooLong) => assert!(data.len() > MAX_BYTES),
    }
}
