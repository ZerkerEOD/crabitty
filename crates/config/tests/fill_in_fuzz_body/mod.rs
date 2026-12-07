//! The body of the `fill_in` fuzz target, shared by the cargo-fuzz project
//! (`fuzz/fuzz_targets/fill_in.rs` includes this file) and the stable
//! replay (`tests/config_fuzz_replay.rs`).

use std::sync::OnceLock;

use crabitty_config::edit::{commented_out, fill_in};
use crabitty_config::{Config, EXAMPLE_CONFIG, Layer, Severity, parse_str};

/// The reference config file the input is filled in from: the shipped
/// example with its keys commented out, as the program's own reference is
/// built (with each system's key list besides).
fn reference() -> &'static str {
    static REFERENCE: OnceLock<String> = OnceLock::new();
    REFERENCE.get_or_init(|| commented_out(EXAMPLE_CONFIG))
}

/// What a config file loads to, with its warnings, or the errors it is
/// refused with; their places in the file aside, which added lines move.
fn outcome(text: &str) -> (Option<Config>, Vec<(Severity, String)>) {
    match parse_str(text, Layer::User) {
        Ok(l) => (
            Some(l.config),
            l.warnings
                .into_iter()
                .map(|d| (d.severity, d.message))
                .collect(),
        ),
        Err(r) => (
            None,
            r.diagnostics
                .into_iter()
                .map(|d| (d.severity, d.message))
                .collect(),
        ),
    }
}

/// Arbitrary bytes as a config file, filled in from the reference and,
/// when the bytes hold a NUL, the part before it filled in from the part
/// after it as a reference of its own (a damaged or hostile one): nothing
/// panics; filling in twice is filling in once; every byte of the file is
/// still there, in order; the file loads to the same configuration with
/// the same warnings, or is refused with the same errors.
pub fn check(bytes: &[u8]) {
    let (file, own) = match bytes.iter().position(|&b| b == 0) {
        Some(i) => (&bytes[..i], Some(&bytes[i + 1..])),
        None => (bytes, None),
    };
    let Ok(text) = std::str::from_utf8(file) else {
        return;
    };
    check_with(text, reference());
    if let Some(own) = own
        && let Ok(own) = std::str::from_utf8(own)
    {
        check_with(text, own);
    }
}

fn check_with(text: &str, reference: &str) {
    let once = fill_in(text, reference);
    assert_eq!(
        fill_in(&once, reference),
        once,
        "a second fill-in changed it"
    );
    let mut rest = once.bytes();
    assert!(
        text.bytes().all(|b| rest.any(|c| c == b)),
        "a byte of the file is gone"
    );
    // Every line of the file is still a line of its own, in order: nothing
    // was put inside one.
    // (A byte order mark stays the file's first character, before what is
    // added at the top.)
    let bom = '\u{feff}';
    let mut lines = once.strip_prefix(bom).unwrap_or(&once).lines();
    assert!(
        text.strip_prefix(bom)
            .unwrap_or(text)
            .lines()
            .all(|l| lines.any(|m| m == l)),
        "a line of the file is no longer whole"
    );
    assert_eq!(outcome(text), outcome(&once), "it loads differently");
}
