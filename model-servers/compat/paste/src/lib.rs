//! Stands in for the unmaintained `paste` crate, which mlx-rs still imports.
//!
//! It re-exports the same macro from `pastey`, the maintained successor. No
//! code of the old crate is here. Remove it when mlx-rs moves on.
#![no_std]
pub use pastey::paste;
