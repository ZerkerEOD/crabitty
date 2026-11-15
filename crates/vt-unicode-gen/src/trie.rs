//! A three-level lookup table over the packed classes.
//!
//! `class_of(cp) = CLASSES[LEAF[(MID[(TOP[cp >> (lo + mid)] << mid) + ((cp >> lo) & mid_mask)] << lo) + (cp & lo_mask)]]`
//!
//! Identical leaf and middle blocks are stored once. The block sizes are
//! chosen by exhaustive search for the smallest total, deterministically.

use std::collections::HashMap;

use crate::ucd::CODE_POINTS;

/// A built table.
#[derive(Clone, Debug)]
pub struct Trie {
    /// log2 of the leaf block length.
    pub lo_bits: u32,
    /// log2 of the middle block length.
    pub mid_bits: u32,
    /// Top level: middle block index per `cp >> (lo_bits + mid_bits)`.
    pub top: Vec<u32>,
    /// Middle level: leaf block index.
    pub mid: Vec<u32>,
    /// Leaf level: class index.
    pub leaf: Vec<u8>,
    /// Distinct packed classes.
    pub classes: Vec<u16>,
}

/// Smallest unsigned element width (bytes) able to hold `max`.
pub fn elem_bytes(max: u32) -> usize {
    if max <= 0xFF {
        1
    } else if max <= 0xFFFF {
        2
    } else {
        4
    }
}

impl Trie {
    /// Byte sizes of (top, mid, leaf, classes).
    pub fn sizes(&self) -> (usize, usize, usize, usize) {
        let mid_max = self.top.iter().copied().max().unwrap_or(0);
        let leaf_max = self.mid.iter().copied().max().unwrap_or(0);
        (
            self.top.len() * elem_bytes(mid_max),
            self.mid.len() * elem_bytes(leaf_max),
            self.leaf.len(),
            self.classes.len() * 2,
        )
    }

    /// Total bytes of static data.
    pub fn total_bytes(&self) -> usize {
        let (a, b, c, d) = self.sizes();
        a + b + c + d
    }

    /// Looks a code point up, exactly as the generated code does.
    pub fn get(&self, cp: u32) -> u16 {
        let lo_mask = (1u32 << self.lo_bits) - 1;
        let mid_mask = (1u32 << self.mid_bits) - 1;
        let m = self.top[(cp >> (self.lo_bits + self.mid_bits)) as usize];
        let l = self.mid[((m << self.mid_bits) + ((cp >> self.lo_bits) & mid_mask)) as usize];
        let c = self.leaf[((l << self.lo_bits) + (cp & lo_mask)) as usize];
        self.classes[c as usize]
    }
}

fn dedupe<T: Clone + Eq + std::hash::Hash>(items: &[T], block: usize) -> (Vec<u32>, Vec<T>) {
    let mut seen: HashMap<&[T], u32> = HashMap::new();
    let mut ids = Vec::with_capacity(items.len() / block);
    let mut store = Vec::new();
    for chunk in items.chunks(block) {
        let next = u32::try_from(seen.len()).unwrap_or(u32::MAX);
        let id = *seen.entry(chunk).or_insert_with(|| {
            store.extend_from_slice(chunk);
            next
        });
        ids.push(id);
    }
    (ids, store)
}

fn build_with(class_ids: &[u8], classes: &[u16], lo_bits: u32, mid_bits: u32) -> Trie {
    let (leaf_ids, leaf) = dedupe(class_ids, 1 << lo_bits);
    let (top, mid) = dedupe(&leaf_ids, 1 << mid_bits);
    Trie {
        lo_bits,
        mid_bits,
        top,
        mid,
        leaf,
        classes: classes.to_vec(),
    }
}

/// Builds the smallest table for `values` (one packed class per code point).
pub fn build(values: &[u16]) -> Result<Trie, crate::BoxError> {
    if values.len() != CODE_POINTS {
        return Err("need one value per code point".into());
    }
    // Distinct classes, in order of first appearance (deterministic).
    let mut classes: Vec<u16> = Vec::new();
    let mut index: HashMap<u16, u8> = HashMap::new();
    let mut ids = Vec::with_capacity(values.len());
    for &v in values {
        let id = match index.get(&v) {
            Some(&i) => i,
            None => {
                let i =
                    u8::try_from(classes.len()).map_err(|_| "more than 256 distinct classes")?;
                classes.push(v);
                index.insert(v, i);
                i
            }
        };
        ids.push(id);
    }
    let mut best: Option<Trie> = None;
    for lo_bits in 3..=9 {
        for mid_bits in 2..=8 {
            if lo_bits + mid_bits > 16 {
                continue;
            }
            let t = build_with(&ids, &classes, lo_bits, mid_bits);
            if best
                .as_ref()
                .is_none_or(|b| t.total_bytes() < b.total_bytes())
            {
                best = Some(t);
            }
        }
    }
    let best = best.ok_or("no table built")?;
    for (cp, &v) in values.iter().enumerate() {
        if best.get(cp as u32) != v {
            return Err(format!("table self-check failed at U+{cp:04X}").into());
        }
    }
    Ok(best)
}
