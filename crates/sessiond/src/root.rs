//! A background session service that runs as root.
//!
//! Root may run sessions of its own on Linux and macOS. What changes then:
//!
//! - The folders come from root's home in the account database, never
//!   from the environment (`crabitty_config::account`), and every folder
//!   and config file the service uses passes the chain check from `/` down
//!   (`crabitty_privilege::chain`). [`preflight`] checks them before the
//!   service binds and makes nothing. On macOS `/etc` and `/var` are links
//!   into `/private`, which the chain check never follows: the account
//!   file, root's home (`/var/root`) and the system config folder are put
//!   into their real form (`/private/...`) first, and the real path is
//!   what is checked.
//! - On macOS the service is started detached, never as a launchd job
//!   (the session transport decides that when it starts one).
//! - The features that run other code, reach the network or let another
//!   account in are refused at configuration time, each with its own
//!   sentence ([`refusals`]): at start (the service does not start) and at
//!   every reload (the change is not applied). Plugins are on by default,
//!   so for root the default is off and only a written `true` is refused
//!   ([`written_plugins`], [`effective`]).
//! - At run time tmux adoption and relay requests are refused
//!   ([`TMUX_RUNTIME`], [`RELAY_RUNTIME`]); the shared socket is never
//!   opened; the key store has no member that talks to a session bus; the
//!   desktop-notification program is never started; new panes get `HOME`,
//!   `USER`, `LOGNAME` and `SHELL` from the account database
//!   (`crate::panes::ConfigFactory`).

use crabitty_config::{Config, Sources};

use crate::{DaemonError, DaemonOptions};

/// Plugins written on.
pub const PLUGINS: &str = "The background session service does not run plugins as root. Remove plugins = true from the [sessiond] table.";
/// The network listener on.
pub const LISTEN: &str = "The background session service does not listen for other devices as root. Turn off [sessiond.listen].";
/// The broker on.
pub const BROKER: &str =
    "The background session service does not connect to a broker as root. Turn off [broker].";
/// A relay address.
pub const RELAY: &str = "The background session service does not report to a relay as root. Remove url from the [relay] table.";
/// tmux sessions to adopt.
pub const TMUX: &str = "The background session service does not adopt tmux sessions as root. Remove adopt from the [tmux] table.";
/// An allow list.
pub const SHARING: &str = "Root's sessions cannot be shared with other accounts. Remove the accounts from the [sharing] table.";
/// A tmux adoption asked for at run time.
pub const TMUX_RUNTIME: &str =
    "The background session service does not adopt tmux sessions as root.";
/// A relay request at run time.
pub const RELAY_RUNTIME: &str =
    "The background session service does not report to a relay as root.";

/// The settings key of the plugins switch.
const PLUGINS_KEY: &str = "sessiond.plugins";

/// Whether this process is a root service (effective uid 0).
#[must_use]
pub fn is_root() -> bool {
    crabitty_privilege::uid::is_root()
}

/// The value of `[sessiond] plugins` as written in the sources: the last
/// layer that names it (system file, user file, `local.toml`, then the
/// overrides), `None` when none does. Files are read with the editor's
/// reader (as root: after the chain check).
#[must_use]
pub fn written_plugins(sources: &Sources) -> Option<bool> {
    use crabitty_config::edit;
    let mut value = None;
    let files = sources
        .system
        .iter()
        .chain(sources.user.iter())
        .cloned()
        .chain(sources.local_file());
    for f in files {
        let Ok(cf) = edit::read_config_file(&f) else {
            continue;
        };
        let Some(t) = edit::parse_table(&cf.text) else {
            continue;
        };
        if let Some(b) = edit::lookup(&t, PLUGINS_KEY).and_then(edit::Value::as_bool) {
            value = Some(b);
        }
    }
    for o in &sources.overrides {
        if let Some((k, v)) = o.split_once('=')
            && k.trim() == PLUGINS_KEY
            && let Ok(b) = v.trim().parse::<bool>()
        {
            value = Some(b);
        }
    }
    value
}

