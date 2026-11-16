//! Inline images and the rest of the terminal: deletion selectors,
//! scrolling, scroll regions, erase, alternate screen, reset, resize and
//! reflow, limits and eviction (`docs/specs/inline-images.md` sections 6,
//! 7 and 9).

mod graphics_support;

use graphics_support::*;
use hermitty_vt_core::Size;

/// Places a `cols` x `rows` cell image with id `id` at (row, col), 1-based,
/// without moving the cursor.
fn place(
    t: &mut hermitty_vt_core::Terminal,
    id: u32,
    row: u16,
    col: u16,
    cols: u32,
    rows: u32,
    z: i32,
) {
    feed(t, &format!("\x1b[{row};{col}H"));
    send_rgba(
        t,
        &format!("a=T,i={id},C=1,q=2,z={z}"),
        cols * 10,
        rows * 20,
    );
}

fn ids(t: &hermitty_vt_core::Terminal) -> Vec<u32> {
    let mut v: Vec<u32> = placements(t).iter().map(|p| p.image_id).collect();
    v.sort_unstable();
    v
}

fn stored(t: &hermitty_vt_core::Terminal) -> Vec<u32> {
    let mut v: Vec<u32> = t.images().map(|i| i.id).collect();
    v.sort_unstable();
    v
}

#[test]
fn delete_selectors() {
    let setup = || {
        let mut t = term(40, 10);
        place(&mut t, 1, 1, 1, 2, 2, 0); // rows 0-1, cols 0-1
        place(&mut t, 2, 3, 5, 3, 1, -1); // row 2, cols 4-6
        place(&mut t, 3, 5, 10, 1, 3, 5); // rows 4-6, col 9
        t
    };
    let cases: [(&str, Vec<u32>); 12] = [
        ("a=d", vec![]),
        ("a=d,d=i,i=2", vec![1, 3]),
        ("a=d,d=p,x=6,y=3", vec![1, 3]),
        ("a=d,d=p,x=8,y=3", vec![1, 2, 3]),
        ("a=d,d=q,x=6,y=3,z=0", vec![1, 2, 3]),
        ("a=d,d=q,x=6,y=3,z=-1", vec![1, 3]),
        ("a=d,d=r,x=2,y=3", vec![1]),
        ("a=d,d=x,x=10", vec![1, 2]),
        ("a=d,d=y,y=2", vec![2, 3]),
        ("a=d,d=z,z=5", vec![1, 2]),
        ("a=d,d=f", vec![1, 2, 3]),
        ("a=d,d=c", vec![1, 2]),
    ];
    for (c, want) in cases {
        let mut t = setup();
        assert_eq!(feed(&mut t, &cmd(c, "")), "", "deletes never answer");
        assert_eq!(ids(&t), want, "{c}");
        // Lowercase keeps the data.
        assert_eq!(stored(&t), vec![1, 2, 3], "{c}");
    }
    // c: at the cursor.
    let mut t = setup();
    feed(&mut t, "\x1b[5;10H");
    feed(&mut t, &cmd("a=d,d=c", ""));
    assert_eq!(ids(&t), vec![1, 2]);
    // Uppercase frees images left without placements.
    let mut t = setup();
    feed(&mut t, &cmd("a=d,d=I,i=2", ""));
    assert_eq!(stored(&t), vec![1, 3]);
    let mut t = setup();
    feed(&mut t, &cmd("a=d,d=A", ""));
    assert!(stored(&t).is_empty());
    // i with p: only that placement.
    let mut t = setup();
    feed(&mut t, &cmd("a=p,i=1,p=4,C=1,q=2", ""));
    feed(&mut t, &cmd("a=d,d=I,i=1,p=4", ""));
    assert_eq!(ids(&t), vec![1, 2, 3]);
    assert_eq!(stored(&t), vec![1, 2, 3], "image 1 still placed");
    // n: newest image with a number.
    let mut t = term(40, 10);
    send_rgba(&mut t, "a=T,I=9,C=1,q=2", 10, 20);
    send_rgba(&mut t, "a=T,I=9,C=1,q=2", 10, 20);
    feed(&mut t, &cmd("a=d,d=N,I=9", ""));
    assert_eq!(t.images().count(), 1);
}

#[test]
fn full_screen_scroll_carries_placements_into_scrollback() {
    let mut t = term(20, 5);
    place(&mut t, 1, 2, 1, 1, 2, 0);
    feed(&mut t, "\x1b[5;1H\n\n");
    let p = placements(&t);
    assert_eq!(p[0].row, -1);
    assert_eq!(t.grid().history_len(), 2);
    // Scrollback eviction deletes it (100 rows of scrollback).
    feed(&mut t, &"\n".repeat(101));
    assert!(placements(&t).is_empty());
    assert!(t.images().next().is_some(), "data kept: id 1 is named");
}

