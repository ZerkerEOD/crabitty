//! Fuzz target bodies. A body must never panic on any input.

use crate::{Facts, i3ipc, reply};

/// What every accepted place of a window keeps to.
fn facts_within_bounds(facts: &Facts) {
    if let Some(ws) = &facts.workspace {
        assert!(crate::names::name_ok(&ws.name), "a workspace name");
        assert!(ws.number.is_none_or(|n| n >= 1), "a workspace number");
    }
    if let Some((w, h)) = facts.size {
        assert!((1..=reply::MAX_PIXELS).contains(&w), "a width");
        assert!((1..=reply::MAX_PIXELS).contains(&h), "a height");
    }
    if facts.floating != Some(true) {
        assert_eq!(facts.position, None, "a tiled window's position");
        assert_eq!(facts.size, None, "a tiled window's size");
    }
}

/// The same bytes as the readers of sway and i3 see them: a tree, a
/// window event, the replies to a command, a subscription and a version
/// request, and a stream of frames.
fn i3ipc_replies(rest: &[u8], pid: u32) {
    for owner in [i3ipc::Owner::Pid(pid), i3ipc::Owner::Window(pid)] {
        if let Ok(views) = i3ipc::tree(rest, owner) {
            assert!(views.len() <= reply::MAX_OURS, "windows");
            for v in &views {
                assert_ne!(v.id, 0, "a container id");
                facts_within_bounds(&v.facts);
                if let Some(output) = &v.output {
                    assert!(crate::names::name_ok(output), "an output name");
                }
            }
        }
        if let Ok(event) = i3ipc::window_event(rest, owner, Some("test.app.Terminal")) {
            assert_ne!(event.id, Some(0), "a container id");
        }
    }
    let _ = i3ipc::command_reply(rest);
    let _ = i3ipc::subscribe_reply(rest);
    let _ = i3ipc::version_reply(rest);
    let mut frames = i3ipc::Frames::default();
    for part in rest.chunks(7) {
        frames.feed(part);
        loop {
            match frames.pop() {
                Ok(Some(frame)) => {
                    assert!(frame.payload.len() <= crate::MAX_REPLY_BYTES, "a frame");
                }
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
}

/// Any bytes as a reply and as an event line of Hyprland, and as what
/// sway and i3 send: the readers refuse them or accept them, and what
/// they accept is within the bounds. The first byte chooses the process
/// id.
pub fn placement_reply(data: &[u8]) {
    let Some((&first, rest)) = data.split_first() else {
        return;
    };
    let pid = u32::from(first) + 1;
    i3ipc_replies(rest, pid);
    if let Ok(list) = reply::clients(rest, pid) {
        assert!(
            rest.len() <= crate::MAX_REPLY_BYTES,
            "an accepted reply is small"
        );
        assert!(list.len() <= reply::MAX_OURS, "windows");
        for client in &list {
            assert_ne!(client.address, 0, "an address");
            facts_within_bounds(&client.facts);
        }
    }
    let _ = reply::version(rest);
    if let Ok(Some(active)) = reply::active(rest) {
        assert!(
            rest.len() <= crate::MAX_REPLY_BYTES,
            "an accepted reply is small"
        );
        assert_ne!(active.address, 0, "an address");
        if let Some(ws) = &active.workspace {
            assert!(crate::names::name_ok(&ws.name), "a workspace name");
            assert!(ws.number.is_none_or(|n| n >= 1), "a workspace number");
        }
    }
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
            b"\x00{\"address\": \"0x1\", \"pid\": 9, \"title\": \"t\", \"workspace\": {\"id\": -98, \"name\": \"special:pad\"}}",
            b"\x00openwindow>>1,2,3,4\nmovewindowv2>>1,2,3\nclosewindow>>1\nchangefloatingmode>>1,1",
            b"\x00openwindow>>,,,\nmovewindowv2>>,,\n>>\n>>>>",
            b"\x00[{\"pid\": 1, \"address\": \"\\ud800\"}]",
            b"\x00\xff\xfe[",
            b"\x00{\"type\":\"workspace\",\"name\":\"3\",\"nodes\":[{\"id\":5,\"pid\":1,\"type\":\"floating_con\",\"rect\":{\"x\":1,\"y\":2,\"width\":3,\"height\":4}}]}",
            b"\x00{\"change\":\"new\",\"container\":{\"id\":5,\"pid\":1,\"app_id\":\"test.app.Terminal\"}}",
            b"\x00[{\"success\":false,\"error\":\"x\"}]",
            b"\x00i3-ipc\x02\x00\x00\x00\x04\x00\x00\x00{}i3-ipc\x00\x00\x00\x00\x03\x00\x00\x80",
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
