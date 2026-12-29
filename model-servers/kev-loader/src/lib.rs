//! Reader for one merged Kev-9B export in MLX's affine 4-bit format.
//!
//! `checkpoint.sha256` names the ten files it accepts, by digest. Every byte
//! is hashed on its way to the caller's [`Stage`], and [`Stage::commit`] runs
//! only after the last digest matched. Weights stay packed. The Python pickle
//! in the head file is never interpreted.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::Path};

mod manifest;
mod mapped;
pub use manifest::Tensor;
pub use mapped::MappedTensor;

/// `sha256sum` lines of the accepted export.
const FILES: &str = include_str!("../checkpoint.sha256");
/// Largest block handed to [`Stage::write`].
const BLOCK: usize = 256 * 1024;
/// Larger than any file of the export.
const FILE_BYTES: u64 = 2 << 30;

/// Where an inference backend collects the export.
///
/// Names and bytes are untrusted until `commit`: keep them private, check
/// shapes, and discard everything on drop.
pub trait Stage {
    type Output;
    /// One block of a tensor, at `offset` bytes from its start.
    fn write(&mut self, tensor: &Tensor, offset: u64, block: &[u8]) -> Result<()>;
    /// Whether whole tensors may arrive through [`Stage::mapped`] instead.
    fn accepts_mapping(&self) -> bool {
        false
    }
    fn mapped(&mut self, tensor: &Tensor, data: MappedTensor) -> Result<()> {
        self.write(tensor, 0, &data)
    }
    /// Called once, after every digest matched.
    fn commit(self) -> Result<Self::Output>;
}

pub struct Checkpoint;

impl Checkpoint {
    /// The fitted temperature stored in the accepted head file.
    pub const TEMPERATURE: f64 = f64::from_bits(0x40018c98599396a9);

    /// What `/healthz` can report: the first half of the manifest's digest.
    pub fn revision() -> String {
        hex(&Sha256::digest(FILES))[..32].to_owned()
    }

    /// Read and verify the export in `dir`.
    ///
    /// # Errors
    ///
    /// A file is missing or is not the accepted one (the error names it), or
    /// the stage refused a tensor.
    pub fn load<S: Stage>(dir: impl AsRef<Path>, mut stage: S) -> Result<S::Output> {
        let dir = dir.as_ref();
        ensure!(
            !dir.join("adapter_config.json").try_exists()?,
            "{} holds an adapter; this reader needs the merged 4-bit export",
            dir.display()
        );
        for line in FILES.lines() {
            let (digest, name) = entry(line)?;
            let path = dir.join(name);
            let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && meta.len() <= FILE_BYTES,
                "{} is not a file of the export",
                path.display()
            );
            if stage.accepts_mapping()
                && name.ends_with(".safetensors")
                && mapped::try_stage(&file, digest, &mut stage)
                    .with_context(|| format!("verifying {}", path.display()))?
            {
                continue;
            }
            stream_file(file, meta.len(), name, digest, &mut stage)
                .with_context(|| format!("verifying {}", path.display()))?;
        }
        stage.commit()
    }
}

/// Split a manifest line into digest and file name.
fn entry(line: &str) -> Result<(&str, &str)> {
    line.split_once("  ").context("invalid manifest")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Hashes what it reads.
struct Hashed<R> {
    inner: R,
    hash: Sha256,
    pos: u64,
}

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(dst)?;
        self.hash.update(&dst[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read> Hashed<R> {
    /// Read up to `end`. Padding and metadata pass through here too, so the
    /// digest covers the whole file.
    fn until(
        &mut self,
        end: u64,
        buf: &mut [u8],
        mut sink: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        ensure!(end >= self.pos, "overlapping data");
        while self.pos < end {
            let n = (end - self.pos).min(buf.len() as u64) as usize;
            self.read_exact(&mut buf[..n])?;
            sink(&buf[..n])?;
        }
        Ok(())
    }
}

/// Read one file forwards, once.
fn stream_file(
    r: impl Read,
    size: u64,
    name: &str,
    digest: &str,
    stage: &mut impl Stage,
) -> Result<()> {
    ensure!(size <= FILE_BYTES, "file exceeds the export's budget");
    let mut input = Hashed {
        inner: r,
        hash: Sha256::new(),
        pos: 0,
    };
    let mut buf = vec![0; BLOCK];
    let tensors = if name.ends_with(".safetensors") {
        manifest::shard(&mut input, size)?
    } else if name == "head.pt" {
        manifest::head()
    } else {
        vec![]
    };
    for t in tensors {
        let end = t.start.checked_add(t.bytes).context("range overflow")?;
        ensure!(end <= size, "truncated tensor");
        input.until(t.start, &mut buf, |_| Ok(()))?;
        let mut offset = 0;
        input.until(end, &mut buf, |data| {
            stage.write(&t, offset, data)?;
            offset += data.len() as u64;
            Ok(())
        })?;
    }
    input.until(size, &mut buf, |_| Ok(()))?;
    ensure!(input.read(&mut [0])? == 0, "file grew during read");
    matches(&input.hash.finalize(), digest)
}

fn matches(actual: &[u8], expected: &str) -> Result<()> {
    let actual = hex(actual);
    ensure!(
        actual == expected,
        "checksum mismatch: expected {expected}, found {actual}"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
