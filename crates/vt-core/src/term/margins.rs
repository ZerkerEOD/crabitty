//! Margins, tab clearing, alignment test and line attributes. Owned by
//! WP-term-b.
//!
//! Sources: VT510 programmer reference (DECSTBM, DECSLRM, DECALN, DECDHL,
//! DECSWL, DECDWL); DEC STD 070; ECMA-48 8.3.154 (TBC); xterm ctlseqs for
//! the `CSI s` choice between DECSLRM and SCOSC.

use super::TermState;
use crate::grid::LineAttr;
use crate::parser::Csi;

impl TermState {
    /// DECALN (`ESC # 8`, VT510): fills the screen with `E` in the default
    /// rendition, resets the top/bottom and left/right margins and moves
    /// the cursor home. Damage becomes full (spec 5).
    pub(super) fn decaln(&mut self) {
        self.margins = self.full_margins();
        let (rows, cols) = (self.rows(), self.cols());
        let line = vec![b'E'; usize::from(cols)];
        let g = self.grid_mut();
        for row in 0..rows {
            let _ = g.write_ascii(row, 0, cols - 1, &line, crate::grid::StyleId::DEFAULT);
            g.set_wrapped(row, false);
        }
        g.mark_full_damage();
        self.last_print = None;
        self.set_pos(0, 0);
    }

    /// DECDHL top/bottom (`ESC # 3` / `ESC # 4`), DECSWL (`ESC # 5`), DECDWL
    /// (`ESC # 6`): the line attribute of the cursor row (DEC STD 070). The
    /// grid blanks the right half when a row becomes double width.
    pub(super) fn line_attr(&mut self, final_byte: u8) {
        let attr = match final_byte {
            b'3' => LineAttr::DoubleHeightTop,
            b'4' => LineAttr::DoubleHeightBottom,
            b'5' => LineAttr::Single,
            b'6' => LineAttr::DoubleWidth,
            _ => return,
        };
        let row = self.cursor.row;
        self.grid_mut().set_line_attr(row, attr);
    }

    /// DECSTBM (`CSI Pt ; Pb r`, VT510): 1-based top and bottom margins;
    /// empty or 0 mean the screen edges, a bottom beyond the screen is
    /// clamped. The region must span at least two lines (Pt < Pb), else the
    /// sequence is ignored. On success the cursor moves home (the top-left
    /// of the margins under DECOM).
    pub(super) fn decstbm(&mut self, csi: &Csi<'_>) {
        let rows = self.rows();
        let top = csi.params.nonzero_or(0, 1);
        let bottom = csi.params.nonzero_or(1, rows).min(rows);
        if top >= bottom {
            return;
        }
        self.margins.top = top - 1;
        self.margins.bottom = bottom - 1;
        self.home();
    }

    /// `CSI Pl ; Pr s`: DECSLRM when DECLRMM (mode 69) is set, otherwise
    /// SCOSC (xterm ctlseqs). DECSLRM (VT510) mirrors DECSTBM for the left
    /// and right margins, including the home move.
    pub(super) fn decslrm_or_scosc(&mut self, csi: &Csi<'_>) {
        if !self.lrmm() {
            // xterm ctlseqs lists SCOSC as `CSI s` without parameters
            // ("available only when DECLRMM is disabled"); with parameters
            // the sequence is neither form and is ignored (as SCORC with
            // parameters is, `cursor.rs`).
            if csi.params.is_empty() {
                self.scosc();
            }
            return;
        }
        // DECSLRM is a VT420 (level 4) function (VT510 DECSCL levels).
        if self.conformance_level < 64 {
            return;
        }
        let cols = self.cols();
        let left = csi.params.nonzero_or(0, 1);
        let right = csi.params.nonzero_or(1, cols).min(cols);
        if left >= right {
            return;
        }
        self.margins.left = left - 1;
        self.margins.right = right - 1;
        self.home();
    }

    /// TBC (`CSI Ps g`, ECMA-48 8.3.154): 0 (default) clears the stop at
    /// the cursor column, 3 clears every stop. The line-tabulation values
    /// (1, 2, 4, 5) and anything else are ignored.
    pub(super) fn tbc(&mut self, csi: &Csi<'_>) {
        match csi.params.get(0).unwrap_or(0) {
            0 => {
                let col = self.cursor.col;
                self.tabs.set(col, false);
            }
            3 => self.tabs.clear_all(),
            _ => {}
        }
    }
}
