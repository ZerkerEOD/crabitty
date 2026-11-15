//! The only module of this crate allowed to use `unsafe` (renderer spec
//! section 15). Win32 and COM calls through `windows` 0.62.2 are unsafe
//! functions; each wrapper here states in a `// SAFETY:` comment which
//! handle validity, thread (UI thread, COM STA) and buffer-length
//! conditions it relies on. Keeping all FFI in one module also confines the
//! later `windows` 0.100 migration to one file (ADR 0110).

#![allow(unsafe_code)]
