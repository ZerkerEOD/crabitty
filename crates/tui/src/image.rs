//! Images in the outer terminal (spec 9.7; WP-TUIR): Kitty graphics
//! re-encoding (upload once, place with source rectangles, delete when
//! gone, 16 MiB/s cap) or placeholder cells.
//!
//! The client never forwards a program's graphics commands: it reads the
//! decoded pixels from the pane's mirror and writes its own commands, whose
//! keys are numbers it computed and whose payload is base64 of RGBA pixels
//! (Kitty graphics protocol, sw.kovidgoyal.net/kitty/graphics-protocol:
//! `a=t` transmit, `a=p` put, `a=d` delete, `f=32`, `m=` chunking, `q=2`,
//! source rectangle `x,y,w,h`, cell box `c,r`, `C=1` no cursor movement,
//! `z` z-index).
//!
//! Identity: an uploaded image is keyed by the address of the pixel buffer
//! (`Arc<dyn ImagePixels>`) and the table holds a clone of that `Arc`, so
//! the address cannot be reused by another image while the upload is
//! known.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use hermitty_vt_core::Terminal;
use hermitty_vt_core::graphics::{ImagePixels, PlacementView};

use crate::CellRect;
use crate::PaneId;
use crate::encode::base64;

/// Upload bandwidth cap in bytes per second (spec 9.7).
pub const UPLOAD_BYTES_PER_S: u64 = 16 << 20;

/// Base64 chunk size of an upload (spec 9.7).
pub const CHUNK_BYTES: usize = 4096;

/// First image id of the client's namespace (our choice: far above the
/// small ids programs pick, so the client's images never collide with an
/// image the user's shell left in the outer terminal).
pub const ID_BASE: u32 = 0x4d00_0000;

/// One wanted placement, in outer cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Placement {
    /// Outer column of the top-left cell.
    pub col: u16,
    /// Outer row of the top-left cell.
    pub row: u16,
    /// Columns covered.
    pub cols: u16,
    /// Rows covered.
    pub rows: u16,
    /// Source rectangle in image pixels.
    pub src: [u32; 4],
    /// Z-index.
    pub z: i32,
}

/// The visible part of a pane's placement: rows and columns in the pane's
/// shown grid, and the matching source rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visible {
    /// First shown column in the pane.
    pub col: u16,
    /// First shown row in the pane.
    pub row: u16,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Source rectangle cropped to the visible cells.
    pub src: [u32; 4],
}

/// Crops a placement to a pane `rect` shown `scroll` rows back from the
/// bottom; `None` when nothing of it shows.
#[must_use]
pub fn visible_part(p: &PlacementView, rect: CellRect, scroll: usize) -> Option<Visible> {
    visible_part_at(p, rect, scroll, (0, 0))
}

/// [`visible_part`] of a pane whose `rect` shows its grid from column and
/// row `origin` (a pane clipped on its left or top by the viewport):
/// `col` and `row` of the result are relative to `rect`.
#[must_use]
pub fn visible_part_at(
    p: &PlacementView,
    rect: CellRect,
    scroll: usize,
    origin: (u16, u16),
) -> Option<Visible> {
    if p.cols == 0 || p.rows == 0 {
        return None;
    }
    let shift = i64::try_from(scroll)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::from(origin.1));
    let (top, bottom) = p.visible_rows();
    let top = top.saturating_add(shift).max(0);
    let bottom = bottom.saturating_add(shift).min(i64::from(rect.rows));
    let anchor_col = i64::from(p.col) - i64::from(origin.0);
    let left = anchor_col.max(0);
    let right = (anchor_col + i64::from(p.cols)).min(i64::from(rect.cols));
    if top >= bottom || left >= right {
        return None;
    }
    let anchor_row = p.row.saturating_add(shift);
    let skip_r = (top - anchor_row).max(0) as u64;
    let skip_c = (left - anchor_col) as u64;
    let vis_r = (bottom - top) as u64;
    let vis_c = (right - left) as u64;
    let [sx, sy, sw, sh] = p.src;
    let (cols, rows) = (u64::from(p.cols), u64::from(p.rows));
    let x = u64::from(sx) + skip_c * u64::from(sw) / cols;
    let y = u64::from(sy) + skip_r * u64::from(sh) / rows;
    let w = vis_c * u64::from(sw) / cols;
    let h = vis_r * u64::from(sh) / rows;
    let u = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    Some(Visible {
        col: left as u16,
        row: top as u16,
        cols: vis_c as u16,
        rows: vis_r as u16,
        src: [u(x), u(y), u(w.max(1)), u(h.max(1))],
    })
}

#[derive(Debug)]
struct Uploaded {
    id: u32,
    _pixels: Arc<dyn ImagePixels>,
    used: bool,
}

