//! Antigravity's terminal command (`agy`): the one file of it that is
//! read, `~/.gemini/antigravity-cli/cache/last_conversations.json`, a JSON
//! object that maps a workspace folder (absolute) to the id of its newest
//! conversation.
//!
//! **Unverified** (see the README's list): the file and its meaning come
//! from Google's published documentation (read 2026-12-26); no real file
//! was seen. An entry that is not a folder with a usable id is left out.

use serde_json::Value;

use crate::sanitize;

/// The file.
pub const LAST_CONVERSATIONS: &str = "~/.gemini/antigravity-cli/cache/last_conversations.json";
/// Largest file read.
pub const MAX_FILE: usize = 1 << 20;
/// Most entries looked at.
pub const MAX_ENTRIES: usize = 4096;

/// The folders and their newest conversation, by folder; `None` when the file is not
/// a JSON object (or over [`MAX_FILE`]).
pub fn read_map(bytes: &[u8]) -> Option<Vec<(String, String)>> {
    if bytes.len() > MAX_FILE {
        return None;
    }
    let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(bytes) else {
        return None;
    };
    let mut out: Vec<(String, String)> = o
        .into_iter()
        .take(MAX_ENTRIES)
        .filter_map(|(folder, id)| {
            let Value::String(id) = id else { return None };
            let folder = crate::live::clean_folder(&folder);
            (sanitize::valid_agent_path(&folder) && crate::cmdline::resumable_id(&id))
                .then_some((folder, id))
        })
        .collect();
    out.sort();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, a folder would not get its conversation, or an entry that
    /// names an option, a path or a relative folder would be taken.
    #[test]
    fn folders_and_their_conversations() {
        let m = read_map(include_bytes!(
            "../tests/fixtures/antigravity/last_conversations.json"
        ))
        .expect("an object");
        assert_eq!(
            m,
            [
                (
                    "/home/user/parser".to_owned(),
                    "8d7f2b1c-0a3e-4b5d-8c6f-1e2d3c4b5a69".to_owned()
                ),
                (
                    r"C:\Users\user\work".to_owned(),
                    "c1a2b3c4-d5e6-4f70-8192-a3b4c5d6e7f8".to_owned()
                ),
            ]
        );
    }

    /// Broken, a file that is no map would be read as one, or one of any
    /// size would be read.
    #[test]
    fn what_is_no_map_is_refused() {
        for bad in [&b""[..], b"[]", b"\"x\"", b"{", b"{\"/w\":"] {
            assert_eq!(read_map(bad), None);
        }
        assert_eq!(read_map(&vec![b' '; MAX_FILE + 1]), None);
        let many: serde_json::Map<String, Value> = (0..MAX_ENTRIES + 5)
            .map(|i| (format!("/w/{i}"), Value::from("abc")))
            .collect();
        let m = read_map(&serde_json::to_vec(&many).unwrap()).unwrap();
        assert_eq!(m.len(), MAX_ENTRIES);
    }
}
