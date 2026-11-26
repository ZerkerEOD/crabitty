//! A bounded pre-scan of a postcard `LayoutDoc`'s split trees.
//!
//! `layout::Node` is recursive and serde's derived decoding recurses once
//! per level, so a hostile 1 MiB `LayoutUpdate` holding a chain of some
//! 300 000 splits would overflow the stack (in decoding, and again in
//! `Drop`) long before `LayoutDoc::validate` could refuse its depth. This
//! scan walks the documented postcard layout of the document without
//! recursion and refuses a tree deeper than `Limits::layout_depth` (the
//! same depth `validate` refuses, root at depth 1) before postcard sees
//! the bytes. Where the bytes are not a well-formed document it stops and
//! lets postcard report the error, so it never refuses what postcard would
//! accept within the depth limit.

use crate::ProtoError;

struct Cur<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cur<'_> {
    fn byte(&mut self) -> Option<u8> {
        let v = *self.b.get(self.i)?;
        self.i += 1;
        Some(v)
    }

    fn varint(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..70).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7F).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    fn skip(&mut self, n: u64) -> Option<()> {
        let n = usize::try_from(n).ok()?;
        let end = self.i.checked_add(n)?;
        (end <= self.b.len()).then(|| self.i = end)
    }

    fn string(&mut self) -> Option<()> {
        let n = self.varint()?;
        self.skip(n)
    }

    fn option(&mut self) -> Option<bool> {
        match self.byte()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

enum Scan {
    Ok,
    TooDeep,
}

/// Checks the trees of the postcard `LayoutDoc` at the start of `doc`.
pub(crate) fn layout_doc(doc: &[u8], max_depth: usize) -> Result<(), ProtoError> {
    let mut c = Cur { b: doc, i: 0 };
    match scan_doc(&mut c, max_depth) {
        Some(Scan::TooDeep) => Err(ProtoError::Layout("tree too deep")),
        _ => Ok(()),
    }
}

/// `Attached { session, client_id, layout, .. }`: two varints first.
pub(crate) fn attached(body: &[u8], max_depth: usize) -> Result<(), ProtoError> {
    let mut c = Cur { b: body, i: 0 };
    if c.varint().is_none() || c.varint().is_none() {
        return Ok(());
    }
    layout_doc(&body[c.i..], max_depth)
}

/// `ControlOpened { control, session, name, rights, layout }`: two
/// varints, a string and one byte first.
pub(crate) fn control_opened(body: &[u8], max_depth: usize) -> Result<(), ProtoError> {
    let mut c = Cur { b: body, i: 0 };
    if c.varint().is_none() || c.varint().is_none() || c.string().is_none() || c.byte().is_none() {
        return Ok(());
    }
    layout_doc(&body[c.i..], max_depth)
}

fn scan_doc(c: &mut Cur<'_>, max_depth: usize) -> Option<Scan> {
    // rev, daemon_now_ms, session, name, cols, rows.
    c.varint()?;
    c.varint()?;
    c.varint()?;
    c.string()?;
    c.varint()?;
    c.varint()?;
    // policy: SizePolicy (Fixed = 3 carries cols, rows).
    if c.varint()? == 3 {
        c.varint()?;
        c.varint()?;
    }
    let tabs = c.varint()?;
    for _ in 0..tabs {
        // id, name.
        c.varint()?;
        if c.option()? {
            c.string()?;
        }
        if let Scan::TooDeep = scan_tree(c, max_depth)? {
            return Some(Scan::TooDeep);
        }
        // focused, zoomed, history, bell, activity, progress.
        c.varint()?;
        if c.option()? {
            c.varint()?;
        }
        let h = c.varint()?;
        for _ in 0..h {
            c.varint()?;
        }
        c.byte()?;
        c.byte()?;
        match c.varint()? {
            1 | 2 | 4 => {
                c.byte()?;
            }
            _ => {}
        }
    }
    // The tray and the facts hold no trees.
    Some(Scan::Ok)
}

fn scan_tree(c: &mut Cur<'_>, max_depth: usize) -> Option<Scan> {
    // Depths of the nodes still to read; pre-order, so the next node read
    // is the one on top.
    let mut pending: Vec<usize> = vec![1];
    while let Some(depth) = pending.pop() {
        if depth > max_depth {
            return Some(Scan::TooDeep);
        }
        match c.varint()? {
            // Leaf(PaneId)
            0 => {
                c.varint()?;
            }
            // Split { axis, ratio_bits, first, second }
            1 => {
                c.varint()?;
                c.varint()?;
                pending.push(depth + 1);
                pending.push(depth + 1);
            }
            _ => return None,
        }
    }
    Some(Scan::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PaneId;
    use crate::intent::Axis;
    use crate::layout::Node;

    fn chain(depth: usize) -> Node {
        let mut n = Node::Leaf(PaneId(0));
        for i in 1..depth {
            n = Node::Split {
                axis: Axis::Vertical,
                ratio_bits: 0.5f32.to_bits(),
                first: Box::new(n),
                second: Box::new(Node::Leaf(PaneId(i as u64))),
            };
        }
        n
    }

    #[test]
    fn agrees_with_validate_on_depth() {
        let l = crate::Limits::default();
        let mut doc = crate::layout::tests_support::doc();
        let b = postcard::to_stdvec(&doc).unwrap();
        assert_eq!(layout_doc(&b, l.layout_depth), Ok(()));
        for depth in [l.layout_depth, l.layout_depth + 1] {
            doc.tabs[0].root = chain(depth);
            let b = postcard::to_stdvec(&doc).unwrap();
            let scan = layout_doc(&b, l.layout_depth);
            assert_eq!(scan.is_ok(), depth <= l.layout_depth, "{depth}");
        }
        // A deep tree in the second tab, after a fixed policy.
        doc.tabs[0].root = Node::Leaf(PaneId(1));
        doc.policy = crate::intent::SizePolicy::Fixed { cols: 10, rows: 5 };
        doc.tabs[1].root = chain(100);
        let b = postcard::to_stdvec(&doc).unwrap();
        assert!(layout_doc(&b, l.layout_depth).is_err());
    }

    #[test]
    fn the_layout_of_a_control_open_answer_is_scanned_too() {
        let l = crate::Limits::default();
        let mut doc = crate::layout::tests_support::doc();
        for (depth, ok) in [(l.layout_depth, true), (l.layout_depth + 1, false)] {
            doc.tabs[0].root = chain(depth);
            let m = crate::msg::ControlMsg::ControlOpened {
                control: 300,
                session: crate::ids::SessionId(70_000),
                name: "a name of some length".into(),
                rights: crate::control::Rights::ALL,
                layout: doc.clone(),
            };
            let mut b = Vec::new();
            let e = crate::codec::kinds::encode_body(&crate::Message::Control(m), &mut b).unwrap();
            assert_eq!(
                control_opened(&b[e.prefix..], l.layout_depth).is_ok(),
                ok,
                "{depth}"
            );
        }
    }

    #[test]
    fn a_hostile_chain_is_refused_without_recursion() {
        // Hand-written postcard: the header of a document, one tab, then a
        // chain of 1 000 000 splits (each `01 00 00`: Split, axis, ratio).
        let mut b = vec![0, 0, 0, 1, b'a', 1, 1, 0, 1, 0, 0];
        for _ in 0..1_000_000 {
            b.extend_from_slice(&[1, 0, 0]);
        }
        assert_eq!(layout_doc(&b, 64), Err(ProtoError::Layout("tree too deep")));
    }
}
