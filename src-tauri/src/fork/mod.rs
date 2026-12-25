//! Fork-only additions.
//!
//! Everything the fork adds lives under this module so upstream files only
//! carry a few one-line call sites. Whenever Handy upstream changes its
//! internals, a conflict here is not possible: upstream never touches this
//! directory.

pub mod adaptive_device;
pub mod pending_paste;
#[cfg(target_os = "windows")]
pub mod win_input;
