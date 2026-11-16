//! Layout strings to split trees (spec 11.2): n-ary rows and columns become
//! right-nested binary splits whose ratios reproduce tmux's cell sizes
//! exactly. Layout strings are hand-written from the format's published
//! description (checksums invented; not verified by this crate).

use hermitty_tmux_cc::layout::{Cell, CellKind, MAX_LAYOUT_DEPTH, MAX_LAYOUT_PANES};
use hermitty_tmux_cc::{Layout, LayoutParseError, TreeSpec, Unrepresentable, layout_to_tree};

/// Lays a tree out in cells exactly as `hermitty-core`'s
/// `SplitTree::layout` does with `LayoutParams { divider: 1, cell: (1, 1),
/// .. }` (spec 5.3; `crates/core/src/layout.rs`, `split_rects` and
/// `first_extent`): the first child gets `round(ratio * (len - 1))` cells,
/// the divider one, the second the rest. Minimum clamping is left out; the
/// panes here are at least `MIN_CELLS`.
fn lay_out(t: &TreeSpec, x: u32, y: u32, w: u32, h: u32, out: &mut Vec<(u32, [u32; 4])>) {
    match t {
        TreeSpec::Pane { id, .. } => out.push((*id, [x, y, w, h])),
        TreeSpec::Split {
            horizontal,
            ratio,
            first,
            second,
        } => {
            let len = if *horizontal { w } else { h };
            let avail = len - 1;
            let want = f64::from(ratio.clamp(0.0, 1.0)) * f64::from(avail);
            let a = want.round() as u32;
            let b = avail - a;
            if *horizontal {
                lay_out(first, x, y, a, h, out);
                lay_out(second, x + a + 1, y, b, h, out);
            } else {
                lay_out(first, x, y, w, a, out);
                lay_out(second, x, y + a + 1, w, b, out);
            }
        }
    }
}

fn tmux_cells(l: &Layout) -> Vec<(u32, [u32; 4])> {
    fn walk(c: &Cell, out: &mut Vec<(u32, [u32; 4])>) {
        match &c.kind {
            CellKind::Pane(id) => {
                out.push((*id, [c.x.into(), c.y.into(), c.cols.into(), c.rows.into()]))
            }
            CellKind::Row(k) | CellKind::Column(k) => k.iter().for_each(|c| walk(c, out)),
        }
    }
    let mut v = Vec::new();
    walk(&l.root, &mut v);
    v
}

fn assert_exact(s: &str) {
    let l = Layout::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    let t = l.to_tree().unwrap_or_else(|e| panic!("{s}: {e}"));
    let mut got = Vec::new();
    let r = &l.root;
    lay_out(
        &t,
        r.x.into(),
        r.y.into(),
        r.cols.into(),
        r.rows.into(),
        &mut got,
    );
    assert_eq!(got, tmux_cells(&l), "{s}");
    // Pane sizes are carried unchanged as well.
    fn sizes(t: &TreeSpec, out: &mut Vec<(u32, u16, u16)>) {
        match t {
            TreeSpec::Pane { id, cols, rows } => out.push((*id, *cols, *rows)),
            TreeSpec::Split {
                first,
                second,
                ratio,
                ..
            } => {
                assert!(*ratio > 0.0 && *ratio < 1.0);
                sizes(first, out);
                sizes(second, out);
            }
        }
    }
    let mut s2 = Vec::new();
    sizes(&t, &mut s2);
    assert_eq!(s2, l.panes());
}

#[test]
fn single_pane() {
    let t = layout_to_tree("a1f0,80x24,0,0,3").unwrap();
    assert_eq!(
        t,
        TreeSpec::Pane {
            id: 3,
            cols: 80,
            rows: 24
        }
    );
    assert_eq!(Layout::parse("a1f0,80x24,0,0,3").unwrap().checksum, 0xa1f0);
}

