//! Fuzz target bodies. A body must never panic on any input.

use crate::reply;

/// Any bytes as a reply and as an event line: the readers refuse them or
/// accept them, and what they accept is within the bounds. The first byte
/// chooses the process id.
pub fn placement_reply(data: &[u8]) {
    let Some((&first, rest)) = data.split_first() else {
        return;
    };
    let pid = u32::from(first) + 1;
    if let Ok(list) = reply::clients(rest, pid) {
        assert!(
            rest.len() <= crate::MAX_REPLY_BYTES,
            "an accepted reply is small"
        );
        assert!(list.len() <= reply::MAX_OURS, "windows");
        for client in &list {
            assert_ne!(client.address, 0, "an address");
            if let Some(ws) = &client.facts.workspace {
                assert!(crate::names::name_ok(&ws.name), "a workspace name");
                assert!(ws.number.is_none_or(|n| n >= 1), "a workspace number");
            }
            if let Some((w, h)) = client.facts.size {
                assert!((1..=reply::MAX_PIXELS).contains(&w), "a width");
                assert!((1..=reply::MAX_PIXELS).contains(&h), "a height");
            }
            if client.facts.floating != Some(true) {
                assert_eq!(client.facts.position, None, "a tiled window's position");
                assert_eq!(client.facts.size, None, "a tiled window's size");
            }
        }
    }
    let _ = reply::version(rest);
    if let Ok(text) = std::str::from_utf8(rest) {
        let _ = reply::address(text);
        let _ = reply::parse_version(text);
        for line in text.lines() {
            match reply::event(line) {
                Some(reply::Event::Moved {
                    workspace: Some(ws),
                    ..
                }) => assert!(crate::names::name_ok(&ws.name), "a workspace name"),
                Some(reply::Event::Opened { address, .. } | reply::Event::Closed { address }) => {
                    assert_ne!(address, 0, "an address");
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::placement_reply;

    #[test]
    fn hostile_replies_do_not_panic() {
        let seeds: &[&[u8]] = &[
            b"",
            b"\x00",
            b"\x00[]",
            b"\x00[{\"address\": \"0x1\", \"pid\": 1, \"floating\": true, \"at\": [1, 2], \"size\": [3, 4], \"workspace\": {\"id\": 1, \"name\": \"1\"}}]",
            b"\x00[{\"address\": \"0x1\", \"pid\": 1, \"at\": [1e400, -1e400], \"size\": [-1, 99999999999999999999]}]",
            b"\x00[{\"pid\": 1, \"address\": \"0xffffffffffffffffff\"}]",
            b"\x00{\"version\": \"0.57.2\"}",
            b"\x00openwindow>>1,2,3,4\nmovewindowv2>>1,2,3\nclosewindow>>1\nchangefloatingmode>>1,1",
            b"\x00openwindow>>,,,\nmovewindowv2>>,,\n>>\n>>>>",
            b"\x00[{\"pid\": 1, \"address\": \"\\ud800\"}]",
            b"\x00\xff\xfe[",
        ];
        for seed in seeds {
            placement_reply(seed);
            // Every prefix and every single changed byte of a seed.
            for cut in 0..seed.len() {
                placement_reply(&seed[..cut]);
                let mut changed = seed.to_vec();
                for b in [0u8, b'"', b'[', b'}', b',', 0xff] {
                    changed[cut] = b;
                    placement_reply(&changed);
                }
            }
        }
        let mut deep = vec![0u8];
        deep.extend(std::iter::repeat_n(b'[', 200_000));
        placement_reply(&deep);
    }
}
