//! Keyboard protocol state changes driven by program output (WP-input,
//! `term/keyboard.rs`).
//!
//! Sources:
//! - Kitty keyboard protocol, sw.kovidgoyal.net/kitty/keyboard-protocol,
//!   "Progressive enhancement" (quoted per case as "Kitty PE").
//! - xterm ctlseqs, "CSI > Pp ; Pv m" (XTMODKEYS), "CSI ? Pp m"
//!   (XTQMODKEYS), "CSI > Ps n" (disable key modifier options).
//! - docs/specs/vt-core.md section 4 ("Kitty keyboard", "Reports") and
//!   section 7 (Kitty flag stacks 16 per screen, oldest evicted).
//!
//! Cases that need the alternate screen (DECSET 1049, WP-term-b) are marked
//! `#[ignore = "WP-term-b ..."]`; the same behaviour is covered now by the
//! unit tests in `term/keyboard.rs`, which set the screen directly.

mod term_support;

use hermitty_vt_core::config::{C1Policy, EngineRole};
use hermitty_vt_core::event::Event;
use hermitty_vt_core::input::KittyKeyboardFlags;
use hermitty_vt_core::{Config, Size, Terminal};
use term_support::*;

fn flags(t: &Terminal) -> u8 {
    t.input_modes().kitty.0
}

fn query(t: &mut Terminal) -> String {
    t.advance(b"\x1b[?u");
    replies(t)
}

fn input_mode_events(t: &mut Terminal) -> usize {
    t.drain_events()
        .filter(|e| *e == Event::InputModesChanged)
        .count()
}

// --- Query -----------------------------------------------------------------

#[test]
fn query_on_power_on_reports_zero() {
    // Kitty PE: "CSI ? u" -> "CSI ? flags u"; the empty stack means 0.
    let mut t = term(10, 3);
    assert_eq!(query(&mut t), "\x1b[?0u");
}

#[test]
fn query_reports_top_of_stack() {
    let mut t = with(10, 3, "\x1b[>1u\x1b[>13u");
    assert_eq!(query(&mut t), "\x1b[?13u");
}

#[test]
fn query_in_mirror_role_replies_nothing() {
    // vt-core spec 4 "Reports": in EngineRole::Mirror replies are discarded.
    let mut t = Terminal::new(Config {
        size: Size::new(10, 3),
        role: EngineRole::Mirror,
        ..Config::default()
    });
    t.advance(b"\x1b[>5u\x1b[?u");
    assert!(!t.has_replies());
    // The state still changes: a mirror must stay identical to the owner.
    assert_eq!(flags(&t), 5);
}

#[test]
fn query_uses_8bit_csi_after_s8c1t() {
    // Replies follow S8C1T like every other report (spec 4, reports.rs).
    let mut t = Terminal::new(Config {
        size: Size::new(10, 3),
        c1: C1Policy::Execute,
        ..Config::default()
    });
    t.advance(b"\x1b G\x1b[>3u\x1b[?u");
    assert_eq!(replies(&mut t), "\u{9b}?3u");
}

// --- Push ------------------------------------------------------------------

#[test]
fn push_sets_effective_flags() {
    // Kitty PE: "CSI > flags u  # for push".
    let t = with(10, 3, "\x1b[>9u");
    assert_eq!(flags(&t), 9);
}

#[test]
fn push_without_flags_pushes_zero() {
    // Kitty PE: "if flags omitted default to zero".
    let mut t = with(10, 3, "\x1b[>3u\x1b[>u");
    assert_eq!(flags(&t), 0);
    t.advance(b"\x1b[<u");
    assert_eq!(flags(&t), 3, "the omitted push was a real entry");
}

#[test]
fn push_masks_high_bits() {
    // Only the five flags of the Kitty PE table are defined.
    let t = with(10, 3, "\x1b[>255u");
    assert_eq!(flags(&t), 31);
    let t = with(10, 3, "\x1b[>65535u");
    assert_eq!(flags(&t), KittyKeyboardFlags::ALL.0);
    let t = with(10, 3, "\x1b[>32u");
    assert_eq!(flags(&t), 0);
}

#[test]
fn push_overflow_evicts_oldest() {
    // Kitty PE: "If a push request is received and the stack is full, the
    // oldest entry from the stack must be evicted." Depth 16 (spec 7).
    let mut t = term(10, 3);
    for f in 1..=17u8 {
        t.advance(format!("\x1b[>{f}u").as_bytes());
    }
    assert_eq!(flags(&t), 17);
    // 16 entries remain: 2..=17. Pop 15 leaves the oldest survivor, 2.
    t.advance(b"\x1b[<15u");
    assert_eq!(flags(&t), 2, "entry 1 was evicted");
    t.advance(b"\x1b[<u");
    assert_eq!(flags(&t), 0, "stack now empty");
}

