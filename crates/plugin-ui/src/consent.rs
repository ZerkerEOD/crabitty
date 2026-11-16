//! Consent dialogs (spec 5.5, 7.1, 7.2).
//!
//! **Install** ([`InstallConsent`]): who the plugin is (name, version,
//! publisher, id) and its trust level in host text, a warning for an
//! untrusted plugin, then its capabilities grouped by how they would be
//! granted at that trust level and tier ([`Capability::grant`]):
//! declared (listed only), granted with the install, confirmed one by one
//! (a checkbox each, **unchecked** by default), asked when first used, and
//! not available at this trust level. Cancel is the default button; the
//! accept button takes input only after [`ARM_DELAY`], so a key press or
//! click aimed at something else cannot install a plugin. An update that
//! asks for new capabilities shows the same dialog for exactly those.
//!
//! **First use** ([`FirstUse`]): `clipboard.read` and other first-use
//! capabilities, asked once per session, Deny the default.
//!
//! Both dialogs are native windows of the shell, never anything a plugin
//! draws; a plugin's key events (`pty.write` goes to a terminal's input,
//! never to a window) cannot reach them.

use std::time::Duration;

use hermitty_core::plugin_ui::{limits, sanitize_line};
use hermitty_plugin_api::{Capability, GrantMode, Manifest, Risk, TrustLevel};
use hermitty_plugin_package::grants::GrantHow;

use crate::wording;

/// How long the accept button of a consent dialog ignores input after the
/// dialog appears (our choice).
pub const ARM_DELAY: Duration = Duration::from_millis(1000);

/// A group of capabilities in the install dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConsentGroup {
    /// Bundled plugins: granted by the declaration.
    Declared,
    /// Granted by installing.
    Install,
    /// Each needs its own tick.
    Individual,
    /// Asked when the plugin first uses it, each session.
    FirstUse,
    /// Cannot be granted at this trust level.
    Never,
}

impl ConsentGroup {
    /// The group's heading.
    pub fn title(self) -> &'static str {
        match self {
            Self::Declared => "Included with the application",
            Self::Install => "Allowed when you install",
            Self::Individual => "Allow each one you agree to",
            Self::FirstUse => "Asked when first used",
            Self::Never => "Not available to plugins you have not endorsed",
        }
    }

    fn of(mode: GrantMode) -> Self {
        match mode {
            GrantMode::Declared => Self::Declared,
            GrantMode::Install => Self::Install,
            GrantMode::Individual => Self::Individual,
            GrantMode::FirstUse => Self::FirstUse,
            GrantMode::Never => Self::Never,
        }
    }
}

/// One capability in a consent dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentRow {
    /// The capability.
    pub capability: Capability,
    /// What it allows ([`wording::describe`]).
    pub text: String,
    /// What could go wrong ([`wording::warning`]).
    pub warning: Option<String>,
    /// Its risk.
    pub risk: Risk,
    /// The manifest string, shown small (`scrollback.read`).
    pub code: String,
}

/// The install (or update) consent dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallConsent {
    /// Window title.
    pub title: String,
    /// Heading: "Install <name> <version>?".
    pub heading: String,
    /// Publisher, id and trust in one line.
    pub identity: String,
    /// The trust badge for untrusted plugins.
    pub badge: Option<String>,
    /// A warning paragraph (untrusted plugins).
    pub warning: Option<String>,
    /// The plugin's description (sanitised, shown dimmed).
    pub description: Option<String>,
    /// Groups in display order, empty ones left out.
    pub groups: Vec<(ConsentGroup, Vec<ConsentRow>)>,
    /// Why installing is not possible (`plugins.allow_untrusted = false`,
    /// a service plugin without a strong sandbox); the accept button is
    /// then off.
    pub blocked: Option<String>,
    /// Accept label.
    pub accept: String,
}

