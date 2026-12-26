//! `features [--json]`: what this command line can do, by name, for a
//! program that drives sessions and wants to know before it asks. Answered
//! from a table compiled in, without connecting to anything; the version
//! and the build id come with it.
//!
//! A name is in [`FEATURES`] only when its command works end to end: its
//! options are parsed, its command line part is built and the session
//! daemon of the same build handles its requests. While a part is
//! a stub, its name is in [`NOT_BUILT`] (this command line) or in
//! `crabitty_sessiond::STUBBED` (the service), and a test refuses it in
//! [`FEATURES`].
//!
//! `--json`: `{"v":1,"version":"…","build":"…","features":[…]}`
//! (`features-schema.json`). Without it: one name per line.

use crabitty_core::launch::exit_code;

use super::control::CtlError;
use super::run::Console;

/// The JSON Schema of the `--json` answer.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("features-schema.json");

/// The names of what works, in the order they are printed.
pub(crate) const FEATURES: &[&str] = &[
    // `-t =NAME`: a session by its exact name, never a prefix.
    "target.exact",
    // `-t $ID`: a session by its id.
    "target.id",
    // `-t %ID` or `-t @ID` alone: the pane or tab in whichever session has
    // it, for every command that takes a target.
    "target.bare_id",
    // `kill` of a pane or a tab, and `kill --json`.
    "kill.pane",
    // `kill --grace DUR`.
    "kill.grace",
    // `new -d --json`.
    "new.json",
    // `new -d --size COLSxROWS`.
    "new.size",
    // `new -d --on-exit hold|close|hold-on-error`.
    "new.on_exit",
    // `new-tab`.
    "new_tab",
    // `split`.
    "split",
    // `forget` and `kill --dormant`.
    "forget",
    // `ls --json --panes`: each pane's process facts in one request.
    "ls.pane_facts",
    // `ls --json --panes`: each position's `tab_name`.
    "ls.tab_name",
    // `capture --json --styled`: each row with its colours.
    "capture.styled",
    // `capture --json --history N`: the rows above the screen.
    "capture.history",
    // `send --key NAME`: keys encoded for the pane's keyboard modes.
    "send.keys",
    // `send --paste` of up to 1 MiB as one paste.
    "send.paste_large",
    // `stream --json`: the screens of panes as they change.
    "stream",
    // `kill --all`: every session ends, the daemon keeps running.
    "kill.all",
    // `join SRC -t DST`: every tab of a session into another one.
    "join",
    // `move-tab -s SRC[:TAB] -t DST`.
    "move_tab",
    // `move-pane -s PANE -t DST[:PANE]` (and `join-pane`).
    "move_pane",
    // `detach-pane`: a pane becomes a session of its own.
    "detach_pane",
    // `history search | show | pane | panes | hosts`.
    "history",
    // `move-pane --new-tab` (and `break-pane`): a pane becomes a tab of its
    // own, in its session or in another one.
    "move_pane.new_tab",
    // `move-pane -t` naming a pane or a tab of the pane's own session: the
    // pane moves into that tab.
    "move_pane.in_session",
    // `swap-pane`: a pane changes places with its neighbour.
    "swap_pane",
    // `agents runs`: the kept record of agent runs.
    "agents.runs",
    // `agents list`: the known agents and how each is started.
    "agents.list",
];

/// The names whose command line part is still a stub, and what the stub
/// calls it in its sentence. A part that is built takes its name out and
/// puts it in [`FEATURES`] once the service has it too. Empty in this
/// build: every command above is built.
pub(crate) const NOT_BUILT: &[(&str, &str)] = &[];

/// The failure of a stub: `feature`'s command is not built yet (exit 1).
/// No command is a stub in this build; the next one added starts as one.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn not_built(feature: &str) -> CtlError {
    let what = NOT_BUILT
        .iter()
        .find(|(n, _)| *n == feature)
        .map_or(feature, |(_, w)| *w);
    CtlError::Failed(format!("{what} is not built yet"))
}

/// The answer, as `features` prints it.
pub(crate) fn text(json: bool) -> String {
    if json {
        // Written in order, `v` first (a JSON object of serde_json sorts
        // its keys). The build id is printable ASCII (see the brand crate).
        let s = |v: &str| serde_json::Value::from(v).to_string();
        format!(
            "{{\"v\":1,\"version\":{},\"build\":{},\"features\":{}}}\n",
            s(env!("CARGO_PKG_VERSION")),
            s(crabitty_brand::BUILD_ID),
            serde_json::json!(FEATURES)
        )
    } else {
        FEATURES.iter().map(|f| format!("{f}\n")).collect()
    }
}

/// `features [--json]`.
pub(crate) fn run(json: bool, con: &mut Console<'_>) -> u8 {
    let _ = con.out.write_all(text(json).as_bytes());
    exit_code::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every feature name the commands of programs that drive sessions use,
    /// so that a typo in a table is caught.
    const KNOWN: &[&str] = &[
        "target.exact",
        "target.id",
        "target.bare_id",
        "kill.pane",
        "kill.grace",
        "new.json",
        "new.size",
        "new.on_exit",
        "new_tab",
        "split",
        "forget",
        "ls.pane_facts",
        "ls.tab_name",
        "capture.styled",
        "capture.history",
        "send.keys",
        "send.paste_large",
        "stream",
        "kill.all",
        "join",
        "move_tab",
        "move_pane",
        "detach_pane",
        "history",
        "move_pane.new_tab",
        "move_pane.in_session",
        "swap_pane",
        "agents.runs",
        "agents.list",
    ];

    #[test]
    fn a_listed_feature_has_no_stub_left() {
        for f in FEATURES {
            assert!(KNOWN.contains(f), "{f} is not a known feature name");
            assert!(
                !NOT_BUILT.iter().any(|(n, _)| n == f),
                "{f} is listed but its command line part is still a stub"
            );
            assert!(
                !crabitty_sessiond::STUBBED.contains(f),
                "{f} is listed but the daemon's part is still a stub"
            );
        }
        for (n, _) in NOT_BUILT {
            assert!(KNOWN.contains(n), "{n}");
        }
        for n in crabitty_sessiond::STUBBED {
            assert!(KNOWN.contains(n), "{n}");
        }
        // Every name is somewhere: listed, or a stub on one side.
        for n in KNOWN {
            assert!(
                FEATURES.contains(n)
                    || NOT_BUILT.iter().any(|(m, _)| m == n)
                    || crabitty_sessiond::STUBBED.contains(n),
                "{n} is neither listed nor a stub"
            );
        }
    }

    #[test]
    fn the_answer_is_the_table_one_per_line_or_one_json_line() {
        let t = text(false);
        assert_eq!(t.lines().collect::<Vec<_>>(), FEATURES);
        let j = text(true);
        assert_eq!(j.lines().count(), 1);
        let v = super::super::control_tests::valid(SCHEMA, &j);
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["build"], crabitty_brand::BUILD_ID);
        assert_eq!(v["features"], serde_json::json!(FEATURES));
        assert!(j.starts_with("{\"v\":1,"), "{j}");
    }

    #[test]
    fn a_stub_says_what_is_not_built() {
        if let Some((n, w)) = NOT_BUILT.first() {
            assert_eq!(not_built(n).message(), format!("{w} is not built yet"));
        }
        let e = not_built("stream.other");
        assert_eq!(e.message(), "stream.other is not built yet");
        assert_eq!(e.exit(), exit_code::FAILURE);
    }
}
