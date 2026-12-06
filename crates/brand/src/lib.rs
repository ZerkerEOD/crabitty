//! The single source of product naming.
//!
//! Every user-visible name, identifier and path prefix comes from here so that a
//! rename is a change to this file alone. Nothing else in the workspace may
//! hard-code the product name.

/// Human-readable product name.
pub const PRODUCT_NAME: &str = "Crabitty";

/// The build's id: the variable `CRABITTY_BUILD_ID` when the build set it
/// (distribution builds, which have no repository), else the source
/// tree's commit (`git rev-parse --short=12 HEAD`, with `-dirty` when
/// tracked files were changed), else `unknown` (`build.rs`). Printed by
/// `--version` and `features`.
pub const BUILD_ID: &str = env!("BRAND_BUILD_ID");

/// The variable a build sets to give its own [`BUILD_ID`].
pub const BUILD_ID_VARIABLE: &str = "CRABITTY_BUILD_ID";

/// The build's time in seconds since 1970, as decimal digits: the variable
/// `CRABITTY_BUILD_TIME` when the build set it, else the time of the
/// source tree's commit (of the build itself when tracked files were
/// changed), else `0` (`build.rs`).
pub const BUILD_TIME: &str = env!("BRAND_BUILD_TIME");

/// The variable a build sets to give its own [`BUILD_TIME`].
pub const BUILD_TIME_VARIABLE: &str = "CRABITTY_BUILD_TIME";

/// The stamp two builds are compared by ([`compare_builds`]):
/// `VERSION+ID.TIME`, the package version, at most 32 bytes of
/// [`BUILD_ID`] and [`BUILD_TIME`]. At most 64 bytes. The session daemon
/// says it in its greeting, so that a window can tell a daemon that an
/// install left running from the program installed since.
pub const VERSION_TEXT: &str = env!("BRAND_VERSION_TEXT");

/// How another build's stamp stands to this one's ([`compare_builds`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildOrder {
    /// The same build.
    Same,
    /// The other build is older.
    TheirsOlder,
    /// The other build is newer.
    TheirsNewer,
    /// Another build, and the stamps do not say which is older (no time
    /// in one of them, or the same time).
    Different,
}

/// The id and the time of a stamp (`VERSION+ID.TIME`); `None` for a text
/// that is not one (a build from before stamps says only its version).
fn stamp_parts(text: &str) -> Option<(&str, u64)> {
    let (_, rest) = text.split_once('+')?;
    let (id, time) = rest.rsplit_once('.')?;
    Some((id, time.parse().ok()?))
}

/// Compares the stamp of this build (`ours`, [`VERSION_TEXT`]) with
/// another build's (`theirs`). A text without a stamp is a build from
/// before stamps existed: older.
#[must_use]
pub fn compare_builds(ours: &str, theirs: &str) -> BuildOrder {
    if ours == theirs {
        return BuildOrder::Same;
    }
    let Some((their_id, their_time)) = stamp_parts(theirs) else {
        return BuildOrder::TheirsOlder;
    };
    let Some((our_id, our_time)) = stamp_parts(ours) else {
        return BuildOrder::Different;
    };
    if our_id == their_id && our_time == their_time {
        return BuildOrder::Same;
    }
    if our_time == 0 || their_time == 0 || our_time == their_time {
        return BuildOrder::Different;
    }
    if their_time < our_time {
        BuildOrder::TheirsOlder
    } else {
        BuildOrder::TheirsNewer
    }
}

/// Name of the main executable (no extension).
pub const BINARY_NAME: &str = "crabitty";

/// Reverse-DNS application identifier: the Wayland `app_id`, the X11
/// `WM_CLASS`, the D-Bus name and the desktop-file stem.
pub const APP_ID: &str = "io.zerkersec.Crabitty";

/// Linux only: the GTK host executable the `BINARY_NAME` launcher starts
/// when no instance is running (ADR 0126, ADR 0119 amendment). Installed
/// next to the launcher or in `<prefix>/lib/<DIR_NAME>/`; not meant to be
/// run by hand. Windows has one executable.
pub const GUI_BINARY_NAME: &str = "crabitty-gui";

