use super::*;

const PID: u32 = 4242;
const APP: &str = "test.app.Terminal";

fn header(len: u32, kind: u32) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&len.to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out
}

// ------------------------------------------------------------- frames

#[test]
fn a_frame_is_magic_length_type_payload_in_native_order() {
    let f = frame(Message::RunCommand, b"floating enable").unwrap();
    assert_eq!(&f[..6], b"i3-ipc");
    assert_eq!(&f[6..10], &15u32.to_ne_bytes());
    assert_eq!(&f[10..14], &0u32.to_ne_bytes());
    assert_eq!(&f[14..], b"floating enable");
    assert_eq!(
        frame(Message::GetTree, b"").unwrap(),
        header(0, 4),
        "GET_TREE has no payload"
    );
    assert_eq!(Message::Subscribe.code(), 2);
    assert_eq!(Message::GetVersion.code(), 7);
    assert_eq!(WINDOW_EVENT, 0x8000_0003);
}

#[test]
fn frames_are_cut_however_the_bytes_arrive() {
    let mut bytes = frame(Message::GetTree, b"{}").unwrap();
    let mut event = header(3, WINDOW_EVENT);
    event.extend_from_slice(b"abc");
    bytes.extend_from_slice(&event);
    for cut in 0..bytes.len() {
        let mut frames = Frames::default();
        let mut got = Vec::new();
        for part in [&bytes[..cut], &bytes[cut..]] {
            frames.feed(part);
            while let Some(f) = frames.pop().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), 2, "{cut}");
        assert_eq!(
            got[0],
            Frame {
                kind: 4,
                payload: b"{}".to_vec()
            }
        );
        assert!(!got[0].is_event());
        assert!(got[1].is_event());
        assert_eq!(got[1].payload, b"abc");
        assert!(!frames.partial());
    }
}

#[test]
fn a_short_header_waits_and_a_wrong_one_ends_the_stream() {
    let mut frames = Frames::default();
    frames.feed(b"i3-ip");
    assert_eq!(frames.pop(), Ok(None));
    assert!(frames.partial());
    frames.feed(b"c\x00\x00");
    assert_eq!(frames.pop(), Ok(None));

    for bad in [
        &b"i3-ipX"[..],
        b"x",
        b"I3-IPC\0\0\0\0\0\0\0\0",
        b"{\"success\":true}",
    ] {
        let mut frames = Frames::default();
        frames.feed(bad);
        assert_eq!(frames.pop(), Err(PlaceError::Malformed), "{bad:?}");
    }
}

#[test]
fn a_length_over_the_cap_is_refused_before_it_is_read() {
    let cap = u32::try_from(MAX_REPLY_BYTES).unwrap();
    let mut frames = Frames::default();
    frames.feed(&header(cap + 1, 4));
    assert_eq!(frames.pop(), Err(PlaceError::TooLarge));
    let mut frames = Frames::default();
    frames.feed(&header(u32::MAX, 4));
    assert_eq!(frames.pop(), Err(PlaceError::TooLarge));
    // At the cap the frame is awaited.
    let mut frames = Frames::default();
    frames.feed(&header(cap, 4));
    assert_eq!(frames.pop(), Ok(None));
}

// --------------------------------------------------------------- tree