#[test]
fn push_respects_configured_depth() {
    let mut c = Config {
        size: Size::new(10, 3),
        ..Config::default()
    };
    c.limits.kitty_keyboard_stack_depth = 2;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b[>1u\x1b[>2u\x1b[>4u\x1b[<u");
    assert_eq!(flags(&t), 2);
    t.advance(b"\x1b[<u");
    assert_eq!(flags(&t), 0, "entry 1 was evicted");
}

#[test]
fn many_pushes_stay_bounded() {
    // Security posture (spec 7): an endless push stream must not grow memory.
    let mut t = term(10, 3);
    let stream = "\x1b[>7u".repeat(10_000);
    t.advance(stream.as_bytes());
    t.advance(b"\x1b[<16u");
    assert_eq!(flags(&t), 0);
}

// --- Pop -------------------------------------------------------------------

#[test]
fn pop_defaults_to_one() {
    // Kitty PE: "CSI < number u # to pop number entries, defaulting to 1".
    let mut t = with(10, 3, "\x1b[>1u\x1b[>2u");
    t.advance(b"\x1b[<u");
    assert_eq!(flags(&t), 1);
}

#[test]
fn pop_zero_counts_as_one() {
    // Choice: 0 is treated like the default (ECMA-48 convention); the Kitty
    // specification does not define a zero count.
    let mut t = with(10, 3, "\x1b[>1u\x1b[>2u");
    t.advance(b"\x1b[<0u");
    assert_eq!(flags(&t), 1);
}

#[test]
fn pop_n_entries() {
    let mut t = with(10, 3, "\x1b[>1u\x1b[>2u\x1b[>4u");
    t.advance(b"\x1b[<2u");
    assert_eq!(flags(&t), 1);
}

#[test]
fn pop_more_than_stack_empties_it() {
    // Kitty PE: "If a pop request is received that empties the stack, all
    // flags are reset." vt-core spec 4: a larger count empties the stack.
    let mut t = with(10, 3, "\x1b[>1u\x1b[>2u");
    t.advance(b"\x1b[<65535u");
    assert_eq!(flags(&t), 0);
    assert_eq!(query(&mut t), "\x1b[?0u");
}

#[test]
fn pop_on_empty_stack_is_harmless() {
    let mut t = term(10, 3);
    let _ = input_mode_events(&mut t);
    t.advance(b"\x1b[<u\x1b[<5u");
    assert_eq!(flags(&t), 0);
    assert_eq!(input_mode_events(&mut t), 0, "nothing changed");
    // Underflow does not corrupt later pushes.
    t.advance(b"\x1b[>3u");
    assert_eq!(flags(&t), 3);
}

// --- Set (CSI = flags ; mode u) ------------------------------------------

#[test]
fn set_mode_1_replaces() {
    // Kitty PE: "1 means all set bits are set and all unset bits are reset".
    let mut t = with(10, 3, "\x1b[>31u");
    t.advance(b"\x1b[=5;1u");
    assert_eq!(flags(&t), 5);
}

#[test]
fn set_mode_defaults_to_1() {
    // Kitty PE: "mode parameter is optional (defaulting to 1)".
    let mut t = with(10, 3, "\x1b[>31u");
    t.advance(b"\x1b[=2u");
    assert_eq!(flags(&t), 2);
}

#[test]
fn set_mode_2_ors() {
    // Kitty PE: "2 means all set bits are set, unset bits are left unchanged".
    let mut t = with(10, 3, "\x1b[>1u");
    t.advance(b"\x1b[=8;2u");
    assert_eq!(flags(&t), 9);
}

#[test]
fn set_mode_3_and_nots() {
    // Kitty PE: "3 means all set bits are reset, unset bits are left
    // unchanged".
    let mut t = with(10, 3, "\x1b[>27u");
    t.advance(b"\x1b[=3;3u");
    assert_eq!(flags(&t), 24);
}

#[test]
fn set_modifies_top_entry_only() {
    let mut t = with(10, 3, "\x1b[>1u\x1b[>2u");
    t.advance(b"\x1b[=16;2u");
    assert_eq!(flags(&t), 18);
    t.advance(b"\x1b[<u");
    assert_eq!(flags(&t), 1, "entry below is untouched");
}

#[test]
fn set_on_empty_stack_creates_the_current_entry() {
    // Choice: with an empty stack the current flags are 0; `CSI =` gives
    // them a value, which a later pop removes ("empties the stack, all flags
    // are reset").
    let mut t = term(10, 3);
    t.advance(b"\x1b[=3u");
    assert_eq!(flags(&t), 3);
    assert_eq!(query(&mut t), "\x1b[?3u");
    t.advance(b"\x1b[<u");
    assert_eq!(flags(&t), 0);
}

#[test]
fn set_unknown_mode_is_ignored() {
    // Kitty PE defines modes 1, 2 and 3 only.
    let mut t = with(10, 3, "\x1b[>1u");
    let _ = input_mode_events(&mut t);
    for m in ["4", "9", "65535"] {
        t.advance(format!("\x1b[=31;{m}u").as_bytes());
        assert_eq!(flags(&t), 1, "mode {m}");
    }
    assert_eq!(input_mode_events(&mut t), 0);
}

#[test]
fn set_mode_0_counts_as_default() {
    // Choice: an explicit 0 reads as the default 1 (ECMA-48 convention).
    let mut t = with(10, 3, "\x1b[>1u");
    t.advance(b"\x1b[=4;0u");
    assert_eq!(flags(&t), 4);
}

#[test]
fn set_masks_high_bits() {
    let mut t = with(10, 3, "\x1b[>1u");
    t.advance(b"\x1b[=96;2u");
    assert_eq!(flags(&t), 1, "bits 5 and 6 are not flags");
    t.advance(b"\x1b[=65535;1u");
    assert_eq!(flags(&t), 31);
}

#[test]
fn sub_parameters_do_not_shift_positions() {
    // ECMA-48 5.4.2: `:` sub-strings belong to the preceding parameter.
    let mut t = with(10, 3, "\x1b[>1u");
    t.advance(b"\x1b[=8:7;2u");
    assert_eq!(flags(&t), 9);
}

// --- Events ----------------------------------------------------------------

#[test]
fn input_modes_changed_only_when_flags_change() {
    let mut t = term(10, 3);
    let _ = input_mode_events(&mut t);
    t.advance(b"\x1b[>1u");
    assert_eq!(input_mode_events(&mut t), 1, "push changed the flags");
    t.advance(b"\x1b[>1u");
    assert_eq!(input_mode_events(&mut t), 0, "same flags pushed");
    t.advance(b"\x1b[=1;2u");
    assert_eq!(input_mode_events(&mut t), 0, "OR with bits already set");
    t.advance(b"\x1b[<u");
    assert_eq!(
        input_mode_events(&mut t),
        0,
        "top was equal to the one below"
    );
    t.advance(b"\x1b[<u");
    assert_eq!(input_mode_events(&mut t), 1, "back to 0");
    t.advance(b"\x1b[?u");
    assert_eq!(input_mode_events(&mut t), 0, "query changes nothing");
}

#[test]
fn ris_clears_both_stacks() {
    let mut t = with(10, 3, "\x1b[>5u\x1bc");
    assert_eq!(flags(&t), 0);
    assert_eq!(query(&mut t), "\x1b[?0u");
}

// --- Per-screen stacks (needs DECSET 1049 from WP-term-b) ----------------

#[test]
#[ignore = "WP-term-b: DECSET 1049 is a stub in this branch; covered by term/keyboard.rs unit tests"]
fn screens_have_separate_stacks() {
    // Kitty PE: "Terminals must maintain separate stacks for the main and
    // alternate screens."
    let mut t = with(10, 3, "\x1b[>1u");
    t.advance(b"\x1b[?1049h");
    assert_eq!(flags(&t), 0, "alternate stack starts empty");
    t.advance(b"\x1b[>4u\x1b[=8;2u");
    assert_eq!(flags(&t), 12);
    t.advance(b"\x1b[?1049l");
    assert_eq!(flags(&t), 1, "primary stack untouched");
    t.advance(b"\x1b[?1049h");
    assert_eq!(flags(&t), 12, "alternate stack kept");
    t.advance(b"\x1b[<99u\x1b[?1049l");
    assert_eq!(flags(&t), 1, "emptying the alternate leaves the primary");
}

// --- XTMODKEYS / XTQMODKEYS ------------------------------------------------

fn mok(t: &Terminal) -> u8 {
    t.input_modes().modify_other_keys
}

#[test]
fn xtmodkeys_sets_modify_other_keys() {
    // ctlseqs "CSI > Pp ; Pv m": Pp = 4 is modifyOtherKeys.
    let mut t = term(10, 3);
    t.advance(b"\x1b[>4;1m");
    assert_eq!(mok(&t), 1);
    t.advance(b"\x1b[>4;2m");
    assert_eq!(mok(&t), 2);
    t.advance(b"\x1b[>4;0m");
    assert_eq!(mok(&t), 0);
}

#[test]
fn xtmodkeys_clamps_value() {
    // vt-core supports levels 0..=2 (spec 9); larger values clamp to 2.
    let mut t = term(10, 3);
    t.advance(b"\x1b[>4;3m");
    assert_eq!(mok(&t), 2);
    t.advance(b"\x1b[>4;65535m");
    assert_eq!(mok(&t), 2);
}

#[test]
fn xtmodkeys_omitted_value_resets() {
    // ctlseqs: "If the second parameter is omitted, the resource is reset to
    // its initial value." The initial modifyOtherKeys is 0.
    let mut t = with(10, 3, "\x1b[>4;2m");
    t.advance(b"\x1b[>4m");
    assert_eq!(mok(&t), 0);
    t.advance(b"\x1b[>4;2m\x1b[>4;m");
    assert_eq!(mok(&t), 0);
}

#[test]
fn xtmodkeys_no_parameters_resets_all() {
    // ctlseqs: "If no parameters are given, all resources are reset to their
    // initial values."
    let mut t = with(10, 3, "\x1b[>4;2m");
    t.advance(b"\x1b[>m");
    assert_eq!(mok(&t), 0);
}

#[test]
fn xtmodkeys_other_resources_ignored() {
    let mut t = with(10, 3, "\x1b[>4;1m");
    for p in [
        "0;2", "1;2", "2;2", "3;2", "5;2", "6;2", "7;2", "0", "65535;2",
    ] {
        t.advance(format!("\x1b[>{p}m").as_bytes());
        assert_eq!(mok(&t), 1, "resource {p}");
    }
}

#[test]
fn xtmodkeys_disable_form() {
    // ctlseqs "CSI > Ps n": disables the resource (value -1, which for
    // modifyOtherKeys means off). Omitted Ps means modifyFunctionKeys.
    let mut t = with(10, 3, "\x1b[>4;2m");
    t.advance(b"\x1b[>n\x1b[>2n\x1b[>1n");
    assert_eq!(mok(&t), 2, "other resources ignored");
    t.advance(b"\x1b[>4n");
    assert_eq!(mok(&t), 0);
}

#[test]
fn xtqmodkeys_replies_as_xtmodkeys() {
    // ctlseqs "CSI ? Pp m": the reply "is formatted as an XTMODKEYS control
    // sequence", `CSI > Pp ; Pv m`.
    let mut t = term(10, 3);
    t.advance(b"\x1b[?4m");
    assert_eq!(replies(&mut t), "\x1b[>4;0m");
    t.advance(b"\x1b[>4;2m\x1b[?4m");
    assert_eq!(replies(&mut t), "\x1b[>4;2m");
}

#[test]
fn xtqmodkeys_other_resources_get_no_reply() {
    let mut t = term(10, 3);
    t.advance(b"\x1b[?m\x1b[?0m\x1b[?1m\x1b[?2m\x1b[?7m");
    assert!(!t.has_replies());
}

#[test]
fn xtqmodkeys_mirror_role_replies_nothing() {
    let mut t = Terminal::new(Config {
        size: Size::new(10, 3),
        role: EngineRole::Mirror,
        ..Config::default()
    });
    t.advance(b"\x1b[>4;1m\x1b[?4m");
    assert!(!t.has_replies());
    assert_eq!(mok(&t), 1);
}

#[test]
fn xtmodkeys_event_only_on_change() {
    let mut t = term(10, 3);
    let _ = input_mode_events(&mut t);
    t.advance(b"\x1b[>4;1m");
    assert_eq!(input_mode_events(&mut t), 1);
    t.advance(b"\x1b[>4;1m\x1b[>0;2m\x1b[?4m");
    assert_eq!(input_mode_events(&mut t), 0);
    let _ = replies(&mut t);
    t.advance(b"\x1b[>4n");
    assert_eq!(input_mode_events(&mut t), 1);
}

#[test]
fn ris_resets_modify_other_keys() {
    let t = with(10, 3, "\x1b[>4;2m\x1bc");
    assert_eq!(mok(&t), 0);
}
