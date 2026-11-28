//! Stable replay of the `manifest` fuzz target's committed seeds and
//! regressions (`fuzz/seeds/manifest`, `fuzz/regressions/manifest`; spec
//! 5.6, 14.2), run in every CI run by `just fuzz-regressions`. Also writes
//! the seeds (`--ignored write_fuzz_seeds`).

mod fuzz_body;

use std::path::{Path, PathBuf};

/// The API 1.1 seed (`seeds/manifest/remote.toml`): every new declaration.
const REMOTE_SEED: &str = "manifest = 1\nid = \"dev.example.agents\"\nname = \"Agents\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"service\"\nhosts = [\"daemon\", \"gui\"]\nactivation = [\"onHook:claude\", \"onChannel:agents\", \"onSession\", \"onEvent:plugin:dev.example.agents/*\", \"onNotifyKind:ntfy\"]\ncapabilities = [\"terminal.processes\", \"events.emit\", \"events.read:plugin:dev.example.agents/*\", \"net.connect:smtp.example.com:587\"]\n[entry]\nlinux = \"bin/agents\"\n[[hook]]\nname = \"claude\"\ntimeout_s = 600\n[[channel]]\nname = \"agents\"\nreadonly = \"observe\"\n[[channel]]\nname = \"agents\"\nplugin = \"dev.example.agents\"\n[[channel_kind]]\nid = \"ntfy\"\ntitle = \"ntfy\"\n[[channel_kind.options]]\nkey = \"topic\"\ntype = \"string\"\ntitle = \"Topic\"\nrequired = true\n";

/// The API 1.3 seed (`seeds/manifest/views.toml`): a view, `part_of` and
/// the two new capabilities.
const VIEWS_SEED: &str = "manifest = 1\nid = \"dev.example.audit\"\nname = \"A\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\npart_of = \"dev.example.audit-daemon\"\nactivation = [\"onView:history\"]\ncapabilities = [\"ui.view\", \"terminal.capture\"]\n[entry]\ncomponent = \"m.wasm\"\n[[views]]\nid = \"history\"\ntitle = \"History\"\n[[panels]]\nid = \"verify\"\ntitle = \"Verify\"\n";

/// The settings sync seed (`seeds/manifest/sync.toml`).
const SYNC_SEED: &str = "manifest = 1\nid = \"dev.example.ssh\"\nname = \"SSH\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\nsync = [\"hosts.toml\", \"inventory/groups.toml\"]\n[entry]\ncomponent = \"m.wasm\"\n";

#[test]
fn the_sync_seed_parses() {
    let m = crabitty_plugin_api::Manifest::parse(SYNC_SEED.as_bytes()).unwrap();
    assert_eq!(m.sync.len(), 2);
    let on_disk = std::fs::read(fuzz_dir().join("seeds/manifest/sync.toml")).unwrap();
    assert_eq!(on_disk, SYNC_SEED.as_bytes(), "run write_fuzz_seeds");
}

#[test]
fn the_api_1_1_seed_parses() {
    let m = crabitty_plugin_api::Manifest::parse(REMOTE_SEED.as_bytes()).unwrap();
    assert_eq!(m.hooks.len(), 1);
    let on_disk = std::fs::read(fuzz_dir().join("seeds/manifest/remote.toml")).unwrap();
    assert_eq!(on_disk, REMOTE_SEED.as_bytes(), "run write_fuzz_seeds");
}

#[test]
fn the_api_1_3_seed_parses() {
    let m = crabitty_plugin_api::Manifest::parse(VIEWS_SEED.as_bytes()).unwrap();
    assert_eq!(m.views.len(), 1);
    assert!(m.part_of.is_some());
    let on_disk = std::fs::read(fuzz_dir().join("seeds/manifest/views.toml")).unwrap();
    assert_eq!(on_disk, VIEWS_SEED.as_bytes(), "run write_fuzz_seeds");
}

