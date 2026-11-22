//! `write_user_file`: atomic replacement, change detection, permissions,
//! planted symbolic links, file and directory creation (daily-driver spec
//! section 12.4).

mod common;

use common::TempDir;
use crabitty_config::edit::{self, Edit, EditError, FileStamp};
use crabitty_config::{Layer, Sources, load, parse_str};

const START: &str = "# mine\n[font]\nsize = 12.0 # keep\n";

fn entries(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn stamp_is_length_and_fnv1a() {
    let s = FileStamp::of(b"");
    assert_eq!(s.len, 0);
    assert_eq!(s.hash, 0xcbf2_9ce4_8422_2325);
    let a = FileStamp::of(b"a");
    assert_eq!(a.hash, 0xaf63_dc4c_8601_ec8c);
    assert_ne!(FileStamp::of(b"ab"), FileStamp::of(b"ba"));
}

#[test]
fn read_reports_missing_and_present_files() {
    let dir = TempDir::new("edit-read");
    let path = dir.join("config.toml");
    let missing = edit::read_config_file(&path).unwrap();
    assert_eq!(missing.text, "");
    assert_eq!(missing.stamp, None);
    std::fs::write(&path, START).unwrap();
    let f = edit::read_config_file(&path).unwrap();
    assert_eq!(f.text, START);
    assert_eq!(f.stamp, Some(FileStamp::of(START.as_bytes())));
    std::fs::write(&path, b"\xff\xfe").unwrap();
    assert!(matches!(
        edit::read_config_file(&path),
        Err(EditError::Unparsable(_))
    ));
    std::fs::write(&path, vec![b'#'; (1 << 20) + 1]).unwrap();
    assert!(matches!(
        edit::read_config_file(&path),
        Err(EditError::Invalid(_))
    ));
}

#[test]
fn writes_atomically_and_leaves_no_temporary_files() {
    let dir = TempDir::new("edit-write");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let before = edit::read_config_file(&path).unwrap();
    let stamp =
        edit::write_user_file(&path, before.stamp, &[Edit::set("font.size", 13.0)]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "# mine\n[font]\nsize = 13.0 # keep\n");
    assert_eq!(stamp, FileStamp::of(text.as_bytes()));
    assert_eq!(entries(dir.path()), ["config.toml"]);
    // The loader reads what was written.
    let sources = Sources {
        system: None,
        user: Some(path.clone()),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    assert_eq!(load(&sources).unwrap().config.font.size, 13.0);
    // A second write with the returned stamp works.
    edit::write_user_file(&path, Some(stamp), &[Edit::unset("font.size")]).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# mine\n[font]\n");
}

#[test]
fn creates_the_file_and_its_directory() {
    let dir = TempDir::new("edit-create");
    let path = dir.join("nested").join("deeper").join("config.toml");
    let stamp = edit::write_user_file(&path, None, &[Edit::set("cursor.shape", "bar")]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "[cursor]\nshape = \"bar\"\n");
    assert_eq!(stamp, FileStamp::of(text.as_bytes()));
    parse_str(&text, Layer::User).unwrap();
}

#[test]
fn nothing_to_write_creates_nothing() {
    let dir = TempDir::new("edit-noop");
    let path = dir.join("config.toml");
    let stamp = edit::write_user_file(&path, None, &[Edit::unset("font.size")]).unwrap();
    assert_eq!(stamp, FileStamp::of(b""));
    assert!(!path.exists());
}

#[test]
fn refuses_when_the_file_changed_since_it_was_read() {
    let dir = TempDir::new("edit-changed");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    // Someone else saves in between.
    let theirs = "# theirs\n[font]\nsize = 20.0\n";
    std::fs::write(&path, theirs).unwrap();
    let r = edit::write_user_file(&path, read.stamp, &[Edit::set("font.size", 13.0)]);
    assert!(matches!(r, Err(EditError::Changed)), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
    // The file appearing after the screen saw none is a change too.
    let other = dir.join("other.toml");
    std::fs::write(&other, theirs).unwrap();
    let r = edit::write_user_file(&other, None, &[Edit::set("font.size", 13.0)]);
    assert!(matches!(r, Err(EditError::Changed)), "{r:?}");
    // And its removal.
    std::fs::remove_file(&path).unwrap();
    let r = edit::write_user_file(&path, read.stamp, &[Edit::set("font.size", 13.0)]);
    assert!(matches!(r, Err(EditError::Changed)), "{r:?}");
    assert!(!path.exists());
}

#[test]
fn concurrent_writers_never_interleave() {
    // Several threads write through the editor with stale and fresh
    // stamps; every successful write is a whole, valid file.
    let dir = TempDir::new("edit-concurrent");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    std::thread::scope(|s| {
        for t in 0..4u32 {
            let path = path.clone();
            s.spawn(move || {
                for i in 0..25u32 {
                    let Ok(f) = edit::read_config_file(&path) else {
                        continue;
                    };
                    let size = f64::from(10 + (t * 25 + i) % 50);
                    match edit::write_user_file(&path, f.stamp, &[Edit::set("font.size", size)]) {
                        Ok(_) | Err(EditError::Changed) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
            });
        }
    });
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# mine\n[font]\nsize = "), "{text}");
    assert!(text.ends_with(" # keep\n"), "{text}");
    parse_str(&text, Layer::User).unwrap();
    assert_eq!(entries(dir.path()), ["config.toml"]);
}

#[test]
fn window_style_is_written_and_refused_when_unknown() {
    let dir = TempDir::new("edit-style");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let stamp =
        edit::write_user_file(&path, read.stamp, &[Edit::set("window.style", "glass")]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(START), "{text}");
    assert!(text.contains("[window]\nstyle = \"glass\"\n"), "{text}");
    let r = edit::write_user_file(&path, Some(stamp), &[Edit::set("window.style", "frosted")]);
    assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn window_toasts_is_written_and_refused_when_not_a_boolean() {
    let dir = TempDir::new("edit-toasts");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let stamp =
        edit::write_user_file(&path, read.stamp, &[Edit::set("window.toasts", false)]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(START), "{text}");
    assert!(text.contains("[window]\ntoasts = false\n"), "{text}");
    let r = edit::write_user_file(
        &path,
        Some(stamp),
        &[Edit::set("window.toasts", "sometimes")],
    );
    assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn minimum_contrast_is_written_and_refused_out_of_range() {
    let dir = TempDir::new("edit-contrast");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let stamp = edit::write_user_file(
        &path,
        read.stamp,
        &[Edit::set("colors.minimum_contrast", 4.5)],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(START), "{text}");
    assert!(text.contains("minimum_contrast = 4.5\n"), "{text}");
    let r = edit::write_user_file(
        &path,
        Some(stamp),
        &[Edit::set("colors.minimum_contrast", 0.5)],
    );
    assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn invalid_result_writes_nothing() {
    let dir = TempDir::new("edit-invalid");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let r = edit::write_user_file(&path, read.stamp, &[Edit::set("font.size", 0.5)]);
    assert!(matches!(r, Err(EditError::Invalid(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), START);
    assert_eq!(entries(dir.path()), ["config.toml"]);
}

#[test]
fn unparsable_file_is_not_touched() {
    let dir = TempDir::new("edit-unparsable");
    let path = dir.join("config.toml");
    let broken = "[font\nsize = 1\n";
    std::fs::write(&path, broken).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let r = edit::write_user_file(&path, read.stamp, &[Edit::set("font.size", 12.0)]);
    assert!(matches!(r, Err(EditError::Unparsable(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
}

#[cfg(unix)]
#[test]
fn keeps_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("edit-perms");
    let path = dir.join("config.toml");
    std::fs::write(&path, START).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    edit::write_user_file(&path, read.stamp, &[Edit::set("font.size", 14.0)]).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o640);
}

#[cfg(unix)]
#[test]
fn refuses_a_planted_symlink() {
    let dir = TempDir::new("edit-symlink");
    let target = dir.join("elsewhere.toml");
    std::fs::write(&target, START).unwrap();
    let path = dir.join("config.toml");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    let r = edit::write_user_file(&path, read.stamp, &[Edit::set("font.size", 14.0)]);
    assert!(matches!(r, Err(EditError::NotRegularFile(_))), "{r:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), START);
    assert!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // A dangling link is refused too (it would otherwise be created through).
    let dangling = dir.join("dangling.toml");
    std::os::unix::fs::symlink(dir.join("nowhere.toml"), &dangling).unwrap();
    let r = edit::write_user_file(&dangling, None, &[Edit::set("font.size", 14.0)]);
    assert!(matches!(r, Err(EditError::NotRegularFile(_))), "{r:?}");
    assert!(!dir.join("nowhere.toml").exists());
}

#[test]
fn refuses_a_directory() {
    let dir = TempDir::new("edit-dir");
    let path = dir.join("config.toml");
    std::fs::create_dir(&path).unwrap();
    let r = edit::write_user_file(&path, None, &[Edit::set("font.size", 14.0)]);
    assert!(
        matches!(r, Err(EditError::NotRegularFile(_)) | Err(EditError::Io(_))),
        "{r:?}"
    );
}

#[test]
fn bom_and_crlf_survive_a_write() {
    let dir = TempDir::new("edit-bom");
    let path = dir.join("config.toml");
    let text = "\u{feff}[font]\r\nsize = 12.0\r\n";
    std::fs::write(&path, text).unwrap();
    let read = edit::read_config_file(&path).unwrap();
    assert_eq!(read.text, text);
    edit::write_user_file(&path, read.stamp, &[Edit::set("font.ligatures", false)]).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "\u{feff}[font]\r\nsize = 12.0\r\nligatures = false\r\n"
    );
}
