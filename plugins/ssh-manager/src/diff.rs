//! A line diff for the review panel (owner spec 5.7: "Never rewrites a
//! hand-edited file without showing a diff"). Unified format with three
//! lines of context. Edits change few lines, so the common prefix and
//! suffix are stripped first and the middle is compared with a bounded
//! longest-common-subsequence table; beyond the bound the middle is shown
//! as one replacement (still correct, just less precise).

/// Most cells of the LCS table (middle lines × middle lines).
pub const MAX_CELLS: usize = 4_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Keep,
    Del,
    Add,
}

fn split(b: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(b)
        .split_inclusive('\n')
        .map(|l| {
            l.trim_end_matches('\n')
                .trim_end_matches('\r')
                .chars()
                .map(|c| {
                    if c.is_control() && c != '\t' {
                        '\u{fffd}'
                    } else {
                        c
                    }
                })
                .collect()
        })
        .collect()
}

/// A unified diff of `old` and `new` under `path`; empty when equal.
pub fn unified(path: &str, old: &[u8], new: &[u8]) -> String {
    if old == new {
        return String::new();
    }
    let a = split(old);
    let b = split(new);
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf]
    {
        suf += 1;
    }
    let am = &a[pre..a.len() - suf];
    let bm = &b[pre..b.len() - suf];
    let mut ops: Vec<Op> = vec![Op::Keep; pre];
    if am.len().saturating_mul(bm.len()) <= MAX_CELLS {
        // LCS lengths from the end.
        let w = bm.len() + 1;
        let mut t = vec![0u32; (am.len() + 1) * w];
        for i in (0..am.len()).rev() {
            for j in (0..bm.len()).rev() {
                t[i * w + j] = if am[i] == bm[j] {
                    t[(i + 1) * w + j + 1] + 1
                } else {
                    t[(i + 1) * w + j].max(t[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < am.len() || j < bm.len() {
            if i < am.len() && j < bm.len() && am[i] == bm[j] {
                ops.push(Op::Keep);
                i += 1;
                j += 1;
            } else if j < bm.len() && (i == am.len() || t[i * w + j + 1] > t[(i + 1) * w + j]) {
                ops.push(Op::Add);
                j += 1;
            } else {
                ops.push(Op::Del);
                i += 1;
            }
        }
    } else {
        ops.extend(std::iter::repeat_n(Op::Del, am.len()));
        ops.extend(std::iter::repeat_n(Op::Add, bm.len()));
    }
    ops.extend(std::iter::repeat_n(Op::Keep, suf));

    // Walk the ops, emitting hunks with 3 lines of context.
    let mut out = format!("--- {path}\n+++ {path} (new)\n");
    let n = ops.len();
    let changed: Vec<usize> = (0..n).filter(|&k| ops[k] != Op::Keep).collect();
    let mut k = 0;
    while k < changed.len() {
        let start = changed[k].saturating_sub(3);
        let mut end = changed[k];
        while k < changed.len() && changed[k] <= end + 7 {
            end = changed[k];
            k += 1;
        }
        let end = (end + 4).min(n);
        // Line numbers at `start`.
        let (mut ai, mut bi) = (0, 0);
        for op in &ops[..start] {
            match op {
                Op::Keep => {
                    ai += 1;
                    bi += 1;
                }
                Op::Del => ai += 1,
                Op::Add => bi += 1,
            }
        }
        let alen = ops[start..end].iter().filter(|o| **o != Op::Add).count();
        let blen = ops[start..end].iter().filter(|o| **o != Op::Del).count();
        out.push_str(&format!(
            "@@ -{},{alen} +{},{blen} @@\n",
            ai + usize::from(alen > 0),
            bi + usize::from(blen > 0)
        ));
        for op in &ops[start..end] {
            match op {
                Op::Keep => {
                    out.push_str(&format!(" {}\n", a[ai]));
                    ai += 1;
                    bi += 1;
                }
                Op::Del => {
                    out.push_str(&format!("-{}\n", a[ai]));
                    ai += 1;
                }
                Op::Add => {
                    out.push_str(&format!("+{}\n", b[bi]));
                    bi += 1;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_only_changes_with_context() {
        let old = b"a\nb\nc\nd\ne\nf\ng\nh\ni\n";
        let new = b"a\nb\nc\nd\nE\nf\ng\nh\ni\nj\n";
        let d = unified("x", old, new);
        assert_eq!(
            d,
            "--- x\n+++ x (new)\n@@ -2,8 +2,9 @@\n b\n c\n d\n-e\n+E\n f\n g\n h\n i\n+j\n"
        );
        assert_eq!(unified("x", old, old), "");
        let d = unified("x", b"", b"Host a\n");
        assert!(d.contains("+Host a"));
        // Huge inputs fall back without the table.
        let big_a: Vec<u8> = (0..3000)
            .flat_map(|i| format!("a{i}\n").into_bytes())
            .collect();
        let big_b: Vec<u8> = (0..3000)
            .flat_map(|i| format!("b{i}\n").into_bytes())
            .collect();
        assert!(unified("x", &big_a, &big_b).lines().count() > 6000);
        let d = unified("x", b"x\x1b[2Jy\n", b"z\n");
        assert!(!d.contains('\x1b'));
    }
}