#[test]
fn two_side_by_side() {
    let t = layout_to_tree("b25d,80x24,0,0{40x24,0,0,1,39x24,41,0,2}").unwrap();
    let TreeSpec::Split {
        horizontal,
        ratio,
        first,
        second,
    } = t
    else {
        panic!()
    };
    assert!(horizontal);
    assert!((ratio - 40.0 / 79.0).abs() < 1e-6);
    assert_eq!(
        *first,
        TreeSpec::Pane {
            id: 1,
            cols: 40,
            rows: 24
        }
    );
    assert_eq!(
        *second,
        TreeSpec::Pane {
            id: 2,
            cols: 39,
            rows: 24
        }
    );
}

#[test]
fn three_stacked_become_right_nested() {
    let s = "0000,80x24,0,0[80x8,0,0,1,80x7,0,9,2,80x7,0,17,3]";
    let t = layout_to_tree(s).unwrap();
    let TreeSpec::Split {
        horizontal: false,
        second,
        ..
    } = &t
    else {
        panic!("{t:?}")
    };
    assert!(matches!(
        **second,
        TreeSpec::Split {
            horizontal: false,
            ..
        }
    ));
    assert_exact(s);
}

#[test]
fn nested_and_uneven_layouts_are_exact() {
    for s in [
        "ffff,120x40,0,0{60x40,0,0[60x20,0,0,1,60x19,0,21,2],59x40,61,0,3}",
        "1234,200x50,0,0{20x50,0,0,1,20x50,21,0,2,20x50,42,0,3,20x50,63,0,4,20x50,84,0,5,95x50,105,0,6}",
        "1234,9999x9999,0,0[9999x1,0,0,7,9999x9997,0,2,8]",
        "abcd,4x5,0,0{2x5,0,0,1,1x5,3,0,2}",
        "beef,81x25,0,0[81x12,0,0{40x12,0,0,1,40x12,41,0,2},81x12,0,13{20x12,0,13,3,60x12,21,13[60x6,21,13,4,60x5,21,20,5]}]",
    ] {
        assert_exact(s);
    }
}

/// Random valid layouts (deterministic xorshift): every one converts
/// exactly.
#[test]
fn generated_layouts_are_exact() {
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % u64::from(n)) as u32
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn make(r: &mut Rng, x: u32, y: u32, w: u32, h: u32, depth: u32, id: &mut u32, s: &mut String) {
        s.push_str(&format!("{w}x{h},{x},{y}"));
        let horizontal = r.next(2) == 0;
        let len = if horizontal { w } else { h };
        let max_kids = ((len + 1) / 3).min(6); // each child at least 2 cells
        if depth > 4 || max_kids < 2 || r.next(3) == 0 {
            *id += 1;
            s.push_str(&format!(",{id}"));
            return;
        }
        let n = 2 + r.next(max_kids - 1);
        // Split `len - (n - 1)` cells into n parts of at least 2.
        let mut parts = vec![2u32; n as usize];
        let mut left = len - (n - 1) - 2 * n;
        while left > 0 {
            let i = r.next(n) as usize;
            let add = 1 + r.next(left);
            parts[i] += add;
            left -= add;
        }
        s.push(if horizontal { '{' } else { '[' });
        let mut pos = if horizontal { x } else { y };
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            if horizontal {
                make(r, pos, y, *p, h, depth + 1, id, s);
            } else {
                make(r, x, pos, w, *p, depth + 1, id, s);
            }
            pos += p + 1;
        }
        s.push(if horizontal { '}' } else { ']' });
    }
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..3000 {
        let w = 4 + r.next(400);
        let h = 2 + r.next(200);
        let mut s = String::from("0000,");
        let mut id = 0;
        make(&mut r, 0, 0, w, h, 0, &mut id, &mut s);
        assert_exact(&s);
    }
}

