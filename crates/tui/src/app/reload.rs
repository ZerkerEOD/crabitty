//! Which settings the terminal client follows while it is attached, and
//! which wait until it attaches again.
//!
//! The event loop watches the config files ([`super::run::RunOptions`]'s
//! `watch`) and hands every change to [`super::App::reload`], which applies
//! again everything the client took from the file when it started. A key
//! the client reads is in exactly one of the two lists below; a test holds
//! every key of the settings table that the terminal client or its
//! connection reads to that, so a new key cannot be added without saying
//! when it applies.

/// Keys a saved change reaches while the client is attached.
pub const FOLLOWED: &[&str] = &[
    // `[client]`.
    "client.prefix",
    "client.status",
    "client.direct_bindings",
    "client.copy_on_select",
    // Focus follows the pointer: the outer terminal's all-motion report is
    // asked for or given back at the next frame.
    "client.focus_follows_mouse",
    "client.bell",
    "client.desktop_notifications",
    "client.prefix_keys",
    // Forced capabilities: the screen is drawn again for them, and the
    // Kitty keyboard flags are set or taken off the outer terminal.
    "client.caps.truecolor",
    "client.caps.kitty_keyboard",
    "client.caps.kitty_graphics",
    "client.caps.hyperlinks",
    "client.caps.osc52",
    // Keys of the window that the client reads as well.
    "keybinds",
    "search.case",
    "search.regex",
    "search.wrap",
    "search.max_matches",
    "status_bar.left",
    "status_bar.center",
    "status_bar.right",
    "status_bar.interval",
    "status_bar.separator",
    "status_bar.format.time",
    "status_bar.format.date",
    "status_bar.format.cpu",
    "status_bar.format.load",
    "status_bar.format.memory",
    "status_bar.format.disk",
    "status_bar.format.battery",
    "status_bar.format.uptime",
    "status_bar.command",
    "clipboard.osc52_write",
    "colors.accent",
    "colors.letterbox",
];

