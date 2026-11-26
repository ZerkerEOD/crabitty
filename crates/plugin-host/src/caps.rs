//! Capability checks on every host call (spec 7.1, 7.2).
//!
//! A plugin holds a capability only when its manifest declares it **and**
//! the grant table allows it at the plugin's trust level and tier:
//! `Declared` cells are granted by the declaration, `Install` and
//! `Individual` cells only when `grants.toml` records the user's consent,
//! `FirstUse` cells are asked at first use in each session, and `Never`
//! cells are never granted, whatever `grants.toml` says.

use std::collections::BTreeSet;
use std::sync::Mutex;

use crabitty_plugin_api::{Capability, GrantMode, Manifest, TrustLevel};

/// The outcome of a check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    /// Granted.
    Granted,
    /// Ask the user first (first-use capability not yet answered this
    /// session).
    Ask,
    /// Not granted: the capability name for `error::denied`.
    Denied(String),
}

/// What one plugin may do this session.
#[derive(Debug)]
pub struct GrantSet {
    /// Granted capabilities (declared and allowed).
    granted: Vec<Capability>,
    /// First-use capabilities (declared, asked per session).
    first_use: Vec<Capability>,
    /// First-use answers this session: `true` = allowed.
    session: Mutex<Vec<(Capability, bool)>>,
}

impl GrantSet {
    /// The grants of `manifest` at `trust`, given the capabilities the user
    /// consented to (`stored`, from `grants.toml`).
    pub fn compute(manifest: &Manifest, trust: TrustLevel, stored: &[Capability]) -> Self {
        let mut granted = Vec::new();
        let mut first_use = Vec::new();
        for cap in &manifest.capabilities {
            match cap.grant(trust, manifest.kind) {
                GrantMode::Declared => granted.push(cap.clone()),
                GrantMode::Install | GrantMode::Individual => {
                    if stored.contains(cap) {
                        granted.push(cap.clone());
                    }
                }
                GrantMode::FirstUse => first_use.push(cap.clone()),
                GrantMode::Never => {}
            }
        }
        Self {
            granted,
            first_use,
            session: Mutex::new(Vec::new()),
        }
    }

    /// Everything granted up front (the `activation.granted` list).
    pub fn granted(&self) -> &[Capability] {
        &self.granted
    }

