//! `install FILE [--sig SIG] [--key KEY]... [--grant CAP]... [--yes]
//! [--allow-downgrade] [--allow-key-change]` (spec 7.2 to 7.5, 9.6).
//!
//! Reads the package and its signature (`FILE.minisig` unless `--sig`),
//! verifies and checks it without writing anything, shows what it is and
//! what it asks for, and installs only after consent: `--yes` or an
//! answer on the terminal. Capabilities that need their own confirmation
//! ("individual") are granted only by `--grant CAP` or a yes on the
//! terminal; first-use capabilities are asked when used; "never" cells are
//! never granted.
//!
//! `install ID[@VERSION]` takes the package from the configured registry
//! (plugins spec 10.2): the signed index is refreshed, the release
//! resolved (the highest compatible, or exactly `VERSION`), the archive
//! downloaded and checked against the index's size and SHA-256, then
//! staged with the same signature, key-pinning, downgrade and consent rules
//! as a file, and its manifest checked against the index entry.

use std::process::ExitCode;

use hermitty_plugin_api::{Capability, GrantMode};
use hermitty_plugin_package::fsutil::read_capped;
use hermitty_plugin_package::installer::sig_path;
use hermitty_plugin_package::lockfile::Source;
use hermitty_plugin_package::rollback::UpdateCheck;
use hermitty_plugin_package::store::{InstallError, Installer as _, Staged, limits};

use super::{Args, Ctx, Outcome, confirm, plain, public_key};

const USAGE: &str = "install FILE|ID[@VERSION] [--sig SIG] [--key KEY] [--grant CAP] [--yes] \
                     [--allow-downgrade] [--allow-key-change]";

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(
        args,
        &["sig", "key", "grant"],
        &["yes", "allow-downgrade", "allow-key-change"],
    )?;
    let [file] = a.pos.as_slice() else {
        return Err(format!("usage: {USAGE}"));
    };
    let path = std::path::Path::new(file);
    let id_part = file.split_once('@').map_or(file.as_str(), |(i, _)| i);
    if !path.exists() && hermitty_plugin_api::PluginId::parse(id_part).is_ok() {
        return run_by_id(file, &a);
    }
    let bytes = read_capped(path, limits::MAX_ARCHIVE)
        .map_err(|e| format!("{file}: {e}"))?
        .ok_or_else(|| format!("{file}: no such file"))?;
    let sig_file = a
        .value("sig")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| sig_path(path));
    let sig = match read_capped(&sig_file, 4096) {
        Ok(Some(b)) => Some(String::from_utf8(b).map_err(|_| "the signature is not text")?),
        Ok(None) if a.value("sig").is_some() => {
            return Err(format!("{}: no such file", sig_file.display()));
        }
        Ok(None) => None,
        Err(e) => return Err(format!("{}: {e}", sig_file.display())),
    };
    let ctx = Ctx::new()?;
    let mut inst = ctx.installer()?;
    let keys = a
        .values("key")
        .into_iter()
        .map(public_key)
        .collect::<Result<Vec<_>, _>>()?;
    inst.set_extra_keys(keys);
    // AOT compile at install (spec 4.3): `Ctx::installer` set the hook.
    let source = Source::File(
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned(),
    );
    let staged = inst
        .stage_from(&bytes, sig.as_deref(), source)
        .map_err(explain)?;
    finish(&mut inst, staged, &a)
}

/// Shows, confirms and commits a staged package (both sources).
fn finish(
    inst: &mut hermitty_plugin_package::installer::FsInstaller,
    mut staged: Staged,
    a: &Args,
) -> Outcome {
    describe(&staged);
    if staged.update == Some(UpdateCheck::Current) {
        println!("already installed; nothing to do");
        return Ok(ExitCode::SUCCESS);
    }
    if !confirm_update(&mut staged, a) {
        return Ok(ExitCode::from(1));
    }
    let Some(granted) = consent(&staged, a)? else {
        println!("not installed");
        return Ok(ExitCode::from(1));
    };
    let m = staged.manifest.clone();
    inst.commit(staged, &granted).map_err(explain)?;
    println!("installed {} {}", m.id, m.version);
    Ok(ExitCode::SUCCESS)
}

/// `install ID[@VERSION]`.
fn run_by_id(spec: &str, a: &Args) -> Outcome {
    let (id, version) = match spec.split_once('@') {
        Some((i, v)) => (i, Some(v)),
        None => (spec, None),
    };
    let req = version
        .map(|v| semver::VersionReq::parse(&format!("={v}")))
        .transpose()
        .map_err(|e| format!("{spec}: {e}"))?;
    let mut client = crate::registry_env::open(false)?;
    let refreshed = client
        .refresh(crate::registry_env::now())
        .map_err(|e| crate::registry_env::plain(&e))?;
    if refreshed.stale {
        eprintln!("warning: the registry index is older than 30 days; the registry may be frozen");
    }
    let index = refreshed.index;
    let plugin = index
        .plugin(id)
        .ok_or_else(|| format!("{id}: not in the registry"))?;
    let release = plugin
        .resolve(req.as_ref(), &hermitty_plugin_api::version::host_api())
        .ok_or_else(|| match version {
            Some(v) => format!("{id} {v}: no such release for this version of the application"),
            None => format!("{id}: no release for this version of the application"),
        })?;
    install_release(&client, &index, plugin, release, a)
}

