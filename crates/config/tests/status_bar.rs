//! The keys of the status bar, the overview and the right-click rule:
//! `[status_bar]` (with `[status_bar.format]` and `[[status_bar.command]]`),
//! `[sessiond.status_command]`, `[overview]` and `mouse.right_click`.
//! Parsing, defaults, the errors and where they point, files without the
//! new keys, placement, the user file and the snapshot.

use crabitty_config::edit::{self, Edit};
use crabitty_config::model::{
    BarCommand, BarItem, BarShow, CommandPlace, OverviewEnter, OverviewExpand, RightClick,
};
use crabitty_config::placement::{is_host_only, is_synced};
use crabitty_config::units::Duration;
use crabitty_config::{
    ApplyScope, Config, Diagnostic, Layer, SETTINGS, Severity, decode_snapshot, encode_snapshot,
    parse_str, scope_of, validate,
};

fn parsed(text: &str) -> Config {
    parse_str(text, Layer::User)
        .unwrap_or_else(|r| panic!("{text}\n{:#?}", r.diagnostics))
        .config
}

fn errors(text: &str) -> Vec<Diagnostic> {
    match parse_str(text, Layer::User) {
        Ok(l) => panic!("accepted: {text}\n{:?}", l.config.status_bar),
        Err(r) => r
            .diagnostics
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect(),
    }
}

/// Broken, this shows a default that changes what a file without the new
/// keys does: the window bar shown, the terminal line's items moved, the
/// overview collapsed, or right-click handed to the program.
#[test]
fn defaults() {
    let c = Config::default();
    assert_eq!(c.status_bar.show, BarShow::Off);
    assert_eq!(c.status_bar.interval, Duration::from_secs(2));
    assert_eq!(c.overview.expand, OverviewExpand::All);
    assert_eq!(c.overview.enter, OverviewEnter::Window);
    assert_eq!(c.mouse.right_click, RightClick::Ask);
    assert!(c.sessiond.status_command.is_empty());
    assert!(c.status_bar.command.is_empty());
    // A file of the last version, without any new key, loads to these.
    let old = "[mouse]\nscroll_lines = 5\n[sessions]\non_close = \"detach\"\n\
               [client]\nstatus = \"top\"\n[sessiond]\nplugins = false\n";
    let l = parsed(old);
    assert_eq!(l.status_bar, c.status_bar);
    assert_eq!(l.overview, c.overview);
    assert_eq!(l.mouse.right_click, RightClick::Ask);
    assert_eq!(l.mouse.scroll_lines, 5);
    assert_eq!(
        l.client.status,
        crabitty_config::model::StatusPosition::Top,
        "client.status stays the terminal client's position"
    );
}

/// Broken, this shows a value of a choice key read as another one, or
/// written differently in the two spellings of the table.
#[test]
fn choice_keys_parse_in_both_spellings() {
    for (text, want) in [
        ("ask", RightClick::Ask),
        ("menu", RightClick::Menu),
        ("program", RightClick::Program),
    ] {
        let table = parsed(&format!("[mouse]\nright_click = \"{text}\"\n"));
        assert_eq!(table.mouse.right_click, want);
        assert_eq!(parsed(&format!("mouse.right_click = \"{text}\"\n")), table);
    }
    for (text, want) in [
        ("all", OverviewExpand::All),
        ("sessions", OverviewExpand::Sessions),
        ("none", OverviewExpand::None),
    ] {
        assert_eq!(
            parsed(&format!("[overview]\nexpand = \"{text}\"\n"))
                .overview
                .expand,
            want
        );
    }
    for (text, want) in [
        ("window", OverviewEnter::Window),
        ("here", OverviewEnter::Here),
    ] {
        assert_eq!(
            parsed(&format!("overview.enter = \"{text}\"\n"))
                .overview
                .enter,
            want
        );
    }
    for (text, want) in [
        ("off", BarShow::Off),
        ("top", BarShow::Top),
        ("bottom", BarShow::Bottom),
    ] {
        assert_eq!(
            parsed(&format!("[status_bar]\nshow = \"{text}\"\n"))
                .status_bar
                .show,
            want
        );
    }
    for bad in [
        "mouse.right_click = \"paste\"\n",
        "overview.expand = \"some\"\n",
        "overview.enter = \"tab\"\n",
        "status_bar.show = \"left\"\n",
        "status_bar.show = true\n",
    ] {
        assert!(!errors(bad).is_empty(), "{bad}");
    }
}