/// Directory name used under the platform config, data, cache and runtime dirs.
pub const DIR_NAME: &str = "crabitty";

/// `TERM` value advertised once our terminfo entry is installed.
pub const TERM_NAME: &str = "xterm-crabitty";

/// Prefix of every environment variable the application reads or sets for
/// itself, for example `<ENV_PREFIX>_TRACE_T0_NS` (ADR 0117) and
/// `<ENV_PREFIX>_CONFIG`.
pub const ENV_PREFIX: &str = "CRABITTY";

/// Plugins (`docs/specs/plugins.md`, ADR 0127): the helper executable the
/// launcher's `+plugin` subcommands exec and the GUI runs to compile,
/// install and sandbox plugins. Installed next to the launcher or next to
/// the GUI host; never linked into the launcher.
pub const PLUGIN_TOOL_BINARY_NAME: &str = "crabitty-plugin";

/// The namespace of the plugin API's WIT package (`<namespace>:plugin`).
/// Part of the public plugin contract: changing it breaks every plugin.
pub const WIT_NAMESPACE: &str = "crabitty";

/// File extension of a plugin package archive (without the dot).
pub const PLUGIN_PACKAGE_EXTENSION: &str = "crabitty-plugin";

/// First line of the trusted comment of every plugin signature
/// (`docs/specs/plugins.md` section 7.4), so a signature made for another
/// purpose with the same key can never pass as a plugin signature.
pub const PLUGIN_SIGNATURE_CONTEXT: &str = "crabitty-plugin-signature-v1";

/// Remote sessions (`docs/specs/remote-sessions.md` 3.1): the executable
/// that holds the session daemon, the SSH stdio bridge, the in-terminal
/// client and the control commands. The launcher execs it for the
/// tmux-style commands and links none of it.
pub const SESSION_BINARY_NAME: &str = "crabitty-session";

/// The helper program a person runs inside a pane for the small commands
/// that act on the pane they are in. Installed next to the launcher.
pub const HELPER_BINARY_NAME: &str = "crab";

/// Windows: the process that keeps one pane's pseudoconsole alive while
/// the process that shows the pane changes (one per pane). Found next to
/// the executable that starts it, never on `PATH`.
pub const PANE_HOST_BINARY_NAME: &str = "crabitty-pane-host";

/// Windows: the console build of the launcher, for typing the command in
/// a console window (the main executable is a window program, which a
/// console does not wait for). Built under this name; how it is installed
/// is the installer's to say.
pub const CONSOLE_BINARY_NAME: &str = "crabitty-console";

/// File stem of the session daemon's socket, lock files and the name part
/// of its Windows pipe (remote-sessions spec 4.1).
pub const SESSION_SOCKET_NAME: &str = "sessiond";

/// First field of every `ClientHello` of the attach protocol
/// (remote-sessions spec 6.3).
pub const SESSION_PROTO_MAGIC: [u8; 8] = *b"CRBTSES\0";

/// Magic of the SSH bridge preamble (remote-sessions spec 4.2 item 3).
/// A frame header can never equal it (its `len` would exceed every
/// `max_frame`).
pub const BRIDGE_PREAMBLE_MAGIC: [u8; 8] = *b"CRBTBRG\0";

/// Prefix of every signature and sealing context string of the relay
/// protocol and the access log (remote-sessions spec 3.5, 15.3). Part of
/// the relay contract, like [`WIT_NAMESPACE`]: changing it breaks every
/// enrolled daemon and the relay's fixtures.
pub const PROTOCOL_CONTEXT: &str = "crabitty";

/// The relay's HTTP header prefix: [`PROTOCOL_CONTEXT`] capitalised
/// (`<Brand>-Key`, `<Brand>-Seq`, `<Brand>-Time`, `<Brand>-Signature`;
/// remote-sessions spec 15.3). Also the webhook channel's header prefix
/// (`X-<Brand>-Signature`, spec 14.2).
pub const PROTOCOL_HEADER_PREFIX: &str = "Crabitty";