fn fuzz_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for sub in ["seeds/manifest", "regressions/manifest"] {
        let Ok(rd) = std::fs::read_dir(fuzz_dir().join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let data = std::fs::read(e.path()).unwrap();
            fuzz_body::check(&data);
            n += 1;
        }
    }
    assert!(n >= 10, "only {n} seeds under {}", fuzz_dir().display());
}

/// Regenerates the hand-written seeds (the shipped manifests are copied
/// separately; see fuzz/README.md).
#[test]
#[ignore = "writes files; run by hand"]
fn write_fuzz_seeds() {
    let dir = fuzz_dir().join("seeds/manifest");
    std::fs::create_dir_all(&dir).unwrap();
    let seeds: &[(&str, &[u8])] = &[
        ("empty.toml", b""),
        ("minimal.toml", b"manifest = 1\nid = \"dev.example.min\"\nname = \"M\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\n[entry]\ncomponent = \"m.wasm\"\n"),
        ("newer.toml", b"manifest = 2\n"),
        ("deep.toml", b"x = [[[[[[[[[[[[[[[[[[[[1]]]]]]]]]]]]]]]]]]]\n"),
        ("bidi.toml", "manifest = 1\nid = \"dev.example.bidi\"\nname = \"a\u{202e}b\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\n[entry]\ncomponent = \"m.wasm\"\n".as_bytes()),
        ("paths.toml", b"manifest = 1\nid = \"dev.example.paths\"\nname = \"P\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"service\"\n[entry]\nlinux = \"../bin/x\"\nwindows = \"C:\\\\x.exe\"\n"),
        ("caps.toml", b"manifest = 1\nid = \"dev.example.caps\"\nname = \"C\"\nversion = \"0.1.0\"\napi = \"1.0.0-draft.1\"\nkind = \"component\"\ncapabilities = [\"net:https://*.example.com/api/*\", \"pane.open:ssh,mosh\", \"pty.write:any\", \"fs.read:~/x\"]\n[entry]\ncomponent = \"m.wasm\"\n[limits]\nmemory_mb = 8\ncall_timeout_ms = 50\n"),
        ("settings.toml", b"manifest = 1\nid = \"dev.example.set\"\nname = \"S\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\n[entry]\ncomponent = \"m.wasm\"\n[[settings]]\nkey = \"c\"\ntype = \"choice\"\ndefault = \"\\\"a\\\"\"\ntitle = \"C\"\nchoices = [\"a\", \"b\"]\n[[settings]]\nkey = \"n\"\ntype = \"integer\"\ndefault = \"5\"\ntitle = \"N\"\nmin = 1\nmax = 9\n"),
        // API 1.1 (remote-sessions spec 16).
        ("remote.toml", REMOTE_SEED.as_bytes()),
        // Settings sync (supporter-services spec 11.5).
        ("sync.toml", SYNC_SEED.as_bytes()),
        ("sync-hostile.toml", b"manifest = 1\nid = \"dev.example.s\"\nname = \"S\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\nsync = [\"../x\", \"/etc/passwd\", \"C:\\\\x\", \"nul.toml\", \".git/config\", \"a//b\", \"a\", \"A\", \"1\", \"2\", \"3\", \"4\", \"5\", \"6\", \"7\"]\n[entry]\ncomponent = \"m.wasm\"\n"),
        // API 1.3: views and part_of.
        ("views.toml", VIEWS_SEED.as_bytes()),
        ("views-hostile.toml", b"manifest = 1\nid = \"dev.example.v\"\nname = \"V\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\npart_of = \"dev.example.v\"\n[entry]\ncomponent = \"m.wasm\"\n[[views]]\nid = \"h\"\ntitle = \"H\"\n[[panels]]\nid = \"h\"\ntitle = \"P\"\n"),
        ("hosts-hostile.toml", b"manifest = 1\nid = \"dev.example.h\"\nname = \"H\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"component\"\nhosts = [\"daemon\", \"daemon\", \"cloud\", \"\"]\n[entry]\ncomponent = \"m.wasm\"\n[[hook]]\nname = \"x\"\ntimeout_s = 601\n"),
    ];
    for (name, bytes) in seeds {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}