impl InstallConsent {
    /// The dialog for installing `manifest` at `trust`. `only` limits the
    /// list to these capabilities (an update asking for new ones).
    pub fn new(
        manifest: &Manifest,
        trust: TrustLevel,
        allow_untrusted: bool,
        only: Option<&[Capability]>,
    ) -> Self {
        let name = sanitize_line(&manifest.name, limits::NAME);
        let version = sanitize_line(&manifest.version.to_string(), 32);
        let publisher = sanitize_line(&manifest.publisher, limits::NAME);
        let mut identity = String::new();
        if !publisher.is_empty() {
            identity.push_str(&format!("From {publisher} \u{b7} "));
        }
        identity.push_str(&format!(
            "{} \u{b7} {}",
            manifest.id.as_str(),
            trust.label()
        ));
        let update = only.is_some();
        let mut groups: Vec<(ConsentGroup, Vec<ConsentRow>)> = Vec::new();
        for cap in &manifest.capabilities {
            if only.is_some_and(|o| !o.contains(cap)) {
                continue;
            }
            let group = ConsentGroup::of(cap.grant(trust, manifest.kind));
            let row = ConsentRow {
                capability: cap.clone(),
                text: wording::describe(cap),
                warning: wording::warning(cap),
                risk: cap.risk(),
                code: sanitize_line(&cap.to_string(), 200),
            };
            match groups.iter_mut().find(|(g, _)| *g == group) {
                Some((_, rows)) => rows.push(row),
                None => groups.push((group, vec![row])),
            }
        }
        let rank = |g: &ConsentGroup| match g {
            ConsentGroup::Individual => 0,
            ConsentGroup::FirstUse => 1,
            ConsentGroup::Install => 2,
            ConsentGroup::Declared => 3,
            ConsentGroup::Never => 4,
        };
        groups.sort_by_key(|(g, _)| rank(g));
        let untrusted = trust.is_untrusted();
        let warning = untrusted.then(|| {
            format!(
                "This plugin is not signed by a publisher {} has endorsed. Install it only if \
                 you trust where it came from. It gets only what you allow below, and you can \
                 revoke any of it later on the Plugins page.",
                hermitty_brand::PRODUCT_NAME
            )
        });
        // The sandbox rule for untrusted service plugins (spec 8.4) is the
        // installer's; it reports it like any other install error.
        let blocked = (untrusted && !allow_untrusted).then(|| {
            "Plugins without an endorsed signature are switched off \
             (plugins.allow_untrusted = false)."
                .to_owned()
        });
        let description =
            Some(sanitize_line(&manifest.description, limits::HELP)).filter(|d| !d.is_empty());
        Self {
            title: if update {
                format!("Update {name}")
            } else {
                format!("Install {name}")
            },
            heading: if update {
                format!("{name} {version} asks for more")
            } else {
                format!("Install {name} {version}?")
            },
            identity,
            badge: untrusted.then(|| trust.label().to_owned()),
            warning,
            description,
            groups,
            blocked,
            accept: if update { "Update" } else { "Install" }.to_owned(),
        }
    }

    /// The rows that need their own tick, in display order.
    pub fn individual(&self) -> &[ConsentRow] {
        self.groups
            .iter()
            .find(|(g, _)| *g == ConsentGroup::Individual)
            .map_or(&[], |(_, r)| r.as_slice())
    }

    /// What accepting with `ticked` (one flag per [`individual`]
    /// row, in order; missing flags count as unticked) grants and how.
    /// First-use and never-granted capabilities are never in the result.
    ///
    /// [`individual`]: Self::individual
    pub fn granted(&self, ticked: &[bool]) -> Vec<(Capability, GrantHow)> {
        let mut out = Vec::new();
        for (group, rows) in &self.groups {
            for (i, row) in rows.iter().enumerate() {
                let how = match group {
                    ConsentGroup::Declared => GrantHow::Declared,
                    ConsentGroup::Install => GrantHow::Install,
                    ConsentGroup::Individual if ticked.get(i) == Some(&true) => {
                        GrantHow::Individual
                    }
                    _ => continue,
                };
                out.push((row.capability.clone(), how));
            }
        }
        out
    }
}

/// The first-use question (spec 6.8: `clipboard.read` asks at first use
/// each session, even for trusted plugins).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstUse {
    /// Heading, naming the plugin (host text).
    pub heading: String,
    /// Body.
    pub body: String,
    /// The trust badge for untrusted plugins.
    pub badge: Option<String>,
    /// Accept label.
    pub allow: String,
    /// Refuse label (the default).
    pub deny: String,
}

