//! Admin event handlers.
//!
//! Split into the "new event" form and its incomplete drafts (`create`),
//! the handlers for a saved event (`single`), and the per-occurrence
//! (recurring-series exception) handlers (`occurrences`). The router in
//! `crate::web::portal` resolves every handler through the re-exports
//! below, so the module path `crate::web::portal::admin::events` is
//! unchanged.

mod create;
mod enrollments;
mod form;
mod occurrences;
mod roster;
mod single;

pub use create::*;
pub use enrollments::*;
pub use form::*;
pub use occurrences::*;
pub use roster::*;
pub use single::*;
