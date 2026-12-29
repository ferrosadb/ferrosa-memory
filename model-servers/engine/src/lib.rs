//! Inference for two small decision models, each owned by one thread.
//!
//! - [`kev`]: calibrated yes/no answers from Kev-9B in 4 bits.
//! - [`qr`]: listwise reranking with QRRanker.
//!
//! The `metal` feature runs them on Apple Silicon through MLX, `cuda` on an
//! NVIDIA GPU under Linux. Kev also runs, slowly, on a CPU. Model files are
//! read from a directory and must match fixed SHA-256 digests. Nothing is
//! downloaded, and there is no fallback from a GPU to another device.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path};
use tokenizers::Tokenizer;

mod error;
pub mod kev;
pub mod qr;
pub use error::Error;

/// Load a tokenizer from bytes whose digest was checked.
fn tokenizer(json: Vec<u8>) -> Result<Tokenizer> {
    tokenizers::from_bytes(json).map_err(|e| anyhow::anyhow!("reading the tokenizer: {e}"))
}

/// Token ids of `text`, with no special tokens added and nothing cut off.
fn encode(tokenizer: &Tokenizer, text: &str) -> Result<Vec<u32>> {
    let options = tokenizers::EncodeOptions::no_specials()
        .without_padding()
        .without_truncation();
    let encodings = tokenizer
        .encode(text, &options)
        .wait()
        .map_err(|e| anyhow::anyhow!("tokenizing: {e}"))?;
    let encoding = encodings.into_iter().next();
    let encoding = encoding.context("the tokenizer returned nothing")?;
    Ok(encoding.ids().to_vec())
}

/// Read a small file and check exactly the bytes returned.
fn verified(path: &Path, expected: &str) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    matches(path, &Sha256::digest(&bytes), expected)?;
    Ok(bytes)
}

/// Check a large file against its digest.
fn verify(path: &Path, expected: &str) -> Result<()> {
    let reading = || format!("reading {}", path.display());
    let mut file = std::fs::File::open(path).with_context(reading)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buffer).with_context(reading)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    matches(path, &hash.finalize(), expected)
}

fn matches(path: &Path, digest: &[u8], expected: &str) -> Result<()> {
    let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    ensure!(
        actual == expected,
        "{} is not the supported file: expected SHA-256 {expected}, found {actual}",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_file_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokenizer.json");
        assert!(format!("{:#}", verify(&path, "00").unwrap_err()).contains("tokenizer.json"));
        std::fs::write(&path, "abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(verified(&path, abc).unwrap(), b"abc");
        assert!(verify(&path, abc).is_ok());
        for error in [
            verify(&path, "00").unwrap_err(),
            verified(&path, "00").unwrap_err(),
        ] {
            let text = error.to_string();
            assert!(
                text.contains("tokenizer.json") && text.contains(abc),
                "{text}"
            );
        }
    }
}
