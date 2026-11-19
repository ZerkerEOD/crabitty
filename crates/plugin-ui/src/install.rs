//! "Install from file…" on the Plugins page (spec 7.2 to 7.5, 9.5): the
//! same installer path as `+plugin install FILE` (`FsInstaller::stage_from`
//! with the package's `.minisig`, the installer's key pinning, downgrade
//! and key-change rules, then `commit` with the user's grants), driven by
//! the shells' dialogs instead of a terminal:
//!
//! 1. [`FileInstall::stage`] reads and checks the package; nothing is
//!    written yet.
//! 2. [`FileInstall::next`] says what to ask: nothing (already installed),
//!    a confirmation (an older version, or a different signer), or the
//!    consent dialog ([`crate::InstallConsent`], only the capabilities an
//!    update adds).
//! 3. [`FileInstall::commit`] installs with the ticked grants. The running
//!    host sees the new index within its stamp check.
//!
//! Components are compiled for the AOT cache at their first activation
//! (the GUI links no compiler); the tool compiles them at install.

use std::path::{Path, PathBuf};

use crabitty_plugin_api::{Capability, GrantMode};
use crabitty_plugin_package::fsutil::read_capped;
use crabitty_plugin_package::installer::{FsInstaller, sig_path};
use crabitty_plugin_package::lockfile::Source;
use crabitty_plugin_package::rollback::UpdateCheck;
use crabitty_plugin_package::store::{Installer as _, Layout, Staged, limits};

use crate::consent::InstallConsent;

/// A confirmation the installer needs before it may commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    /// Installing a lower version than the highest ever installed.
    Downgrade,
    /// A different signer than the pinned key (or less trust).
    KeyChange,
}

impl Confirmation {
    /// The question (heading, detail, accept label).
    pub fn text(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Downgrade => (
                "Install an older version?",
                "A newer version of this plugin was installed before. Older versions can have \
                 problems that were fixed since.",
                "Install older version",
            ),
            Self::KeyChange => (
                "The signer changed",
                "This package is signed by a different key than the installed version. This can \
                 mean the package was replaced by someone else. Continue only if you know why \
                 the publisher changed keys.",
                "Continue",
            ),
        }
    }
}

/// What to ask next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// This version is installed already: nothing to do.
    AlreadyInstalled,
    /// Ask this first ([`FileInstall::confirm`] on yes).
    Confirm(Confirmation),
    /// Show the consent dialog.
    Consent(Box<InstallConsent>),
}

/// One package being installed from a file.
pub struct FileInstall {
    inst: FsInstaller,
    staged: Staged,
    allow_untrusted: bool,
}

impl std::fmt::Debug for FileInstall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileInstall")
            .field("plugin", &self.staged.manifest.id)
            .finish_non_exhaustive()
    }
}

/// The signature file of a package, `<file>.minisig`.
pub fn signature_of(path: &Path) -> PathBuf {
    sig_path(path)
}

