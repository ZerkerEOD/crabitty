//! Stable replay of the `layout_file` fuzz target's committed seeds and
//! regressions (`fuzz/seeds/layout_file`, `fuzz/regressions/layout_file`),
//! run in every CI run with the crate's tests. Also writes the seeds
//! (`--ignored write_layout_fuzz_seeds`).

mod layout_fuzz_body;

use std::path::{Path, PathBuf};

fn fuzz_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz")
}

/// A window with one tab of `panes` panes, each running a program.
fn many_programs(windows: usize, panes: usize) -> Vec<u8> {
    let mut text = String::from("version = 1\n");
    for _ in 0..windows {
        text.push_str("[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = [\"a\"]\n");
        for _ in 1..panes {
            text.push_str("[[window.tab.pane]]\nsplit = \"down\"\nrun = [\"a\", \"b\"]\n");
        }
    }
    text.into_bytes()
}

/// The hand-written seeds: the example, the smallest file, every key,
/// text that must be escaped, files at and past the limits, and text
/// that is not a layout.
fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("empty.toml", Vec::new()),
        (
            "example.toml",
            include_bytes!("fixtures/layout-example.toml").to_vec(),
        ),
        ("smallest.toml", b"version = 1\n[[window]]\n".to_vec()),
        (
            "project.toml",
            b"version = 1\n[[window]]\nsession = \"api\"\nif_exists = \"new\"\ncwd = \".\"\nworkspace = \"web\"\nmonitor = \"DP-1\"\nsize = [80, 24]\nstate = \"fullscreen\"\n[[window.tab]]\nname = \"run\"\n[[window.tab.pane]]\nname = \"a\"\nrun = [\"./scripts/serve\", \"--port\", \"8080\"]\n[[window.tab.pane]]\nname = \"b\"\nsplit = \"right\"\nof = \"a\"\nratio = 0.25\ncwd = \"../other\"\nprofile = \"logs\"\nfocus = true\n[[window.tab.pane]]\nsplit = \"up\"\nof = \"a\"\ncwd = \"~/notes\"\n".to_vec(),
        ),
        (
            "hostile-text.toml",
            "version = 1\n[[window]]\ncwd = \"/srv/a\\u202eb\\nc\"\nprofile = \"p\\u200bq\"\n[[window.tab]]\nname = \"t\\u00adx\"\n[[window.tab.pane]]\nrun = [\"sh\", \"-c\", \"echo \\u001b[2J\\\"\\\\\", \"a\\u2028b\", \"\\ufeff\", \"\\U000e0001\", \"caf\u{e9} \u{202e}x\"]\n".as_bytes().to_vec(),
        ),
        (
            "run-string.toml",
            b"version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = \"make watch\"\n".to_vec(),
        ),
        (
            "wrong-everything.toml",
            b"version = 2\nenv = { A = \"b\" }\ninclude = \"x\"\n[[window]]\nsession = \"a b\"\nif_exists = 1\nworkspace = 0\nmonitor = \"\"\nsize = [1, 0]\nstate = \"tiny\"\nfocus = \"yes\"\nfocus2 = true\n[[window.tab]]\nname = \"\"\n[[window.tab.pane]]\nsplit = \"down\"\nof = \"nobody\"\nratio = 1.0\nrun = []\ncwd = 3\n[[window.tab.pane]]\nratio = nan\nrun = [\"\", 1, [\"x\"]]\n".to_vec(),
        ),
        (
            "duplicate.toml",
            b"version = 1\nversion = 1\n[[window]]\nfocus = true\nfocus = true\n[[window]\n".to_vec(),
        ),
        (
            "shapes.toml",
            b"version = 1\n[window]\ntab = 1\n[window.tab.pane]\nrun = [\"a\"]\n".to_vec(),
        ),
        ("inline.toml", b"version = 1\nwindow = [{ tab = [{ pane = [{ run = [\"a\"] }, { split = \"left\", ratio = 0.9 }] }] }, {}]\n".to_vec()),
        ("programs-64.toml", many_programs(4, 16)),
        ("programs-65.toml", many_programs(5, 13)),
        ("windows-17.toml", format!("version = 1\n{}", "[[window]]\n".repeat(17)).into_bytes()),
        ("deep.toml", format!("version = 1\n[[window]]\n[[window.tab]]\n[[window.tab.pane]]\nrun = {}{}\n", "[".repeat(64), "]".repeat(64)).into_bytes()),
        ("bom.toml", b"\xef\xbb\xbfversion = 1\n[[window]]\n".to_vec()),
        ("not-utf8.toml", b"version = 1\n[[window]]\ncwd = \"/\xff\"\n".to_vec()),
        ("crlf.toml", b"version = 1\r\n[[window]]\r\ncwd = \"~\"\r\n".to_vec()),
    ]
}

#[test]
fn layout_fuzz_seeds_and_regressions_replay() {
    let mut n = 0;
    for sub in ["seeds/layout_file", "regressions/layout_file"] {
        let Ok(rd) = std::fs::read_dir(fuzz_dir().join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let data = std::fs::read(e.path()).unwrap();
            layout_fuzz_body::check(&data);
            n += 1;
        }
    }
    assert!(n >= 17, "only {n} seeds under {}", fuzz_dir().display());
}

#[test]
fn the_committed_layout_seeds_are_current() {
    for (name, bytes) in seeds() {
        let on_disk = std::fs::read(fuzz_dir().join("seeds/layout_file").join(name))
            .unwrap_or_else(|e| panic!("{name}: {e}; run write_layout_fuzz_seeds"));
        assert_eq!(on_disk, bytes, "{name}: run write_layout_fuzz_seeds");
    }
}

/// The seeds are not all refused: the fuzzer starts from accepted files.
#[test]
fn some_seeds_are_accepted_layouts() {
    use crabitty_config::layout::{LayoutKind, LayoutSource, parse_layout};
    // Absolute folders of the system the test runs on: a folder without a
    // drive is not absolute on Windows.
    let (file, folder, home) = if cfg!(windows) {
        (r"C:\work\proj\dev.toml", r"C:\work\proj", r"C:\home\u")
    } else {
        ("/work/proj/dev.toml", "/work/proj", "/home/u")
    };
    let source = LayoutSource {
        kind: LayoutKind::Project,
        file: Path::new(file),
        folder: Path::new(folder),
        home: Path::new(home),
    };
    let accepted: Vec<&str> = seeds()
        .iter()
        .filter(|(_, bytes)| parse_layout(bytes, &source).is_ok())
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(
        accepted,
        [
            "example.toml",
            "smallest.toml",
            "project.toml",
            "hostile-text.toml",
            "inline.toml",
            "programs-64.toml",
            "bom.toml",
            "crlf.toml",
        ]
    );
}

/// Regenerates the hand-written seeds.
#[test]
#[ignore = "writes files; run by hand"]
fn write_layout_fuzz_seeds() {
    let dir = fuzz_dir().join("seeds/layout_file");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in seeds() {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}