/// The client's images on the outer terminal.
#[derive(Debug)]
pub struct OuterImages {
    uploaded: HashMap<usize, Uploaded>,
    /// Last frame's placements: (image id, placement id) → where.
    placed: HashMap<(u32, u32), Placement>,
    /// Placement ids by (pane, placement sequence).
    pids: HashMap<(PaneId, u64), u32>,
    wanted: HashMap<(u32, u32), Placement>,
    next_id: u32,
    next_pid: u32,
    tokens: i64,
    refilled: Option<Instant>,
    cmds: Vec<u8>,
}

impl Default for OuterImages {
    fn default() -> Self {
        Self {
            uploaded: HashMap::new(),
            placed: HashMap::new(),
            pids: HashMap::new(),
            wanted: HashMap::new(),
            next_id: ID_BASE,
            next_pid: 1,
            tokens: UPLOAD_BYTES_PER_S as i64,
            refilled: None,
            cmds: Vec::new(),
        }
    }
}

/// Converts premultiplied RGBA (the engine's format) to straight RGBA
/// (Kitty's `f=32`).
fn unpremultiply(px: &[u8], out: &mut Vec<u8>) {
    out.reserve(px.len());
    for p in px.as_chunks::<4>().0 {
        let a = u32::from(p[3]);
        if a == 0 || a == 255 {
            out.extend_from_slice(if a == 0 { &[0, 0, 0, 0] } else { p });
        } else {
            for &c in &p[..3] {
                out.push(((u32::from(c) * 255 + a / 2) / a).min(255) as u8);
            }
            out.push(p[3]);
        }
    }
}

fn kv(out: &mut Vec<u8>, k: &str, v: impl std::fmt::Display) {
    use std::io::Write;
    if out.last().is_some_and(|&b| b != b'G') {
        out.push(b',');
    }
    let _ = write!(out, "{k}={v}");
}

impl OuterImages {
    /// Starts a frame at `now` (refills the upload budget).
    pub fn begin(&mut self, now: Instant) {
        if let Some(t) = self.refilled {
            let dt = now.saturating_duration_since(t).as_micros();
            let add = (dt * u128::from(UPLOAD_BYTES_PER_S) / 1_000_000) as i64;
            self.tokens = (self.tokens.saturating_add(add)).min(UPLOAD_BYTES_PER_S as i64);
        }
        self.refilled = Some(now);
        self.wanted.clear();
        self.cmds.clear();
        for u in self.uploaded.values_mut() {
            u.used = false;
        }
    }

    /// Asks for a placement of `p` from `pane`, whose engine is `term`
    /// (shown at `rect`, `scroll` rows back). Returns `false` when the
    /// image cannot show yet (pixels not decoded, or its upload waits for
    /// the bandwidth cap): the caller draws the placeholder.
    pub fn want(
        &mut self,
        pane: PaneId,
        term: &Terminal,
        p: &PlacementView,
        rect: CellRect,
        scroll: usize,
        origin: (u16, u16),
    ) -> bool {
        let Some(vis) = visible_part_at(p, rect, scroll, origin) else {
            return true;
        };
        let Some(px) = term.image_pixels(p.image) else {
            return false;
        };
        let key = Arc::as_ptr(px).cast::<u8>() as usize;
        let id = if let Some(u) = self.uploaded.get_mut(&key) {
            u.used = true;
            u.id
        } else {
            let (w, h) = (px.width(), px.height());
            let rgba = px.rgba();
            let need = usize::try_from(u64::from(w) * u64::from(h) * 4).unwrap_or(usize::MAX);
            if w == 0 || h == 0 || rgba.len() != need {
                return false;
            }
            let cost = (need as i64 / 3 + 1) * 4;
            if self.tokens <= 0 {
                return false;
            }
            self.tokens -= cost;
            let id = self.alloc_id();
            self.upload(id, w, h, rgba);
            self.uploaded.insert(
                key,
                Uploaded {
                    id,
                    _pixels: Arc::clone(px),
                    used: true,
                },
            );
            id
        };
        let pid = *self.pids.entry((pane, p.seq)).or_insert_with(|| {
            let v = self.next_pid;
            self.next_pid = self.next_pid.checked_add(1).unwrap_or(1);
            v
        });
        self.wanted.insert(
            (id, pid),
            Placement {
                col: rect.x.saturating_add(vis.col),
                row: rect.y.saturating_add(vis.row),
                cols: vis.cols,
                rows: vis.rows,
                src: vis.src,
                z: p.z,
            },
        );
        true
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(ID_BASE);
        id
    }