impl FileInstall {
    /// Reads `path` (and `<path>.minisig` when present) and stages it in
    /// the store of `layout`. `allow_untrusted` is `plugins.allow_untrusted`.
    pub fn stage(layout: Layout, path: &Path, allow_untrusted: bool) -> Result<Self, String> {
        let name = path.display();
        let bytes = read_capped(path, limits::MAX_ARCHIVE)
            .map_err(|e| format!("{name}: {e}"))?
            .ok_or_else(|| format!("{name}: no such file"))?;
        let sig = match read_capped(&sig_path(path), 4096) {
            Ok(Some(b)) => Some(String::from_utf8(b).map_err(|_| "the signature is not text")?),
            Ok(None) => None,
            Err(e) => return Err(format!("{}: {e}", sig_path(path).display())),
        };
        let mut inst = FsInstaller::open(layout).map_err(|e| e.to_string())?;
        inst.set_allow_untrusted(allow_untrusted);
        let source = Source::File(
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned(),
        );
        let staged = inst
            .stage_from(&bytes, sig.as_deref(), source)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            inst,
            staged,
            allow_untrusted,
        })
    }

    /// The staged package.
    pub fn staged(&self) -> &Staged {
        &self.staged
    }

    /// What to ask next.
    pub fn next(&self) -> Step {
        if self.staged.update == Some(UpdateCheck::Current) {
            return Step::AlreadyInstalled;
        }
        match self.staged.missing_confirmation() {
            Some(UpdateCheck::Downgrade) => Step::Confirm(Confirmation::Downgrade),
            Some(_) => Step::Confirm(Confirmation::KeyChange),
            None => {
                let only = self
                    .staged
                    .update
                    .is_some()
                    .then_some(self.staged.new_capabilities.as_slice());
                Step::Consent(Box::new(InstallConsent::new(
                    &self.staged.manifest,
                    self.staged.trust,
                    self.allow_untrusted,
                    only,
                )))
            }
        }
    }

    /// The user confirmed `c`.
    pub fn confirm(&mut self, c: Confirmation) {
        match c {
            Confirmation::Downgrade => self.staged.confirmed.downgrade = true,
            Confirmation::KeyChange => self.staged.confirmed.key_change = true,
        }
    }

    /// Installs with the consent dialog's grants (only capabilities the
    /// package declares and the grant table allows at its trust level are
    /// kept). Returns "<id> <version>".
    pub fn commit(mut self, granted: &[Capability]) -> Result<String, String> {
        let m = self.staged.manifest.clone();
        let granted: Vec<Capability> = granted
            .iter()
            .filter(|c| m.capabilities.contains(c))
            .filter(|c| {
                matches!(
                    c.grant(self.staged.trust, m.kind),
                    GrantMode::Declared | GrantMode::Install | GrantMode::Individual
                )
            })
            .cloned()
            .collect();
        self.inst
            .commit(self.staged, &granted)
            .map_err(|e| e.to_string())?;
        Ok(format!("{} {}", m.id, m.version))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_plugin_package::archive::{PackEntry, pack};

    fn package(dir: &Path, version: &str) -> PathBuf {
        let manifest = format!(
            "manifest = 1\nid = \"dev.example.file\"\nname = \"From File\"\nversion = \"{version}\"\n\
             api = \"1.0\"\nkind = \"component\"\ncapabilities = [\"ui.notify\", \"scrollback.read\"]\n\n\
             [entry]\ncomponent = \"p.wasm\"\n"
        );
        let bytes = pack(&[
            PackEntry {
                path: "plugin.toml".into(),
                data: manifest.into_bytes(),
                executable: false,
            },
            PackEntry {
                path: "p.wasm".into(),
                data: format!("\0asm {version}").into_bytes(),
                executable: false,
            },
        ])
        .unwrap();
        let p = dir.join(format!("p-{version}.pkg"));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn install_from_file_asks_what_the_tool_asks() {
        let root = std::env::temp_dir().join(format!("ui-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let layout = Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: None,
        };
        let v2 = package(&root, "2.0.0");
        let v1 = package(&root, "1.0.0");
        // Untrusted plugins switched off: the installer refuses to stage.
        let e = FileInstall::stage(layout.clone(), &v2, false).unwrap_err();
        assert!(e.contains("allow_untrusted"), "{e}");
        // A new plugin: the consent with an individually ticked row.
        let f = FileInstall::stage(layout.clone(), &v2, true).unwrap();
        let Step::Consent(c) = f.next() else {
            panic!("expected the consent");
        };
        assert!(c.blocked.is_none());
        assert_eq!(c.individual().len(), 1);
        // The consent's grants; a capability it does not declare is dropped.
        assert_eq!(
            f.commit(&[Capability::UiNotify, Capability::ClipboardRead])
                .unwrap(),
            "dev.example.file 2.0.0"
        );
        // The same version again: nothing to do.
        let f = FileInstall::stage(layout.clone(), &v2, true).unwrap();
        assert_eq!(f.next(), Step::AlreadyInstalled);
        // An older version: the downgrade confirmation first.
        let mut f = FileInstall::stage(layout.clone(), &v1, true).unwrap();
        assert_eq!(f.next(), Step::Confirm(Confirmation::Downgrade));
        f.confirm(Confirmation::Downgrade);
        assert!(matches!(f.next(), Step::Consent(_)));
        f.commit(&[]).unwrap();
        let _ = crabitty_plugin_package::fsutil::remove_tree(&root);
    }
}
