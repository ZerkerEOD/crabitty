//! The body of the `layout_trust` fuzz target, shared by the cargo-fuzz
//! project (`fuzz/fuzz_targets/layout_trust.rs` includes this file) and
//! the stable replay (`tests/trust_fuzz_replay.rs`).

use std::path::Path;

use crabitty_config::layout::{is_never_raw, shown_path};
use crabitty_config::layout_trust::{
    MAX_PATH_BYTES, MAX_RECORDS, Refusal, TrustError, decode_store, encode_store, sha256,
};

/// `body` behind the header of a store that fits it: the mark and the
/// version of this build, the length of `body` and its hash. Without
/// this a fuzzer would have to guess a hash to reach the records.
pub fn framed(body: &[u8]) -> Vec<u8> {
    let empty = encode_store(&[]).expect("a store without records can be written");
    let mut store = empty[..12].to_vec();
    let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
    store.extend_from_slice(&len.to_le_bytes());
    store.extend_from_slice(&sha256(body));
    store.extend_from_slice(body);
    store
}

/// Whether text can be printed as it is, on one line.
fn plain(text: &str) -> bool {
    !text.chars().any(|c| c.is_control() || is_never_raw(c))
}

/// One read of a store: nothing panics; a refusal is one of the three a
/// store's bytes can earn, with a sentence that can be printed; records
/// that are accepted are within the bounds, their paths can be shown on
/// one line without a raw control or format character, and written back
/// they read as the same records.
fn examine(store: &[u8]) {
    let records = match decode_store(store) {
        Ok(records) => records,
        Err(refusal) => {
            assert!(matches!(
                refusal,
                Refusal::TooLarge | Refusal::Version | Refusal::Damaged
            ));
            let said = TrustError::Refused(refusal).to_string();
            assert!(!said.is_empty() && plain(&said));
            return;
        }
    };
    assert!(records.len() <= MAX_RECORDS);
    for record in &records {
        assert!(record.path.len() <= MAX_PATH_BYTES);
        assert!(plain(&shown_path(Path::new(&record.path))));
    }
    let written = encode_store(&records).expect("records that were read can be written");
    assert_eq!(
        decode_store(&written).as_ref(),
        Ok(&records),
        "the store changed on the way through its own writer"
    );
}

/// Arbitrary bytes as a whole store, and as the records of a store whose
/// header is right.
pub fn check(bytes: &[u8]) {
    examine(bytes);
    examine(&framed(bytes));
}
