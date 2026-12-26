//! A frame that another full-screen program fills with its own cells and
//! flushes to the terminal through this crate's minimal-update writer.
//!
//! The in-terminal client draws session mirrors through the compositor;
//! this module is the same writer for a program that has no mirrors (the
//! Repositories screen). r10: screen fills this.
