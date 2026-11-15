//! The only module of this crate allowed to use `unsafe`.
//!
//! Every `glow::HasContext` method is an `unsafe fn`: the caller must
//! guarantee that the context is current on this thread, that object names
//! belong to that context, and that pointers and lengths passed to uploads
//! describe valid memory. Work package G wraps each GL call it needs in a
//! safe function here, with a `// SAFETY:` comment stating which of those
//! conditions the caller (the backend, called only from the shell's render
//! callback) upholds. The rest of the crate stays `unsafe` free.

#![allow(unsafe_code)]
