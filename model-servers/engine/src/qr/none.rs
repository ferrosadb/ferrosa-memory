//! Stands in when the build has no GPU backend. `load` always fails.
use anyhow::{Result, bail};
use std::path::PathBuf;

pub(super) const NAME: &str = "none";

/// Cannot exist.
pub(super) enum Backend {}

impl Backend {
    pub(super) fn load(shards: &[PathBuf]) -> Result<Self> {
        bail!("no GPU backend for {} model files", shards.len())
    }

    pub(super) fn attention(&self, _: &[u32], _: usize) -> Result<Vec<f32>> {
        match *self {}
    }
}
