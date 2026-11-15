//! Windows ConPTY (work package P). Allowed to use `unsafe`.
//!
//! Plan (renderer spec section 8.3): two anonymous pipes; the pseudoconsole
//! from the bundled `conpty.dll` (`ConptyCreatePseudoConsole`, loaded with
//! `LoadLibraryExW` by full path from the executable's directory, never
//! through the DLL search path) or else the inbox `CreatePseudoConsole`;
//! then `CreateProcessW` with `STARTUPINFOEXW` and
//! `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, `EXTENDED_STARTUPINFO_PRESENT |
//! CREATE_UNICODE_ENVIRONMENT` and `bInheritHandles = FALSE`. A waiter
//! thread watches the process handle and closes the pseudoconsole after
//! exit so the output pipe reaches EOF.

#![allow(unsafe_code)]

pub(crate) use super::stub::{Child, Control, Reader, Writer, spawn};
