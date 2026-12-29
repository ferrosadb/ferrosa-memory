//! Stands in for the abandoned `fxhash` crate.
//!
//! `ptr_hash`, which the tokenizer uses, takes only this type from it, for two
//! optional hash aliases. The hashes differ from the original's: never store
//! them.
pub use rustc_hash::FxHasher as FxHasher64;
