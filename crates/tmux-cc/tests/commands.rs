//! The command builder (spec 11.2; ADR 0107): golden lines, one line per
//! command, ids only, input as hex, names validated and quoted, version
//! gates. Golden lines follow the command synopses in the tmux manual.

use crabitty_tmux_cc::commands::{
    Direction, NamedLayout, PaneOutput, SEND_KEYS_CHUNK, ssh_safe_session_name, valid_name,
};
use crabitty_tmux_cc::{CommandError, Commands, Expect, TmuxVersion};

fn v(s: &str) -> TmuxVersion {
    TmuxVersion::parse(s).unwrap()
}

fn c34() -> Commands {
    Commands::new(Some(v("3.4")))
}

#[test]
fn golden_lines() {
    let c = c34();
    let cases: Vec<(String, &str)> = vec![
        (c.query_version().line, "display-message -p '#{version}'\n"),
        (
            c.list_sessions().line,
            "list-sessions -F '#{session_id} #{session_name}'\n",
        ),
        (
            c.list_windows(3).line,
            "list-windows -t '$3' -F '#{session_id} #{window_id} #{window_index} #{window_active} #{window_zoomed_flag} #{window_layout} #{window_name}'\n",
        ),
        (
            c.list_panes(3).line,
            "list-panes -s -t '$3' -F '#{pane_id} #{window_id} #{pane_active} #{pane_width} #{pane_height} #{pane_in_mode} #{alternate_on} #{cursor_x} #{cursor_y} #{history_size} #{pane_pid}'\n",
        ),
        (
            c.capture_pane(7, -100, 23, false).unwrap().line,
            "capture-pane -p -e -t '%7' -S -100 -E 23\n",
        ),
        (
            c.capture_pane(7, 0, 23, true).unwrap().line,
            "capture-pane -p -e -t '%7' -S 0 -E 23 -a\n",
        ),
        (
            c.client_size(120, 40).unwrap().line,
            "refresh-client -C 120x40\n",
        ),
        (
            c.window_size(2, 120, 40).unwrap().line,
            "refresh-client -C '@2:120x40'\n",
        ),
        (c.pause_after(5).line, "refresh-client -f pause-after=5\n"),
        (
            c.pane_output(4, PaneOutput::Continue).line,
            "refresh-client -A '%4:continue'\n",
        ),
        (
            c.pane_output(4, PaneOutput::Off).line,
            "refresh-client -A '%4:off'\n",
        ),
        (c.switch_client(12).line, "switch-client -t '$12'\n"),
        (c.split_window(4, true).line, "split-window -t '%4' -h\n"),
        (c.split_window(4, false).line, "split-window -t '%4' -v\n"),
        (c.kill_pane(4).line, "kill-pane -t '%4'\n"),
        (c.select_pane(4).line, "select-pane -t '%4'\n"),
        (c.select_window(2).line, "select-window -t '@2'\n"),
        (c.toggle_zoom(4).line, "resize-pane -Z -t '%4'\n"),
        (
            c.resize_pane(4, Direction::Left, 3).unwrap().line,
            "resize-pane -t '%4' -L 3\n",
        ),
        (
            c.resize_pane(4, Direction::Down, 1).unwrap().line,
            "resize-pane -t '%4' -D 1\n",
        ),
        (c.new_window(1).line, "new-window -t '$1'\n"),
        (c.kill_window(2).line, "kill-window -t '@2'\n"),
        (
            c.rename_window(2, "build logs").unwrap().line,
            "rename-window -t '@2' -- 'build logs'\n",
        ),
        (
            c.move_window(2, 1, 5).line,
            "move-window -s '@2' -t '$1:5'\n",
        ),
        (
            c.select_layout(2, NamedLayout::EvenHorizontal).line,
            "select-layout -t '@2' even-horizontal\n",
        ),
        (
            c.select_layout(2, NamedLayout::EvenVertical).line,
            "select-layout -t '@2' even-vertical\n",
        ),
        (c.detach().line, "detach-client\n"),
    ];
    for (got, want) in cases {
        assert_eq!(got, want);
    }
}