/// The self-hosted relay's executable (Go, `crabitty-services`; its
/// `internal/brand` mirrors this value).
pub const RELAY_BINARY_NAME: &str = "crabitty-relay";

/// The systemd user unit that runs the session daemon (remote-sessions
/// spec 4.2 item 2).
pub const SESSIOND_UNIT_NAME: &str = "crabitty-sessiond.service";

/// Phase 6 (`docs/specs/supporter-services.md` 3.4): the hosted-channel
/// broker's executable (Go, `crabitty-services`; mirrored there).
pub const BROKER_BINARY_NAME: &str = "crabitty-broker";

/// Phase 6: the settings-sync server's executable (Go, mirrored).
pub const SYNC_BINARY_NAME: &str = "crabitty-sync";

/// Phase 6: the ALPN protocol of the attach protocol over TLS
/// (`<PROTOCOL_CONTEXT>/1`, spec 5.1).
pub const TLS_ALPN: &str = "crabitty/1";

/// Phase 6: the constant SNI every TLS client sends (`<DIR_NAME>.invalid`;
/// names are not authenticated and the broker sees SNI, ADR 0113).
pub const TLS_SNI: &str = "crabitty.invalid";

/// Phase 6: the scheme of pairing and join URIs (`<BINARY_NAME>-pair`,
/// spec 7.2).
pub const PAIR_URI_SCHEME: &str = "crabitty-pair";

/// Phase 6: the context of grant signatures (`<PROTOCOL_CONTEXT> grant
/// v1`, spec 9.2). Part of the grant contract shared with the services.
pub const GRANT_CONTEXT: &str = "crabitty grant v1";

/// Phase 6: the application name in entitlement requests (`DIR_NAME`,
/// spec 14.2).
pub const ENTITLEMENT_APP: &str = "crabitty";

/// Credit line shown in the About dialog and on the mobile first-open splash.
pub const CREDIT_LINE: &str = "Brought to you by Aaron Sullivan (ZerkerEOD)";

// ------------------------------------------------------------- Phase 7
// `docs/specs/mobile.md` 5.1, 19.3; ADR 0134. The mobile shells take these
// through the generated resources (`brand-gen`, feature `gen`).

/// Phase 7: the Android application id and Kotlin package root. Kotlin
/// package declarations and directories spell it (the one exception of the
/// mobile repository's brand guard, mobile spec 19.3).
pub const ANDROID_PACKAGE: &str = "io.zerkersec.crabitty";

/// Phase 7: the iOS bundle identifier ([`APP_ID`]).
pub const IOS_BUNDLE_ID: &str = APP_ID;

/// Phase 7: the iOS App Group the app and its push extension share
/// (`group.` + [`APP_ID`]).
pub const IOS_APP_GROUP: &str = "group.io.zerkersec.Crabitty";

/// Phase 7: the iOS Notification Service Extension's bundle id
/// ([`APP_ID`] + `.push`).
pub const IOS_PUSH_EXTENSION_ID: &str = "io.zerkersec.Crabitty.push";

/// Phase 7: the first line of the splash credit (mobile spec 5.1).
pub const CREDIT_INTRO: &str = "Brought to you by";

/// Phase 7: the second line of the splash credit.
pub const CREDIT_NAME: &str = "Aaron Sullivan";

/// Phase 7: the third line of the splash credit (shown in monospace).
pub const CREDIT_HANDLE: &str = "ZerkerEOD";

/// Phase 7: the localisation key of the push placeholder text (APNs
/// `loc-key`, the Android placeholder string; mobile spec 15.2 P14, 18.5).
/// The relay sends this key, never text.
pub const PUSH_PLACEHOLDER_KEY: &str = "PUSH_PLACEHOLDER";

