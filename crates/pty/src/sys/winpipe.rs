//! Windows: the named pipes of a pane host. The host creates each data
//! pipe itself, with a random name, as the first and only instance, with
//! a DACL for the account alone and remote clients refused; its own ends
//! are overlapped server ends and the pseudoconsole gets synchronous
//! client ends.
//!
//! Not built yet: every call reports "unsupported".

use std::io;
use std::os::windows::io::OwnedHandle;

/// One data pipe of a pane: the server end (overlapped, for the process
/// that shows the pane) and the client end (synchronous, for the
/// pseudoconsole), and the pipe's name.
#[derive(Debug)]
pub struct PipePair {
    /// The server end.
    pub server: OwnedHandle,
    /// The client end.
    pub client: OwnedHandle,
    /// The pipe's name (`\\.\pipe\…`).
    pub name: String,
}

/// Which way a data pipe carries bytes, seen from the pseudoconsole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// The program's input: the pseudoconsole reads the client end.
    Input,
    /// The program's output: the pseudoconsole writes the client end.
    Output,
}

/// Creates one data pipe of a pane.
pub fn pipe_pair(direction: Direction) -> io::Result<PipePair> {
    // r6: P-win fills this
    let _ = direction;
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "pane pipes are not built yet",
    ))
}
