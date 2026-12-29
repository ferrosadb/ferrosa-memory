//! Check a local export: `cargo run --release -p kev-loader --example verify -- DIR`.
//!
//! Beyond the file digests it compares the four head tensors with digests taken
//! from the extracted archive members, which proves the fixed offsets.
use anyhow::{Context, Result, ensure};
use kev_loader::{Checkpoint, Stage, Tensor};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const HEAD: [(&str, &str); 4] = [
    (
        "head.q.weight",
        "c035873c5b8e2e997efae521aa5908e02030c2d32024ded2b3d8484fc8663f1b",
    ),
    (
        "head.q.bias",
        "189decddd15a3bfda4baa94d797574ca8099003a045743415940b362c66492a5",
    ),
    (
        "head.k.weight",
        "8ed200da670e34e5aac80be3638965372da38c9495a5f16139ada53a753875db",
    ),
    (
        "head.k.bias",
        "7f48996bdad57746cc32ca04dc346f83194f543462ba9b217e6d1935a409605d",
    ),
];

#[derive(Default)]
struct Audit {
    heads: BTreeMap<String, Sha256>,
    tensors: usize,
    bytes: u64,
}

impl Stage for Audit {
    type Output = Self;
    fn write(&mut self, t: &Tensor, offset: u64, block: &[u8]) -> Result<()> {
        self.tensors += usize::from(offset == 0);
        self.bytes += block.len() as u64;
        if t.name.starts_with("head.") {
            self.heads.entry(t.name.clone()).or_default().update(block);
        }
        Ok(())
    }
    fn commit(self) -> Result<Self> {
        Ok(self)
    }
}

fn main() -> Result<()> {
    let dir = std::env::args_os().nth(1).context("usage: verify DIR")?;
    let mut audit = Checkpoint::load(dir, Audit::default())?;
    for (name, expected) in HEAD {
        let hash = audit.heads.remove(name).context(name)?.finalize();
        let actual: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        ensure!(actual == expected, "{name} is not at its fixed offset");
    }
    ensure!(
        audit.tensors == 931 && audit.bytes == 5_046_438_400,
        "the export is incomplete"
    );
    println!("verified {} tensors, {} bytes", audit.tensors, audit.bytes);
    Ok(())
}
