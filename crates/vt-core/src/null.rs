//! The empty engine used to prove that the conformance rig runs and fails.

use crate::{CellState, CursorState, Engine, Mode, Screen, Size};

/// An engine that accepts every byte and does nothing with it.
///
/// It always reports a blank grid of its current size, the cursor at the home
/// position, the primary screen, no known modes and no replies. It exists so
/// the conformance harness can run end to end before the real engine does; it
/// is expected to fail almost every conformance case.
#[derive(Clone, Debug)]
pub struct NullEngine {
    size: Size,
    bytes_fed: u64,
}

impl NullEngine {
    /// Creates a null engine of the given size. A zero dimension is raised to 1.
    pub fn new(size: Size) -> Self {
        Self {
            size: clamp(size),
            bytes_fed: 0,
        }
    }

    /// Total number of bytes fed since creation or the last reset.
    pub fn bytes_fed(&self) -> u64 {
        self.bytes_fed
    }
}

fn clamp(size: Size) -> Size {
    Size::new(size.cols.max(1), size.rows.max(1))
}

impl Engine for NullEngine {
    fn name(&self) -> &str {
        "null"
    }

    fn reset(&mut self) {
        self.bytes_fed = 0;
    }

    fn resize(&mut self, size: Size) {
        self.size = clamp(size);
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.bytes_fed = self.bytes_fed.saturating_add(bytes.len() as u64);
    }

    fn at_ground(&self) -> bool {
        true
    }

    fn take_replies(&mut self) -> Vec<u8> {
        Vec::new()
    }

    fn size(&self) -> Size {
        self.size
    }

    fn cursor(&self) -> CursorState {
        CursorState {
            col: 0,
            row: 0,
            pending_wrap: false,
            visible: true,
        }
    }

    fn active_screen(&self) -> Screen {
        Screen::Primary
    }

    fn mode(&self, _mode: Mode) -> Option<bool> {
        None
    }

    fn cell(&self, row: u16, col: u16) -> Option<CellState> {
        (row < self.size.rows && col < self.size.cols).then(CellState::blank)
    }

    fn row_wrapped(&self, row: u16) -> Option<bool> {
        (row < self.size.rows).then_some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_any_bytes_and_stays_blank() {
        let mut e = NullEngine::new(Size::new(10, 3));
        e.feed(b"hello\r\n\x1b[31mred\xff\xfe\x1b[");
        assert_eq!(e.bytes_fed(), 19);
        assert!(e.at_ground());
        assert_eq!(e.cell(0, 0), Some(CellState::blank()));
        assert_eq!(e.cell(3, 0), None);
        assert_eq!(e.cell(0, 10), None);
        assert_eq!(e.cursor().col, 0);
        assert!(e.take_replies().is_empty());
        assert_eq!(e.mode(Mode::Dec(25)), None);
    }

    #[test]
    fn resize_and_reset() {
        let mut e = NullEngine::new(Size::new(0, 0));
        assert_eq!(e.size(), Size::new(1, 1));
        e.resize(Size::new(80, 24));
        assert_eq!(e.size(), Size::new(80, 24));
        e.feed(b"x");
        e.reset();
        assert_eq!(e.bytes_fed(), 0);
        assert_eq!(e.size(), Size::new(80, 24));
    }

    #[test]
    fn is_object_safe() {
        let e: Box<dyn Engine> = Box::new(NullEngine::new(Size::new(2, 2)));
        assert_eq!(e.name(), "null");
    }
}
