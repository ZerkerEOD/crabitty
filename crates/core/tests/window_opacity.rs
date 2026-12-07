//! The opacity actions, "More Opaque" and "More Transparent": each run
//! moves the background opacity one step of 5 percent, saves it as
//! `window.opacity` in the user config file and says the result in a
//! toast. The steps stop at 30 percent and at 100, or at 95 in a glass
//! window, where they start from the glass default.

mod support;

use std::time::Instant;

use crabitty_config::{ActionRef, Sources};
use crabitty_core::action::ActionError;
use crabitty_core::apply::GLASS_OPACITY;
use crabitty_core::render::Image;
use support::Harness;

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("opacity-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A window whose configuration is the user file `text` in `dir`, with
/// the file's place known and no watcher, as before the first frame.
fn window(dir: &TempDir, text: &str) -> (Harness, std::path::PathBuf) {
    let user = dir.0.join("config.toml");
    std::fs::write(&user, text).unwrap();
    let sources = Sources {
        user: Some(user.clone()),
        ..Sources::default()
    };
    let loaded = crabitty_config::load(&sources).expect("the file loads");
    let h = Harness::with_config(40, 8, loaded.config);
    h.window.process_state().config().know_sources(&sources);
    (h, user)
}

fn run(h: &mut Harness, action: &str) -> Result<(), ActionError> {
    let a = ActionRef::parse(action).expect("valid action");
    h.window.perform(&mut h.host, &a)
}

fn act(h: &mut Harness, action: &str) {
    run(h, action).expect(action);
}

/// The `opacity = ...` line of the file, or nothing.
fn saved(user: &std::path::Path) -> String {
    std::fs::read_to_string(user)
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("opacity"))
        .unwrap_or_default()
        .to_owned()
}

/// The alpha of the frame's last pixel, in the padding below the last
/// row: the default background.
fn background_alpha(h: &mut Harness) -> u8 {
    let mut img = Image::new(1, 1);
    h.window
        .render(&mut h.backend, &mut img, Instant::now())
        .expect("soft backend draws");
    img.pixels[img.pixels.len() - 1]
}

#[test]
fn each_step_changes_saves_and_says_the_value() {
    let dir = TempDir::new("steps");
    let (mut h, user) = window(&dir, "# mine\n[font]\nsize = 12.0\n");
    assert_eq!(h.window.config().window.opacity, 1.0);
    assert_eq!(background_alpha(&mut h), 255);

    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.95");
    assert_eq!(h.window.config().window.opacity, 0.95);
    assert_eq!(h.window.toast(), Some("Background 95 %"));
    assert_eq!(h.window.banner(), None);
    assert_eq!(background_alpha(&mut h), 242);

    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.9");
    assert_eq!(h.window.config().window.opacity, 0.9);
    assert_eq!(h.window.toast(), Some("Background 90 %"));

    act(&mut h, "opacity_up");
    assert_eq!(saved(&user), "opacity = 0.95");
    assert_eq!(h.window.toast(), Some("Background 95 %"));
    // What was in the file stays, and so does everything it set.
    let text = std::fs::read_to_string(&user).unwrap();
    let mut lines = text.lines();
    assert!(
        ["# mine", "[font]", "size = 12.0"]
            .iter()
            .all(|l| lines.any(|m| m == *l)),
        "{text}"
    );
    assert_eq!(h.window.config().font.size, 12.0);

    // The top: opaque, and one more run says so and writes nothing.
    act(&mut h, "opacity_up");
    assert_eq!(saved(&user), "opacity = 1.0");
    assert_eq!(h.window.config().window.opacity, 1.0);
    assert_eq!(h.window.toast(), Some("Background 100 %"));
    assert_eq!(background_alpha(&mut h), 255);
    let text = std::fs::read_to_string(&user).unwrap();
    act(&mut h, "opacity_up");
    assert_eq!(h.window.toast(), Some("Background 100 %"));
    assert_eq!(std::fs::read_to_string(&user).unwrap(), text);
}

#[test]
fn a_value_between_two_steps_goes_to_the_next_one() {
    let dir = TempDir::new("between");
    let (mut h, user) = window(&dir, "[window]\nopacity = 0.83\n");
    act(&mut h, "opacity_up");
    assert_eq!(saved(&user), "opacity = 0.85");
    assert_eq!(h.window.toast(), Some("Background 85 %"));
    std::fs::write(&user, "[window]\nopacity = 0.83\n").unwrap();
    act(&mut h, "reload_config");
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.8");
    assert_eq!(h.window.toast(), Some("Background 80 %"));
}

