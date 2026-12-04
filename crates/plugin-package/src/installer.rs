//! The file-system installer (spec 7.3 to 7.6): staging, verification,
//! trust, update rules, atomic commit, removal, grants, publisher list,
//! development directories and the lock file.
//!
//! **Order of an install** (nothing in the archive runs at any point):
//! 1. [`stage`](Installer::stage), in memory: size cap; if signed, the
//!    signature is verified over the archive bytes *before anything is
//!    decompressed* (candidate keys: `--key`, pinned keys, the verified
//!    publisher list); then the archive is scanned (limits, names, types;
//!    nothing written); the manifest is parsed and must match the signed
//!    statement; trust is assigned; the update rules run.
//! 2. [`commit`](Installer::commit), under the installer lock: grants are
//!    checked against the trust table; a journal (`pending.toml`) is
//!    written; the archive is extracted into
//!    `<data>/plugins/.staging/<unique>/` (checked again) and renamed to
//!    `<data>/plugins/<id>/<version>/` in one step; the archive is cached
//!    for offline `sync`; grants are written; the install record is
//!    replaced atomically (**the commit point**); then the lock file is
//!    pinned, the previous version's directory removed, the journal
//!    deleted, the generation bumped and the AOT hook called.
//! 3. A crash anywhere leaves either the old state or the new one:
//!    [`FsInstaller::open`] reads the journal and finishes or rolls back,
//!    removes staging directories and every version directory no record
//!    names, and drops grants that no longer apply.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crabitty_plugin_api::{Capability, Manifest, PluginId, TrustLevel};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::archive::{self, Limits};
use crate::fsutil::{read_capped, remove_tree, sync_dir, unique_name, write_atomic};
use crate::grants::{CapabilityLog, FileLedger, GrantContext, Grants, MAX_LOG_BYTES, read_grants};
use crate::lockfile::{LockEntry, LockFile, Source};
use crate::rollback::{Candidate, InstallRecord, UpdateCheck, check_update};
use crate::signature::{self, PublisherList, VerifyError};
use crate::store::{ArchiveBytes, Confirmations, InstallError, Installer, Layout, Staged};
use crate::{hex, now};

/// Format of `installed.toml`.
pub const INSTALLED_FORMAT: u32 = 1;

/// Largest state file read (install records, journal, dev list).
const MAX_STATE_FILE: u64 = 4 << 20;

/// `installed.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFile {
    /// [`INSTALLED_FORMAT`].
    #[serde(default)]
    pub format: u32,
    /// Records, sorted by id.
    #[serde(default)]
    pub plugin: Vec<InstallRecord>,
}

impl InstalledFile {
    /// The record of `id`.
    pub fn get(&self, id: &PluginId) -> Option<&InstallRecord> {
        self.plugin.iter().find(|r| &r.id == id)
    }
}

/// A development directory (`+plugin dev DIR`, spec 4.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevEntry {
    /// Plugin id (from its manifest when registered).
    pub id: PluginId,
    /// Absolute path of the directory.
    pub path: String,
    /// Seconds since the Unix epoch.
    pub added: u64,
}

/// `dev.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevFile {
    /// Entries.
    #[serde(default)]
    pub dev: Vec<DevEntry>,
}

/// The recovery journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Pending {
    Install {
        id: PluginId,
        version: String,
        previous: Option<String>,
        source: Source,
    },
    Remove {
        id: PluginId,
        purge: bool,
        entry_sha256: Option<String>,
        archive_sha256: String,
    },
}

/// Compiles an installed component into the AOT cache (spec 4.3). The
/// tool implements it by running its own `compile` subcommand (work
/// package WP-HOST); the cache is never required for correctness, so a
/// failure is reported and the install stands.
pub trait AotHook {
    /// `component` is the installed `.wasm`; `sha256_hex` its hash.
    fn compile(&self, component: &Path, sha256_hex: &str) -> Result<(), String>;
}

/// Simulated crashes for the recovery tests: the operation stops at that
/// point without any cleanup, as if the process had been killed.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failpoint {
    /// After extraction into the staging directory.
    AfterExtract,
    /// After the rename into the version directory.
    AfterRename,
    /// After the grants were written.
    AfterGrants,
    /// After the install record (the commit point).
    AfterRecord,
    /// Removal: after the record was deleted.
    RemoveAfterRecord,
}

/// What [`FsInstaller::sync_plan`] decided for one lock entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncAction {
    /// Installed at the pinned version and hash.
    Current(LockEntry),
    /// Must be installed or changed to the pinned version.
    Install(LockEntry),
    /// Installed but not in the lock file.
    Extra(PluginId),
}

/// An archive found by [`FsInstaller::find_archive`]: its bytes and the
/// signature file beside it, if any.
pub type FoundArchive = (Vec<u8>, Option<String>);

/// The installer over a [`Layout`].
pub struct FsInstaller {
    layout: Layout,
    root_keys: Vec<String>,
    extra_keys: Vec<String>,
    allow_untrusted: bool,
    limits: Limits,
    aot: Option<Box<dyn AotHook>>,
    failpoint: Option<Failpoint>,
}