/// Keys the client reads that a saved change reaches only when it attaches
/// again, each with the reason.
pub const AT_NEXT_ATTACH: &[(&str, &str)] = &[
    (
        "session.subscribe",
        "the daemon is told which panes to send when the client attaches",
    ),
    (
        "session.lost_after",
        "the connection to the session daemon is set up with it when it opens",
    ),
    (
        "session.host",
        "the SSH command, and whether the attachment is read-only, are chosen when the \
         connection opens",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_config::{Layer, Reader, SETTINGS, parse_str, setting};

    use crate::caps::OuterCaps;

    /// Broken, this shows a key of the terminal client (or of the
    /// connection it opens) added to the settings table without a decision
    /// on whether a change reaches a running client, a key named twice, or
    /// a name in these lists that is not a setting at all.
    #[test]
    fn every_key_the_client_reads_is_followed_or_waits_for_the_next_attach() {
        for s in SETTINGS {
            if !matches!(s.reader, Reader::TerminalClient | Reader::Connection) {
                continue;
            }
            let followed = FOLLOWED.contains(&s.path);
            let waits = AT_NEXT_ATTACH.iter().any(|(k, _)| *k == s.path);
            assert!(
                followed != waits,
                "{}: in neither list or in both (followed {followed}, waits {waits})",
                s.path
            );
        }
        for k in FOLLOWED
            .iter()
            .copied()
            .chain(AT_NEXT_ATTACH.iter().map(|(k, _)| *k))
        {
            assert!(setting(k).is_some(), "{k} is not a setting");
        }
        let mut all: Vec<&str> = FOLLOWED.to_vec();
        all.extend(AT_NEXT_ATTACH.iter().map(|(k, _)| *k));
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n, "a key is named twice");
        for (k, why) in AT_NEXT_ATTACH {
            assert!(!why.is_empty(), "{k} says no reason");
        }
    }

    /// For each followed key: the config text before, and after a change
    /// of that key alone.
    const CHANGES: &[(&str, &str, &str)] = &[
        ("client.prefix", "", "[client]\nprefix = \"ctrl+a\"\n"),
        ("client.status", "", "[client]\nstatus = \"top\"\n"),
        (
            "client.direct_bindings",
            "[keybinds]\n\"ctrl+shift+z\" = \"toggle_zoom\"\n",
            "[client]\ndirect_bindings = false\n[keybinds]\n\"ctrl+shift+z\" = \"toggle_zoom\"\n",
        ),
        (
            "client.copy_on_select",
            "",
            "[client]\ncopy_on_select = false\n",
        ),
        (
            "client.focus_follows_mouse",
            "",
            "[client]\nfocus_follows_mouse = true\n",
        ),
        ("client.bell", "", "[client]\nbell = \"ignore\"\n"),
        (
            "client.desktop_notifications",
            "",
            "[client]\ndesktop_notifications = true\n",
        ),
        (
            "client.prefix_keys",
            "",
            "[client.prefix_keys]\n\"y\" = \"detach\"\n",
        ),
        (
            "client.caps.truecolor",
            "",
            "[client.caps]\ntruecolor = true\n",
        ),
        (
            "client.caps.kitty_keyboard",
            "",
            "[client.caps]\nkitty_keyboard = true\n",
        ),
        (
            "client.caps.kitty_graphics",
            "",
            "[client.caps]\nkitty_graphics = false\n",
        ),
        (
            "client.caps.hyperlinks",
            "",
            "[client.caps]\nhyperlinks = true\n",
        ),
        ("client.caps.osc52", "", "[client.caps]\nosc52 = false\n"),
        (
            "keybinds",
            "",
            "[keybinds]\n\"ctrl+shift+y\" = \"toggle_zoom\"\n",
        ),
        ("search.case", "", "[search]\ncase = \"sensitive\"\n"),
        ("search.regex", "", "[search]\nregex = true\n"),
        ("search.wrap", "", "[search]\nwrap = false\n"),
        ("search.max_matches", "", "[search]\nmax_matches = 7\n"),
        ("status_bar.left", "", "[status_bar]\nleft = [\"time\"]\n"),
        (
            "status_bar.center",
            "",
            "[status_bar]\ncenter = [\"date\"]\n",
        ),
        ("status_bar.right", "", "[status_bar]\nright = [\"cpu\"]\n"),
        (
            "status_bar.interval",
            "",
            "[status_bar]\ninterval = \"7s\"\n",
        ),
        (
            "status_bar.separator",
            "",
            "[status_bar]\nseparator = \" / \"\n",
        ),
        (
            "status_bar.format.time",
            "",
            "[status_bar.format]\ntime = \"%H\"\n",
        ),
        (
            "status_bar.format.date",
            "",
            "[status_bar.format]\ndate = \"%d\"\n",
        ),
        (
            "status_bar.format.cpu",
            "",
            "[status_bar.format]\ncpu = \"c {percent}\"\n",
        ),
        (
            "status_bar.format.load",
            "",
            "[status_bar.format]\nload = \"l {1m}\"\n",
        ),
        (
            "status_bar.format.memory",
            "",
            "[status_bar.format]\nmemory = \"m {percent}\"\n",
        ),
        (
            "status_bar.format.disk",
            "",
            "[status_bar.format]\ndisk = \"d {free}\"\n",
        ),
        (
            "status_bar.format.battery",
            "",
            "[status_bar.format]\nbattery = \"b {percent}\"\n",
        ),
        (
            "status_bar.format.uptime",
            "",
            "[status_bar.format]\nuptime = \"u {uptime}\"\n",
        ),
        (
            "status_bar.command",
            "",
            "[[status_bar.command]]\nname = \"near\"\nargv = [\"true\"]\n",
        ),
        (
            "clipboard.osc52_write",
            "",
            "[clipboard]\nosc52_write = \"deny\"\n",
        ),
        ("colors.accent", "", "[colors]\naccent = \"#102030\"\n"),
        (
            "colors.letterbox",
            "",
            "[colors]\nletterbox = \"#203040\"\n",
        ),
    ];

    /// What the client takes from a config: its settings and the
    /// capabilities it forces.
    fn taken(text: &str) -> (super::super::AppConfig, crate::caps::CapsOverrides) {
        let c = parse_str(text, Layer::User)
            .unwrap_or_else(|e| panic!("{text:?}: {:?}", e.diagnostics))
            .config;
        let caps = OuterCaps {
            color: crate::caps::ColorDepth::TrueColor,
            ..OuterCaps::default()
        };
        (
            super::super::AppConfig::from_config(&c, &caps).0,
            super::super::run::caps_overrides(&c.client.caps),
        )
    }

    /// Broken, this shows a key in [`FOLLOWED`] that the client does not
    /// take from the config at all, so a reload could not reach it, or a
    /// followed key without a change written here to show it.
    #[test]
    fn every_followed_key_changes_what_the_client_takes() {
        for k in FOLLOWED {
            let Some((_, before, after)) = CHANGES.iter().find(|(c, _, _)| c == k) else {
                panic!("{k}: no change written for it");
            };
            assert_ne!(
                taken(before),
                taken(after),
                "{k}: changing it changes nothing"
            );
        }
    }
}
