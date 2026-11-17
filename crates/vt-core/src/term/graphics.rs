//! The executor side of inline images (Kitty graphics protocol): APC `G`
//! dispatch, transmissions, puts, deletes, queries, responses, and the
//! hooks other handlers call (scrolls, clears, screen switches, resize).
//! Rules: `docs/specs/inline-images.md`.

use std::fmt::Write as _;
use std::sync::Arc;

use super::TermState;
use crate::graphics::codec::{Base64Error, png_size};
use crate::graphics::command::Command;
use crate::graphics::{
    Deferred, Graphics, Image, ImageData, ImageFormat, ImagePixels, Placement, Upload,
};
use crate::grid::Screen;
use crate::grid::ops::{ReflowMark, Region};

/// Cell size assumed while the embedder has not reported one (our choice;
/// inline-images spec 5).
pub(crate) const FALLBACK_CELL: (u16, u16) = (8, 16);

/// Largest footprint in cells, per dimension (spec 5, item 4).
const MAX_FOOTPRINT: u32 = 4096;

/// Z-index below which images go under non-default cell backgrounds
/// (protocol page: "below INT32_MIN/2").
pub const Z_BELOW_BACKGROUNDS: i32 = i32::MIN / 2;

/// What a command needs for its response.
#[derive(Clone, Copy, Debug)]
struct ReplyTo {
    id: u32,
    number: u32,
    placement: u32,
    quiet: u32,
}

impl ReplyTo {
    fn of(c: &Command) -> Self {
        Self {
            id: c.id,
            number: c.number,
            placement: c.placement,
            quiet: c.quiet,
        }
    }
}

impl TermState {
    fn screen_slot(&self) -> usize {
        usize::from(self.active == Screen::Alternate)
    }

    /// Queues a graphics response (spec 3.1): only for commands naming an
    /// image, filtered by the quiet level.
    fn graphics_reply(&mut self, to: ReplyTo, message: &str) {
        if to.id == 0 && to.number == 0 {
            return;
        }
        let ok = message == "OK";
        if (ok && to.quiet >= 1) || to.quiet >= 2 {
            return;
        }
        let mut s = String::with_capacity(32 + message.len());
        s.push_str("\x1b_G");
        let mut sep = "";
        if to.id != 0 {
            let _ = write!(s, "i={}", to.id);
            sep = ",";
        }
        if to.number != 0 {
            let _ = write!(s, "{sep}I={}", to.number);
            sep = ",";
        }
        if to.placement != 0 {
            let _ = write!(s, "{sep}p={}", to.placement);
        }
        s.push(';');
        s.push_str(message);
        s.push_str("\x1b\\");
        self.reply(s.as_bytes());
    }