impl std::fmt::Debug for FsInstaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsInstaller")
            .field("layout", &self.layout)
            .field("allow_untrusted", &self.allow_untrusted)
            .finish_non_exhaustive()
    }
}

/// Holds the installer lock until dropped.
struct LockGuard(std::fs::File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn io_other(m: impl Into<String>) -> InstallError {
    InstallError::Io(std::io::Error::other(m.into()))
}

impl FsInstaller {
    /// Opens the store and recovers from an interrupted operation.
    pub fn open(layout: Layout) -> Result<Self, InstallError> {
        let mut me = Self {
            layout,
            root_keys: signature::ROOT_KEYS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            extra_keys: Vec::new(),
            allow_untrusted: true,
            limits: Limits::default(),
            aot: None,
            failpoint: None,
        };
        me.recover()?;
        Ok(me)
    }

    /// The layout.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Replaces the root keys (tests; the product uses
    /// [`signature::ROOT_KEYS`]).
    pub fn set_root_keys(&mut self, keys: Vec<String>) {
        self.root_keys = keys;
    }

    /// Keys to try besides pinned and endorsed ones (`--key`, the registry
    /// entry's key).
    pub fn set_extra_keys(&mut self, keys: Vec<String>) {
        self.extra_keys = keys;
    }

    /// `plugins.allow_untrusted`.
    pub fn set_allow_untrusted(&mut self, allow: bool) {
        self.allow_untrusted = allow;
    }

    /// Archive limits (tests lower them).
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }

    /// The AOT compile hook.
    pub fn set_aot_hook(&mut self, hook: Box<dyn AotHook>) {
        self.aot = Some(hook);
    }

    #[doc(hidden)]
    pub fn set_failpoint(&mut self, f: Option<Failpoint>) {
        self.failpoint = f;
    }

    fn fail(&self, at: Failpoint) -> Result<(), InstallError> {
        if self.failpoint == Some(at) {
            return Err(io_other(format!("simulated crash at {at:?}")));
        }
        Ok(())
    }

    fn lock(&self) -> Result<LockGuard, InstallError> {
        let p = self.layout.lock_path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&p)?;
        f.lock()?;
        Ok(LockGuard(f))
    }

    // ----- state files -----

    /// The install records.
    pub fn installed(&self) -> Result<InstalledFile, InstallError> {
        match read_capped(&self.layout.installed_file(), MAX_STATE_FILE)? {
            None => Ok(InstalledFile {
                format: INSTALLED_FORMAT,
                plugin: Vec::new(),
            }),
            Some(b) => {
                let text =
                    String::from_utf8(b).map_err(|_| io_other("installed.toml is not UTF-8"))?;
                let f: InstalledFile =
                    toml::from_str(&text).map_err(|e| io_other(format!("installed.toml: {e}")))?;
                if f.format > INSTALLED_FORMAT {
                    return Err(io_other("installed.toml is from a newer version"));
                }
                Ok(f)
            }
        }
    }

    fn write_installed(&self, mut f: InstalledFile) -> Result<(), InstallError> {
        f.format = INSTALLED_FORMAT;
        f.plugin.sort_by(|a, b| a.id.cmp(&b.id));
        let text = toml::to_string(&f).map_err(|e| io_other(e.to_string()))?;
        write_atomic(&self.layout.installed_file(), text.as_bytes())?;
        Ok(())
    }

    /// The manifest of an installed version, read from its directory.
    pub fn manifest_of(&self, rec: &InstallRecord) -> Result<Manifest, InstallError> {
        let p = self
            .layout
            .version_dir(&rec.id, &rec.version)
            .join(archive::MANIFEST_NAME);
        let b = read_capped(&p, crabitty_plugin_api::manifest::MAX_MANIFEST_BYTES as u64)?
            .ok_or_else(|| io_other(format!("{} is missing", p.display())))?;
        Manifest::parse(&b).map_err(InstallError::Manifest)
    }

    /// Development registrations.
    pub fn dev_entries(&self) -> Result<DevFile, InstallError> {
        match read_capped(&self.layout.dev_file(), MAX_STATE_FILE)? {
            None => Ok(DevFile::default()),
            Some(b) => {
                let t = String::from_utf8(b).map_err(|_| io_other("dev.toml is not UTF-8"))?;
                toml::from_str(&t).map_err(|e| io_other(format!("dev.toml: {e}")))
            }
        }
    }

    fn read_pending(&self) -> Result<Option<Pending>, InstallError> {
        match read_capped(&self.layout.pending_file(), MAX_STATE_FILE)? {
            None => Ok(None),
            Some(b) => {
                let t = String::from_utf8(b).map_err(|_| io_other("pending.toml is not UTF-8"))?;
                // An unreadable journal is dropped: recovery then falls
                // back to the generic clean-up, which is always safe.
                Ok(toml::from_str(&t).ok())
            }
        }
    }

    fn write_pending(&self, p: &Pending) -> Result<(), InstallError> {
        let t = toml::to_string(p).map_err(|e| io_other(e.to_string()))?;
        write_atomic(&self.layout.pending_file(), t.as_bytes())?;
        Ok(())
    }

    fn clear_pending(&self) -> Result<(), InstallError> {
        match std::fs::remove_file(self.layout.pending_file()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// The lock file (empty when missing).
    pub fn read_lock(&self) -> Result<LockFile, InstallError> {
        match read_capped(&self.layout.lock_file(), 1 << 20)? {
            None => Ok(LockFile::default()),
            Some(b) => {
                let t = String::from_utf8(b).map_err(|_| io_other("plugins.lock is not UTF-8"))?;
                LockFile::parse(&t).map_err(|e| io_other(format!("plugins.lock: {e}")))
            }
        }
    }

    fn update_lock(&self, f: impl FnOnce(&mut LockFile)) -> Result<(), InstallError> {
        let mut l = self.read_lock()?;
        let before = l.clone();
        f(&mut l);
        if l != before || !self.layout.lock_file().exists() {
            write_atomic(&self.layout.lock_file(), l.to_toml().as_bytes())?;
        }
        Ok(())
    }

    /// Bumps `<cache>/plugins/generation` so a running host re-reads the
    /// install records, grants and development directories.
    pub fn bump_generation(&self) -> Result<u64, InstallError> {
        let p = self.layout.generation_file();
        let cur = read_capped(&p, 64)
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let next = cur.wrapping_add(1);
        write_atomic(&p, format!("{next}\n").as_bytes())?;
        Ok(next)
    }

    /// The verified publisher list, or an empty one.
    pub fn publishers(&self) -> PublisherList {
        let p = self.layout.publishers_file();
        let Ok(Some(text)) = read_capped(&p, signature::MAX_PUBLISHER_LIST_BYTES as u64) else {
            return PublisherList::default();
        };
        let Ok(Some(sig)) = read_capped(&sig_path(&p), signature::MAX_SIGNATURE_BYTES as u64)
        else {
            return PublisherList::default();
        };
        let keys: Vec<&str> = self.root_keys.iter().map(String::as_str).collect();
        String::from_utf8(sig)
            .ok()
            .and_then(|s| PublisherList::verify(&text, &s, &keys, 0).ok())
            .unwrap_or_default()
    }

    // ----- grants -----

    /// The grants, checked against the installed plugins and the trust
    /// table (never cells, undeclared and first-use capabilities and
    /// removed plugins dropped).
    pub fn load_grants(&self) -> Result<Grants, InstallError> {
        let mut g = read_grants(&self.layout.grants_file()).map_err(io_other)?;
        self.sanitize(&mut g)?;
        Ok(g)
    }

    fn sanitize(&self, g: &mut Grants) -> Result<usize, InstallError> {
        let installed = self.installed()?;
        let mut ctx: Vec<(
            PluginId,
            TrustLevel,
            crabitty_plugin_api::PluginKind,
            Vec<Capability>,
        )> = Vec::new();
        for r in &installed.plugin {
            if let Ok(m) = self.manifest_of(r) {
                ctx.push((r.id.clone(), r.trust, m.kind, m.capabilities));
            }
        }
        for d in self.dev_entries()?.dev {
            if let Ok(Some(b)) = read_capped(
                &Path::new(&d.path).join(archive::MANIFEST_NAME),
                crabitty_plugin_api::manifest::MAX_MANIFEST_BYTES as u64,
            ) && let Ok(m) = Manifest::parse(&b)
                && m.id == d.id
            {
                ctx.push((d.id, TrustLevel::Unsigned, m.kind, m.capabilities));
            }
        }
        Ok(g.sanitize(|id| {
            ctx.iter()
                .find(|(i, ..)| i == id)
                .map(|(_, trust, kind, declared)| GrantContext {
                    trust: *trust,
                    kind: *kind,
                    declared,
                })
        }))
    }

    fn write_grants(&self, g: &Grants) -> Result<(), InstallError> {
        write_atomic(&self.layout.grants_file(), g.to_toml().as_bytes())?;
        Ok(())
    }

    /// Grants one capability to an installed plugin (the plugin page's
    /// "allow", or `+plugin grants ID --grant CAP`).
    pub fn grant(&mut self, id: &PluginId, cap: Capability) -> Result<(), InstallError> {
        let _l = self.lock()?;
        let (trust, kind, declared) = self.context_of(id)?;
        let mut g = self.load_grants()?;
        g.grant(
            id,
            cap,
            now(),
            GrantContext {
                trust,
                kind,
                declared: &declared,
            },
        )
        .map_err(InstallError::Grant)?;
        self.write_grants(&g)?;
        self.bump_generation()?;
        Ok(())
    }

    fn context_of(
        &self,
        id: &PluginId,
    ) -> Result<(TrustLevel, crabitty_plugin_api::PluginKind, Vec<Capability>), InstallError> {
        if let Some(r) = self.installed()?.get(id) {
            let m = self.manifest_of(r)?;
            return Ok((r.trust, m.kind, m.capabilities));
        }
        if let Some(d) = self.dev_entries()?.dev.into_iter().find(|d| &d.id == id) {
            let m = read_dev_manifest(Path::new(&d.path))?;
            return Ok((TrustLevel::Unsigned, m.kind, m.capabilities));
        }
        Err(InstallError::NotInstalled(id.to_string()))
    }

    /// Revokes one capability; `true` when it was granted. Takes effect at
    /// once in a running host (the generation is bumped).
    pub fn revoke(&mut self, id: &PluginId, cap: &Capability) -> Result<bool, InstallError> {
        let _l = self.lock()?;
        let mut g = self.load_grants()?;
        let changed = g.revoke(id, cap);
        if changed {
            self.write_grants(&g)?;
            self.bump_generation()?;
        }
        Ok(changed)
    }

    /// The ledger the host uses (grants loaded and checked now).
    pub fn ledger(&self) -> Result<FileLedger, InstallError> {
        Ok(FileLedger::new(
            self.layout.grants_file(),
            self.load_grants()?,
            CapabilityLog::new(self.layout.capability_log(), MAX_LOG_BYTES),
        ))
    }

    // ----- publisher list -----

    /// Verifies a new publisher list against the root keys and the serial
    /// already seen, stores it, and re-evaluates installed plugins: a key
    /// no longer endorsed (revoked or removed) drops its plugins from
    /// Trusted to Signed and flags them; a pinned key that became endorsed
    /// makes its plugins Trusted.
    pub fn update_publishers(
        &mut self,
        text: &[u8],
        sig: &str,
    ) -> Result<PublisherList, InstallError> {
        let _l = self.lock()?;
        let p = self.layout.publishers_file();
        let current = self.publishers();
        let seen = current.serial;
        let keys: Vec<&str> = self.root_keys.iter().map(String::as_str).collect();
        let list =
            PublisherList::verify(text, sig, &keys, seen).map_err(InstallError::Signature)?;
        if list.serial == seen && seen > 0 {
            let stored = read_capped(&p, signature::MAX_PUBLISHER_LIST_BYTES as u64)?;
            if stored.as_deref() != Some(text) {
                return Err(InstallError::Signature(VerifyError::BadList(format!(
                    "serial {seen} was already seen with other contents"
                ))));
            }
            return Ok(list);
        }
        write_atomic(&sig_path(&p), sig.as_bytes())?;
        write_atomic(&p, text)?;
        let mut installed = self.installed()?;
        let mut changed = false;
        for r in &mut installed.plugin {
            let Some(key) = r.key.clone() else { continue };
            let endorsed = list.endorses(&key, &r.id);
            match (r.trust, endorsed) {
                (TrustLevel::Trusted, false) => {
                    r.trust = TrustLevel::Signed;
                    r.revoked = true;
                    changed = true;
                }
                (TrustLevel::Signed, true) => {
                    r.trust = TrustLevel::Trusted;
                    r.revoked = false;
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            self.write_installed(installed)?;
            let mut g = read_grants(&self.layout.grants_file()).map_err(io_other)?;
            if self.sanitize(&mut g)? > 0 {
                self.write_grants(&g)?;
            }
        }
        self.bump_generation()?;
        Ok(list)
    }

    // ----- staging -----

    /// [`Installer::stage`] with the source recorded in the lock file.
    pub fn stage_from(
        &self,
        archive_bytes: &[u8],
        sig: Option<&str>,
        source: Source,
    ) -> Result<Staged, InstallError> {
        if archive_bytes.len() as u64 > self.limits.max_archive {
            return Err(InstallError::Archive(format!(
                "the archive is larger than {} bytes",
                self.limits.max_archive
            )));
        }
        let installed = self.installed()?;
        let publishers = self.publishers();
        // 1. The signature, over the raw bytes, before decompressing.
        let verified = match sig {
            None => None,
            Some(sig) => {
                let comment = minisign_verify::Signature::decode(sig)
                    .map_err(|_| InstallError::Signature(VerifyError::Malformed))?
                    .trusted_comment()
                    .to_owned();
                let st = signature::Statement::parse(&comment)
                    .ok_or(InstallError::Signature(VerifyError::NoStatement))?;
                let mut cands: BTreeSet<&str> =
                    self.extra_keys.iter().map(String::as_str).collect();
                cands.extend(installed.plugin.iter().filter_map(|r| r.key.as_deref()));
                let cands: Vec<&str> = cands.into_iter().collect();
                Some(
                    signature::verify_package(
                        archive_bytes,
                        sig,
                        &st.id,
                        &st.version,
                        &publishers,
                        &cands,
                    )
                    .map_err(InstallError::Signature)?,
                )
            }
        };
        // 2. The archive, read and checked without writing.
        let scan = archive::scan(archive_bytes, &self.limits)?;
        let manifest = Manifest::parse(&scan.manifest).map_err(InstallError::Manifest)?;
        if let Some(v) = &verified
            && (v.statement.id != manifest.id || v.statement.version != manifest.version)
        {
            return Err(InstallError::Signature(VerifyError::Mismatch));
        }
        check_entry_files(&manifest, &scan)?;
        let id = &manifest.id;
        if self.layout.bundled_dir(id).is_some() {
            return Err(InstallError::Refused(format!(
                "{id} is bundled with the application and cannot be replaced"
            )));
        }
        if self.dev_entries()?.dev.iter().any(|d| &d.id == id) {
            return Err(InstallError::Refused(format!(
                "{id} is registered as a development directory; remove that first (`dev --remove {id}`)"
            )));
        }
        // 3. Trust.
        let trust = verified.as_ref().map_or(TrustLevel::Unsigned, |v| v.trust);
        if trust.is_untrusted() && !self.allow_untrusted {
            return Err(InstallError::UntrustedBlocked);
        }
        let archive_sha256: [u8; 32] = Sha256::digest(archive_bytes).into();
        // 4. Update rules.
        let (update, new_capabilities) = match installed.get(id) {
            None => (None, manifest.capabilities.clone()),
            Some(rec) => {
                let check = check_update(
                    rec,
                    &Candidate {
                        version: manifest.version.clone(),
                        trust,
                        key: verified.as_ref().map(|v| v.key.clone()),
                    },
                );
                if check == UpdateCheck::Current && rec.archive_sha256 != hex(&archive_sha256) {
                    return Err(InstallError::Refused(format!(
                        "{id} {} is already installed from a different archive; a changed \
                         package needs a new version",
                        manifest.version
                    )));
                }
                let newcaps = match self.manifest_of(rec) {
                    Ok(old) => manifest.new_capabilities(&old),
                    Err(_) => manifest.capabilities.clone(),
                };
                (Some(check), newcaps)
            }
        };
        Ok(Staged {
            manifest,
            verified,
            archive_sha256,
            trust,
            archive: ArchiveBytes(Arc::from(archive_bytes)),
            signature: sig.map(str::to_owned),
            scan,
            update,
            new_capabilities,
            confirmed: Confirmations::default(),
            source,
        })
    }

    // ----- commit -----

    fn do_commit(&mut self, staged: Staged, granted: &[Capability]) -> Result<(), InstallError> {
        if staged.update == Some(UpdateCheck::Current) {
            return Ok(());
        }
        if let Some(c) = staged.missing_confirmation() {
            return Err(InstallError::NeedsConfirmation(c));
        }
        let _l = self.lock()?;
        let m = &staged.manifest;
        let id = m.id.clone();
        let mut installed = self.installed()?;
        let previous = installed.get(&id).cloned();
        // Re-check against the records as they are now (another process
        // may have installed meanwhile).
        let again = previous.as_ref().map(|rec| {
            check_update(
                rec,
                &Candidate {
                    version: m.version.clone(),
                    trust: staged.trust,
                    key: staged.verified.as_ref().map(|v| v.key.clone()),
                },
            )
        });
        if again != staged.update {
            return Err(InstallError::Refused(
                "the installed plugins changed since the package was checked; try again".into(),
            ));
        }
        // Grants: checked against the trust table before anything is
        // written.
        let ctx = GrantContext {
            trust: staged.trust,
            kind: m.kind,
            declared: &m.capabilities,
        };
        let mut grants = self.load_grants()?;
        if previous.is_some() {
            // An update keeps what is still declared and still allowed.
            grants.sanitize_one(&id, ctx);
        } else {
            grants.forget(&id);
        }
        let t = now();
        for cap in granted {
            match ctx.check(cap) {
                Ok(_) => grants
                    .grant(&id, cap.clone(), t, ctx)
                    .map_err(InstallError::Grant)?,
                Err(crate::grants::GrantError::FirstUseOnly(_)) => {}
                Err(e) => return Err(InstallError::Grant(e)),
            }
        }

        let version_dir = self.layout.version_dir(&id, &m.version);
        let previous_version = previous.as_ref().map(|r| r.version.to_string());
        self.write_pending(&Pending::Install {
            id: id.clone(),
            version: m.version.to_string(),
            previous: previous_version.clone(),
            source: staged.source.clone(),
        })?;

        // Extract into a fresh staging directory.
        let staging = self.layout.staging_dir().join(unique_name("x"));
        std::fs::create_dir_all(&staging)?;
        if let Err(e) = archive::extract(&staged.archive.0, &self.limits, &staged.scan, &staging) {
            let _ = remove_tree(&staging);
            let _ = self.clear_pending();
            return Err(e.into());
        }
        self.fail(crate::installer::Failpoint::AfterExtract)?;

        // One rename into place.
        let undo = |me: &Self| {
            let _ = remove_tree(&staging);
            let _ = me.clear_pending();
        };
        if let Err(e) = remove_tree(&version_dir) {
            undo(self);
            return Err(e.into());
        }
        if let Err(e) = std::fs::create_dir_all(self.layout.plugin_dir(&id))
            .and_then(|()| std::fs::rename(&staging, &version_dir))
        {
            undo(self);
            return Err(e.into());
        }
        sync_dir(&self.layout.plugin_dir(&id));
        let _ = std::fs::remove_dir(self.layout.staging_dir());
        self.fail(Failpoint::AfterRename)?;

        let sha_hex = hex(&staged.archive_sha256);
        let cache_result = (|| -> std::io::Result<()> {
            let a = self.layout.cached_archive(&sha_hex);
            write_atomic(&a, &staged.archive.0)?;
            if let Some(s) = &staged.signature {
                write_atomic(&sig_path(&a), s.as_bytes())?;
            }
            Ok(())
        })();
        let rollback_dir = |me: &Self| {
            let _ = remove_tree(&version_dir);
            let _ = me.clear_pending();
        };
        if let Err(e) = cache_result {
            rollback_dir(self);
            return Err(e.into());
        }
        if let Err(e) = self.write_grants(&grants) {
            rollback_dir(self);
            return Err(e);
        }
        self.fail(Failpoint::AfterGrants)?;

        // The commit point.
        let highest = previous.as_ref().map_or(m.version.clone(), |r| {
            r.highest.clone().max(m.version.clone())
        });
        let entry_sha256 = m
            .entry
            .component
            .as_deref()
            .and_then(|c| staged.scan.file(c))
            .map(|f| hex(&f.sha256));
        installed.plugin.retain(|r| r.id != id);
        installed.plugin.push(InstallRecord {
            id: id.clone(),
            version: m.version.clone(),
            highest,
            trust: staged.trust,
            key: staged.verified.as_ref().map(|v| v.key.clone()),
            archive_sha256: sha_hex,
            entry_sha256,
            revoked: false,
            installed_at: t,
        });
        if let Err(e) = self.write_installed(installed) {
            rollback_dir(self);
            return Err(e);
        }
        self.fail(Failpoint::AfterRecord)?;
        self.finish_install(&id, previous_version.as_deref(), &staged.source)?;
        // Old AOT artefacts of a replaced component are left to the
        // tool's `gc` (spec 4.3).
        Ok(())
    }

    /// The steps after the commit point (also run by recovery).
    fn finish_install(
        &self,
        id: &PluginId,
        previous: Option<&str>,
        source: &Source,
    ) -> Result<(), InstallError> {
        let installed = self.installed()?;
        let Some(rec) = installed.get(id) else {
            return Ok(());
        };
        self.update_lock(|l| {
            l.pin(LockEntry {
                id: id.to_string(),
                version: rec.version.to_string(),
                sha256: rec.archive_sha256.clone(),
                source: source.clone(),
            });
        })?;
        // `previous` comes from the journal: only a version number names a
        // directory to delete.
        if let Some(prev) = previous.and_then(|p| semver::Version::parse(p).ok())
            && prev != rec.version
        {
            remove_tree(&self.layout.version_dir(id, &prev))?;
        }
        self.gc_archive_cache(&installed);
        self.clear_pending()?;
        self.bump_generation()?;
        // AOT compile (spec 4.3). Call site for WP-HOST's `compile`: the
        // tool installs a hook that runs it; without one, the host compiles
        // on the first activation's cache miss.
        if let (Some(hook), Some(sha)) = (&self.aot, &rec.entry_sha256)
            && let Ok(m) = self.manifest_of(rec)
            && let Some(c) = &m.entry.component
        {
            let path = self.layout.version_dir(id, &rec.version).join(c);
            let _ = hook.compile(&path, sha);
        }
        Ok(())
    }

    // ----- removal -----

    fn do_remove(&mut self, id: &PluginId, purge: bool) -> Result<(), InstallError> {
        let _l = self.lock()?;
        let mut installed = self.installed()?;
        let Some(rec) = installed.get(id).cloned() else {
            if self.layout.bundled_dir(id).is_some() {
                return Err(InstallError::Refused(format!(
                    "{id} is bundled with the application: it can be disabled, not uninstalled"
                )));
            }
            if self.dev_entries()?.dev.iter().any(|d| &d.id == id) {
                return Err(InstallError::Refused(format!(
                    "{id} is a development directory: use `dev --remove {id}`"
                )));
            }
            return Err(InstallError::NotInstalled(id.to_string()));
        };
        self.write_pending(&Pending::Remove {
            id: id.clone(),
            purge,
            entry_sha256: rec.entry_sha256.clone(),
            archive_sha256: rec.archive_sha256.clone(),
        })?;
        installed.plugin.retain(|r| &r.id != id);
        self.write_installed(installed)?;
        self.fail(Failpoint::RemoveAfterRecord)?;
        self.finish_remove(id, purge, rec.entry_sha256.as_deref(), &rec.archive_sha256)
    }

    fn finish_remove(
        &self,
        id: &PluginId,
        purge: bool,
        entry_sha256: Option<&str>,
        archive_sha256: &str,
    ) -> Result<(), InstallError> {
        let mut g = read_grants(&self.layout.grants_file()).map_err(io_other)?;
        g.forget(id);
        self.write_grants(&g)?;
        self.update_lock(|l| l.plugins.retain(|e| e.id != id.as_str()))?;
        let dir = self.layout.plugin_dir(id);
        if purge {
            // The plugin's storage goes too. Its keychain entries
            // (`secrets`, spec 6.8) belong to the host's secrets backend,
            // which this crate does not link: the GUI's uninstall dialog
            // deletes them (work package WP-HOST).
            remove_tree(&dir)?;
        } else if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.file_name() != "data" {
                    remove_tree(&e.path())?;
                }
            }
            let _ = std::fs::remove_dir(&dir);
        }
        if let Some(sha) = entry_sha256 {
            for p in self.layout.aot_entries(sha) {
                let _ = std::fs::remove_file(p);
            }
        }
        let a = self.layout.cached_archive(archive_sha256);
        let _ = std::fs::remove_file(sig_path(&a));
        let _ = std::fs::remove_file(&a);
        self.clear_pending()?;
        self.bump_generation()?;
        Ok(())
    }

    // ----- recovery -----

    /// Finishes or rolls back an interrupted operation and removes
    /// anything no record names. Runs at [`open`](Self::open).
    pub fn recover(&mut self) -> Result<(), InstallError> {
        let _l = self.lock()?;
        let installed = self.installed()?;
        match self.read_pending()? {
            Some(Pending::Install {
                id,
                version,
                previous,
                source,
            }) => {
                if installed
                    .get(&id)
                    .is_some_and(|r| r.version.to_string() == version)
                {
                    self.finish_install(&id, previous.as_deref(), &source)?;
                }
                // Otherwise the commit point was not reached: the clean-up
                // below removes the new version's directory.
            }
            Some(Pending::Remove {
                id,
                purge,
                entry_sha256,
                archive_sha256,
            }) if installed.get(&id).is_none() => {
                self.finish_remove(&id, purge, entry_sha256.as_deref(), &archive_sha256)?;
            }
            Some(Pending::Remove { .. }) | None => {}
        }
        self.clear_pending()?;
        remove_tree(&self.layout.staging_dir())?;
        // Version directories no record names.
        if let Ok(rd) = std::fs::read_dir(self.layout.plugins_dir()) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Ok(id) = PluginId::parse(&name) else {
                    continue;
                };
                let keep = installed.get(&id).map(|r| r.version.to_string());
                if let Ok(vs) = std::fs::read_dir(e.path()) {
                    for v in vs.flatten() {
                        let vname = v.file_name().to_string_lossy().into_owned();
                        if vname != "data" && Some(&vname) != keep.as_ref() {
                            remove_tree(&v.path())?;
                        }
                    }
                }
                // Fails (and stays) when the plugin's storage is there.
                let _ = std::fs::remove_dir(e.path());
            }
        }
        self.gc_archive_cache(&installed);
        let mut g = read_grants(&self.layout.grants_file()).map_err(io_other)?;
        if self.sanitize(&mut g)? > 0 {
            self.write_grants(&g)?;
        }
        Ok(())
    }

    /// Removes cached archives of versions that are not installed.
    fn gc_archive_cache(&self, installed: &InstalledFile) {
        if let Ok(rd) = std::fs::read_dir(self.layout.archive_cache_dir()) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let sha = name.split('.').next().unwrap_or("");
                if !installed.plugin.iter().any(|r| r.archive_sha256 == sha) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    // ----- development directories -----

    /// Registers an unpacked plugin directory (spec 4.9): its manifest must
    /// be valid; never for a bundled or installed id. The host loads it
    /// (Unsigned, badge "dev") only while `plugins.developer_mode` is on.
    pub fn dev_register(&mut self, dir: &Path) -> Result<DevEntry, InstallError> {
        let dir = std::fs::canonicalize(dir)?;
        let m = read_dev_manifest(&dir)?;
        if self.layout.is_protected(&dir) {
            return Err(InstallError::Refused(
                "a development directory cannot be inside the application's own directories".into(),
            ));
        }
        let _l = self.lock()?;
        if self.layout.bundled_dir(&m.id).is_some() {
            return Err(InstallError::Refused(format!(
                "{} is a bundled plugin; developer mode never replaces bundled plugins",
                m.id
            )));
        }
        if self.installed()?.get(&m.id).is_some() {
            return Err(InstallError::Refused(format!(
                "{} is installed; remove it before loading it from a directory",
                m.id
            )));
        }
        let mut f = self.dev_entries()?;
        f.dev.retain(|d| d.id != m.id);
        let e = DevEntry {
            id: m.id,
            path: dir.to_string_lossy().into_owned(),
            added: now(),
        };
        f.dev.push(e.clone());
        f.dev.sort_by(|a, b| a.id.cmp(&b.id));
        let t = toml::to_string(&f).map_err(|e| io_other(e.to_string()))?;
        write_atomic(&self.layout.dev_file(), t.as_bytes())?;
        self.bump_generation()?;
        Ok(e)
    }

    /// Removes a development registration (and its grants); `true` if it
    /// existed.
    pub fn dev_unregister(&mut self, id: &PluginId) -> Result<bool, InstallError> {
        let _l = self.lock()?;
        let mut f = self.dev_entries()?;
        let before = f.dev.len();
        f.dev.retain(|d| &d.id != id);
        if f.dev.len() == before {
            return Ok(false);
        }
        let t = toml::to_string(&f).map_err(|e| io_other(e.to_string()))?;
        write_atomic(&self.layout.dev_file(), t.as_bytes())?;
        let mut g = read_grants(&self.layout.grants_file()).map_err(io_other)?;
        g.forget(id);
        self.write_grants(&g)?;
        self.bump_generation()?;
        Ok(true)
    }

    // ----- sync -----

    /// Compares the lock file with the installed plugins.
    pub fn sync_plan(&self, lock: &LockFile) -> Result<Vec<SyncAction>, InstallError> {
        let installed = self.installed()?;
        let mut out = Vec::new();
        for e in &lock.plugins {
            if matches!(e.source, Source::Bundled) {
                continue;
            }
            let current = PluginId::parse(&e.id)
                .ok()
                .and_then(|id| installed.get(&id).cloned())
                .is_some_and(|r| {
                    r.version.to_string() == e.version && r.archive_sha256 == e.sha256
                });
            out.push(if current {
                SyncAction::Current(e.clone())
            } else {
                SyncAction::Install(e.clone())
            });
        }
        for r in &installed.plugin {
            if !lock.plugins.iter().any(|e| e.id == r.id.as_str()) {
                out.push(SyncAction::Extra(r.id.clone()));
            }
        }
        Ok(out)
    }

    /// Finds an archive with this SHA-256 (hex) in the archive cache or in
    /// `dirs` (files with the package extension), checking the hash.
    /// Returns the bytes and the signature beside it, if any.
    pub fn find_archive(
        &self,
        sha256_hex: &str,
        dirs: &[PathBuf],
    ) -> Result<Option<FoundArchive>, InstallError> {
        let mut candidates = vec![self.layout.cached_archive(sha256_hex)];
        let ext = crabitty_brand::PLUGIN_PACKAGE_EXTENSION;
        for d in dirs {
            if let Ok(rd) = std::fs::read_dir(d) {
                let mut v: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == ext))
                    .collect();
                v.sort();
                candidates.extend(v);
            }
        }
        for p in candidates {
            let Ok(Some(bytes)) = read_capped(&p, self.limits.max_archive) else {
                continue;
            };
            if hex(&Sha256::digest(&bytes)) == sha256_hex {
                let sig = read_capped(&sig_path(&p), signature::MAX_SIGNATURE_BYTES as u64)
                    .ok()
                    .flatten()
                    .and_then(|b| String::from_utf8(b).ok());
                return Ok(Some((bytes, sig)));
            }
        }
        Ok(None)
    }
}