impl FirstUse {
    /// The question for `cap`, asked for the plugin named `who` (see
    /// `hermitty_core::plugin_ui::attribution`).
    pub fn new(who: &str, badge: Option<String>, cap: &Capability) -> Self {
        let what = wording::describe(cap);
        let mut body = format!("{who} wants to: {}.", lower_first(&what));
        if let Some(w) = wording::warning(cap) {
            body.push(' ');
            body.push_str(&w);
        }
        body.push_str(" Your answer lasts until you quit.");
        Self {
            heading: format!("Allow {who}?"),
            body,
            badge,
            allow: "Allow this session".into(),
            deny: "Deny".into(),
        }
    }
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(caps: &[&str], kind: &str) -> Manifest {
        let caps = caps
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let entry = if kind == "service" {
            "[entry]\nlinux = \"bin/x\"\nwindows = \"bin/x.exe\"\n"
        } else {
            "[entry]\ncomponent = \"x.wasm\"\n"
        };
        let text = format!(
            "manifest = 1\nid = \"dev.example.hosts\"\nname = \"Hosts\"\nversion = \"1.2.0\"\n\
             api = \"1.0\"\nkind = \"{kind}\"\npublisher = \"Example Corp\"\n\
             description = \"Lists hosts.\"\ncapabilities = [{caps}]\n{entry}"
        );
        Manifest::parse(text.as_bytes()).unwrap_or_else(|e| panic!("{e:?}"))
    }

    #[test]
    fn untrusted_install_groups_and_unticked_high_risk() {
        let m = manifest(
            &[
                "ui.status",
                "scrollback.read",
                "net:https://api.example.com/*",
                "clipboard.read",
                "pty.write:any",
            ],
            "component",
        );
        let c = InstallConsent::new(&m, TrustLevel::Unsigned, true, None);
        assert_eq!(c.heading, "Install Hosts 1.2.0?");
        assert_eq!(
            c.identity,
            "From Example Corp \u{b7} dev.example.hosts \u{b7} unsigned"
        );
        assert_eq!(c.badge.as_deref(), Some("unsigned"));
        assert!(c.warning.is_some());
        let groups: Vec<ConsentGroup> = c.groups.iter().map(|(g, _)| *g).collect();
        assert_eq!(
            groups,
            [
                ConsentGroup::Individual,
                ConsentGroup::FirstUse,
                ConsentGroup::Install,
                ConsentGroup::Never,
            ]
        );
        let codes: Vec<&str> = c.individual().iter().map(|r| r.code.as_str()).collect();
        assert_eq!(codes, ["scrollback.read", "net:https://api.example.com/*"]);
        // Nothing ticked: only the install group.
        assert_eq!(c.granted(&[]), [(Capability::UiStatus, GrantHow::Install)]);
        // One ticked.
        let g = c.granted(&[false, true]);
        assert!(g.contains(&(
            Capability::parse("net:https://api.example.com/*").unwrap(),
            GrantHow::Individual
        )));
        assert!(!g.iter().any(|(c, _)| *c == Capability::ScrollbackRead));
        assert!(
            !g.iter()
                .any(|(c, _)| matches!(c, Capability::PtyWrite { .. }))
        );
        assert!(c.blocked.is_none());
        let blocked = InstallConsent::new(&m, TrustLevel::Signed, false, None);
        assert!(blocked.blocked.is_some());
    }

    #[test]
    fn bundled_is_declared_and_updates_list_only_new_ones() {
        let m = manifest(&["ui.status", "process.spawn:ssh"], "service");
        let c = InstallConsent::new(&m, TrustLevel::Bundled, false, None);
        assert_eq!(c.groups.len(), 1);
        assert_eq!(c.groups[0].0, ConsentGroup::Declared);
        assert!(c.badge.is_none() && c.warning.is_none() && c.blocked.is_none());
        let only = [Capability::parse("process.spawn:ssh").unwrap()];
        let u = InstallConsent::new(&m, TrustLevel::Trusted, true, Some(&only));
        assert_eq!(u.heading, "Hosts 1.2.0 asks for more");
        assert_eq!(u.accept, "Update");
        assert_eq!(u.individual().len(), 1);
        assert_eq!(u.groups.len(), 1);
    }

    #[test]
    fn first_use_question() {
        let f = FirstUse::new(
            "Hosts (unsigned plugin)",
            Some("unsigned".into()),
            &Capability::ClipboardRead,
        );
        assert_eq!(f.heading, "Allow Hosts (unsigned plugin)?");
        assert!(
            f.body
                .starts_with("Hosts (unsigned plugin) wants to: read the clipboard.")
        );
        assert_eq!(f.deny, "Deny");
    }
}
