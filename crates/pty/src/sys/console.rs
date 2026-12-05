//! Windows: the console this process runs in, for the in-terminal client:
//! save and restore its modes, turn on the virtual-terminal input and
//! output modes, and read its size.
//!
//! Not built yet: every call reports "unsupported".

use std::io;

/// The input and output modes of the console, as saved before the client
/// changed them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleModes {
    /// The input handle's mode.
    pub input: u32,
    /// The output handle's mode.
    pub output: u32,
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "the console is not handled on this system yet",
    )
}

/// The console's modes now.
pub fn save() -> io::Result<ConsoleModes> {
    // r6: T fills this
    Err(unsupported())
}

/// Puts back modes [`save`] read.
pub fn restore(modes: &ConsoleModes) -> io::Result<()> {
    // r6: T fills this
    let _ = modes;
    Err(unsupported())
}

/// Turns on virtual-terminal input and output processing and turns off
/// line input and echo, so that keys arrive as the bytes a terminal sends.
pub fn enable_vt() -> io::Result<()> {
    // r6: T fills this
    Err(unsupported())
}

/// The console window's size in cells: columns, rows.
pub fn size() -> io::Result<(u16, u16)> {
    // r6: T fills this
    Err(unsupported())
}