/// A tree in the shape sway-ipc(7) documents, with one tiled and one
/// floating window of this process, a window of another process with a
/// title that a name would accept, the scratchpad, and fields the reader
/// does not know.
const TREE: &str = r#"{
  "id": 1, "name": "root", "type": "root", "rect": {"x":0,"y":0,"width":3840,"height":1080},
  "nodes": [
    {"id": 2147483647, "name": "__i3", "type": "output", "nodes": [
      {"id": 2147483646, "name": "__i3_scratch", "type": "workspace", "nodes": [],
       "floating_nodes": [
        {"id": 40, "type": "floating_con", "pid": 4242, "app_id": "test.app.Terminal",
         "rect": {"x": 1, "y": 2, "width": 300, "height": 200}, "nodes": [], "floating_nodes": []}
       ]}
    ]},
    {"nodes": [
      {"type": "workspace", "nodes": [
        {"id": 7, "name": "split", "type": "con", "layout": "splith", "nodes": [
          {"id": 10, "name": "~/src", "type": "con", "pid": 4242, "app_id": "test.app.Terminal",
           "shell": "xdg_shell", "visible": true, "focused": true, "floating": null,
           "rect": {"x": 0, "y": 30, "width": 960, "height": 1050}, "nodes": [], "floating_nodes": []},
          {"id": 11, "name": "secret", "type": "con", "pid": 999, "app_id": "other.app",
           "rect": {"x": 960, "y": 30, "width": 960, "height": 1050}, "nodes": [], "floating_nodes": []}
        ], "floating_nodes": []}
       ],
       "floating_nodes": [
        {"id": 12, "name": "float me", "type": "floating_con", "pid": 4242,
         "app_id": "test.app.Terminal", "marks": ["x"], "sticky": false,
         "rect": {"x": -100, "y": 200, "width": 640, "height": 480},
         "nodes": [], "floating_nodes": []}
       ], "name": "3:mail", "id": 5, "num": 3}
     ], "type": "output", "name": "DP-1", "id": 3, "future_field": {"a": [1, {"b": 2}]}},
    {"id": 4, "name": "HDMI-A-1", "type": "output", "nodes": [
      {"id": 6, "name": "4", "type": "workspace", "nodes": [
        {"id": 13, "type": "con", "pid": 4242, "app_id": null, "rect": {"x":0,"y":0,"width":1,"height":1},
         "nodes": [], "floating_nodes": []}
      ], "floating_nodes": []}
    ]}
  ],
  "floating_nodes": []
}"#;

fn ws(name: &str, number: Option<i32>) -> Option<Workspace> {
    Some(Workspace {
        name: name.to_owned(),
        number,
    })
}

#[test]
fn only_this_process_windows_are_kept_with_their_place() {
    let views = tree(TREE.as_bytes(), Owner::Pid(PID)).unwrap();
    let ids: Vec<u64> = views.iter().map(|v| v.id).collect();
    assert_eq!(ids, [40, 10, 12, 13]);
    let by = |id: u64| views.iter().find(|v| v.id == id).unwrap();

    // The scratchpad is no workspace, and its output is sway's own.
    assert_eq!(by(40).facts.workspace, None);
    assert_eq!(by(40).output, None);
    assert_eq!(by(40).facts.floating, Some(true));

    // Keys come in any order: the workspace's name after its nodes.
    assert_eq!(by(10).facts.workspace, ws("3:mail", None));
    assert_eq!(by(10).output.as_deref(), Some("DP-1"));
    assert_eq!(
        by(10).facts,
        Facts {
            workspace: ws("3:mail", None),
            floating: Some(false),
            position: None,
            size: None,
            state: None,
        }
    );
    assert_eq!(
        by(12).facts,
        Facts {
            workspace: ws("3:mail", None),
            floating: Some(true),
            position: Some((-100, 200)),
            size: Some((640, 480)),
            state: None,
        }
    );
    assert_eq!(by(13).facts.workspace, ws("4", Some(4)));
    assert_eq!(by(13).output.as_deref(), Some("HDMI-A-1"));

    assert!(tree(TREE.as_bytes(), Owner::Pid(1)).unwrap().is_empty());
}

