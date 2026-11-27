use super::*;
use crate::control::{ceiling, granted};
use crabitty_session_proto::msg::Role;

fn entry(name: &str, token: [u8; 32]) -> Entry {
    Entry {
        name: name.into(),
        hash: hash(&token),
        rights: Rights(Rights::READ_SCREEN | Rights::WRITE),
        session: Some("work".into()),
        expires_ms: 2_000_000,
        created_ms: 1_000_000,
        created_pid: Some(7),
        created_uid: Some(1000),
        last_used_ms: None,
        uses: 0,
    }
}

#[test]
fn an_entry_round_trips_and_holds_no_token() {
    let token = [0x42; 32];
    let e = entry("build-bot", token);
    let b = encode(&e);
    assert_eq!(decode("build-bot", &b), Some(e.clone()));
    // The token is nowhere in what is stored, as bytes or as hex.
    let text = String::from_utf8(b.clone()).unwrap();
    assert!(!text.contains(&"42".repeat(32)), "{text}");
    assert!(!b.windows(32).any(|w| w == token));
    // Nor in a debug print, which leaves the hash out too.
    let d = format!("{e:?}");
    assert!(!d.contains(&hex(&e.hash)), "{d}");
}

#[test]
fn a_damaged_entry_is_not_loaded() {
    let e = entry("bot", [1; 32]);
    let good = encode(&e);
    let edit = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut v: serde_json::Value = serde_json::from_slice(&good).unwrap();
        f(&mut v);
        serde_json::to_vec(&v).unwrap()
    };
    assert_eq!(decode("other", &good), None, "stored under another name");
    for bad in [
        edit(&|v| v["v"] = 2.into()),
        edit(&|v| v["rights"] = 0x10.into()),
        edit(&|v| v["rights"] = 0.into()),
        edit(&|v| v["sha256"] = "zz".repeat(32).into()),
        edit(&|v| v["sha256"] = "ab".into()),
        edit(&|v| v["expires_ms"] = 1_000_000.into()),
        edit(&|v| v["expires_ms"] = (1_000_000 + LIFE_MAX_MS + 1).into()),
        edit(&|v| v["session"] = "".into()),
        edit(&|v| v["session"] = "s".repeat(65).into()),
        edit(&|v| v["extra"] = 1.into()),
        b"not json".to_vec(),
        Vec::new(),
    ] {
        assert_eq!(
            decode("bot", &bad),
            None,
            "{}",
            String::from_utf8_lossy(&bad)
        );
    }
}

#[test]
fn the_index_keeps_valid_names_once_and_at_most_64() {
    let names: Vec<String> = (0..70).map(|i| format!("t{i}")).collect();
    let b = encode_index(names.iter().map(String::as_str));
    let back = decode_index(&b).unwrap();
    assert_eq!(back.len(), TOKENS_MAX);
    assert_eq!(back[0], "t0");
    let messy = br#"["a","a","~index","b c","","b"]"#;
    assert_eq!(decode_index(messy).unwrap(), ["a", "b"]);
    assert_eq!(decode_index(b"{}"), None);
}

#[test]
fn a_mint_is_checked_before_anything_is_made() {
    let r = Rights(Rights::READ_SCREEN);
    assert_eq!(
        check_mint("a", r, None, 0),
        Ok((r, u64::from(TOKEN_LIFE_DEFAULT_S) * 1000))
    );
    assert_eq!(
        check_mint("a", r, Some("work"), TOKEN_LIFE_MAX_S),
        Ok((r, LIFE_MAX_MS))
    );
    assert_eq!(
        check_mint("a", r, None, TOKEN_LIFE_MAX_S + 1),
        Err(MintError::Life)
    );
    assert_eq!(check_mint("a b", r, None, 0), Err(MintError::Name));
    assert_eq!(check_mint(INDEX, r, None, 0), Err(MintError::Name));
    assert_eq!(
        check_mint("a", Rights(0xF0), None, 0),
        Err(MintError::Rights)
    );
    assert_eq!(check_mint("a", r, Some(""), 0), Err(MintError::Session));
    // Unknown bits are dropped, never kept.
    assert_eq!(
        check_mint("a", Rights(0xF1), None, 1).map(|x| x.0),
        Ok(Rights(Rights::READ_SCREEN))
    );
}

#[test]
fn the_table_holds_64_names_once_and_finds_by_hash() {
    let mut t = Table::default();
    for i in 0..TOKENS_MAX {
        let mut tok = [0u8; 32];
        tok[0] = i as u8;
        assert!(t.insert(entry(&format!("t{i}"), tok)));
    }
    assert!(!t.insert(entry("one-more", [0xEE; 32])), "the 65th");
    assert!(!t.insert(entry("t3", [0xEF; 32])), "a name taken");
    let mut tok = [0u8; 32];
    tok[0] = 5;
    assert_eq!(t.find(&tok, 1_500_000).map(|e| e.name.as_str()), Some("t5"));
    // Ended, unknown, or one bit off: nothing.
    assert!(t.find(&tok, 2_000_000).is_none());
    assert!(t.find(&[0xEE; 32], 1_500_000).is_none());
    tok[31] ^= 1;
    assert!(t.find(&tok, 1_500_000).is_none());
    // The token itself as a hash matches nothing either.
    let mut as_hash = [0u8; 32];
    as_hash[0] = 5;
    assert!(t.get("t5").is_some_and(|e| e.hash != as_hash));
    assert_eq!(t.take_ended(2_000_000).len(), TOKENS_MAX);
    assert!(t.is_empty());
}

/// A token narrows and never widens (R5): for every token, ceiling and
/// wish, the rights granted are a subset of each of the three, a
/// read-only connection never gets a right to write, and no bit this
/// build does not know is ever granted. Every value of each set is tried.
#[test]
fn granted_rights_are_a_subset_of_token_ceiling_and_wish() {
    for (role, paired_not_admin) in [
        (Role::ReadWrite, false),
        (Role::ReadWrite, true),
        (Role::ReadOnly, false),
    ] {
        let c = ceiling(role, paired_not_admin);
        for token in 0..=u8::MAX {
            for want in 0..=u8::MAX {
                let g = granted(c, Rights(token), Rights(want));
                assert_eq!(g.0 & !token, 0);
                assert_eq!(g.0 & !want, 0);
                assert_eq!(g.0 & !c.0, 0);
                assert_eq!(g.0 & !Rights::KNOWN, 0);
                if role == Role::ReadOnly || paired_not_admin {
                    assert!(!g.any(Rights::WRITE));
                }
            }
        }
    }
}