#[test]
fn scroll_regions_move_only_placements_inside_and_clip() {
    let mut t = term(20, 10);
    place(&mut t, 1, 3, 1, 1, 3, 0); // rows 2-4, inside 2..=7
    place(&mut t, 2, 1, 5, 1, 1, 0); // row 0, outside
    place(&mut t, 3, 7, 9, 1, 3, 0); // rows 6-8: straddles the bottom margin
    feed(&mut t, "\x1b[3;8r"); // region rows 2..=7
    feed(&mut t, "\x1b[2S"); // SU 2
    let p = placements(&t);
    let one = p.iter().find(|p| p.image_id == 1).unwrap();
    assert_eq!(
        (one.row, one.clip_top),
        (0, 2),
        "moved up 2, top 2 rows clipped"
    );
    assert_eq!(one.visible_rows(), (2, 3));
    assert_eq!(p.iter().find(|p| p.image_id == 2).unwrap().row, 0);
    assert_eq!(p.iter().find(|p| p.image_id == 3).unwrap().row, 6);
    // Scrolling the rest out deletes it.
    feed(&mut t, "\x1b[1S");
    assert!(placements(&t).iter().all(|p| p.image_id != 1));
    // SD clips at the bottom.
    place(&mut t, 4, 6, 1, 1, 2, 0); // rows 5-6
    feed(&mut t, "\x1b[2T");
    let four = placements(&t)
        .into_iter()
        .find(|p| p.image_id == 4)
        .unwrap();
    assert_eq!((four.row, four.clip_bottom), (7, 1));
    // IL/DL do not move images (spec 7.1).
    feed(&mut t, "\x1b[r\x1b[1;1H\x1b[3L\x1b[2M");
    assert_eq!(
        placements(&t).iter().find(|p| p.image_id == 2).unwrap().row,
        0
    );
}

#[test]
fn top_anchored_region_feeds_scrollback_with_its_placements() {
    let mut t = term(20, 10);
    place(&mut t, 1, 1, 1, 1, 1, 0); // row 0, in the region
    place(&mut t, 2, 9, 1, 1, 1, 0); // row 8, below it
    feed(&mut t, "\x1b[1;5r\x1b[5;1H\n");
    let p = placements(&t);
    assert_eq!(p.iter().find(|p| p.image_id == 1).unwrap().row, -1);
    assert_eq!(p.iter().find(|p| p.image_id == 2).unwrap().row, 8);
}

#[test]
fn horizontal_margins_limit_which_placements_move() {
    let mut t = term(20, 10);
    place(&mut t, 1, 3, 3, 2, 1, 0); // cols 2-3
    place(&mut t, 2, 3, 12, 2, 1, 0); // cols 11-12
    feed(&mut t, "\x1b[?69h\x1b[1;10s\x1b[1S");
    let p = placements(&t);
    assert_eq!(p.iter().find(|p| p.image_id == 1).unwrap().row, 1);
    assert_eq!(p.iter().find(|p| p.image_id == 2).unwrap().row, 2);
}

#[test]
fn erase_rules() {
    let mut t = term(20, 5);
    place(&mut t, 1, 1, 1, 1, 1, 0);
    // EL, ECH, ED 0/1, DCH and rectangle erases leave images alone.
    feed(
        &mut t,
        "\x1b[1;1H\x1b[2K\x1b[5X\x1b[J\x1b[1J\x1b[3P\x1b[1;1;5;5$z",
    );
    assert_eq!(ids(&t), vec![1]);
    // ED 2 clears what is on the screen.
    feed(&mut t, "\x1b[2J");
    assert!(ids(&t).is_empty());
    // ED 3 clears only what is entirely in scrollback.
    place(&mut t, 2, 1, 1, 1, 1, 0);
    place(&mut t, 3, 5, 1, 1, 1, 0);
    feed(&mut t, "\x1b[5;1H\n\n");
    feed(&mut t, "\x1b[3J");
    assert_eq!(ids(&t), vec![3]);
}

#[test]
fn alternate_screen_has_its_own_placements() {
    let mut t = term(20, 5);
    place(&mut t, 1, 1, 1, 1, 1, 0);
    feed(&mut t, "\x1b[?1049h");
    assert!(placements(&t).is_empty());
    assert!(!t.has_image_placements());
    feed(&mut t, &cmd("a=p,i=1,C=1,q=2", ""));
    assert_eq!(ids(&t), vec![1]);
    feed(&mut t, "\x1b[?1049l");
    assert_eq!(ids(&t), vec![1], "primary placement back");
    feed(&mut t, "\x1b[?1049h");
    assert!(
        placements(&t).is_empty(),
        "1049 clears the alternate screen"
    );
    // Scrolling the alternate screen drops placements off the top.
    feed(&mut t, &cmd("a=p,i=1,C=1,q=2", ""));
    feed(&mut t, "\x1b[5;1H\n");
    assert!(placements(&t).is_empty());
}