#[test]
fn i3_windows_are_found_by_their_x11_id() {
    let i3 = r#"{"id": 1, "type": "root", "nodes": [
      {"id": 2, "type": "output", "name": "eDP-1", "nodes": [
        {"id": 3, "type": "workspace", "name": "1", "nodes": [
          {"id": 94, "type": "con", "window": 31457283, "floating": "auto_off",
           "window_properties": {"class": "Other", "title": "a title"}, "nodes": []},
          {"id": 95, "type": "con", "window": 31457290, "floating": "user_on",
           "rect": {"x": 5, "y": 6, "width": 70, "height": 80}, "nodes": []}
        ], "floating_nodes": []}]}]}"#;
    let views = tree(i3.as_bytes(), Owner::Window(31_457_290)).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].id, 95);
    assert_eq!(views[0].output.as_deref(), Some("eDP-1"));
    assert_eq!(
        views[0].facts,
        Facts {
            workspace: ws("1", Some(1)),
            floating: Some(true),
            position: Some((5, 6)),
            size: Some((70, 80)),
            state: None,
        }
    );
    // A window id of 0 is nobody's; sway's tree has no `window` for a
    // Wayland window.
    assert!(tree(i3.as_bytes(), Owner::Window(0)).unwrap().is_empty());
    assert!(
        tree(TREE.as_bytes(), Owner::Window(PID))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_tree_that_is_not_nodes_is_refused() {
    for bad in [
        &b""[..],
        b"[]",
        b"null",
        b"{\"nodes\": 3}",
        b"{\"nodes\": [1]}",
        b"{\"nodes\": [{}], \"floating_nodes\": {}}",
        b"{} trailing",
        b"{\"id\": 1,}",
    ] {
        assert_eq!(
            tree(bad, Owner::Pid(PID)),
            Err(PlaceError::Malformed),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
    assert_eq!(tree(b"{}", Owner::Pid(PID)), Ok(Vec::new()));
}

#[test]
fn values_of_the_wrong_type_count_as_absent() {
    let odd = br#"{"type": "workspace", "name": "two words", "nodes": [
      {"id": "10", "pid": 4242},
      {"id": 0, "pid": 4242},
      {"id": -3, "pid": 4242},
      {"id": 11, "pid": "4242"},
      {"id": 12, "pid": 4242.0, "type": "floating_con", "rect": [1, 2, 3, 4]},
      {"id": 13, "pid": 4242, "type": "floating_con",
       "rect": {"x": 1e300, "y": 0, "width": 70000, "height": 5}},
      {"id": 14, "pid": 4242, "type": ["con"], "floating": 7, "rect": "0,0"},
      {"id": 14, "pid": 4242}
    ]}"#;
    let views = tree(odd, Owner::Pid(PID)).unwrap();
    let ids: Vec<u64> = views.iter().map(|v| v.id).collect();
    assert_eq!(ids, [12, 13, 14]);
    for v in &views {
        assert_eq!(v.facts.workspace, None, "a name with a space is not kept");
    }
    assert_eq!(views[0].facts.floating, Some(true));
    assert_eq!((views[0].facts.position, views[0].facts.size), (None, None));
    assert_eq!((views[1].facts.position, views[1].facts.size), (None, None));
    assert_eq!(views[2].facts.floating, Some(false));
}

#[test]
fn nesting_counts_and_size_are_bounded() {
    let deep = |n: usize| {
        let mut s = String::new();
        for _ in 0..n {
            s.push_str("{\"nodes\": [");
        }
        s.push_str("{\"id\": 9, \"pid\": 4242}");
        for _ in 0..n {
            s.push_str("]}");
        }
        s
    };
    // Each level of nodes is two levels of nesting.
    assert_eq!(tree(deep(15).as_bytes(), Owner::Pid(PID)).unwrap().len(), 1);
    assert_eq!(
        tree(deep(16).as_bytes(), Owner::Pid(PID)),
        Err(PlaceError::Malformed)
    );
    assert_eq!(
        tree(deep(100_000).as_bytes(), Owner::Pid(PID)),
        Err(PlaceError::Malformed)
    );

    let many = |n: usize, pid: u32| {
        let items: Vec<String> = (1..=n)
            .map(|i| format!("{{\"id\": {i}, \"pid\": {pid}}}"))
            .collect();
        format!("{{\"nodes\": [{}]}}", items.join(","))
    };
    assert_eq!(
        tree(many(MAX_OURS + 10, PID).as_bytes(), Owner::Pid(PID))
            .unwrap()
            .len(),
        MAX_OURS
    );
    assert!(
        tree(many(MAX_NODES - 1, 7).as_bytes(), Owner::Pid(PID))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        tree(many(MAX_NODES, 7).as_bytes(), Owner::Pid(PID)),
        Err(PlaceError::Malformed)
    );

    let mut large = vec![b' '; MAX_REPLY_BYTES + 1];
    large[0] = b'{';
    large[MAX_REPLY_BYTES] = b'}';
    assert_eq!(tree(&large, Owner::Pid(PID)), Err(PlaceError::TooLarge));
    assert_eq!(command_reply(&large), Err(PlaceError::TooLarge));
    assert_eq!(
        window_event(&large, Owner::Pid(PID), None),
        Err(PlaceError::TooLarge)
    );
}

#[test]
fn a_workspace_name_is_kept_only_when_it_may_be_sent_back() {
    assert_eq!(workspace_of("3"), ws("3", Some(3)));
    assert_eq!(workspace_of("03"), ws("03", None));
    assert_eq!(workspace_of("0"), ws("0", None));
    assert_eq!(workspace_of("2147483648"), ws("2147483648", None));
    assert_eq!(workspace_of("1:web"), ws("1:web", None));
    assert_eq!(workspace_of("__i3_scratch"), None);
    assert_eq!(workspace_of("a b"), None);
    assert_eq!(workspace_of(""), None);
}

// ------------------------------------------------------------- events

fn new_event(pid: u32, app: &str) -> String {
    format!(
        r#"{{"change": "new", "container": {{"id": 12, "name": null, "type": "con",
        "rect": {{"x": 0, "y": 0, "width": 0, "height": 0}}, "focused": false, "nodes": [],
        "floating_nodes": [], "window": null, "pid": {pid}, "app_id": "{app}",
        "window_properties": {{"class": "x"}}}}}}"#
    )
}

