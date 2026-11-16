//! `restore_display` target: an arbitrary [`SavedState`] (the `restore`
//! target's decoder) into the display-mode restore, and the remote-session
//! operations a screen-mode client performs on it
//! (`docs/specs/remote-sessions.md` 6.5, 6.7).
//!
//! Checks: no panic; display mode accepts whatever an exact restore
//! accepts, with the same result, and any conformance revision otherwise;
//! an accepted state satisfies the structural invariants, resizes, saves,
//! and its save restores again (exact and display) to the same state;
//! deferred image data supplied later never changes the memory charge and
//! keeps the state restorable; down-converted saves (versions 5 and 4)
//! restore; history pages of it are well-formed. `advance` is never called
//! on a display-mode terminal (that is a debug assertion by design).

use hermitty_vt_core::snapshot::{RestoreMode, SaveOptions, SavedState};
use hermitty_vt_core::{CONFORMANCE_REV, Config, Size, Terminal};

use crate::check::{self, Origin};
use crate::reader::Reader;

fn save(t: &Terminal) -> SavedState {
    t.save_state(&SaveOptions::default())
}

/// Restores `s` in both modes and checks they agree.
fn restore_both(s: &SavedState, config: &Config, what: &str) -> Terminal {
    let exact = Terminal::restore_state_mode(s, config.clone(), RestoreMode::Exact)
        .unwrap_or_else(|e| panic!("{what}: exact restore failed: {e}"));
    let display = Terminal::restore_state_mode(s, config.clone(), RestoreMode::Display)
        .unwrap_or_else(|e| panic!("{what}: display restore failed: {e}"));
    assert!(display.is_display_only() && !exact.is_display_only());
    assert_eq!(save(&display), save(&exact), "{what}: modes disagree");
    display
}

/// Target body.
pub fn run(data: &[u8]) {
    let mut r = Reader::new(data);
    let mut saved = crate::restore::decode(&mut r);
    let mut config = Config::default();
    config.limits.scrollback_rows = 16;
    // Another engine's revision, sometimes.
    let other_rev = r.u8();
    let exact = Terminal::restore_state(&saved, config.clone());
    if other_rev & 1 != 0 {
        saved.conformance_rev = saved.conformance_rev.wrapping_add(u32::from(other_rev));
    }
    let display = Terminal::restore_state_mode(&saved, config.clone(), RestoreMode::Display);
    if let Ok(e) = &exact {
        // The revision is the only thing display mode does not check.
        let d = display
            .as_ref()
            .unwrap_or_else(|err| panic!("exact restore accepted, display refused: {err}"));
        assert_eq!(save(d), save(e), "display and exact restore differ");
    }
    let Ok(mut t) = display else {
        return;
    };
    assert!(t.is_display_only());
    check::terminal(&t, Origin::Restored);

    // Its save restores again, in both modes, to the same state.
    let resave = save(&t);
    assert_eq!(resave.conformance_rev, CONFORMANCE_REV);
    let again = restore_both(&resave, &config, "re-save");
    assert_eq!(again.digest(), t.digest(), "digest changed by re-save");
    assert_eq!(save(&again), resave, "save(restore(save(t))) != save(t)");

    // Down-converted saves restore.
    for v in [5, 4] {
        let down = t
            .save_state_version(&SaveOptions::default(), v)
            .unwrap_or_else(|| panic!("no version {v} save"));
        assert_eq!(down.version, v);
        let back = restore_both(&down, &config, "down-converted");
        check::terminal(&back, Origin::Restored);
    }

    // Deferred data arriving, right or wrong: the charge never moves (a
    // resize may delete images, so it is read before each delivery).
    while !r.is_empty() {
        let memory = t.image_memory_bytes();
        let tag = u64::from(r.u8() % 5);
        let n = match r.u8() % 4 {
            0 => 4 * usize::from(r.u8() % 37),
            1 => 3 * usize::from(r.u8() % 37),
            _ => usize::from(r.u8()),
        };
        let bytes = r.take(n).to_vec();
        let filled = t.provide_image_pixels(tag, bytes);
        assert!(
            filled <= t.images().count(),
            "filled more images than exist"
        );
        assert_eq!(t.image_memory_bytes(), memory, "charge changed by data");
        let mut jobs = Vec::new();
        t.take_image_decodes(&mut jobs);
        if r.u8() & 3 == 0 {
            t.resize(Size::new(
                1 + u16::from(r.u8() % 30),
                1 + u16::from(r.u8() % 10),
            ));
            check::terminal(&t, Origin::Restored);
        }
    }
    let after = save(&t);
    let back = restore_both(&after, &config, "after data");
    assert_eq!(save(&back), after, "data changed restorability");

    // History pages of it are well-formed: they prepend into a mirror of
    // its newest rows.
    let snap = t.save_state(&SaveOptions {
        history_rows: Some(1),
    });
    let mut mirror = Terminal::restore_state_mode(&snap, config, RestoreMode::Display)
        .unwrap_or_else(|e| panic!("paged save refused: {e}"));
    let page = t.save_history_page(mirror.primary_grid().oldest_row_id().0, 64);
    let added = mirror
        .prepend_history(&page)
        .unwrap_or_else(|e| panic!("an honest page was refused: {e}"));
    assert!(added <= page.rows.len());
    check::terminal(&mirror, Origin::Restored);
}
