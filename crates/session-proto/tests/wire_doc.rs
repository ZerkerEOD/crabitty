//! `WIRE.md` agrees with the code: the kind tables of section 4 name every
//! kind of the codec's table with its lane, number and cap letter (and, for
//! the Phase 6 kinds, its feature bit), the Phase 6 direction table names
//! every Phase 6 kind once, and the Phase 6 enum lines of section 6 give
//! each variant the index postcard writes.
#![cfg(feature = "codec")]

#[allow(dead_code)] // the golden test uses the rest
mod support;

use std::collections::{BTreeMap, BTreeSet};

use crabitty_session_proto::msg::{DeviceRole, IdentityWhich, Platform, ServiceKind, ServiceState};
use crabitty_session_proto::{Lane, Limits, Message, features, kind_of, kind_table};

use support::samples;

fn wire() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/WIRE.md")).unwrap()
}

/// The cells of a table row, trimmed.
fn cells(line: &str) -> Vec<&str> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect()
}

fn ticked(s: &str) -> Option<&str> {
    s.strip_prefix('`')?.strip_suffix('`')
}

fn kind_num(s: &str) -> Option<u8> {
    u8::from_str_radix(s.strip_prefix("0x")?, 16).ok()
}

/// `(lane, kind) → (name, cap letter or "", rest of the row)` from the
/// tables of section 4.
fn kind_rows(doc: &str) -> BTreeMap<(u8, u8), (String, String, String)> {
    let mut rows = BTreeMap::new();
    for line in doc.lines().filter(|l| l.starts_with("| ")) {
        let c = cells(line);
        // 4.1: | kind | `Name` | cap | fields |
        if c.len() == 4
            && let (Some(k), Some(name)) = (kind_num(c[0]), ticked(c[1]))
        {
            let old = rows.insert((0, k), (name.into(), c[2].into(), c[3].into()));
            assert!(old.is_none(), "control 0x{k:02X} twice");
        }
        // 4.2: | lane | kind | `Name` | fields |
        if c.len() == 4
            && let (Ok(lane), Some(k), Some(name)) =
                (c[0].parse::<u8>(), kind_num(c[1]), ticked(c[2]))
        {
            let old = rows.insert((lane, k), (name.into(), String::new(), c[3].into()));
            assert!(old.is_none(), "lane {lane} 0x{k:02X} twice");
        }
    }
    rows
}

#[test]
fn the_kind_tables_match_the_codec() {
    let doc = wire();
    let rows = kind_rows(&doc);
    let table: BTreeMap<(u8, u8), &str> = kind_table().map(|(l, k, n)| ((l as u8, k), n)).collect();
    assert_eq!(
        rows.keys().collect::<BTreeSet<_>>(),
        table.keys().collect::<BTreeSet<_>>(),
        "kinds in WIRE.md vs the codec"
    );
    for (key, name) in &table {
        assert_eq!(rows[key].0, *name, "{key:?}");
    }
    let l = Limits::default();
    for m in samples::all() {
        let (lane, k, name) = kind_of(&m);
        let (_, cap, fields) = &rows[&(lane as u8, k)];
        if lane == Lane::Control {
            let want = match m.size_cap(&l) {
                x if x == l.hello_bytes => "H",
                x if x == l.large_control_bytes => "L",
                x if x == l.hook_message_bytes() => "K",
                x if x == crabitty_session_proto::automation::PASTE_BODY_MAX => "P",
                x if x == l.control_bytes => "C",
                x => panic!("{name}: cap {x}"),
            };
            assert_eq!(cap, want, "{name}");
        }
        if lane == Lane::Control && k >= 0x70 {
            let bit = match m.required_feature() {
                x if x == features::SHARING | features::ACCOUNT_IDS | features::SHARE_APPLIED => {
                    "(`SHARING`, `ACCOUNT_IDS`, `SHARE_APPLIED`)"
                }
                x if x == features::SHARING | features::ACCOUNT_IDS => "(`SHARING`, `ACCOUNT_IDS`)",
                features::DEVICES => "(`DEVICES`)",
                features::SERVICES => "(`SERVICES`)",
                features::SYNC => "(`SYNC`)",
                features::PROMOTE => "(`PROMOTE`)",
                features::COMMANDS => "(`COMMANDS`)",
                features::CONTROL => "(`CONTROL`)",
                features::SHARING => "(`SHARING`)",
                features::ROSTER => "(`ROSTER`)",
                features::AUTOMATION => "(`AUTOMATION`)",
                features::CLIENT_ENV => "(`CLIENT_ENV`)",
                features::PASTE => "(`PASTE`)",
                features::PRELUDE => "(`PRELUDE`)",
                features::MOVE_IN => "(`MOVE_IN`)",
                features::SHOWN => "(`SHOWN`)",
                features::HOST_STATS => "(`HOST_STATS`)",
                features::CONFIG_STATE => "(`CONFIG_STATE`)",
                features::REMOTE_MARKS => "(`REMOTE_MARKS`)",
                x => panic!("{name}: feature {x:#x}"),
            };
            assert!(fields.ends_with(bit), "{name}: {fields}");
        }
    }
}

