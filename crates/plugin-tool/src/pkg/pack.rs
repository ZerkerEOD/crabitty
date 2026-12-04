//! `pack DIR OUT` (spec 11.4 "package it"): writes the files of an
//! unpacked plugin directory as a package (`archive::pack`: gzip-compressed
//! ustar, `plugin.toml` first, reproducible bytes). Refuses symbolic links,
//! hidden files and names the installer would refuse, and checks the
//! manifest and the files it names, so a package that packs also installs.

use std::path::Path;
use std::process::ExitCode;

use crabitty_plugin_package::archive::{Limits, PackEntry, pack, scan};

use super::{Args, Outcome};

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(args, &[], &[])?;
    let [dir, out] = a.pos.as_slice() else {
        return Err(format!(
            "usage: pack DIR OUT.{}",
            crabitty_brand::PLUGIN_PACKAGE_EXTENSION
        ));
    };
    let mut entries = Vec::new();
    collect(Path::new(dir), Path::new(dir), &mut entries)?;
    // The Linux and macOS service executables are marked executable
    // whatever the file system says (Windows has no execute bit).
    let unix: Vec<String> = entries
        .iter()
        .find(|e| e.path == crabitty_plugin_package::archive::MANIFEST_NAME)
        .and_then(|e| crabitty_plugin_api::Manifest::parse(&e.data).ok())
        .map(|m| m.entry.linux.into_iter().chain(m.entry.macos).collect())
        .unwrap_or_default();
    for l in &unix {
        for e in entries.iter_mut().filter(|e| &e.path == l) {
            e.executable = true;
        }
    }
    let bytes = pack(&entries).map_err(|e| e.to_string())?;
    let s = scan(&bytes, &Limits::default()).map_err(|e| e.to_string())?;
    let m = crabitty_plugin_api::Manifest::parse(&s.manifest).map_err(|e| e.to_string())?;
    for p in [
        &m.entry.component,
        &m.entry.linux,
        &m.entry.windows,
        &m.entry.macos,
    ]
    .into_iter()
    .flatten()
    {
        if s.file(p).is_none() {
            return Err(format!("{p} (named in plugin.toml) is not in {dir}"));
        }
    }
    crabitty_plugin_package::fsutil::write_atomic(Path::new(out), &bytes)
        .map_err(|e| format!("{out}: {e}"))?;
    println!(
        "wrote {out}: {} {}, {} files, {} bytes",
        m.id,
        m.version,
        s.files.len(),
        bytes.len()
    );
    Ok(ExitCode::SUCCESS)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<PackEntry>) -> Result<(), String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .collect();
    names.sort_by_key(|e| e.file_name());
    for e in names {
        let p = e.path();
        let meta = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let rel = p
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if meta.file_type().is_symlink() {
            return Err(format!("{rel}: symbolic links cannot go into a package"));
        }
        if meta.is_dir() {
            collect(root, &p, out)?;
        } else if meta.is_file() {
            let data = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            out.push(PackEntry {
                path: rel,
                data,
                executable: is_executable(&meta),
            });
        } else {
            return Err(format!("{rel}: only regular files can go into a package"));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

/// Windows has no execute bit (the manifest's Linux entry is marked by
/// the caller).
#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}