#[test]
fn malformed_layouts() {
    for s in [
        "",
        "80x24,0,0,1",
        "zzzz,80x24,0,0,1",
        "abcd;80x24,0,0,1",
        "abcd,80x24,0,0",
        "abcd,80x24,0,0,",
        "abcd,80x24,0,0,1,",
        "abcd,80x24,0,0,1x",
        "abcd,0x24,0,0,1",
        "abcd,80x0,0,0,1",
        "abcd,10001x24,0,0,1",
        "abcd,80x24,0,0,99999999999",
        "abcd,80x24,0,0{40x24,0,0,1,39x24,41,0,2]",
        "abcd,80x24,0,0{40x24,0,0,1,39x24,41,0,2",
        "abcd,80x24,0,0{}",
        "abcd,80x24,0,0{40x24,0,0,1,39x24,41,0,1}",
        "abcd,80x24,0,0,1 trailing",
        "abcd,-80x24,0,0,1",
    ] {
        assert!(
            matches!(Layout::parse(s), Err(LayoutParseError::Malformed(_))),
            "{s:?}"
        );
    }
}

#[test]
fn geometry_we_cannot_reproduce_is_refused() {
    for s in [
        // Two-cell gap between siblings.
        "abcd,80x24,0,0{40x24,0,0,1,38x24,42,0,2}",
        // Children do not fill the parent.
        "abcd,80x24,0,0{40x24,0,0,1,30x24,41,0,2}",
        // A child shorter than its row.
        "abcd,80x24,0,0{40x24,0,0,1,39x20,41,0,2}",
        // A child offset across the axis.
        "abcd,80x24,0,0{40x24,0,0,1,39x24,41,1,2}",
        // Overlap.
        "abcd,80x24,0,0{40x24,0,0,1,40x24,40,0,2}",
    ] {
        assert!(
            matches!(layout_to_tree(s), Err(LayoutParseError::Unrepresentable(_))),
            "{s:?}"
        );
    }
}

#[test]
fn panes_below_our_minimum_are_reported() {
    let l = Layout::parse("abcd,5x3,0,0{1x3,0,0,1,3x3,2,0,2}").unwrap();
    assert!(
        l.to_tree().is_ok(),
        "tmux decides sizes; the tree still forms"
    );
    assert_eq!(
        l.unrepresentable((2, 1)),
        vec![Unrepresentable::BelowMinimum { pane: 1 }]
    );
    let l = Layout::parse("abcd,80x24,0,0,1").unwrap();
    assert!(l.unrepresentable((2, 1)).is_empty());
}

#[test]
fn single_child_container_collapses() {
    assert_eq!(
        layout_to_tree("abcd,80x24,0,0{80x24,0,0,5}").unwrap(),
        TreeSpec::Pane {
            id: 5,
            cols: 80,
            rows: 24
        }
    );
}

#[test]
fn huge_layouts_are_bounded() {
    // Too deep: refused before the stack is at risk.
    let mut s = String::from("abcd,");
    for _ in 0..=MAX_LAYOUT_DEPTH + 1 {
        s.push_str("80x24,0,0{");
    }
    s.push_str("80x24,0,0,1");
    for _ in 0..=MAX_LAYOUT_DEPTH + 1 {
        s.push('}');
    }
    assert_eq!(
        Layout::parse(&s),
        Err(LayoutParseError::Malformed("layout too deep"))
    );

    // Very deep nesting far beyond the limit does not overflow the stack.
    let deep = format!("abcd,{}", "80x24,0,0{".repeat(5000));
    assert!(Layout::parse(&deep).is_err());

    // Too many panes.
    let n = MAX_LAYOUT_PANES + 1;
    let w = 2 * n + (n - 1);
    let mut s = format!("abcd,{w}x1,0,0{{");
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("2x1,{},0,{i}", i * 3));
    }
    s.push('}');
    assert!(matches!(
        Layout::parse(&s),
        Err(LayoutParseError::Malformed(_))
    ));

    // Too long.
    let long = format!(
        "abcd,80x24,0,0,{}",
        "1".repeat(hermitty_tmux_cc::layout::MAX_LAYOUT_LEN)
    );
    assert_eq!(
        Layout::parse(&long),
        Err(LayoutParseError::Malformed("layout too long"))
    );

    // The most panes accepted, in one row, still convert exactly.
    let n = MAX_LAYOUT_PANES;
    let w = 2 * n + (n - 1);
    let mut s = format!("abcd,{w}x3,0,0{{");
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("2x3,{},0,{i}", i * 3));
    }
    s.push('}');
    assert_exact(&s);
}
