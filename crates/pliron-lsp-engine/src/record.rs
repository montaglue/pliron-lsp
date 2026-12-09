//! Parsing a document while recording what was parsed where (operations,
//! names, types, attributes, keywords, regions), recovering from errors.
//!
//! Older plirons do this with pliron-lsp's instrumentation patch
//! (`pliron::lsp`). A pliron with `ParseListener` reports parse events
//! itself: the bundle enables `pliron_listener` and the engine records the
//! events and recovers from errors on its own ([`listener`]), with the same
//! events and errors as the patch.

#[cfg(not(feature = "pliron_listener"))]
pub(crate) use pliron::lsp::{Event, RecordOptions, parse_recorded};

#[cfg(feature = "pliron_listener")]
mod listener;
#[cfg(feature = "pliron_listener")]
pub(crate) use listener::{Event, RecordOptions, parse_recorded};
