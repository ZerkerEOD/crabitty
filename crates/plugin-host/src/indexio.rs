//! Reading, rebuilding and refreshing the manifest index (spec 4.1).
//!
//! The index is a cache. A missing, stale or undecodable index is rebuilt
//! by scanning the plugin directories (never an error the user sees):
//! installed plugins under `<data>/plugins/<id>/<version>/` (the highest
//! version present), bundled plugins under the install prefix. Trust of a
//! scanned plugin: `bundled` for the install prefix; otherwise `unsigned`
//! (the safe default) unless the existing index recorded more, which only
//! the installer writes.

use std::path::{Path, PathBuf};

use crabitty_plugin_api::index::{FileStamp, IndexEntry, ManifestIndex};
use crabitty_plugin_api::{Manifest, PluginKind, TrustLevel};
use crabitty_plugin_package::store::Layout;

/// Writes the index atomically (temporary file, rename).
pub fn write(layout: &Layout, index: &ManifestIndex) -> std::io::Result<()> {
    let path = layout.index_file();
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let bytes = index
        .encode()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let tmp = dir.join(format!(".index-{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The entry file of a plugin directory (component or this platform's
/// executable).
pub fn entry_file(dir: &Path, m: &Manifest) -> Option<PathBuf> {
    let rel = match m.kind {
        PluginKind::Component => m.entry.component.as_ref()?,
        PluginKind::Service => {
            if cfg!(windows) {
                m.entry.windows.as_ref()?
            } else if cfg!(target_os = "macos") {
                m.entry.macos.as_ref()?
            } else {
                m.entry.linux.as_ref()?
            }
        }
    };
    Some(dir.join(rel))
}

/// Builds an index entry for the plugin in `dir`.
pub fn scan_dir(dir: &Path, trust: TrustLevel) -> Result<IndexEntry, String> {
    let toml = dir.join("plugin.toml");
    let bytes = std::fs::read(&toml).map_err(|e| format!("{}: {e}", toml.display()))?;
    let manifest = Manifest::parse(&bytes).map_err(|e| format!("{}: {e}", toml.display()))?;
    let stamp = FileStamp::of(&toml).unwrap_or_default();
    let sha = entry_file(dir, &manifest)
        .and_then(|p| std::fs::read(p).ok())
        .map_or([0; 32], |b| crate::aot::sha256(&b));
    Ok(IndexEntry {
        manifest,
        trust,
        enabled: true,
        dir: dir.to_path_buf(),
        manifest_stamp: stamp,
        entry_sha256: sha,
        palette: Vec::new(),
        profiles: Vec::new(),
    })
}

fn highest_version_dir(plugin_dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(semver::Version, PathBuf)> = None;
    for e in std::fs::read_dir(plugin_dir).ok()?.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(v) = semver::Version::parse(&name) else {
            continue;
        };
        if e.path().join("plugin.toml").is_file() && best.as_ref().is_none_or(|(b, _)| v > *b) {
            best = Some((v, e.path()));
        }
    }
    best.map(|(_, p)| p)
}

/// Scans the plugin directories. `previous` supplies trust levels and
/// cached contributions the installer or an earlier session recorded.
pub fn rebuild(layout: &Layout, previous: Option<&ManifestIndex>) -> ManifestIndex {
    let mut entries: Vec<IndexEntry> = Vec::new();
    if let Some(b) = &layout.bundled
        && let Ok(rd) = std::fs::read_dir(b)
    {
        for e in rd.flatten() {
            if let Ok(entry) = scan_dir(&e.path(), TrustLevel::Bundled) {
                entries.push(entry);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(layout.data.join("plugins")) {
        for e in rd.flatten() {
            let Some(dir) = highest_version_dir(&e.path()) else {
                continue;
            };
            let trust = previous
                .and_then(|p| {
                    p.entries
                        .iter()
                        .find(|x| x.dir == dir && x.trust != TrustLevel::Bundled)
                })
                .map_or(TrustLevel::Unsigned, |x| x.trust);
            if let Ok(entry) = scan_dir(&dir, trust)
                && !entries.iter().any(|x| x.manifest.id == entry.manifest.id)
            {
                entries.push(entry);
            }
        }
    }
    if let Some(p) = previous {
        for e in &mut entries {
            if let Some(old) = p.entries.iter().find(|x| x.manifest.id == e.manifest.id) {
                e.palette = old.palette.clone();
                e.profiles = old.profiles.clone();
            }
        }
    }
    entries.sort_by(|a, b| a.manifest.id.as_str().cmp(b.manifest.id.as_str()));
    ManifestIndex {
        api_version: crabitty_plugin_api::API_VERSION.into(),
        entries,
    }
}

/// Reads the index, rebuilding it when missing or stale. Returns the
/// index and whether it was rebuilt (and should be written).
pub fn load_or_rebuild(layout: &Layout) -> (ManifestIndex, bool) {
    match ManifestIndex::read(&layout.index_file()) {
        Ok(i) => (i, false),
        Err(_) => (rebuild(layout, None), true),
    }
}

/// Freshness check (spec 4.1 item 3): re-parses entries whose
/// `plugin.toml` changed on disk; drops entries whose directory is gone.
/// Returns whether anything changed.
///
/// A bundled entry is one of this build: its directory is
/// `<layout.bundled>/<id>` and nothing else. The index is a cache that
/// several builds may share (an update into another folder, a second
/// copy of the application), so an entry that names another folder is
/// read again from this build's own (keeping whether it is enabled and
/// what it contributed), or dropped when this build has no such plugin.
/// Without this an updated application would go on running the plugins
/// of the folder it was updated from for as long as that folder exists,
/// and a cache file could give a folder outside the application the
/// trust of a bundled plugin. A layout that does not know its bundled
/// folder leaves such entries as they are.
pub fn refresh(layout: &Layout, index: &mut ManifestIndex) -> bool {
    let mut changed = false;
    let mut keep = Vec::with_capacity(index.entries.len());
    for e in index.entries.drain(..) {
        let own = match (&layout.bundled, e.trust) {
            (Some(b), TrustLevel::Bundled) => Some(b.join(e.manifest.id.as_str())),
            _ => None,
        };
        let moved = own.as_ref().is_some_and(|d| *d != e.dir);
        let dir = own.unwrap_or_else(|| e.dir.clone());
        let toml = dir.join("plugin.toml");
        match FileStamp::of(&toml) {
            Err(_) => changed = true,
            Ok(s) if !moved && s == e.manifest_stamp => keep.push(e),
            Ok(_) => {
                changed = true;
                if let Ok(mut fresh) = scan_dir(&dir, e.trust) {
                    fresh.enabled = e.enabled;
                    fresh.palette = e.palette;
                    fresh.profiles = e.profiles;
                    keep.push(fresh);
                }
            }
        }
    }
    index.entries = keep;
    changed
}

/// The second half of the freshness check (spec 4.1 item 3): plugin
/// directories the index does not list yet (a bundled plugin shipped with
/// an update of the application, or an index written by a process that did
/// not know the bundled directory) are scanned and added with the rules of
/// [`rebuild`]. Returns whether anything was added.
pub fn add_new(layout: &Layout, index: &mut ManifestIndex) -> bool {
    // Only directories whose name is not a listed id are parsed (a plugin's
    // directory is named by its id), so the usual check reads two
    // directory listings and no manifest.
    let known = |name: &str| index.entries.iter().any(|x| x.manifest.id.as_str() == name);
    let mut new = Vec::new();
    if let Some(b) = &layout.bundled
        && let Ok(rd) = std::fs::read_dir(b)
    {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !known(&name)
                && let Ok(entry) = scan_dir(&e.path(), TrustLevel::Bundled)
            {
                new.push(entry);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(layout.data.join("plugins")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if known(&name)
                || new
                    .iter()
                    .any(|x: &IndexEntry| x.manifest.id.as_str() == name)
            {
                continue;
            }
            if let Some(dir) = highest_version_dir(&e.path())
                && let Ok(entry) = scan_dir(&dir, TrustLevel::Unsigned)
            {
                new.push(entry);
            }
        }
    }
    let mut added = false;
    for e in new {
        if !index.entries.iter().any(|x| x.manifest.id == e.manifest.id) {
            index.entries.push(e);
            added = true;
        }
    }
    if added {
        index
            .entries
            .sort_by(|a, b| a.manifest.id.as_str().cmp(b.manifest.id.as_str()));
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_scans_and_refresh_notices_changes() {
        let root = std::env::temp_dir().join(format!("plugin-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let layout = Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: Some(root.join("bundled")),
        };
        let manifest = |id: &str, v: &str| {
            format!(
                "manifest = 1\nid = \"{id}\"\nname = \"X\"\nversion = \"{v}\"\napi = \"1.0\"\n\
                 kind = \"component\"\n[entry]\ncomponent = \"x.wasm\"\n"
            )
        };
        for v in ["1.0.0", "1.2.0"] {
            let d = layout.data.join("plugins/dev.example.a").join(v);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("plugin.toml"), manifest("dev.example.a", v)).unwrap();
            std::fs::write(d.join("x.wasm"), v).unwrap();
        }
        let b = layout.bundled.as_ref().unwrap().join("dev.example.b");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("plugin.toml"), manifest("dev.example.b", "0.1.0")).unwrap();
        let (mut idx, rebuilt) = load_or_rebuild(&layout);
        assert!(rebuilt);
        assert_eq!(idx.entries.len(), 2);
        let a = idx.get("dev.example.a").unwrap();
        assert_eq!(a.manifest.version.to_string(), "1.2.0");
        assert_eq!(a.trust, TrustLevel::Unsigned);
        assert_eq!(a.entry_sha256, crate::aot::sha256(b"1.2.0"));
        assert_eq!(idx.get("dev.example.b").unwrap().trust, TrustLevel::Bundled);
        write(&layout, &idx).unwrap();
        assert!(!load_or_rebuild(&layout).1);
        assert!(!refresh(&layout, &mut idx));
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            b.join("plugin.toml"),
            manifest("dev.example.b", "0.2.0") + "\n",
        )
        .unwrap();
        assert!(refresh(&layout, &mut idx));
        assert_eq!(
            idx.get("dev.example.b")
                .unwrap()
                .manifest
                .version
                .to_string(),
            "0.2.0"
        );
        // A bundled plugin the index does not list yet is added.
        assert!(!add_new(&layout, &mut idx));
        let c = layout.bundled.as_ref().unwrap().join("dev.example.c");
        std::fs::create_dir_all(&c).unwrap();
        std::fs::write(c.join("plugin.toml"), manifest("dev.example.c", "1.0.0")).unwrap();
        assert!(add_new(&layout, &mut idx));
        assert_eq!(idx.get("dev.example.c").unwrap().trust, TrustLevel::Bundled);
        assert!(!add_new(&layout, &mut idx));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Broken, this shows an application updated into another folder (or
    /// a second copy of it) going on with the plugins of the folder its
    /// index was written for, as long as that folder exists; or an index
    /// file giving a folder outside the application the trust of a
    /// bundled plugin.
    #[test]
    fn a_bundled_entry_belongs_to_this_builds_own_folder() {
        let root = std::env::temp_dir().join(format!("plugin-index-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let layout_of = |bundled: &str| Layout {
            data: root.join("data"),
            state: root.join("state"),
            cache: root.join("cache"),
            config: root.join("config"),
            bundled: Some(root.join(bundled)),
        };
        let manifest = |id: &str, v: &str| {
            format!(
                "manifest = 1\nid = \"{id}\"\nname = \"X\"\nversion = \"{v}\"\napi = \"1.0\"\n\
                 kind = \"component\"\n[entry]\ncomponent = \"x.wasm\"\n"
            )
        };
        let put = |bundled: &str, id: &str, v: &str| {
            let d = root.join(bundled).join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("plugin.toml"), manifest(id, v)).unwrap();
            std::fs::write(d.join("x.wasm"), v).unwrap();
            d
        };
        // The older build: two plugins, one switched off by the person.
        let old = layout_of("old");
        put("old", "dev.example.kept", "1.0.0");
        put("old", "dev.example.gone", "1.0.0");
        let mut idx = rebuild(&old, None);
        for e in &mut idx.entries {
            if e.manifest.id.as_str() == "dev.example.kept" {
                e.enabled = false;
            }
        }
        assert!(!refresh(&old, &mut idx), "its own index is current");

        // The newer build in another folder, the older one still there;
        // even the manifest's bytes are the same as before.
        let new = layout_of("new");
        let kept = put("new", "dev.example.kept", "1.0.0");
        put("new", "dev.example.added", "2.0.0");
        assert!(refresh(&new, &mut idx), "the entries named another folder");
        assert!(idx.get("dev.example.gone").is_none(), "not in this build");
        let e = idx.get("dev.example.kept").unwrap();
        assert_eq!(e.dir, kept, "read from this build's own folder");
        assert_eq!(e.trust, TrustLevel::Bundled);
        assert!(!e.enabled, "the person's choice is kept");
        assert!(add_new(&new, &mut idx));
        assert_eq!(
            idx.get("dev.example.added").unwrap().dir,
            root.join("new").join("dev.example.added")
        );
        assert!(!refresh(&new, &mut idx), "current now");

        // An index that claims the trust of a bundled plugin for a folder
        // that is not this build's: the entry does not survive.
        let outside = put("elsewhere", "dev.example.forged", "9.9.9");
        let mut forged = scan_dir(&outside, TrustLevel::Bundled).unwrap();
        forged.enabled = true;
        idx.entries.push(forged);
        assert!(refresh(&new, &mut idx));
        assert!(idx.get("dev.example.forged").is_none());

        // A plugin the person installed is not touched by any of this.
        let mine = root.join("data/plugins/dev.example.mine/1.0.0");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(
            mine.join("plugin.toml"),
            manifest("dev.example.mine", "1.0.0"),
        )
        .unwrap();
        std::fs::write(mine.join("x.wasm"), "1.0.0").unwrap();
        idx.entries
            .push(scan_dir(&mine, TrustLevel::Unsigned).unwrap());
        assert!(!refresh(&new, &mut idx));
        assert_eq!(idx.get("dev.example.mine").unwrap().dir, mine);

        // A layout that does not know its bundled folder judges nothing.
        let unknown = Layout {
            bundled: None,
            ..layout_of("new")
        };
        let before = idx.entries.len();
        assert!(!refresh(&unknown, &mut idx));
        assert_eq!(idx.entries.len(), before);
        let _ = std::fs::remove_dir_all(&root);
    }
}
