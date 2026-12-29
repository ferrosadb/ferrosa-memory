//! QRRanker: rank all documents of a request in one pass.
//!
//! The model reads the documents and then the query. A document's score is the
//! attention that sixteen chosen heads pay to it from the query's tokens, so
//! scores compare only within one request. The head list and the prompt are
//! published with the model.
use crate::Error;
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use tokenizers::Tokenizer;

#[cfg(all(target_os = "macos", feature = "metal"))]
#[path = "qr/metal.rs"]
mod backend;
#[cfg(all(target_os = "linux", feature = "cuda"))]
#[path = "qr/cuda.rs"]
mod backend;
#[cfg(not(any(
    all(target_os = "macos", feature = "metal"),
    all(target_os = "linux", feature = "cuda")
)))]
#[path = "qr/none.rs"]
mod backend;
mod prompt;

pub use prompt::Style;

/// Files of the published model and their SHA-256 digests.
const SHARDS: [(&str, &str); 2] = [
    (
        "model-00001-of-00002.safetensors",
        "2a3ac26b8bc75eac6041c2f9f18ebfe452992897cd0397c1ff1c25ffa996e5e4",
    ),
    (
        "model-00002-of-00002.safetensors",
        "bcaf871750830078b99143838c686a600de5deaa6190327ea715431c33c4f464",
    ),
];
const TOKENIZER: (&str, &str) = (
    "tokenizer.json",
    "3c3dfe474a8bbe89b0e83627fd9ff784ad71027f12fd8c618708c818e808789d",
);

/// Layers the published checkpoint keeps.
const LAYERS: usize = 25;

/// The scoring heads of a layer: `qr_head_list` in the model's `config.json`.
fn heads(layer: usize) -> &'static [i32] {
    match layer {
        17 => &[27, 25, 17, 4],
        18 => &[15, 19],
        19 => &[12],
        20 => &[15],
        21 => &[11, 10, 8, 18, 31],
        22 => &[4],
        23 => &[10],
        24 => &[13],
        _ => &[],
    }
}

/// The scores of a request, in document order.
#[derive(Debug, Clone, PartialEq)]
pub struct Ranking {
    pub scores: Vec<f32>,
    pub input_tokens: usize,
}

/// A loaded model. Keep it on the thread that loaded it.
pub struct QrRanker {
    tokenizer: Tokenizer,
    model: backend::Backend,
}

impl QrRanker {
    /// Where the model runs: `metal` or `cuda`. `none` cannot run it.
    pub const BACKEND: &str = backend::NAME;
    /// Most tokens of a whole request.
    pub const MAX_TOKENS: usize = 32_768;
    /// Most bytes of query and documents, checked before tokenizing.
    pub const MAX_BYTES: usize = 4 << 20;

    /// Whether this build can run the model at all.
    ///
    /// # Errors
    ///
    /// It has no GPU backend.
    pub fn available() -> Result<()> {
        ensure!(
            Self::BACKEND != "none",
            "QRRanker needs a GPU: build with --features metal on Apple Silicon \
             or --features cuda on Linux"
        );
        Ok(())
    }

    /// Load and verify the model in `dir`, then rank one short document, so a
    /// device that cannot run the model fails here and not on a request.
    ///
    /// # Errors
    ///
    /// A file is missing or has another digest, this build has no GPU
    /// backend, or the device failed.
    pub fn load(dir: &Path) -> Result<Self> {
        Self::available()?;
        let json = crate::verified(&dir.join(TOKENIZER.0), TOKENIZER.1)?;
        let mut shards: Vec<PathBuf> = Vec::new();
        for (name, digest) in SHARDS {
            let path = dir.join(name);
            crate::verify(&path, digest)?;
            shards.push(path);
        }
        let ranker = Self {
            tokenizer: crate::tokenizer(json)?,
            model: backend::Backend::load(&shards)?,
        };
        ranker
            .rank("Is it raining?", &["It rains."], Style::default())
            .context("trying the model")?;
        Ok(ranker)
    }

    /// Identifies the verified files.
    pub fn revision() -> String {
        let digests: Vec<_> = SHARDS.iter().map(|(_, digest)| &digest[..16]).collect();
        digests.join("-")
    }

    /// Score all documents against `query` in one pass. Higher is better.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] and [`Error::TooLong`] before anything ran,
    /// [`Error::Model`] when inference failed.
    pub fn rank(&self, query: &str, documents: &[&str], style: Style) -> Result<Ranking, Error> {
        if query.trim().is_empty() {
            return Err(Error::Invalid("the query is empty".into()));
        }
        if documents.is_empty() {
            return Err(Error::Invalid("there are no documents".into()));
        }
        let bytes = documents.iter().map(|d| d.len()).sum::<usize>() + query.len();
        if bytes > Self::MAX_BYTES {
            let limit = Self::MAX_BYTES;
            return Err(Error::Invalid(format!(
                "the query and documents are {bytes} bytes; the limit is {limit}"
            )));
        }
        let prompt = prompt::build(&self.tokenizer, query, documents, style)?;
        let ids = crate::encode(&self.tokenizer, &prompt.text)?;
        if ids.len() > Self::MAX_TOKENS {
            return Err(Error::TooLong {
                what: "the query with its documents",
                tokens: ids.len(),
                limit: Self::MAX_TOKENS,
            });
        }
        let spans = prompt.tokens(&self.tokenizer, &ids)?;
        let attention = self.model.attention(&ids, spans.query)?;
        check(&attention)?;
        Ok(Ranking {
            scores: spans
                .documents
                .into_iter()
                .map(|span| attention[span].iter().sum())
                .collect(),
            input_tokens: ids.len(),
        })
    }
}

/// Every head spreads a total weight of one, whatever the input. Anything
/// else is a numerical failure, not a low score.
fn check(attention: &[f32]) -> Result<()> {
    let expected = (0..LAYERS).map(|i| heads(i).len()).sum::<usize>() as f32;
    let total = attention.iter().sum::<f32>();
    ensure!(
        attention.iter().all(|a| a.is_finite()) && (total - expected).abs() < 0.02,
        "the attention adds up to {total} instead of {expected}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_must_add_up_to_the_number_of_heads() {
        assert!(check(&[10., 6.]).is_ok());
        assert!(check(&[10., 5.9]).is_err());
        assert!(check(&[f32::NAN, 16.]).is_err());
        assert!(check(&[]).is_err());
    }
}
