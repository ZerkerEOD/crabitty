//! The phone core: the one library both apps link (`docs/specs/mobile.md`
//! 4, 11; ADR 0134). Kotlin `<ANDROID_PACKAGE>.core`, Swift `MobileCore`.
//!
//! `api` is the fixed UniFFI interface (integration-owned). Each module
//! below belongs to one wave-1 package (spec 23.2) and fills the stubs W0
//! left there; modules meet only through `api::ctx::Ctx` (and its
//! [`api::ctx::Signal`]s), `term::with_focused` and
//! `crabitty_mobile_surface::FrameSource` (spec 11.5, 23.3).
//!
//! | module | package |
//! |---|---|
//! | `hosts` | MHOSTS |
//! | `term` (with `term::surface`) | MTERM |
//! | `input` | MINPUT |
//! | `push` | MPUSH |
//! | `agents` | MAGENTS |
//! | `sync` | MSYNC |

uniffi::setup_scaffolding!();

pub mod api;

// The agents channel's schema, sanitiser and command lines
// (`plugins/agents`), at the crate root because the reused agents-ui model
// (the `agents` module, spec 9) names them `crate::schema` and so on.
#[allow(dead_code)] // the phone starts and resumes nothing itself
#[path = "../../../plugins/agents/src/cmdline.rs"]
mod cmdline;
#[path = "../../../plugins/agents-ui/src/registry.rs"]
mod registry;
#[allow(dead_code)] // the plugin's side of the schema is not used here
#[path = "../../../plugins/agents/src/sanitize.rs"]
mod sanitize;
#[allow(dead_code)]
#[path = "../../../plugins/agents/src/schema.rs"]
mod schema;

mod agents;
mod conn;
mod hosts;
mod input;
mod push;
mod sync;
mod term;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

// The fuzz target bodies (spec 20.1), for `fuzz/` and its replay test.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod fuzz;

pub use api::*;