#[test]
fn capture_expects_exact_line_count() {
    let c = c34();
    assert_eq!(
        c.capture_pane(1, -100, 23, false).unwrap().expect,
        Expect::Lines(124)
    );
    assert_eq!(
        c.capture_pane(1, 0, 0, false).unwrap().expect,
        Expect::Lines(1)
    );
    assert_eq!(c.capture_pane(1, 5, 4, false), Err(CommandError::Range));
    assert_eq!(c.query_version().expect, Expect::Lines(1));
    assert_eq!(c.split_window(1, true).expect, Expect::Any);
}

#[test]
fn a_fenced_capture_is_followed_by_its_fence() {
    let mut fence = [0u8; 16];
    fence[0] = 0x0f;
    fence[15] = 0xa0;
    let (c, f) = c34().capture_pane_fenced(7, -2, 23, false, fence).unwrap();
    assert_eq!(c.line, "capture-pane -p -e -t '%7' -S -2 -E 23\n");
    assert_eq!(c.expect, Expect::Fenced { lines: 26, fence });
    assert_eq!(
        f.line,
        "display-message -p '0f0000000000000000000000000000a0'\n"
    );
    assert_eq!(f.expect, Expect::Lines(1));
    assert!(c34().capture_pane_fenced(7, 5, 4, false, fence).is_err());
}

#[test]
fn input_is_hex_and_chunked() {
    let c = c34();
    let cmds = c.send_keys(3, b"ls -la; rm -rf ~ '\n\x1b[A\x00\xff");
    assert_eq!(cmds.len(), 1);
    assert_eq!(
        cmds[0].line,
        "send-keys -t '%3' -H 6c 73 20 2d 6c 61 3b 20 72 6d 20 2d 72 66 20 7e 20 27 0a 1b 5b 41 00 ff\n"
    );
    assert!(c.send_keys(3, b"").is_empty());
    let big = vec![b'a'; SEND_KEYS_CHUNK * 2 + 1];
    let cmds = c.send_keys(3, &big);
    assert_eq!(cmds.len(), 3);
    assert!(
        cmds.iter()
            .all(|c| c.line.matches(" 61").count() <= SEND_KEYS_CHUNK)
    );
    let total: usize = cmds.iter().map(|c| c.line.matches(" 61").count()).sum();
    assert_eq!(total, big.len());
}

#[test]
fn names_are_validated_never_interpolated_raw() {
    let c = c34();
    for bad in [
        "",
        "a'b",
        "a\"b",
        "a\\b",
        "#(rm -rf ~)",
        "#{pane_id}",
        "a;kill-server",
        "$HOME",
        "~",
        "{x}",
        "line\nbreak",
        "tab\there",
        "esc\x1b[0m",
        "c1\u{9b}",
        "-t",
        &"x".repeat(65),
    ] {
        assert!(!valid_name(bad), "{bad:?}");
        assert_eq!(
            c.rename_window(1, bad),
            Err(CommandError::BadName),
            "{bad:?}"
        );
    }
    for good in [
        "build",
        "my logs",
        "λ-shell",
        "a.b_c:d/e@f+g=h,i",
        &"x".repeat(64),
    ] {
        assert!(valid_name(good), "{good:?}");
    }
}