/// Phase 7 palette (mobile spec 5.1), `0xRRGGBB`: crimson.
pub const PALETTE_CRIMSON: u32 = 0xB3_00_1B;
/// crimsonBright.
pub const PALETTE_CRIMSON_BRIGHT: u32 = 0xE5_24_3B;
/// crimsonDeep.
pub const PALETTE_CRIMSON_DEEP: u32 = 0x7A_00_12;
/// ink (true black).
pub const PALETTE_INK: u32 = 0x00_00_00;
/// ink1.
pub const PALETTE_INK1: u32 = 0x0A_0A_0A;
/// ink2.
pub const PALETTE_INK2: u32 = 0x11_11_11;
/// ink3.
pub const PALETTE_INK3: u32 = 0x18_18_18;
/// ink4.
pub const PALETTE_INK4: u32 = 0x22_22_22;
/// chalk.
pub const PALETTE_CHALK: u32 = 0xED_ED_ED;
/// chalkDim.
pub const PALETTE_CHALK_DIM: u32 = 0xA3_A3_A3;

/// The palette with the names the mobile resources use (mobile spec 5.1).
pub const PALETTE: [(&str, u32); 10] = [
    ("crimson", PALETTE_CRIMSON),
    ("crimsonBright", PALETTE_CRIMSON_BRIGHT),
    ("crimsonDeep", PALETTE_CRIMSON_DEEP),
    ("ink", PALETTE_INK),
    ("ink1", PALETTE_INK1),
    ("ink2", PALETTE_INK2),
    ("ink3", PALETTE_INK3),
    ("ink4", PALETTE_INK4),
    ("chalk", PALETTE_CHALK),
    ("chalkDim", PALETTE_CHALK_DIM),
];

#[cfg(feature = "gen")]
pub mod generate;

#[cfg(test)]
mod tests {
    // Broken, this would show a window taking a daemon that an install
    // left running for the installed program (no notice), a notice for
    // the very same build, or a build from before stamps taken for new.
    #[test]
    fn builds_are_compared_by_their_stamps() {
        use super::{BuildOrder, VERSION_TEXT, compare_builds};
        let ours = "0.0.0+aaaaaaaaaaaa.2000";
        assert_eq!(compare_builds(ours, ours), BuildOrder::Same);
        assert_eq!(compare_builds(ours, "0.0.0"), BuildOrder::TheirsOlder);
        assert_eq!(
            compare_builds(ours, "0.0.0+bbbbbbbbbbbb.1000"),
            BuildOrder::TheirsOlder
        );
        assert_eq!(
            compare_builds(ours, "0.0.0+bbbbbbbbbbbb.3000"),
            BuildOrder::TheirsNewer
        );
        // The same time, another id; or no time in one of them.
        assert_eq!(
            compare_builds(ours, "0.0.0+bbbbbbbbbbbb.2000"),
            BuildOrder::Different
        );
        assert_eq!(
            compare_builds(ours, "0.0.0+unknown.0"),
            BuildOrder::Different
        );
        assert_eq!(
            compare_builds("0.0.0+unknown.0", "0.0.0+unknown.0"),
            BuildOrder::Same
        );
        // An id with a full stop in it keeps its time.
        assert_eq!(
            compare_builds("1.2.3+v1.2.3-4.2000", "1.2.3+v1.2.2-9.1000"),
            BuildOrder::TheirsOlder
        );
        // This build's own stamp: version, id, time, within the field.
        assert!(VERSION_TEXT.len() <= 64, "{VERSION_TEXT}");
        assert!(VERSION_TEXT.starts_with(env!("CARGO_PKG_VERSION")));
        assert_eq!(compare_builds(VERSION_TEXT, VERSION_TEXT), BuildOrder::Same);
        assert!(super::BUILD_TIME.bytes().all(|b| b.is_ascii_digit()));
    }

    use super::*;

    #[test]
    fn identifiers_are_well_formed() {
        assert!(BINARY_NAME.chars().all(|c| c.is_ascii_lowercase()));
        assert_eq!(DIR_NAME, BINARY_NAME);
        assert!(APP_ID.split('.').count() >= 3);
        assert!(
            APP_ID
                .split('.')
                .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        );
        assert!(TERM_NAME.starts_with("xterm-"));
        assert_eq!(ENV_PREFIX, BINARY_NAME.to_ascii_uppercase());
    }