    /// Entry point: the payload of an APC string that starts with `G`
    /// (the `G` removed).
    pub(super) fn graphics_apc(&mut self, body: &[u8]) {
        let (control, data) = match body.iter().position(|&b| b == b';') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &[][..]),
        };
        let cmd = Command::parse(control);
        if self.graphics.upload.is_some() {
            if cmd.is_continuation() {
                self.graphics_continue(&cmd, data);
                return;
            }
            let feature_query = cmd.action == b'q' && cmd.has(b'e');
            let standalone_query = cmd.action == b'q' && !cmd.more;
            if !feature_query && !standalone_query {
                // Documented for deletes; our choice for anything else
                // (spec 4.2).
                self.graphics.upload = None;
            }
        }
        if cmd.invalid {
            self.graphics_reply(ReplyTo::of(&cmd), "EINVAL:malformed command");
            return;
        }
        if cmd.id != 0 && cmd.number != 0 {
            self.graphics_reply(ReplyTo::of(&cmd), "EINVAL:i and I cannot be used together");
            return;
        }
        match cmd.action {
            b'q' if cmd.has(b'e') => self.graphics_feature_query(&cmd),
            b't' | b'T' | b'q' => self.graphics_transmit(cmd, control, data),
            b'p' => self.graphics_put(&cmd),
            b'd' => self.graphics_delete(&cmd),
            b'f' | b'a' | b'c' => {
                self.graphics_reply(ReplyTo::of(&cmd), "EINVAL:animation is not supported");
            }
            _ => self.graphics_reply(ReplyTo::of(&cmd), "EINVAL:unknown action"),
        }
    }

    /// Checks shared by puts and transmit-and-display: features this
    /// engine does not implement (spec 13).
    fn placement_unsupported(cmd: &Command) -> Option<&'static str> {
        if cmd.unicode != 0 {
            return Some("EINVAL:unicode placeholders are not supported");
        }
        if cmd.parent_image != 0 || cmd.parent_placement != 0 || cmd.has(b'H') || cmd.has(b'V') {
            return Some("EINVAL:relative placements are not supported");
        }
        None
    }

    fn graphics_transmit(&mut self, cmd: Command, control: &[u8], data: &[u8]) {
        let to = ReplyTo::of(&cmd);
        if cmd.medium != b'd' {
            // Refused by design (spec 1): the payload names a file or a
            // memory object and is never interpreted.
            self.graphics_reply(to, "EINVAL:transmission medium not supported");
            return;
        }
        let format = match cmd.format {
            24 => ImageFormat::Rgb,
            32 => ImageFormat::Rgba,
            100 => ImageFormat::Png,
            _ => {
                self.graphics_reply(to, "EINVAL:unsupported format");
                return;
            }
        };
        match cmd.compression {
            0 => {}
            b'z' if format != ImageFormat::Png => {}
            b'z' => {
                self.graphics_reply(to, "EINVAL:compressed PNG data is not supported");
                return;
            }
            _ => {
                self.graphics_reply(to, "EINVAL:unsupported compression");
                return;
            }
        }
        if cmd.action == b'T'
            && let Some(e) = Self::placement_unsupported(&cmd)
        {
            self.graphics_reply(to, e);
            return;
        }
        if format != ImageFormat::Png {
            if cmd.width == 0 || cmd.height == 0 {
                self.graphics_reply(to, "EINVAL:width and height are required");
                return;
            }
            if let Some(e) = self.check_size(cmd.width, cmd.height) {
                self.graphics_reply(to, e);
                return;
            }
        }
        let more = cmd.more;
        let up = Upload {
            control: control.to_vec(),
            cmd,
            b64: crate::graphics::codec::Base64Stream::default(),
            bytes: Vec::new(),
            error: None,
        };
        if more {
            self.graphics.upload = Some(up);
            self.graphics_continue(&Command::parse(b"m=1"), data);
        } else {
            let mut up = up;
            self.upload_feed(&mut up, data);
            self.graphics_finish(up);
        }
    }

    fn check_size(&self, w: u32, h: u32) -> Option<&'static str> {
        let l = &self.config.limits.images;
        if w > l.max_dimension || h > l.max_dimension || u64::from(w) * u64::from(h) > l.max_pixels
        {
            return Some("EFBIG:image too large");
        }
        None
    }

    fn upload_feed(&self, up: &mut Upload, data: &[u8]) {
        if up.error.is_some() {
            return;
        }
        let limit = self.config.limits.images.max_payload_bytes;
        match up.b64.feed(data, &mut up.bytes, limit) {
            Ok(()) => {}
            Err(Base64Error::Invalid) => {
                up.error = Some("EINVAL:invalid base64 data");
                up.bytes = Vec::new();
            }
            Err(Base64Error::TooLarge) => {
                up.error = Some("EFBIG:image data too large");
                up.bytes = Vec::new();
            }
        }
    }

    /// A chunk of the transmission in progress.
    fn graphics_continue(&mut self, chunk: &Command, data: &[u8]) {
        let Some(mut up) = self.graphics.upload.take() else {
            return;
        };
        if chunk.has(b'q') {
            up.cmd.quiet = chunk.quiet;
        }
        self.upload_feed(&mut up, data);
        if chunk.more {
            self.graphics.upload = Some(up);
        } else {
            self.graphics_finish(up);
        }
    }

    /// The last chunk arrived: validate, store, place, answer.
    fn graphics_finish(&mut self, mut up: Upload) {
        let limit = self.config.limits.images.max_payload_bytes;
        if up.error.is_none() {
            match up.b64.finish(&mut up.bytes, limit) {
                Ok(()) => {}
                Err(Base64Error::Invalid) => up.error = Some("EINVAL:invalid base64 data"),
                Err(Base64Error::TooLarge) => up.error = Some("EFBIG:image data too large"),
            }
        }
        let cmd = up.cmd;
        let to = ReplyTo::of(&cmd);
        if let Some(e) = up.error {
            self.graphics_reply(to, e);
            return;
        }
        let (format, zlib) = match cmd.format {
            24 => (ImageFormat::Rgb, cmd.compression == b'z'),
            100 => (ImageFormat::Png, false),
            _ => (ImageFormat::Rgba, cmd.compression == b'z'),
        };
        let mut bytes = up.bytes;
        let (w, h) = match format {
            ImageFormat::Png => match png_size(&bytes) {
                Some(s) => s,
                None => {
                    self.graphics_reply(to, "EBADPNG:invalid PNG header");
                    return;
                }
            },
            _ => (cmd.width, cmd.height),
        };
        if let Some(e) = self.check_size(w, h) {
            self.graphics_reply(to, e);
            return;
        }
        let immediate = format != ImageFormat::Png && !zlib;
        if immediate {
            let bpp: u64 = if format == ImageFormat::Rgb { 3 } else { 4 };
            let need = u64::from(w) * u64::from(h) * bpp;
            if (bytes.len() as u64) < need {
                self.graphics_reply(to, "ENODATA:insufficient image data");
                return;
            }
            bytes.truncate(need as usize);
        }
        if cmd.action == b'q' {
            self.graphics_reply(to, "OK");
            return;
        }
        // Store.
        let limits = self.config.limits.images;
        let mut id = cmd.id;
        if let Some(old) = self.graphics.by_id(id) {
            self.graphics.remove_image(old);
        }
        if cmd.number != 0 {
            id = self.graphics.free_id();
        }
        // Fixed for the image's life (remote-sessions spec 6.5).
        let cost = Image::charge_for(w, h, bytes.len() as u64);
        let rows = self.rows();
        let slot = self.screen_slot();
        if !self.graphics.make_room(cost, &limits, slot, rows) {
            self.graphics_reply(to, "ENOSPC:out of image memory");
            return;
        }
        self.graphics.next_key += 1;
        let key = self.graphics.next_key;
        self.graphics.tick += 1;
        let to = ReplyTo { id, ..to };
        self.graphics.images.insert(
            key,
            Image {
                id,
                number: cmd.number,
                width: w,
                height: h,
                data: ImageData::Pending {
                    format,
                    zlib,
                    bytes: Arc::from(bytes),
                    queued: false,
                },
                last_use: self.graphics.tick,
                deferred: None,
                charge: cost,
            },
        );
        self.graphics.generation += 1;
        if cmd.action == b'T'
            && let Err(e) = self.place_image(key, &cmd)
        {
            self.graphics_reply(to, e);
            self.graphics.collect_unplaced(&[]);
            return;
        }
        if immediate {
            self.graphics_reply(to, "OK");
        } else if let Some(img) = self.graphics.images.get_mut(&key) {
            img.deferred = Some(Deferred {
                id: to.id,
                number: to.number,
                placement: to.placement,
                quiet: to.quiet,
            });
        }
        self.graphics.collect_unplaced(&[]);
    }

    fn graphics_put(&mut self, cmd: &Command) {
        let to = ReplyTo::of(cmd);
        if let Some(e) = Self::placement_unsupported(cmd) {
            self.graphics_reply(to, e);
            return;
        }
        let key = if cmd.number != 0 {
            self.graphics.by_number(cmd.number)
        } else {
            self.graphics.by_id(cmd.id)
        };
        let Some(key) = key else {
            let msg = if cmd.id == 0 && cmd.number == 0 {
                "EINVAL:no image id"
            } else {
                "ENOENT:image not found"
            };
            self.graphics_reply(to, msg);
            return;
        };
        let id = self.graphics.images.get(&key).map_or(0, |i| i.id);
        let to = ReplyTo { id, ..to };
        match self.place_image(key, cmd) {
            Ok(()) => self.graphics_reply(to, "OK"),
            Err(e) => self.graphics_reply(to, e),
        }
    }

    /// Creates a placement of image `key` at the cursor (spec 5) and moves
    /// the cursor by the policy.
    fn place_image(&mut self, key: u64, cmd: &Command) -> Result<(), &'static str> {
        let Some(img) = self.graphics.images.get(&key) else {
            return Err("ENOENT:image not found");
        };
        let (iw, ih, image_id) = (img.width, img.height, img.id);
        // 1. Source rectangle.
        if cmd.x >= iw || cmd.y >= ih {
            return Err("EINVAL:source rectangle outside the image");
        }
        let sw = if cmd.w == 0 {
            iw - cmd.x
        } else {
            cmd.w.min(iw - cmd.x)
        };
        let sh = if cmd.h == 0 {
            ih - cmd.y
        } else {
            cmd.h.min(ih - cmd.y)
        };
        // 2. Cell size and offsets.
        let (cw, ch) = match self.config.cell_pixels {
            (0, _) | (_, 0) => FALLBACK_CELL,
            c => c,
        };
        let (cwu, chu) = (u64::from(cw), u64::from(ch));
        let ox = u64::from(cmd.cell_x.min(u32::from(cw) - 1));
        let oy = u64::from(cmd.cell_y.min(u32::from(ch) - 1));
        // 3. Size.
        let (swu, shu) = (u64::from(sw), u64::from(sh));
        let cols_req = u64::from(cmd.cols.min(MAX_FOOTPRINT));
        let rows_req = u64::from(cmd.rows.min(MAX_FOOTPRINT));
        let rdiv = |a: u64, b: u64| (a + b / 2) / b.max(1);
        let (dx, dy, dw, dh) = match (cols_req, rows_req) {
            (0, 0) => (0, 0, swu, shu),
            (c, 0) => {
                let dw = c * cwu;
                (0, 0, dw, rdiv(dw * shu, swu).max(1))
            }
            (0, r) => {
                let dh = r * chu;
                (0, 0, rdiv(dh * swu, shu).max(1), dh)
            }
            (c, r) => {
                let (bw, bh) = (c * cwu, r * chu);
                // Fit inside the box, keeping the aspect ratio, centred.
                let (dw, dh) = if bw * shu <= bh * swu {
                    (bw, rdiv(bw * shu, swu).max(1))
                } else {
                    (rdiv(bh * swu, shu).max(1), bh)
                };
                ((bw - dw.min(bw)) / 2, (bh - dh.min(bh)) / 2, dw, dh)
            }
        };
        // 4. Footprint.
        let cols = if cols_req > 0 {
            cols_req
        } else {
            (ox + dw).div_ceil(cwu)
        }
        .clamp(1, u64::from(MAX_FOOTPRINT)) as u16;
        let rows = if rows_req > 0 {
            rows_req
        } else {
            (oy + dh).div_ceil(chu)
        }
        .clamp(1, u64::from(MAX_FOOTPRINT)) as u16;
        let clamp32 = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        let slot = self.screen_slot();
        if !self.graphics.has_placements(slot) {
            // The screen's row counter is only kept while it has
            // placements; any value works for the first one.
            self.graphics.top_abs[slot] = 0;
        }
        self.graphics.seq += 1;
        let p = Placement {
            image: key,
            id: if image_id == 0 { 0 } else { cmd.placement },
            abs_row: self.graphics.top_abs[slot] + i64::from(self.cursor.row),
            col: self.cursor.col,
            cols,
            rows,
            clip_top: 0,
            clip_bottom: 0,
            dest: [clamp32(ox + dx), clamp32(oy + dy), clamp32(dw), clamp32(dh)],
            cell: (cw, ch),
            src: [cmd.x, cmd.y, sw, sh],
            z: cmd.z,
            seq: self.graphics.seq,
        };
        let limit = self.config.limits.images.max_placements;
        self.graphics.add_placement(slot, p, image_id, limit);
        self.graphics.touch(key);
        // 6. Cursor.
        if cmd.cursor_policy != 1 {
            for _ in 0..rows {
                self.index();
            }
            let r = self.region();
            let right = if self.in_hmargins(&r) {
                r.right
            } else {
                self.cols() - 1
            };
            let col = self.cursor.col.saturating_add(cols).min(right);
            let row = self.cursor.row;
            self.set_pos(row, col);
        }
        Ok(())
    }

    fn graphics_delete(&mut self, cmd: &Command) {
        let free = cmd.delete.is_ascii_uppercase();
        let slot = self.screen_slot();
        let (crow, ccol) = (i64::from(self.cursor.row), u32::from(self.cursor.col));
        let rows = i64::from(self.rows());
        let hits_cell = |p: &Placement, (a, b): (i64, i64), row: i64, col: u32| {
            let (l, r) = p.cols_range();
            a <= row && row < b && l <= col && col < r
        };
        // 1-based cell coordinates from x and y.
        let x_col = cmd.x.max(1) - 1;
        let y = i64::from(cmd.y.max(1)) - 1;
        let keys_of = |g: &Graphics, by_number: bool| -> Vec<u64> {
            if by_number {
                g.by_number(cmd.number).into_iter().collect()
            } else {
                g.images
                    .iter()
                    .filter(|(_, i)| cmd.id != 0 && i.id == cmd.id)
                    .map(|(k, _)| *k)
                    .collect()
            }
        };
        match cmd.delete.to_ascii_lowercase() {
            b'a' => self
                .graphics
                .delete_where(slot, free, |_, (a, b)| b > 0 && a < rows),
            b'i' | b'n' => {
                let keys = keys_of(&self.graphics, cmd.delete.eq_ignore_ascii_case(&b'n'));
                let pid = cmd.placement;
                // By image: every screen holds placements of it.
                for s in 0..2 {
                    self.graphics.delete_where(s, false, |p, _| {
                        keys.contains(&p.image) && (pid == 0 || p.id == pid)
                    });
                }
                if free {
                    self.graphics.collect_unplaced(&keys);
                }
            }
            b'c' => self
                .graphics
                .delete_where(slot, free, |p, r| hits_cell(p, r, crow, ccol)),
            b'p' => self
                .graphics
                .delete_where(slot, free, |p, r| hits_cell(p, r, y, x_col)),
            b'q' => {
                let z = cmd.z;
                self.graphics
                    .delete_where(slot, free, |p, r| p.z == z && hits_cell(p, r, y, x_col));
            }
            b'r' => {
                let (lo, hi) = (cmd.x, cmd.y);
                let ids: Vec<(u64, u32)> = self
                    .graphics
                    .images
                    .iter()
                    .map(|(k, i)| (*k, i.id))
                    .collect();
                let keys: Vec<u64> = ids
                    .iter()
                    .filter(|(_, id)| *id != 0 && lo <= *id && *id <= hi)
                    .map(|(k, _)| *k)
                    .collect();
                for s in 0..2 {
                    self.graphics
                        .delete_where(s, false, |p, _| keys.contains(&p.image));
                }
                if free {
                    self.graphics.collect_unplaced(&keys);
                }
            }
            b'x' => self.graphics.delete_where(slot, free, |p, _| {
                let (l, r) = p.cols_range();
                l <= x_col && x_col < r
            }),
            b'y' => self
                .graphics
                .delete_where(slot, free, |_, (a, b)| a <= y && y < b),
            b'z' => {
                let z = cmd.z;
                self.graphics.delete_where(slot, free, |p, _| p.z == z);
            }
            // f/F: no animation frames exist. Anything else: ignored.
            _ => {}
        }
    }

    /// Feature query (spec 4.4): the reply lists `e` and every key of the
    /// query with a non-default value this engine supports for the action.
    fn graphics_feature_query(&mut self, cmd: &Command) {
        if cmd.id == 0 {
            return;
        }
        let mut s = format!("\x1b_Gi={}", cmd.id);
        let mut keys = String::new();
        let mut add = |k: char, v: &dyn std::fmt::Display| {
            let _ = write!(keys, ",{k}={v}");
        };
        let transmit = matches!(cmd.feature, b't' | b'T' | b'q');
        let put = matches!(cmd.feature, b'T' | b'p');
        let delete = cmd.feature == b'd';
        if transmit {
            if cmd.has(b'f') && matches!(cmd.format, 24 | 32 | 100) && cmd.format != 32 {
                add('f', &cmd.format);
            }
            if cmd.has(b't') && cmd.medium == b'd' {
                // `d` is the default: not reported.
            }
            if cmd.has(b'o') && cmd.compression == b'z' {
                add('o', &'z');
            }
            if cmd.has(b's') && cmd.width != 0 {
                add('s', &cmd.width);
            }
            if cmd.has(b'v') && cmd.height != 0 {
                add('v', &cmd.height);
            }
        }
        if put {
            for (k, v) in [
                ('x', cmd.x),
                ('y', cmd.y),
                ('w', cmd.w),
                ('h', cmd.h),
                ('X', cmd.cell_x),
                ('Y', cmd.cell_y),
                ('c', cmd.cols),
                ('r', cmd.rows),
                ('p', cmd.placement),
            ] {
                if cmd.has(k as u8) && v != 0 {
                    add(k, &v);
                }
            }
            if cmd.has(b'C') && cmd.cursor_policy == 1 {
                add('C', &1);
            }
            if cmd.has(b'z') && cmd.z != 0 {
                add('z', &cmd.z);
            }
        }
        if delete {
            if cmd.has(b'd') && cmd.delete != b'a' && b"AiInNcCpPqQrRxXyYzZ".contains(&cmd.delete) {
                add('d', &(cmd.delete as char));
            }
            for (k, v) in [('x', cmd.x), ('y', cmd.y), ('p', cmd.placement)] {
                if cmd.has(k as u8) && v != 0 {
                    add(k, &v);
                }
            }
            if cmd.has(b'z') && cmd.z != 0 {
                add('z', &cmd.z);
            }
        }
        if transmit || put || delete {
            let _ = write!(s, ",e={}", cmd.feature as char);
            s.push_str(&keys);
        }
        if cmd.quiet >= 1 {
            return;
        }
        s.push_str(";OK\x1b\\");
        self.reply(s.as_bytes());
    }

    // ------------------------------------------------------------- hooks

    /// Scrolls `r` up by `n` (IND at the bottom margin, SU) and moves the
    /// placements with it (spec 7.1).
    pub(super) fn scroll_up_with_images(&mut self, r: Region, n: u16) {
        let st = self.erase_style_id();
        self.grid_mut().scroll_up(r, n, st);
        let slot = self.screen_slot();
        if !self.graphics.has_placements(slot) {
            return;
        }
        let (rows, cols) = (self.rows(), self.cols());
        let bottom = r.bottom.min(rows - 1);
        let n = n.min(bottom.saturating_sub(r.top) + 1);
        let full_width = r.left == 0 && r.right + 1 >= cols;
        let full = full_width && r.top == 0 && bottom == rows - 1;
        let history = full_width && r.top == 0 && self.active == Screen::Primary;
        let hist = self.grid().logical_history_len();
        self.graphics.scroll_up(
            slot,
            (r.top, bottom, r.left, r.right.min(cols - 1)),
            n,
            full,
            history,
            hist,
        );
    }

    /// Scrolls `r` down by `n` (RI at the top margin, SD).
    pub(super) fn scroll_down_with_images(&mut self, r: Region, n: u16) {
        let st = self.erase_style_id();
        self.grid_mut().scroll_down(r, n, st);
        let slot = self.screen_slot();
        if !self.graphics.has_placements(slot) {
            return;
        }
        let (rows, cols) = (self.rows(), self.cols());
        let bottom = r.bottom.min(rows - 1);
        let n = n.min(bottom.saturating_sub(r.top) + 1);
        self.graphics
            .scroll_down(slot, (r.top, bottom, r.left, r.right.min(cols - 1)), n);
    }

    /// ED 2 / DECCOLM: placements intersecting the active area go.
    pub(super) fn images_clear_visible(&mut self) {
        let slot = self.screen_slot();
        if !self.graphics.has_placements(slot) {
            return;
        }
        let rows = i64::from(self.rows());
        self.graphics
            .delete_where(slot, false, |_, (a, b)| b > 0 && a < rows);
    }

    /// ED 3: placements lying entirely in scrollback go.
    pub(super) fn images_clear_history(&mut self) {
        let slot = self.screen_slot();
        if self.graphics.has_placements(slot) {
            self.graphics.delete_where(slot, false, |_, (_, b)| b <= 0);
        }
    }

    /// Clearing the alternate screen (1049 entry, 1047/1049 exit with
    /// clear) removes its placements.
    pub(super) fn images_clear_alternate(&mut self) {
        if self.graphics.has_placements(1) {
            self.graphics.delete_where(1, false, |_, _| true);
        }
    }

    /// Placement anchors as reflow marks for one screen.
    pub(super) fn image_marks(&self, slot: usize) -> Vec<ReflowMark> {
        let top = self.graphics.top_abs[slot];
        self.graphics.placements[slot]
            .iter()
            .map(|p| ReflowMark {
                row: p.abs_row - top,
                col: p.col,
                alive: true,
            })
            .collect()
    }

    /// Applies remapped anchors after a resize (spec 7.3).
    pub(super) fn apply_image_marks(&mut self, slot: usize, marks: &[ReflowMark]) {
        if marks.is_empty() {
            return;
        }
        let top = self.graphics.top_abs[slot];
        let mut i = 0;
        self.graphics.placements[slot].retain_mut(|p| {
            let m = marks[i];
            i += 1;
            p.abs_row = top + m.row;
            p.col = m.col;
            // Rows clipped by an earlier region scroll stay clipped: the
            // text they covered scrolled away.
            m.alive
        });
        self.graphics.generation += 1;
        self.graphics.collect_unplaced(&[]);
    }

    // ------------------------------------------------------ embedder API

    pub(super) fn finish_decode(
        &mut self,
        key: u64,
        result: Result<Arc<dyn ImagePixels>, crate::graphics::DecodeError>,
    ) {
        let Some(img) = self.graphics.images.get_mut(&key) else {
            return;
        };
        if !matches!(img.data, ImageData::Pending { .. }) {
            return;
        }
        let result = result.and_then(|px| {
            let want = u64::from(img.width) * u64::from(img.height) * 4;
            if px.width() == img.width
                && px.height() == img.height
                && px.rgba().len() as u64 == want
            {
                Ok(px)
            } else {
                Err(crate::graphics::DecodeError::Corrupt)
            }
        });
        let deferred = img.deferred.take();
        let message = match result {
            Ok(px) => {
                img.data = ImageData::Ready(px);
                "OK"
            }
            Err(e) => {
                img.data = ImageData::Failed;
                e.response_text()
            }
        };
        self.graphics.generation += 1;
        if let Some(d) = deferred {
            self.graphics_reply(
                ReplyTo {
                    id: d.id,
                    number: d.number,
                    placement: d.placement,
                    quiet: d.quiet,
                },
                message,
            );
        }
    }
}

impl crate::graphics::DecodeError {
    pub(crate) fn response_text(self) -> &'static str {
        match self {
            Self::Corrupt => "EBADPNG:corrupt image data",
            Self::Short => "ENODATA:insufficient image data",
            Self::TooLarge => "EFBIG:image too large",
            Self::NoMemory => "ENOSPC:out of image memory",
        }
    }
}