/// Broken, this shows a whole bar that does not load as written, or an
/// item that comes back with another spelling.
#[test]
fn a_whole_bar_loads() {
    let text = r#"
[status_bar]
show = "bottom"
left = ["session", "host", "folder", "program"]
center = ["tabs", "text:on call"]
right = ["cmd:branch", "cmd:builds", "plugin:com.example.tool", "plugins", "cpu", "load", "memory", "disk:/", "disk:/home", "battery", "uptime", "date", "time", "jobs", "marks", "prefix"]
interval = "5s"
separator = " | "

[status_bar.format]
time = "%H:%M:%S"
cpu = "{percent}%"

[[status_bar.command]]
name = "branch"
argv = ["git", "branch", "--show-current"]
interval = "30s"
timeout = "3s"

[[status_bar.command]]
name = "builds"
on = "session"

[[status_bar.command]]
name = "users"
command = "who | wc -l"
shell = true

[sessiond.status_command.builds]
argv = ["/opt/bin/build-status"]
timeout = "500ms"
"#;
    let c = parsed(text);
    let b = &c.status_bar;
    assert_eq!(b.show, BarShow::Bottom);
    assert_eq!(b.right.len(), 16);
    assert_eq!(b.right[7], BarItem::Disk("/".into()));
    assert_eq!(b.center[1], BarItem::Text("on call".into()));
    assert_eq!(b.right[2], BarItem::Plugin("com.example.tool".into()));
    assert_eq!(b.interval, Duration::from_secs(5));
    assert_eq!(b.separator, " | ");
    assert_eq!(b.format.time, "%H:%M:%S");
    assert_eq!(
        b.format.date, "%a %d %b",
        "an unset format keeps its default"
    );
    assert_eq!(b.command.len(), 3);
    assert_eq!(
        b.command[0],
        BarCommand {
            name: "branch".into(),
            argv: vec!["git".into(), "branch".into(), "--show-current".into()],
            command: None,
            shell: false,
            interval: Duration::from_secs(30),
            timeout: Duration::from_secs(3),
            on: CommandPlace::Here,
        }
    );
    assert_eq!(b.command[1].on, CommandPlace::Session);
    assert_eq!(b.command[1].interval, Duration::from_secs(10));
    assert_eq!(b.command[1].timeout, Duration::from_secs(2));
    assert!(b.command[2].shell);
    let def = &c.sessiond.status_command["builds"];
    assert_eq!(def.argv, ["/opt/bin/build-status"]);
    assert_eq!(def.timeout, Duration::from_millis(500));
    assert_eq!(validate(&c), Ok(()));
    // The items write back as they were read.
    let t = edit::config_table(&c).expect("a table");
    let right = edit::lookup(&t, "status_bar.right").expect("right");
    assert_eq!(
        right
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()[7..9],
        ["disk:/", "disk:/home"]
    );
    // And through the startup cache.
    assert_eq!(decode_snapshot(&encode_snapshot(3, &c), 3), Some(c));
}

/// Broken, this shows an unknown item accepted, the error not naming it
/// and the known ones, or the error pointing elsewhere than the item.
#[test]
fn an_unknown_item_is_an_error_that_names_it() {
    let e = errors("[status_bar]\nleft = [\"session\", \"clock\"]\n");
    assert_eq!(e.len(), 1, "{e:#?}");
    assert_eq!((e[0].line, e[0].column), (2, 20), "{e:#?}");
    assert!(
        e[0].message.contains("`status_bar.left`"),
        "{}",
        e[0].message
    );
    assert!(e[0].message.contains("\"clock\""), "{}", e[0].message);
    for name in [
        "\"session\"",
        "\"disk:PATH\"",
        "\"cmd:NAME\"",
        "\"text:TEXT\"",
    ] {
        assert!(e[0].message.contains(name), "{name}: {}", e[0].message);
    }
    for bad in [
        "status_bar.center = [\"Tabs\"]\n",
        "status_bar.right = [\"disk:\"]\n",
        "status_bar.right = [\"plugin:tool\"]\n",
        "status_bar.right = [\"text:\"]\n",
        "status_bar.right = [1]\n",
        "status_bar.right = \"time\"\n",
    ] {
        assert!(!errors(bad).is_empty(), "{bad}");
    }
}

