//! Kev-9B in MLX's 4-bit format: the probability of "yes" for each question.
//!
//! The export and its digests are described in the `kev-loader` crate. Input
//! is rendered and tokenized as the Kev project's own server does it. Every
//! question of a request shares the state's prefix and cannot see the others.
use crate::Error;
use anyhow::{Context, Result, ensure};
use kev_loader::Checkpoint;
use serde_json::Value;
use std::path::Path;
use tokenizers::Tokenizer;

mod cpu;
#[cfg(all(target_os = "linux", feature = "cuda"))]
mod cuda;
#[cfg(all(target_os = "macos", feature = "metal"))]
mod metal;
mod text;
mod weights;

/// Whether this build can use a GPU.
pub const GPU: bool = cfg!(any(
    all(target_os = "macos", feature = "metal"),
    all(target_os = "linux", feature = "cuda")
));
/// Threads of the CPU path.
const CPU_THREADS: usize = 6;

/// How to run the model.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Use the CPU although the build has a GPU backend.
    pub cpu: bool,
    /// Round normalized activations as stock MLX does, before the learned
    /// scale instead of after it. Scores then match Kev's own MLX server on
    /// this export. The default is the order the model was trained with.
    /// The CPU path does not round and refuses this option.
    pub mlx_rounding: bool,
}

/// Answers in the order of the questions.
#[derive(Debug, Clone, PartialEq)]
pub struct Decisions {
    /// Probability of "yes", rounded to four decimals.
    pub probabilities: Vec<f64>,
    pub input_tokens: usize,
}

/// One question: its tokens, and the positions of the "no" and "yes" options.
struct Row {
    ids: Vec<u32>,
    options: [usize; 2],
}

/// A loaded model. Keep it on the thread that loaded it.
pub struct Kev {
    tokenizer: Tokenizer,
    model: weights::Store,
    /// Set when the CPU does the work.
    pool: Option<rayon::ThreadPool>,
}

impl Kev {
    /// Most questions in one request.
    pub const MAX_QUESTIONS: usize = 64;

    /// Load and verify the export in `dir`. On a GPU, also run one short
    /// question, so that a device that cannot run the model fails here and not
    /// on a request.
    ///
    /// # Errors
    ///
    /// A file is missing or has another digest, or the device failed.
    pub fn load(dir: &Path, options: Options) -> Result<Self> {
        let cpu = options.cpu || !GPU;
        ensure!(
            !(cpu && options.mlx_rounding),
            "MLX rounding needs the metal or cuda backend"
        );
        #[cfg(all(target_os = "macos", feature = "metal"))]
        if !cpu {
            metal::limit_memory()?;
        }
        let tensors = Checkpoint::load(dir, weights::Tensors::default())?;
        let tokenizer = dir.join("tokenizer.json");
        let tokenizer = std::fs::read(&tokenizer)
            .with_context(|| format!("reading {}", tokenizer.display()))?;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(CPU_THREADS);
        let mut kev = Self {
            tokenizer: crate::tokenizer(tokenizer)?,
            model: weights::Store::new(Options { cpu, ..options }, tensors),
            pool: cpu.then(|| pool.build()).transpose()?,
        };
        if !cpu {
            let question = Value::from("Is it raining?");
            kev.decide(&Value::from("It rains."), &[&question])
                .context("trying the model")?;
        }
        Ok(kev)
    }

    /// Where the model runs: `metal`, `cuda` or `cpu`.
    pub fn backend(&self) -> &'static str {
        match (&self.pool, cfg!(target_os = "macos")) {
            (Some(_), _) => "cpu",
            (None, true) => "metal",
            (None, false) => "cuda",
        }
    }

    /// Identifies the verified files.
    pub fn revision() -> String {
        Checkpoint::revision()
    }

    /// Most tokens of the state and one question together.
    pub fn max_tokens(&self) -> usize {
        // The other backends were checked up to here only, and CUDA's table of
        // positions ends here.
        if self.backend() == "metal" {
            8192
        } else {
            1024
        }
    }

    /// Answer each question about `state`. A string is used as it is; other
    /// JSON is written out as indented text, in its own order.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] and [`Error::TooLong`] before anything ran,
    /// [`Error::Model`] when inference failed.
    pub fn decide(&mut self, state: &Value, questions: &[&Value]) -> Result<Decisions, Error> {
        if questions.is_empty() || questions.len() > Self::MAX_QUESTIONS {
            let limit = Self::MAX_QUESTIONS;
            return Err(Error::Invalid(format!("ask 1 to {limit} questions")));
        }
        let prefix = text::prefix(&self.tokenizer, state)?;
        let rows = questions
            .iter()
            .map(|question| text::row(&self.tokenizer, question))
            .collect::<Result<Vec<_>, _>>()?;
        let longest = rows.iter().map(|row| row.ids.len()).max().unwrap_or(0);
        let (tokens, limit) = (prefix.len() + longest, self.max_tokens());
        if tokens > limit {
            let what = "the state with its longest question";
            return Err(Error::TooLong {
                what,
                tokens,
                limit,
            });
        }
        let scores = match &self.pool {
            Some(pool) => {
                let tensors = &self.model.tensors;
                pool.install(|| tensors.cpu_scores(&prefix, &rows))?
            }
            None => self.model.gpu_scores(&prefix, &rows)?,
        };
        if scores.len() != questions.len() {
            return Err(anyhow::anyhow!("the model skipped a question").into());
        }
        Ok(Decisions {
            // Kev rounds the 32-bit result as a 64-bit float.
            probabilities: scores
                .into_iter()
                .map(|p| (f64::from(p) * 10000.).round_ties_even() / 10000.)
                .collect(),
            input_tokens: prefix.len() + rows.iter().map(|row| row.ids.len()).sum::<usize>(),
        })
    }
}