#[test]
fn the_phase6_direction_table_names_every_phase6_kind_once() {
    let doc = wire();
    let start = doc.find("| Kind | Sent by | Answered with |").unwrap();
    let mut seen = Vec::new();
    for line in doc[start..].lines().skip(2) {
        if !line.starts_with('|') {
            break;
        }
        let first = cells(line)[0];
        for name in first.split(',') {
            seen.push(ticked(name.trim()).unwrap().to_string());
        }
    }
    let mut want: Vec<String> = kind_table()
        .filter(|(l, k, _)| *l == Lane::Control && *k >= 0x70)
        .map(|(_, _, n)| n.to_string())
        .collect();
    want.sort();
    seen.sort();
    assert_eq!(seen, want);
}

/// `- `Enum` (Phase 6): 0 `A`, 1 `B`` → `[(0, "A"), (1, "B")]`.
fn enum_line(doc: &str, name: &str) -> Vec<(u8, String)> {
    let prefix = format!("- `{name}` (Phase 6): ");
    let line = doc
        .lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("{name} not in WIRE.md 6"));
    line.split(", ")
        .map(|v| {
            let (i, n) = v.split_once(' ').unwrap();
            (i.parse().unwrap(), ticked(n).unwrap().to_string())
        })
        .collect()
}

fn indices<T: serde::Serialize + std::fmt::Debug>(all: &[T]) -> Vec<(u8, String)> {
    all.iter()
        .map(|v| (postcard::to_stdvec(v).unwrap()[0], format!("{v:?}")))
        .collect()
}

#[test]
fn the_phase6_enum_indices_match_postcard() {
    let doc = wire();
    assert_eq!(
        enum_line(&doc, "Platform"),
        indices(&[
            Platform::Linux,
            Platform::Windows,
            Platform::Macos,
            Platform::Ios,
            Platform::Android,
            Platform::Other,
        ])
    );
    assert_eq!(
        enum_line(&doc, "DeviceRole"),
        indices(&[
            DeviceRole::ReadOnly,
            DeviceRole::ReadWrite,
            DeviceRole::Admin
        ])
    );
    assert_eq!(
        enum_line(&doc, "ServiceKind"),
        indices(&[ServiceKind::Relay, ServiceKind::Sync, ServiceKind::Tunnel])
    );
    assert_eq!(
        enum_line(&doc, "IdentityWhich"),
        indices(&[IdentityWhich::Daemon, IdentityWhich::Device])
    );
    assert_eq!(
        enum_line(&doc, "ServiceState"),
        indices(&[
            ServiceState::Unconfigured,
            ServiceState::NoGrant,
            ServiceState::Ready,
            ServiceState::Renewing,
            ServiceState::Failed,
            ServiceState::Ending,
        ])
    );
    // Every Phase 6 sample is a control message (lane 0).
    assert!(
        samples::all()
            .iter()
            .filter(|m| kind_of(m).1 >= 0x70)
            .all(|m| matches!(m, Message::Control(_)))
    );
}