/// Broken, this shows a limit of the table not enforced when the file is
/// read: list length, disks, separator, formats, interval.
#[test]
fn limits() {
    let many: Vec<String> = (0..17).map(|_| "\"time\"".to_owned()).collect();
    assert!(!errors(&format!("status_bar.left = [{}]\n", many.join(", "))).is_empty());
    // Five disks in one list, and five spread over the three.
    assert!(
        !errors(
            "status_bar.left = [\"disk:/a\", \"disk:/b\", \"disk:/c\", \"disk:/d\", \"disk:/e\"]\n"
        )
        .is_empty()
    );
    let e = errors(
        "[status_bar]\nleft = [\"disk:/a\", \"disk:/b\"]\ncenter = [\"disk:/c\"]\n\
         right = [\"disk:/d\", \"disk:/e\"]\n",
    );
    assert!(e.iter().any(|d| d.message.contains("disk")), "{e:#?}");
    for bad in [
        "status_bar.interval = \"999ms\"\n",
        "status_bar.interval = \"61s\"\n",
        "status_bar.interval = 2\n",
        "status_bar.separator = \"-----------------\"\n",
        "status_bar.separator = \"\\t\"\n",
        "status_bar.format.time = \"%Q\"\n",
        "status_bar.format.cpu = \"{used}\"\n",
        "status_bar.format.memory = \"{used\"\n",
        "status_bar.format.nope = \"x\"\n",
    ] {
        match parse_str(bad, Layer::User) {
            Err(_) => {}
            // An unknown key is a warning, as everywhere in the file.
            Ok(l) if bad.contains("nope") => assert_eq!(l.warnings.len(), 1, "{bad}"),
            Ok(_) => panic!("accepted: {bad}"),
        }
    }
    assert_eq!(
        parsed("status_bar.interval = \"60s\"\n")
            .status_bar
            .interval,
        Duration::from_secs(60)
    );
    assert_eq!(
        parsed("status_bar.interval = \"1s\"\n").status_bar.interval,
        Duration::from_secs(1)
    );
}

/// Broken, this shows a command that would run in a way nobody asked for
/// accepted: a shell without `shell = true`, a program sent to the
/// session's computer, a timeout over ten seconds, a misspelt key taken
/// as its default, more than eight commands, a name used twice, or a
/// `cmd:` item without its command.
#[test]
fn command_entries() {
    for bad in [
        // No program.
        "[[status_bar.command]]\nname = \"a\"\n",
        // A shell line without the switch, and the switch with argv.
        "[[status_bar.command]]\nname = \"a\"\ncommand = \"ls | wc\"\n",
        "[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\nshell = true\n",
        // Both.
        "[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\ncommand = \"ls\"\nshell = true\n",
        // A program for the session's computer.
        "[[status_bar.command]]\nname = \"a\"\non = \"session\"\nargv = [\"ls\"]\n",
        // Limits.
        "[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\ntimeout = \"11s\"\n",
        "[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\ninterval = \"500ms\"\n",
        "[[status_bar.command]]\nname = \"A b\"\nargv = [\"ls\"]\n",
        "[[status_bar.command]]\nargv = [\"ls\"]\n",
        // A misspelt key.
        "[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\nshel = true\n",
        "[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\non = \"there\"\n",
        // Twice.
        "[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\n[[status_bar.command]]\nname = \"a\"\nargv = [\"ls\"]\n",
        // An item without its command.
        "status_bar.right = [\"cmd:nope\"]\n",
        "status_bar.command = [1]\n",
    ] {
        assert!(!errors(bad).is_empty(), "{bad}");
    }
    let nine: String = (0..9)
        .map(|i| format!("[[status_bar.command]]\nname = \"c{i}\"\nargv = [\"ls\"]\n"))
        .collect();
    assert!(!errors(&nine).is_empty());
    let eight: String = (0..8)
        .map(|i| format!("[[status_bar.command]]\nname = \"c{i}\"\nargv = [\"ls\"]\n"))
        .collect();
    assert_eq!(parsed(&eight).status_bar.command.len(), 8);
    // The item and its command may come from two layers: the rule is
    // checked on the merged result.
    let c = parsed(
        "status_bar.right = [\"cmd:w\"]\n[[status_bar.command]]\nname = \"w\"\nargv = [\"date\"]\n",
    );
    assert_eq!(c.status_bar.right, [BarItem::Cmd("w".into())]);
}