    #[test]
    fn session_names_derive_from_the_binary_name() {
        assert_eq!(SESSION_BINARY_NAME, format!("{BINARY_NAME}-session"));
        assert_eq!(PANE_HOST_BINARY_NAME, format!("{BINARY_NAME}-pane-host"));
        assert_eq!(CONSOLE_BINARY_NAME, format!("{BINARY_NAME}-console"));
        assert_ne!(HELPER_BINARY_NAME, BINARY_NAME);
        assert_eq!(RELAY_BINARY_NAME, format!("{BINARY_NAME}-relay"));
        assert_eq!(
            SESSIOND_UNIT_NAME,
            format!("{BINARY_NAME}-{SESSION_SOCKET_NAME}.service")
        );
        assert_eq!(PROTOCOL_CONTEXT, BINARY_NAME);
        let mut cap = PROTOCOL_CONTEXT.to_string();
        cap[..1].make_ascii_uppercase();
        assert_eq!(PROTOCOL_HEADER_PREFIX, cap);
        // Both magics are 8 bytes ending in NUL and differ from each other.
        assert_eq!(SESSION_PROTO_MAGIC[7], 0);
        assert_eq!(BRIDGE_PREAMBLE_MAGIC[7], 0);
        assert_ne!(SESSION_PROTO_MAGIC, BRIDGE_PREAMBLE_MAGIC);
    }

    #[test]
    fn phase6_names_derive_from_the_base_names() {
        assert_eq!(BROKER_BINARY_NAME, format!("{BINARY_NAME}-broker"));
        assert_eq!(SYNC_BINARY_NAME, format!("{BINARY_NAME}-sync"));
        assert_eq!(TLS_ALPN, format!("{PROTOCOL_CONTEXT}/1"));
        assert_eq!(TLS_SNI, format!("{DIR_NAME}.invalid"));
        assert_eq!(PAIR_URI_SCHEME, format!("{BINARY_NAME}-pair"));
        assert_eq!(GRANT_CONTEXT, format!("{PROTOCOL_CONTEXT} grant v1"));
        assert_eq!(ENTITLEMENT_APP, DIR_NAME);
    }

    #[test]
    fn phase7_names_derive_from_the_base_names() {
        assert_eq!(IOS_BUNDLE_ID, APP_ID);
        assert_eq!(IOS_APP_GROUP, format!("group.{APP_ID}"));
        assert_eq!(IOS_PUSH_EXTENSION_ID, format!("{APP_ID}.push"));
        assert_eq!(
            CREDIT_LINE,
            format!("{CREDIT_INTRO} {CREDIT_NAME} ({CREDIT_HANDLE})")
        );
        assert!(ANDROID_PACKAGE.ends_with(&format!(".{BINARY_NAME}")));
        assert!(ANDROID_PACKAGE.split('.').all(|s| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        }));
        assert!(PALETTE.iter().all(|(_, v)| *v <= 0xFF_FF_FF));
        assert_eq!(PALETTE[1], ("crimsonBright", 0xE5_24_3B));
    }

    /// The Go services mirror these constants in `internal/brand`; their
    /// test reads this fixture (`../crabitty/crates/brand/tests/fixtures/
    /// brand.txt`), so the two repositories cannot drift (spec 3.4).
    #[test]
    fn the_shared_brand_fixture_matches() {
        let fixture = include_str!("../tests/fixtures/brand.txt");
        let got: Vec<String> = [
            ("PROTOCOL_CONTEXT", PROTOCOL_CONTEXT),
            ("PROTOCOL_HEADER_PREFIX", PROTOCOL_HEADER_PREFIX),
            ("RELAY_BINARY_NAME", RELAY_BINARY_NAME),
            ("BROKER_BINARY_NAME", BROKER_BINARY_NAME),
            ("SYNC_BINARY_NAME", SYNC_BINARY_NAME),
            ("TLS_ALPN", TLS_ALPN),
            ("TLS_SNI", TLS_SNI),
            ("PAIR_URI_SCHEME", PAIR_URI_SCHEME),
            ("GRANT_CONTEXT", GRANT_CONTEXT),
            ("ENTITLEMENT_APP", ENTITLEMENT_APP),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
        let want: Vec<&str> = fixture
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        assert_eq!(got, want);
    }
}
