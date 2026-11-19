//! The plugin's own storage (WIT interface `storage`, spec 6.7): a
//! key-value store and files in its data directory, 16 MiB in all.
//! Capability: none. Keys are 1 to 256 bytes, values at most 64 KiB;
//! paths are relative, `/`-separated, without `.`, `..`, empty or hidden
//! components.

use crate::error::{Result, r};
use crate::generated::crabitty::plugin::storage as wit;

/// A key's value.
pub fn get(key: &str) -> Result<Option<Vec<u8>>> {
    r(wit::get(key))
}

/// A key's value as text (invalid UTF-8 is replaced).
pub fn get_string(key: &str) -> Result<Option<String>> {
    Ok(get(key)?.map(|v| String::from_utf8_lossy(&v).into_owned()))
}

/// Stores a value, atomically per key. `quota` when the store is full.
pub fn set(key: &str, value: impl AsRef<[u8]>) -> Result<()> {
    r(wit::set(key, value.as_ref()))
}

/// Removes a key.
pub fn delete(key: &str) -> Result<()> {
    r(wit::delete(key))
}

/// Keys starting with `prefix`, sorted, at most 10 000.
pub fn keys(prefix: &str) -> Result<Vec<String>> {
    r(wit::keys(prefix))
}

/// Reads a file (at most 8 MiB).
pub fn read_file(path: &str) -> Result<Vec<u8>> {
    r(wit::read_file(path))
}

/// Replaces a file atomically, creating parent directories.
pub fn write_file(path: &str, contents: impl AsRef<[u8]>) -> Result<()> {
    r(wit::write_file(path, contents.as_ref()))
}

/// Appends to a file.
pub fn append_file(path: &str, contents: impl AsRef<[u8]>) -> Result<()> {
    r(wit::append_file(path, contents.as_ref()))
}

/// Deletes a file or an empty directory.
pub fn remove(path: &str) -> Result<()> {
    r(wit::remove(path))
}

/// Names in a directory (`""` = the root).
pub fn list_dir(path: &str) -> Result<Vec<String>> {
    r(wit::list_dir(path))
}
