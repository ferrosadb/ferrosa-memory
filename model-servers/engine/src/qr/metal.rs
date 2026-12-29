//! QRRanker's truncated Qwen3 decoder on Apple Silicon, through MLX.
use super::{LAYERS, heads};
use anyhow::{Context, Result};
use mlx_rs::{Array as A, fast::*, ops::*};
use std::{collections::HashMap, path::PathBuf};

pub(super) const NAME: &str = "metal";

const HEADS: i32 = 32;
const KV_HEADS: i32 = 8;
const HEAD_DIM: i32 = 128;
/// Query tokens scored at a time, which bounds the attention held in memory.
const TILE: usize = 16;

pub(super) struct Backend {
    weights: HashMap<String, A>,
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.weights.clear();
        if let Err(error) = mlx_rs::memory::clear_cache() {
            tracing::warn!(%error, "MLX kept its buffer cache");
        }
    }
}

impl Backend {
    pub(super) fn load(shards: &[PathBuf]) -> Result<Self> {
        mlx_rs::memory::set_cache_limit(128 << 20).context("limiting the MLX cache")?;
        let mut weights = HashMap::new();
        for shard in shards {
            weights.extend(A::load_safetensors(shard)?);
        }
        Ok(Self { weights })
    }

    fn weight(&self, name: &str) -> Result<&A> {
        let weight = self.weights.get(&format!("{name}.weight"));
        weight.with_context(|| format!("missing {name}"))
    }

    fn norm(&self, x: &A, name: &str) -> Result<A> {
        Ok(rms_norm(x, Some(self.weight(name)?), 1e-6)?)
    }

    fn linear(&self, x: &A, name: &str) -> Result<A> {
        Ok(x.matmul(self.weight(name)?.transpose()?)?)
    }

    /// The attention mass each token gets from tokens `start..`, summed over
    /// the scoring heads and averaged over those tokens.
    pub(super) fn attention(&self, ids: &[u32], start: usize) -> Result<Vec<f32>> {
        let t = i32::try_from(ids.len())?;
        let mut x = self
            .weight("embed_tokens")?
            .take_axis(A::from_slice(ids, &[1, t]), 0)?;
        let mut capture = Capture {
            start,
            scores: vec![0.; ids.len()],
        };
        for i in 0..LAYERS {
            let p = format!("layers.{i}");
            let z = self.norm(&x, &format!("{p}.input_layernorm"))?;
            let q = self.rotated(&z, &p, "q", HEADS)?;
            let k = self.rotated(&z, &p, "k", KV_HEADS)?;
            capture.record(heads(i), &q, &k)?;
            // The last layer is there only for its scoring head.
            if i + 1 < LAYERS {
                x = self.rest(&x, &z, &p, &q, &k)?;
                x.eval()?;
            }
        }
        Ok(capture.scores)
    }

    fn split(&self, z: &A, p: &str, key: &str, heads: i32) -> Result<A> {
        let t = z.shape()[1];
        let x = self.linear(z, &format!("{p}.self_attn.{key}_proj"))?;
        Ok(x.reshape(&[1, t, heads, HEAD_DIM])?)
    }

    fn rotated(&self, z: &A, p: &str, key: &str, heads: i32) -> Result<A> {
        let x = self.split(z, p, key, heads)?;
        let x = self.norm(&x, &format!("{p}.self_attn.{key}_norm"))?;
        let x = x.transpose_axes(&[0, 2, 1, 3])?;
        Ok(rope(x, HEAD_DIM, false, 5e6, 1., 0, None)?)
    }

    /// The layer's attention output and feed-forward block.
    fn rest(&self, x: &A, z: &A, p: &str, q: &A, k: &A) -> Result<A> {
        let v = self
            .split(z, p, "v", KV_HEADS)?
            .transpose_axes(&[0, 2, 1, 3])?;
        let scale = 1. / 128f32.sqrt();
        let causal = ScaledDotProductAttentionMask::Causal;
        let a = scaled_dot_product_attention(q, k, &v, scale, causal, None)?
            .transpose_axes(&[0, 2, 1, 3])?
            .reshape(&[1, z.shape()[1], HEADS * HEAD_DIM])?;
        let y = x.add(self.linear(&a, &format!("{p}.self_attn.o_proj"))?)?;
        let z = self.norm(&y, &format!("{p}.post_attention_layernorm"))?;
        let g = self.linear(&z, &format!("{p}.mlp.gate_proj"))?;
        let u = g
            .multiply(sigmoid(&g)?)?
            .multiply(self.linear(&z, &format!("{p}.mlp.up_proj"))?)?;
        Ok(y.add(self.linear(&u, &format!("{p}.mlp.down_proj"))?)?)
    }
}

/// Adds up attention from the query's tokens.
struct Capture {
    start: usize,
    scores: Vec<f32>,
}

impl Capture {
    fn record(&mut self, heads: &[i32], q: &A, k: &A) -> Result<()> {
        if heads.is_empty() {
            return Ok(());
        }
        let t = self.scores.len();
        let h = i32::try_from(heads.len())?;
        // Four query heads share one key head.
        let shared = heads
            .iter()
            .map(|n| n / (HEADS / KV_HEADS))
            .collect::<Vec<_>>();
        let k = k
            .take_axis(A::from_slice(&shared, &[h]), 1)?
            .as_type::<f32>()?
            .transpose_axes(&[0, 1, 3, 2])?;
        for first in (self.start..t).step_by(TILE) {
            let rows = (first..t.min(first + TILE))
                .map(|row| row as i32)
                .collect::<Vec<_>>();
            let raw = q
                .take_axis(A::from_slice(&rows, &[i32::try_from(rows.len())?]), 2)?
                .take_axis(A::from_slice(heads, &[h]), 1)?
                .as_type::<f32>()?
                .matmul(&k)?;
            for (j, row) in raw.try_as_slice::<f32>()?.chunks_exact(t).enumerate() {
                let end = first + j % rows.len() + 1;
                add_softmax(&mut self.scores, &row[..end], t - self.start);
            }
        }
        Ok(())
    }
}

/// Add the softmax of one query token's products, divided by `count`.
fn add_softmax(scores: &mut [f32], row: &[f32], count: usize) {
    let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let exp = |x: f32| ((x - max) / 128f32.sqrt()).exp();
    let divisor = row.iter().map(|&x| exp(x)).sum::<f32>() * count as f32;
    for (s, &v) in scores.iter_mut().zip(row) {
        *s += exp(v) / divisor;
    }
}