/// What a root service refuses in `config`, one sentence per feature, in
/// a fixed order. `plugins_written` is [`written_plugins`] of its sources:
/// only a written `true` is refused (the default is off for root).
#[must_use]
pub fn refusals(config: &Config, plugins_written: Option<bool>) -> Vec<&'static str> {
    let mut out = Vec::new();
    if plugins_written == Some(true) {
        out.push(PLUGINS);
    }
    if config.sessiond.listen.enabled {
        out.push(LISTEN);
    }
    if config.broker.enabled {
        out.push(BROKER);
    }
    if !config.relay.url.trim().is_empty() {
        out.push(RELAY);
    }
    if !config.tmux.adopt.is_empty() {
        out.push(TMUX);
    }
    if !config.sharing.accounts.is_empty() {
        out.push(SHARING);
    }
    out
}

/// The configuration a root service uses: plugins off (the refused
/// features are refused before this is used).
#[must_use]
pub fn effective(mut config: Config) -> Config {
    config.sessiond.plugins = false;
    config
}

/// The sentence of a path that failed the chain check.
#[cfg(unix)]
#[must_use]
pub fn untrusted(e: &crabitty_privilege::chain::ChainError) -> String {
    format!("The background session service does not start as root, because {e}.")
}

/// The sentence of refused features (one or more).
#[must_use]
pub fn refused(sentences: &[&str]) -> String {
    sentences.join(" ")
}

/// The checks of a root service before it binds (nothing is made): on
/// Windows a daemon of SYSTEM is refused first
/// (`crabitty_session_transport::system_service_refusal`); a system that
/// refuses a root service says why at once
/// (`crabitty_session_transport::root_service_refusal`, none today);
/// otherwise the config files it will read and the folders above them,
/// the existing part of its state folder and of its socket's folder pass
/// the chain check; then the configuration is loaded and [`refusals`]
/// must be empty. Not root: nothing to check.
pub fn preflight(o: &DaemonOptions) -> Result<(), DaemonError> {
    // Windows: no daemon runs as SYSTEM.
    if let Some(m) = crabitty_session_transport::system_service_refusal() {
        return Err(DaemonError::Privilege(m.to_owned()));
    }
    if !is_root() {
        return Ok(());
    }
    // A system that refuses a root service: before anything is read.
    if let Some(m) = crabitty_session_transport::root_service_refusal(std::env::consts::OS) {
        return Err(DaemonError::Privilege(m.to_owned()));
    }
    #[cfg(unix)]
    {
        preflight_with(o, &crabitty_privilege::chain::Policy::root())
    }
    #[cfg(not(unix))]
    {
        let _ = o;
        Ok(())
    }
}

