//! The single source of product naming.
//!
//! Every user-visible name, identifier and path prefix comes from here so that a
//! rename is a change to this file alone. Nothing else in the workspace may
//! hard-code the product name.

/// Human-readable product name.
pub const PRODUCT_NAME: &str = "Hermitty";

/// Name of the main executable (no extension).
pub const BINARY_NAME: &str = "hermitty";

/// Reverse-DNS application identifier: the Wayland `app_id`, the X11
/// `WM_CLASS`, the D-Bus name and the desktop-file stem.
pub const APP_ID: &str = "io.zerkersec.Hermitty";

/// Linux only: the GTK host executable the `BINARY_NAME` launcher starts
/// when no instance is running (ADR 0126, ADR 0119 amendment). Installed
/// next to the launcher or in `<prefix>/lib/<DIR_NAME>/`; not meant to be
/// run by hand. Windows has one executable.
pub const GUI_BINARY_NAME: &str = "hermitty-gui";

/// Directory name used under the platform config, data, cache and runtime dirs.
pub const DIR_NAME: &str = "hermitty";

/// `TERM` value advertised once our terminfo entry is installed.
pub const TERM_NAME: &str = "xterm-hermitty";

/// Prefix of every environment variable the application reads or sets for
/// itself, for example `<ENV_PREFIX>_TRACE_T0_NS` (ADR 0117) and
/// `<ENV_PREFIX>_CONFIG`.
pub const ENV_PREFIX: &str = "HERMITTY";

/// Plugins (`docs/specs/plugins.md`, ADR 0127): the helper executable the
/// launcher's `+plugin` subcommands exec and the GUI runs to compile,
/// install and sandbox plugins. Installed next to the launcher or next to
/// the GUI host; never linked into the launcher.
pub const PLUGIN_TOOL_BINARY_NAME: &str = "hermitty-plugin";

/// The namespace of the plugin API's WIT package (`<namespace>:plugin`).
/// Part of the public plugin contract: changing it breaks every plugin.
pub const WIT_NAMESPACE: &str = "hermitty";

/// File extension of a plugin package archive (without the dot).
pub const PLUGIN_PACKAGE_EXTENSION: &str = "hermitty-plugin";

/// First line of the trusted comment of every plugin signature
/// (`docs/specs/plugins.md` section 7.4), so a signature made for another
/// purpose with the same key can never pass as a plugin signature.
pub const PLUGIN_SIGNATURE_CONTEXT: &str = "hermitty-plugin-signature-v1";

/// Remote sessions (`docs/specs/remote-sessions.md` 3.1): the executable
/// that holds the session daemon, the SSH stdio bridge, the in-terminal
/// client and the control commands. The launcher execs it for the
/// tmux-style commands and links none of it.
pub const SESSION_BINARY_NAME: &str = "hermitty-session";

/// File stem of the session daemon's socket, lock files and the name part
/// of its Windows pipe (remote-sessions spec 4.1).
pub const SESSION_SOCKET_NAME: &str = "sessiond";

/// First field of every `ClientHello` of the attach protocol
/// (remote-sessions spec 6.3).
pub const SESSION_PROTO_MAGIC: [u8; 8] = *b"HMTYSES\0";

/// Magic of the SSH bridge preamble (remote-sessions spec 4.2 item 3).
/// A frame header can never equal it (its `len` would exceed every
/// `max_frame`).
pub const BRIDGE_PREAMBLE_MAGIC: [u8; 8] = *b"HMTYBRG\0";

/// Prefix of every signature and sealing context string of the relay
/// protocol and the access log (remote-sessions spec 3.5, 15.3). Part of
/// the relay contract, like [`WIT_NAMESPACE`]: changing it breaks every
/// enrolled daemon and the relay's fixtures.
pub const PROTOCOL_CONTEXT: &str = "hermitty";

/// The relay's HTTP header prefix: [`PROTOCOL_CONTEXT`] capitalised
/// (`<Brand>-Key`, `<Brand>-Seq`, `<Brand>-Time`, `<Brand>-Signature`;
/// remote-sessions spec 15.3). Also the webhook channel's header prefix
/// (`X-<Brand>-Signature`, spec 14.2).
pub const PROTOCOL_HEADER_PREFIX: &str = "Hermitty";

/// The self-hosted relay's executable (Go, `hermitty-services`; its
/// `internal/brand` mirrors this value).
pub const RELAY_BINARY_NAME: &str = "hermitty-relay";

/// The systemd user unit that runs the session daemon (remote-sessions
/// spec 4.2 item 2).
pub const SESSIOND_UNIT_NAME: &str = "hermitty-sessiond.service";

/// Phase 6 (`docs/specs/supporter-services.md` 3.4): the hosted-channel
/// broker's executable (Go, `hermitty-services`; mirrored there).
pub const BROKER_BINARY_NAME: &str = "hermitty-broker";

/// Phase 6: the settings-sync server's executable (Go, mirrored).
pub const SYNC_BINARY_NAME: &str = "hermitty-sync";

/// Phase 6: the ALPN protocol of the attach protocol over TLS
/// (`<PROTOCOL_CONTEXT>/1`, spec 5.1).
pub const TLS_ALPN: &str = "hermitty/1";

/// Phase 6: the constant SNI every TLS client sends (`<DIR_NAME>.invalid`;
/// names are not authenticated and the broker sees SNI, ADR 0113).
pub const TLS_SNI: &str = "hermitty.invalid";

/// Phase 6: the scheme of pairing and join URIs (`<BINARY_NAME>-pair`,
/// spec 7.2).
pub const PAIR_URI_SCHEME: &str = "hermitty-pair";

/// Phase 6: the context of grant signatures (`<PROTOCOL_CONTEXT> grant
/// v1`, spec 9.2). Part of the grant contract shared with the services.
pub const GRANT_CONTEXT: &str = "hermitty grant v1";

/// Phase 6: the application name in entitlement requests (`DIR_NAME`,
/// spec 14.2).
pub const ENTITLEMENT_APP: &str = "hermitty";

/// Credit line shown in the About dialog and on the mobile first-open splash.
pub const CREDIT_LINE: &str = "Brought to you by Aaron Sullivan (ZerkerEOD)";

#[cfg(test)]
mod tests {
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

    /// The Go services mirror these constants in `internal/brand`; their
    /// test reads this fixture (`../hermitty/crates/brand/tests/fixtures/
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