#[test]
fn a_window_event_says_what_changed_and_whose_it_is() {
    let owner = Owner::Pid(PID);
    let e = window_event(new_event(PID, APP).as_bytes(), owner, Some(APP)).unwrap();
    assert_eq!(
        e,
        WindowEvent {
            change: WindowChange::New,
            id: Some(12),
            ours: true,
            app: true,
            floating: Some(false),
        }
    );
    let other_app = window_event(new_event(PID, "other.app").as_bytes(), owner, Some(APP)).unwrap();
    assert!(other_app.ours && !other_app.app);
    let other_pid = window_event(new_event(999, APP).as_bytes(), owner, Some(APP)).unwrap();
    assert!(!other_pid.ours && other_pid.app);

    for (change, want) in [
        ("close", WindowChange::Close),
        ("move", WindowChange::Move),
        ("floating", WindowChange::Floating),
        ("focus", WindowChange::Other),
        ("title", WindowChange::Other),
        ("fullscreen_mode", WindowChange::Other),
    ] {
        let text = format!(
            r#"{{"container": {{"id": 5, "type": "floating_con", "pid": 4242}}, "change": "{change}"}}"#
        );
        let e = window_event(text.as_bytes(), owner, Some(APP)).unwrap();
        assert_eq!(e.change, want);
        assert_eq!(e.floating, Some(true));
        assert!(!e.app, "no app_id");
    }
    // i3 asks about no application id.
    let i3 = br#"{"change": "new", "container": {"id": 5, "window": 77, "floating": "auto_off"}}"#;
    let e = window_event(i3, Owner::Window(77), None).unwrap();
    assert!(e.ours && e.app);
    assert_eq!(e.floating, Some(false));

    for bad in [
        &b"{}"[..],
        b"{\"change\": \"new\"}",
        b"{\"change\": \"new\", \"container\": 3}",
        b"[]",
        b"",
    ] {
        assert_eq!(
            window_event(bad, owner, Some(APP)),
            Err(PlaceError::Malformed)
        );
    }
}

// ------------------------------------------------------------ replies