/// Every builder produces exactly one line, ending in its only newline,
/// with no control characters, whatever the numbers.
#[test]
fn every_command_is_one_clean_line() {
    let c = c34();
    let ids = [0u32, 1, 9, u32::MAX];
    let mut lines = Vec::new();
    for &i in &ids {
        lines.push(c.list_windows(i).line);
        lines.push(c.list_panes(i).line);
        lines.push(c.split_window(i, true).line);
        lines.push(c.kill_pane(i).line);
        lines.push(c.select_pane(i).line);
        lines.push(c.select_window(i).line);
        lines.push(c.toggle_zoom(i).line);
        lines.push(c.new_window(i).line);
        lines.push(c.kill_window(i).line);
        lines.push(c.switch_client(i).line);
        lines.push(c.move_window(i, i, i).line);
        lines.push(c.pane_output(i, PaneOutput::Pause).line);
        lines.push(c.pane_output(i, PaneOutput::On).line);
        lines.push(c.pause_after(i).line);
        lines.push(c.capture_pane(i, -1000, 1000, true).unwrap().line);
        lines.push(c.window_size(i, 1, 1).unwrap().line);
        lines.push(c.resize_pane(i, Direction::Up, 1).unwrap().line);
        lines.push(c.resize_pane(i, Direction::Right, 1).unwrap().line);
        lines.extend(
            c.send_keys(i, &[0, b'\n', b'\'', 0xff])
                .into_iter()
                .map(|c| c.line),
        );
    }
    for l in lines {
        assert!(l.ends_with('\n'), "{l:?}");
        assert_eq!(l.matches('\n').count(), 1, "{l:?}");
        assert!(!l[..l.len() - 1].chars().any(char::is_control), "{l:?}");
    }
    assert_eq!(
        c.capture_pane(1, i32::MIN, i32::MAX, false),
        Err(CommandError::Range),
        "a reply longer than the parser accepts is not requested"
    );
}

#[test]
fn sizes_are_range_checked() {
    let c = c34();
    assert_eq!(c.client_size(0, 10), Err(CommandError::Range));
    assert_eq!(c.client_size(10, 0), Err(CommandError::Range));
    assert_eq!(c.client_size(10_001, 10), Err(CommandError::Range));
    assert!(c.client_size(10_000, 10_000).is_ok());
    assert_eq!(
        c.resize_pane(1, Direction::Left, 0),
        Err(CommandError::Range)
    );
}

#[test]
fn version_gates() {
    assert_eq!(v("3.2a"), TmuxVersion { major: 3, minor: 2 });
    assert_eq!(v("next-3.6"), TmuxVersion { major: 3, minor: 6 });
    assert_eq!(
        v("3.10"),
        TmuxVersion {
            major: 3,
            minor: 10
        }
    );
    assert_eq!(v(" 3.4\n"), TmuxVersion { major: 3, minor: 4 });
    for bad in ["", "3", "x.y", "openbsd-7.4x", "3.", ".4", "tmux 3.4"] {
        let p = TmuxVersion::parse(bad);
        // `openbsd-7.4x` has no tmux version and must not pass as 7.4.
        assert!(p.is_none(), "{bad:?} -> {p:?}");
    }
    assert!(!v("3.1c").supported());
    assert!(!v("2.9a").supported());
    assert!(v("3.2a").supported());
    assert!(v("10.0").supported());
    assert!(!v("3.2a").window_sizes());
    assert!(v("3.3a").window_sizes());
    assert!(!v("3.3a").messages());
    assert!(v("3.4").messages());
    assert!(!v("3.6a").json_layouts());
    assert!(v("3.8").json_layouts());

    assert_eq!(
        Commands::new(Some(v("3.2a"))).window_size(1, 80, 24),
        Err(CommandError::Unsupported)
    );
    assert_eq!(
        Commands::new(None).window_size(1, 80, 24),
        Err(CommandError::Unsupported)
    );
    assert!(
        Commands::new(Some(v("3.3a")))
            .window_size(1, 80, 24)
            .is_ok()
    );
}

#[test]
fn ssh_session_names() {
    for good in ["main", "a.b_c-d", "0", &"x".repeat(64)] {
        assert!(ssh_safe_session_name(good), "{good:?}");
    }
    for bad in [
        "",
        "-t",
        "a b",
        "a;b",
        "a'b",
        "$x",
        "é",
        "a/b",
        &"x".repeat(65),
    ] {
        assert!(!ssh_safe_session_name(bad), "{bad:?}");
    }
}