/// Downloads, checks, stages and (with consent) installs one release from
/// the registry (`install ID`, `update`).
pub(super) fn install_release<T: hermitty_plugin_registry::Transport>(
    client: &hermitty_plugin_registry::Client<T>,
    index: &hermitty_plugin_registry::RegistryIndex,
    plugin: &hermitty_plugin_registry::index::IndexedPlugin,
    release: &hermitty_plugin_registry::index::Release,
    a: &Args,
) -> Outcome {
    let ctx = Ctx::new()?;
    let mut inst = ctx.installer()?;
    let mut keys = a
        .values("key")
        .into_iter()
        .map(public_key)
        .collect::<Result<Vec<_>, _>>()?;
    // The key the signed index names for this release is a candidate, like
    // `--key`; pinning and key changes are the installer's rules.
    keys.extend(release.key.clone());
    inst.set_extra_keys(keys);
    let d = client
        .download(index, release)
        .map_err(|e| crate::registry_env::plain(&e))?;
    let source = Source::Registry(client.base().map(ToString::to_string).unwrap_or_default());
    let staged = inst
        .stage_from(&d.archive, d.signature.as_deref(), source)
        .map_err(explain)?;
    // The consent shows what the package declares; it must be what the
    // signed index said.
    hermitty_plugin_registry::client::check_manifest(&staged, plugin, release)
        .map_err(|e| crate::registry_env::plain(&e))?;
    finish(&mut inst, staged, a)
}

/// A message with the next step for the common failures.
pub(super) fn explain(e: InstallError) -> String {
    match e {
        InstallError::Signature(hermitty_plugin_package::signature::VerifyError::BadSignature) => {
            "the signature does not verify with any known key; if you trust the publisher, \
             pass their public key with --key"
                .into()
        }
        e => e.to_string(),
    }
}

/// Prints what the package is.
pub(super) fn describe(s: &Staged) {
    let m = &s.manifest;
    println!("{} {} ({})", m.id, m.version, plain(&m.name));
    if !m.publisher.is_empty() {
        println!("  publisher (as the package says): {}", plain(&m.publisher));
    }
    println!("  trust: {}", s.trust.label());
    if let Some(v) = &s.verified {
        println!("  signed by key {}", v.key);
    }
    if s.trust.is_untrusted() {
        println!(
            "  warning: this plugin is not endorsed by the project; install it only if you \
             trust where it came from"
        );
    }
    if let Some(u) = &s.update {
        println!("  update: {}", u.describe());
    }
}

/// Asks for (or takes from flags) the confirmations a downgrade or key
/// change needs.
pub(super) fn confirm_update(s: &mut Staged, a: &Args) -> bool {
    match s.missing_confirmation() {
        None => true,
        Some(UpdateCheck::Downgrade) => {
            s.confirmed.downgrade =
                a.flag("allow-downgrade") || confirm("warning: install the older version anyway?");
            if !s.confirmed.downgrade {
                eprintln!("refused: pass --allow-downgrade to install an older version");
            }
            s.confirmed.downgrade
        }
        Some(_) => {
            s.confirmed.key_change = a.flag("allow-key-change")
                || confirm(
                    "WARNING: the signer changed; this can mean the package was replaced by someone else. Continue?",
                );
            if !s.confirmed.key_change {
                eprintln!("refused: pass --allow-key-change if you know why the signer changed");
            }
            s.confirmed.key_change
        }
    }
}

/// Shows the capabilities the package asks for (new ones only, for an
/// update) and returns the ones to grant, or `None` without consent.
pub(super) fn consent(s: &Staged, a: &Args) -> Result<Option<Vec<Capability>>, String> {
    let wanted: Vec<Capability> = a
        .values("grant")
        .into_iter()
        .map(|c| Capability::parse(c).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let m = &s.manifest;
    let mut granted = Vec::new();
    let mut individual = Vec::new();
    if !s.new_capabilities.is_empty() {
        println!(
            "  {}capabilities:",
            if s.update.is_some() { "new " } else { "" }
        );
    }
    for c in &s.new_capabilities {
        let mode = c.grant(s.trust, m.kind);
        let note = match mode {
            GrantMode::Declared | GrantMode::Install => "granted with this install",
            GrantMode::Individual => "needs its own yes",
            GrantMode::FirstUse => "asked when first used",
            GrantMode::Never => "never granted at this trust level",
        };
        println!(
            "    {:<40} {:<7} {note}",
            c.to_string(),
            format!("{:?}", c.risk())
        );
        match mode {
            GrantMode::Declared | GrantMode::Install => granted.push(c.clone()),
            GrantMode::Individual => individual.push(c.clone()),
            GrantMode::FirstUse | GrantMode::Never => {}
        }
    }
    for w in &wanted {
        if !s.manifest.capabilities.contains(w) {
            return Err(format!("--grant {w}: the plugin does not declare it"));
        }
    }
    if !(a.flag("yes") || confirm("Install?")) {
        return Ok(None);
    }
    for c in individual {
        if wanted.contains(&c) || confirm(&format!("Allow {c}?")) {
            granted.push(c);
        } else {
            println!("    {c}: not granted (grant it later with `grants ID --grant {c}`)");
        }
    }
    Ok(Some(granted))
}