#[test]
fn the_steps_stop_at_thirty_percent() {
    let dir = TempDir::new("bottom");
    let (mut h, user) = window(&dir, "[window]\nopacity = 0.35\n");
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.3");
    assert_eq!(h.window.toast(), Some("Background 30 %"));
    let text = std::fs::read_to_string(&user).unwrap();
    act(&mut h, "opacity_down");
    assert_eq!(h.window.toast(), Some("Background 30 %"));
    assert_eq!(h.window.config().window.opacity, 0.3);
    assert_eq!(std::fs::read_to_string(&user).unwrap(), text);
    // A value set by hand below the range is left there, and one step
    // up brings it into the range.
    std::fs::write(&user, "[window]\nopacity = 0.1\n").unwrap();
    act(&mut h, "reload_config");
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.1");
    assert_eq!(h.window.toast(), Some("Background 10 %"));
    act(&mut h, "opacity_up");
    assert_eq!(saved(&user), "opacity = 0.3");
    assert_eq!(h.window.toast(), Some("Background 30 %"));
}

#[test]
fn glass_starts_from_its_default_and_stops_at_ninety_five() {
    assert_eq!(GLASS_OPACITY, 0.72);
    // Up from the glass default.
    let dir = TempDir::new("glass-up");
    let (mut h, user) = window(&dir, "[window]\nstyle = \"glass\"\n");
    h.window.set_glass(&mut h.host, true);
    assert_eq!(h.window.config().window.opacity, 1.0);
    act(&mut h, "opacity_up");
    assert_eq!(saved(&user), "opacity = 0.75");
    assert_eq!(h.window.toast(), Some("Background 75 %"));
    for (line, said) in [
        ("opacity = 0.8", "Background 80 %"),
        ("opacity = 0.85", "Background 85 %"),
        ("opacity = 0.9", "Background 90 %"),
        ("opacity = 0.95", "Background 95 %"),
    ] {
        act(&mut h, "opacity_up");
        assert_eq!(saved(&user), line);
        assert_eq!(h.window.toast(), Some(said));
    }
    // The top under glass: 1 would mean the glass default again.
    let text = std::fs::read_to_string(&user).unwrap();
    act(&mut h, "opacity_up");
    assert_eq!(h.window.toast(), Some("Background 95 %"));
    assert_eq!(h.window.config().window.opacity, 0.95);
    assert_eq!(std::fs::read_to_string(&user).unwrap(), text);
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.9");

    // Down from the glass default.
    let dir = TempDir::new("glass-down");
    let (mut h, user) = window(&dir, "[window]\nstyle = \"glass\"\n");
    h.window.set_glass(&mut h.host, true);
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.7");
    assert_eq!(h.window.toast(), Some("Background 70 %"));
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.65");
    assert_eq!(h.window.toast(), Some("Background 65 %"));

    // A shell that does not show glass draws the opacity as it is set:
    // the steps are those of a solid window.
    let dir = TempDir::new("glass-unshown");
    let (mut h, user) = window(&dir, "[window]\nstyle = \"glass\"\n");
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.95");
    act(&mut h, "opacity_up");
    assert_eq!(saved(&user), "opacity = 1.0");
    assert_eq!(h.window.toast(), Some("Background 100 %"));
}

#[test]
fn with_confirmations_off_the_value_still_changes() {
    let dir = TempDir::new("quiet");
    let (mut h, user) = window(&dir, "[window]\ntoasts = false\n");
    act(&mut h, "opacity_down");
    assert_eq!(saved(&user), "opacity = 0.95");
    assert_eq!(h.window.config().window.opacity, 0.95);
    assert_eq!(h.window.toast(), None);
}

#[test]
fn without_a_known_config_file_nothing_changes() {
    let mut h = Harness::new(40, 8);
    assert_eq!(
        run(&mut h, "opacity_down"),
        Err(ActionError::Unavailable(
            "the config file location is not known"
        ))
    );
    assert_eq!(h.window.config().window.opacity, 1.0);
    assert_eq!(h.window.toast(), None);
    // At a limit there is nothing to save: the toast alone.
    act(&mut h, "opacity_up");
    assert_eq!(h.window.toast(), Some("Background 100 %"));
}

#[test]
fn a_file_that_cannot_be_written_is_a_banner() {
    let dir = TempDir::new("unwritable");
    // The folder the file would be in is a file.
    let blocker = dir.0.join("not-a-folder");
    std::fs::write(&blocker, "x").unwrap();
    let sources = Sources {
        user: Some(blocker.join("config.toml")),
        ..Sources::default()
    };
    let mut h = Harness::new(40, 8);
    h.window.process_state().config().know_sources(&sources);
    act(&mut h, "opacity_down");
    let banner = h.window.banner().expect("a banner").to_owned();
    assert!(
        banner.starts_with("Cannot save the background opacity: "),
        "{banner}"
    );
    assert_eq!(h.window.toast(), None);
    assert_eq!(h.window.config().window.opacity, 1.0);
    assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "x");
}