    fn upload(&mut self, id: u32, w: u32, h: u32, rgba: &[u8]) {
        let mut straight = Vec::new();
        unpremultiply(rgba, &mut straight);
        let mut b64 = Vec::with_capacity(straight.len() / 3 * 4 + 4);
        base64(&straight, &mut b64);
        let chunks: Vec<&[u8]> = b64.chunks(CHUNK_BYTES).collect();
        let n = chunks.len();
        for (i, c) in chunks.into_iter().enumerate() {
            self.cmds.extend_from_slice(b"\x1b_G");
            if i == 0 {
                kv(&mut self.cmds, "a", "t");
                kv(&mut self.cmds, "f", 32);
                kv(&mut self.cmds, "t", "d");
                kv(&mut self.cmds, "s", w);
                kv(&mut self.cmds, "v", h);
                kv(&mut self.cmds, "i", id);
                kv(&mut self.cmds, "q", 2);
            }
            kv(&mut self.cmds, "m", u8::from(i + 1 < n));
            self.cmds.push(b';');
            self.cmds.extend_from_slice(c);
            self.cmds.extend_from_slice(b"\x1b\\");
        }
    }

    /// Ends the frame: the commands that bring the outer terminal's images
    /// to what [`want`](Self::want) asked for, appended to `out`. They move
    /// the cursor.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.cmds);
        let mut gone: Vec<(u32, u32)> = self
            .placed
            .keys()
            .filter(|k| !self.wanted.contains_key(k))
            .copied()
            .collect();
        gone.sort_unstable();
        for (id, pid) in gone {
            out.extend_from_slice(b"\x1b_G");
            kv(out, "a", "d");
            kv(out, "d", "i");
            kv(out, "i", id);
            kv(out, "p", pid);
            kv(out, "q", 2);
            out.extend_from_slice(b"\x1b\\");
        }
        let mut wanted: Vec<(&(u32, u32), &Placement)> = self.wanted.iter().collect();
        wanted.sort_unstable_by_key(|(k, _)| **k);
        for (&(id, pid), pl) in wanted {
            if self.placed.get(&(id, pid)) == Some(pl) {
                continue;
            }
            out.extend_from_slice(format!("\x1b[{};{}H", pl.row + 1, pl.col + 1).as_bytes());
            out.extend_from_slice(b"\x1b_G");
            kv(out, "a", "p");
            kv(out, "i", id);
            kv(out, "p", pid);
            kv(out, "x", pl.src[0]);
            kv(out, "y", pl.src[1]);
            kv(out, "w", pl.src[2]);
            kv(out, "h", pl.src[3]);
            kv(out, "c", pl.cols);
            kv(out, "r", pl.rows);
            kv(out, "C", 1);
            kv(out, "z", pl.z);
            kv(out, "q", 2);
            out.extend_from_slice(b"\x1b\\");
        }
        self.placed = std::mem::take(&mut self.wanted);
        // Images no longer shown are deleted with their data (spec 9.7).
        let mut dead: Vec<(usize, u32)> = self
            .uploaded
            .iter()
            .filter(|(_, u)| !u.used)
            .map(|(k, u)| (*k, u.id))
            .collect();
        dead.sort_unstable_by_key(|d| d.1);
        for (k, id) in dead {
            self.uploaded.remove(&k);
            out.extend_from_slice(b"\x1b_G");
            kv(out, "a", "d");
            kv(out, "d", "I");
            kv(out, "i", id);
            kv(out, "q", 2);
            out.extend_from_slice(b"\x1b\\");
        }
        let live: std::collections::HashSet<u32> = self.placed.keys().map(|k| k.1).collect();
        self.pids.retain(|_, pid| live.contains(pid));
    }

    /// Forgets placements (after a full repaint, which may clear them): the
    /// next frame places every image again.
    pub fn replace_all(&mut self, out: &mut Vec<u8>) {
        for &(id, pid) in self.placed.keys() {
            out.extend_from_slice(b"\x1b_G");
            kv(out, "a", "d");
            kv(out, "d", "i");
            kv(out, "i", id);
            kv(out, "p", pid);
            kv(out, "q", 2);
            out.extend_from_slice(b"\x1b\\");
        }
        self.placed.clear();
    }

    /// Deletes every image the client uploaded (detach, `prefix r`).
    pub fn clear(&mut self, out: &mut Vec<u8>) {
        let mut ids: Vec<u32> = self.uploaded.values().map(|u| u.id).collect();
        ids.sort_unstable();
        for id in ids {
            out.extend_from_slice(b"\x1b_G");
            kv(out, "a", "d");
            kv(out, "d", "I");
            kv(out, "i", id);
            kv(out, "q", 2);
            out.extend_from_slice(b"\x1b\\");
        }
        self.uploaded.clear();
        self.placed.clear();
        self.pids.clear();
    }

    /// Images uploaded and still known.
    #[must_use]
    pub fn uploaded_count(&self) -> usize {
        self.uploaded.len()
    }
}
