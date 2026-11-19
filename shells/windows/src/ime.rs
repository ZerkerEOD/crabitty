//! IMM32 composition strings to [`ImeEvent`]s (renderer spec section 9.3).
//! Pure code.
//!
//! Sources (Microsoft Learn `ImmGetCompositionStringW` and "IME Composition
//! String", read 2026-11-16): `GCS_COMPSTR` and `GCS_RESULTSTR` return
//! UTF-16 text with the length in **bytes** and no terminator;
//! `GCS_CURSORPOS` returns the caret as a UTF-16 index; `GCS_COMPATTR`
//! returns one attribute byte per UTF-16 unit of the composition string:
//! `ATTR_INPUT` 0, `ATTR_TARGET_CONVERTED` 1, `ATTR_CONVERTED` 2,
//! `ATTR_TARGET_NOTCONVERTED` 3, `ATTR_INPUT_ERROR` 4,
//! `ATTR_FIXEDCONVERTED` 5. The "target" clause (1 or 3) is the segment
//! being converted, drawn thicker by the core.

use crabitty_core::ImeEvent;

const ATTR_TARGET_CONVERTED: u8 = 1;
const ATTR_TARGET_NOTCONVERTED: u8 = 3;

/// `GCS_COMPSTR`.
pub(crate) const GCS_COMPSTR: u32 = 0x0008;
/// `GCS_COMPATTR`.
pub(crate) const GCS_COMPATTR: u32 = 0x0010;
/// `GCS_CURSORPOS`.
pub(crate) const GCS_CURSORPOS: u32 = 0x0080;
/// `GCS_RESULTSTR`.
pub(crate) const GCS_RESULTSTR: u32 = 0x0800;

/// Byte offset in the UTF-8 form of `units` of the UTF-16 index `index`
/// (clamped to the end; an index inside a surrogate pair rounds down).
fn utf8_offset(units: &[u16], index: usize) -> usize {
    let mut bytes = 0;
    let mut i = 0;
    for c in char::decode_utf16(units.iter().copied()) {
        // A lone surrogate is one unit and becomes U+FFFD (as in `decode`).
        let (c, n) = match c {
            Ok(c) => (c, c.len_utf16()),
            Err(_) => (char::REPLACEMENT_CHARACTER, 1),
        };
        if i + n > index {
            break;
        }
        i += n;
        bytes += c.len_utf8();
    }
    bytes
}

/// UTF-16 to a string, lone surrogates replaced.
pub(crate) fn decode(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// The pre-edit event for a composition string with optional caret (UTF-16
/// index) and attributes. An empty string ends the pre-edit.
pub(crate) fn preedit(units: &[u16], caret: Option<usize>, attrs: &[u8]) -> ImeEvent {
    let text = decode(units);
    let caret = caret.map(|c| utf8_offset(units, c.min(units.len())));
    let target = |a: &u8| *a == ATTR_TARGET_CONVERTED || *a == ATTR_TARGET_NOTCONVERTED;
    let n = attrs.len().min(units.len());
    let highlight = attrs[..n].iter().position(target).map(|start| {
        let end = attrs[start..n]
            .iter()
            .position(|a| !target(a))
            .map_or(n, |len| start + len);
        (utf8_offset(units, start), utf8_offset(units, end))
    });
    ImeEvent::Preedit {
        text,
        caret,
        highlight,
    }
}

/// The commit event for a result string; `None` if it is empty.
pub(crate) fn commit(units: &[u16]) -> Option<ImeEvent> {
    (!units.is_empty()).then(|| ImeEvent::Commit(decode(units)))
}

/// Converts the byte buffer `ImmGetCompositionStringW` fills (length in
/// bytes; an odd trailing byte is dropped) to UTF-16 units.
pub(crate) fn units_from_bytes(bytes: &[u8]) -> Vec<u16> {
    let (pairs, _) = bytes.as_chunks::<2>();
    pairs.iter().map(|b| u16::from_le_bytes(*b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn japanese_preedit_with_target_clause() {
        // "にほんご" with the caret at the end and "ほん" as the target clause.
        let units = u("にほんご");
        let ev = preedit(&units, Some(4), &[2, 1, 1, 2]);
        assert_eq!(
            ev,
            ImeEvent::Preedit {
                text: "にほんご".into(),
                caret: Some(12),
                highlight: Some((3, 9)),
            }
        );
    }

    #[test]
    fn caret_and_attrs_edge_cases() {
        let units = u("a😀b");
        // Caret after the emoji (UTF-16 index 3) is byte 5.
        let ImeEvent::Preedit { caret, .. } = preedit(&units, Some(3), &[]) else {
            panic!()
        };
        assert_eq!(caret, Some(5));
        // Index inside the pair rounds down to before it.
        let ImeEvent::Preedit { caret, .. } = preedit(&units, Some(2), &[]) else {
            panic!()
        };
        assert_eq!(caret, Some(1));
        // Caret beyond the end clamps.
        let ImeEvent::Preedit {
            caret, highlight, ..
        } = preedit(&units, Some(99), &[3, 3, 3, 3, 3])
        else {
            panic!()
        };
        assert_eq!(caret, Some(6));
        assert_eq!(highlight, Some((0, 6)));
        // No target clause.
        let ImeEvent::Preedit { highlight, .. } = preedit(&units, None, &[0, 0]) else {
            panic!()
        };
        assert_eq!(highlight, None);
        // Empty string ends the pre-edit.
        assert_eq!(
            preedit(&[], None, &[]),
            ImeEvent::Preedit {
                text: String::new(),
                caret: None,
                highlight: None
            }
        );
    }

    #[test]
    fn result_and_bytes() {
        assert_eq!(commit(&u("中文")), Some(ImeEvent::Commit("中文".into())));
        assert_eq!(commit(&[]), None);
        assert_eq!(
            units_from_bytes(&[0x2D, 0x4E, 0x87, 0x65, 0xFF]),
            vec![0x4E2D, 0x6587]
        );
        // Lone surrogate is replaced, not dropped.
        assert_eq!(decode(&[0xD800, 0x41]), "\u{FFFD}A");
        let ImeEvent::Preedit { caret, .. } = preedit(&[0xD800, 0x41], Some(1), &[]) else {
            panic!()
        };
        assert_eq!(caret, Some(3));
    }
}
