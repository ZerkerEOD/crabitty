//! The Repositories plugin (internal spec `repositories.md`): one program,
//! two roles.
//!
//! - [`model`]: what the reading side gives the screen (shared by both).
//! - The reading side: [`settings`], [`store`] and the modules it uses
//!   ([`scan`], [`others`], [`product`]).
//! - The screen: [`screen`] (the guardian, the loop, drawing, keys,
//!   opening things).
//! - The plugin part: [`part`] (started by the plugin host).

#![forbid(unsafe_code)]

pub mod model;
pub mod others;
pub mod part;
pub mod product;
pub mod scan;
pub mod screen;
pub mod settings;
pub mod store;

#[doc(hidden)]
pub mod fuzz;

/// The plugin's id (the manifest's `id`, the settings table's name).
pub const PLUGIN_ID: &str = "io.zerkersec.repositories";
/// The plugin's version (the manifest's `version`).
pub const VERSION: &str = "0.1.0";
/// The first argument that selects the screen role.
pub const SCREEN_WORD: &str = "screen";
/// The exit code with which the screen asks its guardian to run a program
/// on the clean terminal and start the screen again ("here").
pub const EXIT_RUN_HERE: u8 = 75;
