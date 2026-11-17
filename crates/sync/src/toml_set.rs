//! The synced config's exclusions (spec 11.5): the tables `[sessiond]`,
//! `[relay]`, `[services]`, `[sync]` and the keys under
//! `[session.host."…"]` are removed on upload and kept from the local file
//! on apply, with the lossless editor. Stubs (WP-SYNCC), each failing
//! closed: nothing is uploaded, the local file is kept.

/// The config text to upload, without the excluded tables. Stub: empty
/// (nothing of the user's file leaves the device until this is built).
#[must_use]
pub fn strip_excluded(config_toml: &str) -> String {
    let _ = config_toml;
    String::new()
}

/// The remote config with the local file's excluded tables kept. Stub:
/// the local file unchanged.
#[must_use]
pub fn merge_excluded(remote: &str, local: &str) -> String {
    let _ = remote;
    local.to_owned()
}