impl Installer for FsInstaller {
    fn stage(&self, archive: &[u8], signature: Option<&str>) -> Result<Staged, InstallError> {
        self.stage_from(archive, signature, Source::File(String::new()))
    }

    fn commit(&mut self, staged: Staged, granted: &[Capability]) -> Result<(), InstallError> {
        self.do_commit(staged, granted)
    }

    fn remove(&mut self, id: &PluginId, purge: bool) -> Result<(), InstallError> {
        self.do_remove(id, purge)
    }
}

/// `<path>.minisig`.
pub fn sig_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".minisig");
    PathBuf::from(s)
}

/// Reads and parses `DIR/plugin.toml`.
pub fn read_dev_manifest(dir: &Path) -> Result<Manifest, InstallError> {
    let p = dir.join(archive::MANIFEST_NAME);
    let b = read_capped(&p, crabitty_plugin_api::manifest::MAX_MANIFEST_BYTES as u64)?
        .ok_or_else(|| io_other(format!("{} is missing", p.display())))?;
    Manifest::parse(&b).map_err(InstallError::Manifest)
}

/// The files the manifest names must be in the archive (a Linux or macOS
/// service executable must be marked executable).
fn check_entry_files(m: &Manifest, scan: &archive::Scan) -> Result<(), InstallError> {
    let mut need: Vec<&str> = Vec::new();
    need.extend(m.entry.component.as_deref());
    need.extend(m.entry.windows.as_deref());
    need.extend(m.themes.iter().map(|t| t.file.as_str()));
    for p in need {
        if scan.file(p).is_none() {
            return Err(InstallError::Archive(format!(
                "{p} (named in the manifest) is missing"
            )));
        }
    }
    for l in [m.entry.linux.as_deref(), m.entry.macos.as_deref()]
        .into_iter()
        .flatten()
    {
        match scan.file(l) {
            None => {
                return Err(InstallError::Archive(format!(
                    "{l} (named in the manifest) is missing"
                )));
            }
            Some(f) if !f.executable => {
                return Err(InstallError::Archive(format!(
                    "{l} is not marked executable in the archive"
                )));
            }
            Some(_) => {}
        }
    }
    Ok(())
}