#[test]
fn reset_clears_images() {
    let mut t = term(20, 5);
    place(&mut t, 1, 1, 1, 1, 1, 0);
    feed(&mut t, &cmd("i=2,f=32,s=1,v=1,m=1", "AA"));
    feed(&mut t, "\x1bc");
    assert!(placements(&t).is_empty());
    assert_eq!(t.images().count(), 0);
    assert!(!t.image_upload_in_progress());
    place(&mut t, 1, 1, 1, 1, 1, 0);
    t.reset();
    assert_eq!(t.images().count(), 0);
    // DECSTR leaves them.
    place(&mut t, 1, 1, 1, 1, 1, 0);
    feed(&mut t, "\x1b[!p");
    assert_eq!(ids(&t), vec![1]);
}

#[test]
fn reflow_keeps_placements_on_their_line() {
    let mut t = term(20, 5);
    feed(&mut t, "0123456789012345\r\n");
    place(&mut t, 1, 2, 4, 1, 1, 0); // row 1, col 3
    feed(&mut t, "\x1b[3;1H");
    t.resize(Size::new(10, 5));
    // Row 0 wrapped into two rows, so the image's line moved down one.
    let p = placements(&t);
    assert_eq!((p[0].row, p[0].col), (2, 3));
    t.resize(Size::new(20, 5));
    let p = placements(&t);
    assert_eq!((p[0].row, p[0].col), (1, 3));
    // Shrinking the height pushes rows (and the placement) into
    // scrollback.
    feed(&mut t, "\x1b[5;1Hx");
    t.resize(Size::new(20, 2));
    assert_eq!(placements(&t)[0].row, -2);
}

#[test]
fn alternate_screen_resize_moves_anchors_with_rows() {
    let mut t = term(20, 6);
    feed(&mut t, "\x1b[?1049h");
    send_rgba(&mut t, "a=T,i=1,C=1,q=2", 10, 20); // row 0
    feed(&mut t, "\x1b[4;1H");
    send_rgba(&mut t, "a=T,i=2,C=1,q=2", 10, 20); // row 3
    feed(&mut t, "\x1b[6;1H");
    t.resize(Size::new(20, 3));
    // Three rows removed from the top: image 1 is gone, image 2 at row 0.
    assert_eq!(ids(&t), vec![2]);
    assert_eq!(placements(&t)[0].row, 0);
}

#[test]
fn eviction_order_and_limits() {
    // Room for exactly two 10x10 images (400 decoded bytes each).
    let mut t = term_with(40, 10, |c| c.limits.images.max_images = 2);
    send_rgba(&mut t, "i=1,q=2", 10, 10);
    place(&mut t, 2, 1, 1, 1, 1, 0);
    decode_all(&mut t);
    send_rgba(&mut t, "i=3,q=2", 10, 10);
    // The unplaced image 1 went first.
    assert_eq!(stored(&t), vec![2, 3]);
    // Next: 3 (unplaced) again, never the one being stored.
    send_rgba(&mut t, "i=4,q=2", 10, 10);
    assert_eq!(stored(&t), vec![2, 4]);
    // Images placed only in scrollback go before visible ones.
    place(&mut t, 4, 10, 1, 1, 1, 0);
    feed(&mut t, "\x1b[10;1H\n\n");
    // Now 2 is in scrollback (row -2... still visible? row 0 - 2 < 0),
    // 4 at row 7 is visible.
    send_rgba(&mut t, "i=5,q=2", 10, 10);
    assert_eq!(stored(&t), vec![4, 5]);

    // An image larger than the whole budget is refused.
    let mut t = term_with(40, 10, |c| c.limits.images.max_memory_bytes = 1 << 20);
    assert_eq!(
        send_rgba_chunked(&mut t, "i=1", 600, 600),
        "\x1b_Gi=1;ENOSPC:out of image memory\x1b\\"
    );
    assert!(t.image_memory_bytes() <= 1 << 20);
}

#[test]
fn placement_limit_drops_the_oldest() {
    let mut t = term_with(40, 10, |c| c.limits.images.max_placements = 3);
    send_rgba(&mut t, "i=1,q=2", 10, 20);
    for row in 1..=5 {
        feed(&mut t, &format!("\x1b[{row};1H"));
        feed(&mut t, &cmd("a=p,i=1,C=1,q=2", ""));
    }
    let rows: Vec<i64> = placements(&t).iter().map(|p| p.row).collect();
    assert_eq!(rows, vec![2, 3, 4]);
}

#[test]
fn z_order_constant_matches_the_documentation() {
    assert_eq!(hermitty_vt_core::term::Z_BELOW_BACKGROUNDS, -1_073_741_824);
}

#[test]
fn generation_tracks_changes() {
    let mut t = term(20, 5);
    let g0 = t.graphics_generation();
    send_rgba(&mut t, "a=T,i=1,q=2", 10, 20);
    let g1 = t.graphics_generation();
    assert!(g1 > g0);
    feed(&mut t, "plain text");
    assert_eq!(t.graphics_generation(), g1);
    decode_all(&mut t);
    assert!(t.graphics_generation() > g1);
}
