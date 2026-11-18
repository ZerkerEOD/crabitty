//! The UniFFI binding generator (mobile spec 19.2), built with feature
//! `bindgen` and run by `scripts/mobile/bindgen.sh` in library mode on the
//! unstripped host library.

fn main() {
    uniffi::uniffi_bindgen_main();
}