/// Broken, this shows the daemon's own table accepting a command it could
/// not run safely, or a misspelt key taken as its default.
#[test]
fn the_daemons_command_table() {
    for bad in [
        "[sessiond.status_command.a]\n",
        "[sessiond.status_command.a]\nargv = []\n",
        "[sessiond.status_command.a]\nargv = [\"ls\"]\ntimeout = \"30s\"\n",
        "[sessiond.status_command.a]\nargv = [\"ls\"]\nshell = true\n",
        "[sessiond.status_command.\"Bad name\"]\nargv = [\"ls\"]\n",
        "sessiond.status_command = { a = 1 }\n",
        "sessiond.status_command = [\"a\"]\n",
    ] {
        assert!(!errors(bad).is_empty(), "{bad}");
    }
    let nine: String = (0..9)
        .map(|i| format!("[sessiond.status_command.c{i}]\nargv = [\"ls\"]\n"))
        .collect();
    assert!(!errors(&nine).is_empty());
}

/// Broken, this shows a synced file carrying commands to every device,
/// or the bar's own look kept from syncing.
#[test]
fn placement() {
    for p in [
        "status_bar.command",
        "sessiond.status_command",
        "sessiond.status_command.builds.argv",
    ] {
        assert!(is_host_only(p), "{p}");
    }
    for p in [
        "status_bar.show",
        "status_bar.left",
        "status_bar.center",
        "status_bar.right",
        "status_bar.interval",
        "status_bar.separator",
        "status_bar.format.time",
        "overview.expand",
        "overview.enter",
        "mouse.right_click",
    ] {
        assert!(is_synced(p), "{p}");
    }
}

/// Broken, this shows a new key that waits for a restart, or a key of the
/// schema without its scope.
#[test]
fn every_new_key_is_live() {
    let new: Vec<&str> = SETTINGS
        .iter()
        .map(|s| s.path)
        .filter(|p| {
            p.starts_with("status_bar.")
                || p.starts_with("overview.")
                || *p == "mouse.right_click"
                || *p == "sessiond.status_command"
        })
        .collect();
    assert_eq!(new.len(), 19, "{new:?}");
    for p in new {
        assert_eq!(scope_of(p), Some(ApplyScope::Live), "{p}");
    }
}

/// Broken, this shows a value the settings screen writes refused by the
/// file, or a written list read back in another order.
#[test]
fn the_user_file_takes_the_new_keys() {
    let out = edit::apply_edits(
        "font.size = 12\n",
        &[
            Edit::set(
                "status_bar.left",
                crabitty_config::edit::Value::Array(vec!["time".into(), "cpu".into()]),
            ),
            Edit::set("status_bar.show", "top"),
            Edit::set("overview.expand", "sessions"),
            Edit::set("mouse.right_click", "program"),
        ],
    )
    .expect("accepted");
    let c = parsed(&out);
    assert_eq!(c.status_bar.left, [BarItem::Time, BarItem::Cpu]);
    assert_eq!(c.status_bar.show, BarShow::Top);
    assert_eq!(c.overview.expand, OverviewExpand::Sessions);
    assert_eq!(c.mouse.right_click, RightClick::Program);
    // An item the file would refuse is refused by the editor too.
    assert!(
        edit::apply_edits(
            "",
            &[Edit::set(
                "status_bar.left",
                crabitty_config::edit::Value::Array(vec!["clock".into()]),
            )]
        )
        .is_err()
    );
}
