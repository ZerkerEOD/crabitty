//! Stable replay of the `config_file` fuzz target's committed seeds and
//! regressions (`fuzz/seeds/config_file`, `fuzz/regressions/config_file`),
//! run in every CI run with the crate's tests. Also writes the seeds
//! (`--ignored write_fuzz_seeds`). The `fill_in` target's seeds (written by
//! hand) and regressions are replayed here too.

mod fill_in_fuzz_body;
mod fuzz_body;

use std::path::{Path, PathBuf};

fn fuzz_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

/// The hand-written seeds: the example configuration, the Phase 5 and 6
/// tables, the sharing list, the status bar with its commands, the
/// overview and the right-click rule, hostile shapes and managed
/// documents.
fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("empty.toml", Vec::new()),
        (
            "example.toml",
            include_bytes!("../example-config.toml").to_vec(),
        ),
        (
            "phase5.toml",
            include_bytes!("fixtures/snapshot-v6.toml").to_vec(),
        ),
        (
            "phase6.toml",
            b"[sessiond.listen]\nenabled = true\naddress = \"[fd00::5]:7443\"\nallow_public_bind = \"i-understand\"\n[notify]\naccept_managed = false\n[broker]\nenabled = true\nallow_plain_private = true\n[services]\nsync = \"https://sync.example/base\"\ntunnel = \"http://127.0.0.1:9000\"\n[sync]\nenabled = true\ninterval = \"2h\"\n".to_vec(),
        ),
        (
            "credential.toml",
            b"[services]\nsync = \"https://TESTKEY-fuzz@sync.example\"\ntunnel = \"TESTKEY-fuzz@t\"\n[relay]\nurl = \"https://u:TESTKEY-fuzz@r\"\n".to_vec(),
        ),
        (
            "bounds.toml",
            b"sync.interval = \"59s\"\nsessiond.listen.address = \"localhost:0\"\nsessiond.listen.allow_public_bind = \"yes\"\n".to_vec(),
        ),
        (
            "managed.toml",
            b"[notify]\nlong_command = \"30s\"\ndefault_rules = false\n[[notify.rule]]\nname = \"a\"\nevents = [\"command.*\"]\n[[notify.channel]]\nname = \"c\"\nkind = \"log\"\n".to_vec(),
        ),
        (
            "managed-hostile.toml",
            b"[notify]\naccept_managed = true\n[sessiond.listen]\nenabled = true\n[a.b.c.d.e.f.g.h.i.j.k]\nx = 1\n".to_vec(),
        ),
        (
            "sharing.toml",
            b"[[sharing.accounts]]\nuser = \"dana\"\n[[sharing.accounts]]\nuser = \"#1001\"\nrole = \"read-write\"\nsessions = [\"build\", \"a.b_c-1\"]\n[[sharing.accounts]]\nuser = \"root\"\nrole = \"read_write\"\nsessions = []\nextra = 1\n".to_vec(),
        ),
        (
            "status-bar.toml",
            b"[status_bar]\nshow = \"bottom\"\nleft = [\"session\", \"host\", \"disk:/\", \"text:on call\"]\ncenter = [\"tabs\"]\nright = [\"cmd:w\", \"cmd:b\", \"plugin:com.example.tool\", \"time\", \"marks\", \"prefix\"]\ninterval = \"5s\"\nseparator = \" | \"\n[status_bar.format]\ntime = \"%H:%M:%S\"\ncpu = \"{percent}%\"\n[[status_bar.command]]\nname = \"w\"\nargv = [\"date\", \"+%H\"]\ntimeout = \"3s\"\n[[status_bar.command]]\nname = \"b\"\non = \"session\"\n[sessiond.status_command.b]\nargv = [\"/bin/true\"]\n[overview]\nexpand = \"sessions\"\nenter = \"here\"\n[mouse]\nright_click = \"menu\"\n".to_vec(),
        ),
        (
            "status-bar-hostile.toml",
            b"[status_bar]\nleft = [\"clock\", \"disk:\", \"disk:/a\", \"disk:/b\", \"disk:/c\", \"disk:/d\", \"disk:/e\", \"text:\\u001b[31m\"]\nseparator = \"\\t\"\n[status_bar.format]\ntime = \"%Q\"\nmemory = \"{used\"\n[[status_bar.command]]\nname = \"A b\"\ncommand = \"rm -rf /\"\n[[status_bar.command]]\nname = \"s\"\non = \"session\"\nargv = [\"x\"]\ntimeout = \"99s\"\n[sessiond.status_command.\"../x\"]\nargv = []\nshell = true\n[overview]\nexpand = 1\n".to_vec(),
        ),
        ("deep.toml", format!("x = {}{}", "[".repeat(64), "]".repeat(64)).into_bytes()),
        ("bom.toml", b"\xef\xbb\xbfsync.enabled = true\n".to_vec()),
    ]
}

#[test]
fn fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for sub in ["seeds/config_file", "regressions/config_file"] {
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

#[test]
fn the_committed_seeds_are_current() {
    for (name, bytes) in seeds() {
        let on_disk = std::fs::read(fuzz_dir().join("seeds/config_file").join(name))
            .unwrap_or_else(|e| panic!("{name}: {e}; run write_fuzz_seeds"));
        assert_eq!(on_disk, bytes, "{name}: run write_fuzz_seeds");
    }
}

/// Regenerates the hand-written seeds.
#[test]
#[ignore = "writes files; run by hand"]
fn write_fuzz_seeds() {
    let dir = fuzz_dir().join("seeds/config_file");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in seeds() {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}

/// Broken, this shows a committed file on which fill-in panics, loses a
/// byte, changes what the file loads to, or adds lines a second time (see
/// `fill_in_fuzz_body`), or a seed folder that lost its seeds.
#[test]
fn fill_in_fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for sub in ["seeds/fill_in", "regressions/fill_in"] {
        let Ok(rd) = std::fs::read_dir(fuzz_dir().join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let data = std::fs::read(e.path()).unwrap();
            fill_in_fuzz_body::check(&data);
            n += 1;
        }
    }
    assert!(n >= 12, "only {n} seeds under {}", fuzz_dir().display());
}