    /// The granted capabilities as manifest strings.
    pub fn granted_strings(&self) -> Vec<String> {
        let mut v: Vec<String> = self.granted.iter().map(ToString::to_string).collect();
        for (c, yes) in self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if *yes {
                v.push(c.to_string());
            }
        }
        v
    }

    /// Whether a capability matching `pred` is granted (or was allowed at
    /// first use this session).
    fn find(&self, pred: impl Fn(&Capability) -> bool) -> bool {
        self.granted.iter().any(&pred)
            || self
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|(c, yes)| *yes && pred(c))
    }

    /// A capability without scope (`ui.notify`, `terminal.info`, ...).
    pub fn check(&self, cap: &Capability) -> Check {
        if self.find(|c| c == cap) {
            return Check::Granted;
        }
        if self.first_use.contains(cap) {
            let s = self.session.lock().unwrap_or_else(|e| e.into_inner());
            return match s.iter().find(|(c, _)| c == cap) {
                Some((_, false)) => Check::Denied(cap.to_string()),
                Some((_, true)) => Check::Granted,
                None => Check::Ask,
            };
        }
        Check::Denied(cap.to_string())
    }

    /// Records the user's first-use answer for this session.
    pub fn answer(&self, cap: &Capability, allowed: bool) {
        let mut s = self.session.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|(c, _)| c != cap);
        s.push((cap.clone(), allowed));
    }

    /// `pty.write`: own panes need `pty.write` (or `:any`); other panes
    /// need `pty.write:any`.
    pub fn pty_write(&self, own_pane: bool) -> Check {
        if self.find(|c| matches!(c, Capability::PtyWrite { any: true })) {
            return Check::Granted;
        }
        if own_pane && self.find(|c| matches!(c, Capability::PtyWrite { any: false })) {
            return Check::Granted;
        }
        Check::Denied(
            if own_pane {
                "pty.write"
            } else {
                "pty.write:any"
            }
            .into(),
        )
    }

    /// `pane.open` for a profile (`exe` = `None`) or explicit argv whose
    /// executable basename is `exe`.
    pub fn pane_open(&self, exe: Option<&str>) -> Check {
        let ok = self.find(|c| match (c, exe) {
            (Capability::PaneOpen { .. }, None) => true,
            (Capability::PaneOpen { executables }, Some(e)) => executables.iter().any(|x| x == e),
            _ => false,
        });
        if ok {
            Check::Granted
        } else {
            Check::Denied(match exe {
                None => "pane.open".into(),
                Some(e) => format!("pane.open:{e}"),
            })
        }
    }

    /// Whether a granted capability (or one allowed at first use) admits
    /// `pred` (scoped capabilities of API 1.1: `events.read:<patterns>`,
    /// `net.connect:<targets>`).
    pub fn holds(&self, pred: impl Fn(&Capability) -> bool) -> bool {
        self.find(pred)
    }

    /// `events.read`: a granted pattern covers `pattern`.
    pub fn admits_events(&self, pattern: &str) -> bool {
        self.find(|c| c.admits_events(pattern))
    }

    /// `net.connect`: a grant names exactly `host:port`.
    pub fn admits_connect(&self, host: &str, port: u16) -> bool {
        self.find(|c| c.admits_connect(host, port))
    }

    /// Every granted `net:` pattern.
    pub fn net_patterns(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut add = |c: &Capability| {
            if let Capability::Net { patterns } = c {
                out.extend(patterns.iter().cloned());
            }
        };
        self.granted.iter().for_each(&mut add);
        out
    }

    /// The high-risk capabilities granted (for the indicator).
    pub fn indicator_capabilities(&self) -> BTreeSet<String> {
        self.granted
            .iter()
            .filter(|c| c.has_indicator())
            .map(|c| c.name().to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_plugin_api::PluginKind;

    fn manifest(caps: &[&str], kind: &str) -> Manifest {
        let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
        let entry = if kind == "service" {
            "linux = \"bin/x\"\nwindows = \"bin/x.exe\""
        } else {
            "component = \"x.wasm\""
        };
        let text = format!(
            "manifest = 1\nid = \"dev.example.caps\"\nname = \"Caps\"\nversion = \"1.0.0\"\n\
             api = \"1.0\"\nkind = \"{kind}\"\ncapabilities = [{}]\n[entry]\n{entry}\n",
            list.join(",")
        );
        Manifest::parse(text.as_bytes()).unwrap()
    }

    #[test]
    fn declared_install_individual_never() {
        let m = manifest(
            &[
                "ui.notify",
                "terminal.info",
                "scrollback.read",
                "pty.write:any",
                "clipboard.read",
            ],
            "component",
        );
        assert_eq!(m.kind, PluginKind::Component);
        // Bundled: everything declared (clipboard.read too).
        let b = GrantSet::compute(&m, TrustLevel::Bundled, &[]);
        assert_eq!(b.check(&Capability::ScrollbackRead), Check::Granted);
        assert_eq!(b.check(&Capability::ClipboardRead), Check::Granted);
        assert_eq!(b.pty_write(false), Check::Granted);
        // Unsigned with no consent recorded: nothing.
        let u = GrantSet::compute(&m, TrustLevel::Unsigned, &[]);
        assert_eq!(
            u.check(&Capability::UiNotify),
            Check::Denied("ui.notify".into())
        );
        assert_eq!(u.check(&Capability::ClipboardRead), Check::Ask);
        // Unsigned with consent for everything: pty.write:any stays never.
        let all: Vec<Capability> = m.capabilities.clone();
        let u = GrantSet::compute(&m, TrustLevel::Unsigned, &all);
        assert_eq!(u.check(&Capability::UiNotify), Check::Granted);
        assert_eq!(u.check(&Capability::TerminalInfo), Check::Granted);
        assert_eq!(u.pty_write(false), Check::Denied("pty.write:any".into()));
        assert_eq!(u.pty_write(true), Check::Denied("pty.write".into()));
        // First use: asked, then remembered for the session.
        assert_eq!(u.check(&Capability::ClipboardRead), Check::Ask);
        u.answer(&Capability::ClipboardRead, false);
        assert_eq!(
            u.check(&Capability::ClipboardRead),
            Check::Denied("clipboard.read".into())
        );
        u.answer(&Capability::ClipboardRead, true);
        assert_eq!(u.check(&Capability::ClipboardRead), Check::Granted);
        // Undeclared: never, whatever is stored.
        let u = GrantSet::compute(&m, TrustLevel::Unsigned, &[Capability::Secrets]);
        assert_eq!(
            u.check(&Capability::Secrets),
            Check::Denied("secrets".into())
        );
    }

    #[test]
    fn service_only_capabilities_never_reach_components() {
        // The manifest parser already refuses them; the grant table is the
        // second line.
        let text = "manifest = 1\nid = \"dev.example.caps\"\nname = \"Caps\"\nversion = \"1.0.0\"\n\
                    api = \"1.0\"\nkind = \"component\"\ncapabilities = [\"process.spawn:ssh\"]\n\
                    [entry]\ncomponent = \"x.wasm\"\n";
        assert!(Manifest::parse(text.as_bytes()).is_err());
        let mut m = manifest(&[], "component");
        m.capabilities = vec![
            Capability::parse("process.spawn:ssh").unwrap(),
            Capability::AgentSock,
        ];
        let b = GrantSet::compute(&m, TrustLevel::Bundled, &m.capabilities.clone());
        assert!(b.granted().is_empty());
    }

    /// The bundled agents plugin's manifest as shipped.
    const AGENTS: &str = include_str!("../../../plugins/agents/plugin.toml");

    #[test]
    fn the_bundled_agents_plugin_holds_the_commands_and_the_rows_without_a_question() {
        let m = Manifest::parse(AGENTS.as_bytes()).unwrap();
        assert_eq!(m.kind, PluginKind::Service);
        for cap in [Capability::TerminalCommands, Capability::ScrollbackRead] {
            assert!(m.capabilities.contains(&cap), "{cap}");
            // Owner choice 12: a bundled plugin's declaration is its grant
            // (`Capability::grant`: bundled is `Declared`), so nothing is
            // asked and `grants.toml` needs no entry.
            assert_eq!(cap.grant(TrustLevel::Bundled, m.kind), GrantMode::Declared);
        }
        let g = GrantSet::compute(&m, TrustLevel::Bundled, &[]);
        assert_eq!(g.check(&Capability::TerminalCommands), Check::Granted);
        assert_eq!(g.check(&Capability::ScrollbackRead), Check::Granted);
        assert_eq!(g.pty_write(false), Check::Granted);
        // Shown with the indicator like the other high-risk ones.
        let lit = g.indicator_capabilities();
        assert!(lit.contains("terminal.commands") && lit.contains("scrollback.read"));
    }

    #[test]
    fn a_plugin_that_is_not_bundled_whose_manifest_grows_is_asked_for_each() {
        let old = manifest(&["terminal.info"], "service");
        let new = manifest(
            &["terminal.info", "terminal.commands", "scrollback.read"],
            "service",
        );
        let grown = new.new_capabilities(&old);
        assert_eq!(
            grown,
            [Capability::TerminalCommands, Capability::ScrollbackRead]
        );
        for trust in [
            TrustLevel::Trusted,
            TrustLevel::Signed,
            TrustLevel::Unsigned,
        ] {
            for cap in &grown {
                // Each needs its own yes at the update (the tool's consent
                // asks for every new capability of this mode).
                assert_eq!(
                    cap.grant(trust, new.kind),
                    GrantMode::Individual,
                    "{trust:?}"
                );
            }
            // Until the person said yes, the host refuses both.
            let g = GrantSet::compute(&new, trust, &old.capabilities);
            assert_eq!(
                g.check(&Capability::TerminalCommands),
                Check::Denied("terminal.commands".into())
            );
            assert_eq!(
                g.check(&Capability::ScrollbackRead),
                Check::Denied("scrollback.read".into())
            );
            let g = GrantSet::compute(&new, trust, &new.capabilities);
            assert_eq!(g.check(&Capability::ScrollbackRead), Check::Granted);
        }
    }

    #[test]
    fn pane_open_scopes() {
        let m = manifest(&["pane.open:ssh"], "component");
        let g = GrantSet::compute(&m, TrustLevel::Bundled, &[]);
        assert_eq!(g.pane_open(Some("ssh")), Check::Granted);
        assert_eq!(g.pane_open(None), Check::Granted);
        assert_eq!(
            g.pane_open(Some("sh")),
            Check::Denied("pane.open:sh".into())
        );
    }
}