/// [`preflight`] under `policy` (root's; tests pass "trusted = me").
#[cfg(unix)]
pub fn preflight_with(
    o: &DaemonOptions,
    policy: &crabitty_privilege::chain::Policy,
) -> Result<(), DaemonError> {
    use crabitty_privilege::chain;
    let bad = |e: chain::ChainError| DaemonError::Privilege(untrusted(&e));
    let mut sources = Sources::platform_default(o.config.clone());
    sources.overrides = Vec::new();
    let files = sources
        .system
        .iter()
        .chain(sources.user.iter())
        .cloned()
        .chain(sources.local_file());
    for f in files {
        chain::open_file(&f, policy).map_err(bad)?;
    }
    if let Some(themes) = sources.theme_dir() {
        chain::check_existing_chain(&themes, policy).map_err(bad)?;
    }
    chain::check_existing_chain(&o.dirs.state, policy).map_err(bad)?;
    if let Some(dir) = o.endpoint.path.parent() {
        chain::check_existing_chain(dir, policy).map_err(bad)?;
    }
    let config = crabitty_config::load(&sources)
        .map(|l| l.config)
        .unwrap_or_default();
    let no = refusals(&config, written_plugins(&sources));
    if no.is_empty() {
        Ok(())
    } else {
        Err(DaemonError::Privilege(refused(&no)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The defaults with one change.
    fn with(change: impl FnOnce(&mut Config)) -> Config {
        let mut c = Config::default();
        change(&mut c);
        c
    }

    fn listen(c: &mut Config) {
        c.sessiond.listen.enabled = true;
    }
    fn broker(c: &mut Config) {
        c.broker.enabled = true;
    }
    fn relay(c: &mut Config) {
        c.relay.url = "https://relay.example".into();
    }
    fn tmux(c: &mut Config) {
        c.tmux.adopt = vec!["main".into()];
    }
    fn sharing(c: &mut Config) {
        c.sharing
            .accounts
            .push(crabitty_config::sharing::SharedAccount {
                user: "dana".into(),
                role: crabitty_config::sharing::ShareRole::default(),
                sessions: None,
            });
    }

    #[test]
    fn each_refused_feature_has_its_own_sentence() {
        /// A change that turns a feature on, and the sentence refusing it.
        type Case = (fn(&mut Config), &'static str);
        let cases: [Case; 5] = [
            (listen, LISTEN),
            (broker, BROKER),
            (relay, RELAY),
            (tmux, TMUX),
            (sharing, SHARING),
        ];
        for (change, sentence) in cases {
            assert_eq!(refusals(&with(change), None), [sentence], "{sentence}");
        }
        assert_eq!(refusals(&Config::default(), Some(true)), [PLUGINS]);
        // All at once, in a fixed order, joined into one message.
        let all = with(|c| {
            listen(c);
            broker(c);
            relay(c);
            tmux(c);
            sharing(c);
        });
        let got = refusals(&all, Some(true));
        assert_eq!(got, [PLUGINS, LISTEN, BROKER, RELAY, TMUX, SHARING]);
        assert!(refused(&got).starts_with(PLUGINS));
        for s in &got {
            assert!(s.ends_with('.'), "{s}");
        }
        // A blank relay address is no address.
        assert!(refusals(&with(|c| c.relay.url = "  ".into()), None).is_empty());
    }

    #[test]
    fn the_defaults_start_and_plugins_are_off_for_root_unless_written() {
        let defaults = Config::default();
        // The default `plugins = true` is not a refusal...
        assert!(defaults.sessiond.plugins);
        assert!(refusals(&defaults, None).is_empty());
        // ...a written `false` is none either, and root's effective value
        // is off.
        assert!(refusals(&defaults, Some(false)).is_empty());
        assert!(!effective(defaults).sessiond.plugins);
    }

    #[test]
    fn the_written_plugins_value_is_the_last_layer_that_names_it() {
        let base = std::env::temp_dir().join(format!("sd-root-written-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("user")).unwrap();
        let system = base.join("system.toml");
        let user = base.join("user").join("config.toml");
        let local = base.join("user").join("local.toml");
        let sources = |overrides: &[&str]| Sources {
            system: Some(system.clone()),
            user: Some(user.clone()),
            overrides: overrides.iter().map(|s| (*s).to_owned()).collect(),
            prefers_dark: None,
        };
        // Nothing written: none.
        assert_eq!(written_plugins(&sources(&[])), None);
        std::fs::write(&system, "[sessiond]\nplugins = true\n").unwrap();
        assert_eq!(written_plugins(&sources(&[])), Some(true));
        std::fs::write(&user, "[sessiond]\nplugins = false\n").unwrap();
        assert_eq!(written_plugins(&sources(&[])), Some(false));
        std::fs::write(&local, "sessiond.plugins = true\n").unwrap();
        assert_eq!(written_plugins(&sources(&[])), Some(true));
        assert_eq!(
            written_plugins(&sources(&["sessiond.plugins = false"])),
            Some(false)
        );
        // Another key of the table is not the switch.
        std::fs::write(&local, "[sessiond]\nhost_label = \"x\"\n").unwrap();
        assert_eq!(written_plugins(&sources(&[])), Some(false));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_fails_the_chain_check_is_named_in_the_refusal() {
        let e = crabitty_privilege::chain::ChainError {
            path: "/home/dana".into(),
            problem: crabitty_privilege::chain::Problem::Owner(1000),
        };
        assert_eq!(
            untrusted(&e),
            "The background session service does not start as root, because /home/dana belongs to another account (user id 1000)."
        );
    }
}