#[test]
fn a_command_reply_is_one_success_per_command() {
    assert_eq!(command_reply(br#"[{"success": true}]"#), Ok(()));
    assert_eq!(
        command_reply(br#"[{"success": true}, {"success": true}]"#),
        Ok(())
    );
    assert_eq!(
        command_reply(
            br#"[{"success": false, "parse_error": true, "error": "Invalid/unknown command"}]"#
        ),
        Err(PlaceError::Refused)
    );
    assert_eq!(
        command_reply(br#"[{"success": true}, {"success": false, "error": "x"}]"#),
        Err(PlaceError::Refused)
    );
    for bad in [
        &b"[]"[..],
        b"{\"success\": true}",
        b"[{}]",
        b"[{\"success\": \"true\"}]",
        b"[1]",
        b"",
    ] {
        assert_eq!(command_reply(bad), Err(PlaceError::Malformed), "{bad:?}");
    }
    let many = format!(
        "[{}]",
        vec![r#"{"success":true}"#; MAX_RESULTS + 1].join(",")
    );
    assert_eq!(command_reply(many.as_bytes()), Err(PlaceError::Malformed));
}

#[test]
fn the_subscription_and_the_version_are_read_as_documented() {
    assert_eq!(subscribe_reply(br#"{"success": true}"#), Ok(()));
    assert_eq!(
        subscribe_reply(br#"{"success": false}"#),
        Err(PlaceError::Refused)
    );
    assert_eq!(subscribe_reply(b"[]"), Err(PlaceError::Malformed));

    let v = br#"{"human_readable": "1.12 (Jun 2026, branch 'v1.12')", "variant": "sway",
        "major": 1, "minor": 12, "patch": 0, "loaded_config_file_name": "/x/config"}"#;
    assert_eq!(
        version_reply(v),
        Ok(Version {
            major: 1,
            minor: 12,
            patch: 0
        })
    );
    for bad in [
        &br#"{"major": 1, "minor": 12}"#[..],
        br#"{"major": -1, "minor": 0, "patch": 0}"#,
        br#"{"major": "1", "minor": 0, "patch": 0}"#,
        br#"{"major": 10000000, "minor": 0, "patch": 0}"#,
        b"[]",
    ] {
        assert_eq!(version_reply(bad), Err(PlaceError::Malformed));
    }
}

// ----------------------------------------------------------- commands

/// The bytes `name_ok` accepts.
const ACCEPTED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.:+-";

/// Splits a command string the way sway(5) and i3's user's guide
/// describe it: commands end at `;` or `,` outside quotes, and an
/// argument in `"..."` or `'...'` may hold spaces. A backslash is taken
/// as escaping the next byte, the most generous reading, so a test that
/// passes here passes under any stricter one. Gives the commands, each a
/// list of (argument, was quoted).
fn split_commands(text: &str) -> Option<Vec<Vec<(String, bool)>>> {
    let bytes = text.as_bytes();
    let mut commands = vec![Vec::new()];
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' => i += 1,
            b';' | b',' => {
                commands.push(Vec::new());
                i += 1;
            }
            q @ (b'"' | b'\'') => {
                let mut arg = Vec::new();
                i += 1;
                loop {
                    let b = *bytes.get(i)?;
                    if b == b'\\' {
                        arg.push(*bytes.get(i + 1)?);
                        i += 2;
                    } else if b == q {
                        i += 1;
                        break;
                    } else {
                        arg.push(b);
                        i += 1;
                    }
                }
                commands
                    .last_mut()?
                    .push((String::from_utf8(arg).ok()?, true));
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !matches!(bytes[i], b' ' | b'\t' | b';' | b',' | b'"' | b'\'')
                {
                    i += 1;
                }
                commands
                    .last_mut()?
                    .push((text[start..i].to_owned(), false));
            }
        }
    }
    Some(commands)
}

/// `command` is one command whose last argument is `name`, quoted.
fn one_command_ending_in(command: &str, name: &str) {
    let commands = split_commands(command).expect("the quotes close");
    assert_eq!(commands.len(), 1, "one command: {command}");
    let last = commands[0].last().expect("an argument");
    assert_eq!(last, &(name.to_owned(), true), "{command}");
    // Every other argument is a fixed word, a number or the criteria.
    for (arg, quoted) in &commands[0][..commands[0].len() - 1] {
        assert!(!quoted, "{command}");
        assert!(
            arg.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'[' | b']' | b'=' | b'_')),
            "{command}"
        );
    }
}

fn check_name(name: &str) {
    let workspace = Workspace {
        name: name.to_owned(),
        number: None,
    };
    if let Some(command) = move_to_workspace(77, &workspace) {
        assert!(command.starts_with("[con_id=77] move container to workspace \""));
        one_command_ending_in(&command, name);
    }
    if let Some(command) = move_to_output(77, name) {
        assert!(command.starts_with("[con_id=77] move container to output \""));
        one_command_ending_in(&command, name);
    }
}

/// Every name the allow-list accepts gives, when it is sent at all, one
/// quoted string and one command.
#[test]
fn every_accepted_name_gives_one_quoted_string_and_one_command() {
    for &a in ACCEPTED {
        check_name(std::str::from_utf8(&[a]).unwrap());
        for &b in ACCEPTED {
            check_name(std::str::from_utf8(&[a, b]).unwrap());
            for &c in b".:+-_0aZ" {
                check_name(std::str::from_utf8(&[a, b, c]).unwrap());
            }
        }
    }
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut step = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..5000 {
        let len = 1 + (step() % 128) as usize;
        let name: Vec<u8> = (0..len)
            .map(|_| ACCEPTED[(step() % ACCEPTED.len() as u64) as usize])
            .collect();
        let name = String::from_utf8(name).unwrap();
        assert!(name_ok(&name));
        check_name(&name);
    }
}

/// A name that is not accepted never becomes a command, whatever it
/// holds.
#[test]
fn a_name_outside_the_allow_list_gives_no_command() {
    for bad in [
        "",
        "a b",
        "a\"b",
        "a'b",
        "a\\b",
        "a;b",
        "a,b",
        "a]b",
        "a\nb",
        "3\"; exec rm -rf ~; \"",
        "x, exec foo",
        "é",
        &"a".repeat(129),
    ] {
        let workspace = Workspace {
            name: bad.to_owned(),
            number: None,
        };
        assert_eq!(workspace_arg(&workspace), None, "{bad:?}");
        assert_eq!(move_to_workspace(1, &workspace), None, "{bad:?}");
        assert_eq!(output_arg(bad), None, "{bad:?}");
        assert_eq!(move_to_output(1, bad), None, "{bad:?}");
    }
    for &b in &[
        0u8, b' ', b'"', b'\'', b'\\', b';', b',', b'[', b']', b'\n', 0x7f,
    ] {
        let name = format!("a{}b", char::from(b));
        assert_eq!(output_arg(&name), None, "{b}");
    }
}

#[test]
fn a_word_with_a_meaning_of_its_own_is_not_sent_as_a_name() {
    for word in [
        "next",
        "prev",
        "NEXT",
        "next_on_output",
        "prev_on_output",
        "back_and_forth",
        "current",
        "number",
        "--no-auto-back-and-forth",
        "-1",
        "__i3_scratch",
    ] {
        let workspace = Workspace {
            name: word.to_owned(),
            number: None,
        };
        assert_eq!(workspace_arg(&workspace), None, "{word}");
    }
    for word in [
        "current",
        "up",
        "Left",
        "right",
        "down",
        "primary",
        "nonprimary",
        "next",
        "-x",
        "__i3",
    ] {
        assert_eq!(output_arg(word), None, "{word}");
    }
    let named = |n: &str| Workspace {
        name: n.to_owned(),
        number: None,
    };
    assert_eq!(workspace_arg(&named("3")).as_deref(), Some("\"3\""));
    assert_eq!(
        workspace_arg(&named("1:mail")).as_deref(),
        Some("\"1:mail\"")
    );
    assert_eq!(
        workspace_arg(&named("nextcloud")).as_deref(),
        Some("\"nextcloud\"")
    );
    assert_eq!(output_arg("DP-1").as_deref(), Some("\"DP-1\""));
}

#[test]
fn the_commands_are_the_documented_forms() {
    let three = Workspace {
        name: "3".to_owned(),
        number: Some(3),
    };
    assert_eq!(
        move_to_workspace(12, &three).as_deref(),
        Some("[con_id=12] move container to workspace \"3\"")
    );
    assert_eq!(
        move_to_output(12, "HDMI-A-1").as_deref(),
        Some("[con_id=12] move container to output \"HDMI-A-1\"")
    );
    assert_eq!(floating_enable(12), "[con_id=12] floating enable");
    assert_eq!(
        move_position(Dialect::Sway, 12, -100, 20),
        "[con_id=12] move absolute position -100 20"
    );
    assert_eq!(
        move_position(Dialect::I3, 12, 5, 6),
        "[con_id=12] move position 5 px 6 px"
    );
    assert_eq!(
        resize(12, 640, 480),
        "[con_id=12] resize set width 640 px height 480 px"
    );
    for command in [
        floating_enable(u64::MAX),
        move_position(Dialect::Sway, u64::MAX, i32::MIN, i32::MAX),
        resize(u64::MAX, u32::MAX, u32::MAX),
    ] {
        let parts = split_commands(&command).unwrap();
        assert_eq!(parts.len(), 1, "{command}");
    }
    assert_eq!(SUBSCRIBE_WINDOW, b"[\"window\"]");
}
