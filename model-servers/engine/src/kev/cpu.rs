//! The model on a CPU, and the decision head that every backend shares.
//!
//! A row of the packed weights is expanded only while it is multiplied, so no
//! full-precision copy of the model exists.
use super::Row;
use super::weights::{Tensors, unpack};
use anyhow::{Result, ensure};
use kev_loader::Checkpoint;
use rayon::prelude::*;

/// Hidden size.
pub(super) const D: usize = 4096;
pub(super) const LAYERS: usize = 32;
pub(super) const VOCABULARY: u32 = 248_320;
const MAX_TOKENS: usize = 1024;
/// Rows of a weight matrix each thread expands at a time.
const TILE: usize = 128;

fn sig(x: f32) -> f32 {
    1. / (1. + (-x).exp())
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut s = [0.; 8];
    for (a, b) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0.iter()) {
        for i in 0..8 {
            s[i] += a[i] * b[i]
        }
    }
    s.iter().sum()
}

fn rms(x: &mut [f32], w: &[f32]) {
    let scale = (dot(x, x) / x.len() as f32 + 1e-6).sqrt().recip();
    for (v, a) in x.iter_mut().zip(w) {
        *v *= scale * a;
    }
}

fn normalized(x: &[f32], w: &[f32]) -> Vec<f32> {
    let mut out = x.to_owned();
    for row in out.chunks_exact_mut(w.len()) {
        rms(row, w)
    }
    out
}

/// Rotary position embedding of the first quarter of a 256-wide head.
fn rope(x: &mut [f32], pos: usize) {
    for i in 0..32 {
        let (s, c) = (pos as f32 * 1e7_f32.powf(-(i as f32) / 32.)).sin_cos();
        let (a, b) = (x[i], x[i + 32]);
        x[i] = c * a - s * b;
        x[i + 32] = s * a + c * b;
    }
}

fn add(x: &mut [f32], y: Vec<f32>) {
    for (a, b) in x.iter_mut().zip(y) {
        *a += b
    }
}

/// Causal convolution over four tokens, SiLU, then unit-length queries and keys.
fn convolve(raw: &[f32], conv: &[f32]) -> Vec<f32> {
    let mut qkv = vec![0.; raw.len()];
    qkv.par_chunks_mut(8192).enumerate().for_each(|(t, row)| {
        for j in 0..=t.min(3) {
            for i in 0..8192 {
                row[i] += raw[(t - j) * 8192 + i] * conv[i * 4 + 3 - j]
            }
        }
        for elem in row.iter_mut() {
            *elem *= sig(*elem)
        }
        for (i, h) in row[..4096].as_chunks_mut::<128>().0.iter_mut().enumerate() {
            let scale = (dot(h, h) + 128e-6).sqrt().recip()
                * if i < 16 { 128_f32.sqrt().recip() } else { 1. };
            for v in h {
                *v *= scale
            }
        }
    });
    qkv
}

/// Per head: how much of the state to keep, and how much of an update to apply.
struct Gates<'a> {
    a: &'a [f32],
    b: &'a [f32],
    decay: &'a [f32],
    bias: &'a [f32],
}

impl Gates<'_> {
    fn at(&self, t: usize, h: usize) -> (f32, f32) {
        let u = self.a[t * 32 + h] + self.bias[h];
        let keep = (-self.decay[h].exp() * (u.max(0.) + (-u.abs()).exp().ln_1p())).exp();
        (keep, sig(self.b[t * 32 + h]))
    }
}

/// Run one head's 128 x 128 recurrent state over all tokens.
fn recur(h: usize, qkv: &[f32], gates: &Gates, norm: &[f32], out: &mut [f32]) {
    let mut state = vec![0.; 128 * 128];
    for (t, y) in out.as_chunks_mut::<128>().0.iter_mut().enumerate() {
        let r = &qkv[t * 8192..];
        let off = h / 2 * 128;
        let q = &r[off..off + 128];
        let k = &r[2048 + off..][..128];
        let v = &r[4096 + h * 128..][..128];
        let (g, beta) = gates.at(t, h);
        for (i, s) in state.as_chunks_mut::<128>().0.iter_mut().enumerate() {
            let delta = (v[i] - g * dot(s, k)) * beta;
            for j in 0..128 {
                s[j] = g * s[j] + delta * k[j]
            }
            y[i] = dot(s, q);
        }
        rms(y, norm);
    }
}

impl Tensors {
    /// One full pass per question.
    pub fn cpu_scores(&self, prefix: &[u32], rows: &[Row]) -> Result<Vec<f32>> {
        let mut ids = prefix.to_vec();
        rows.iter()
            .map(|row| {
                ids.truncate(prefix.len());
                ids.extend(&row.ids);
                self.predict(&ids, row.options.map(|i| i + prefix.len()))
            })
            .collect()
    }

    fn predict(&self, ids: &[u32], options: [usize; 2]) -> Result<f32> {
        let n = ids.len();
        ensure!(
            n > 0
                && n <= MAX_TOKENS
                && options[0] < options[1]
                && options[1] < n
                && ids.iter().all(|&x| x < VOCABULARY),
            "invalid token row"
        );
        let mut h = self.embed(ids);
        for i in 0..LAYERS {
            let p = format!("layers.{i}");
            let x = normalized(&h, self.vec(&format!("{p}.input_layernorm.weight")));
            let y = if i % 4 == 3 {
                self.attention(&format!("{p}.self_attn"), &x, n)?
            } else {
                self.delta(&format!("{p}.linear_attn"), &x, n)?
            };
            add(&mut h, y);
            let norm = self.vec(&format!("{p}.post_attention_layernorm.weight"));
            let x = normalized(&h, norm);
            let mut gate = self.linear(&format!("{p}.mlp.gate_proj"), &x, n)?;
            let up = self.linear(&format!("{p}.mlp.up_proj"), &x, n)?;
            for (e, u) in gate.iter_mut().zip(up) {
                *e *= sig(*e) * u
            }
            add(
                &mut h,
                self.linear(&format!("{p}.mlp.down_proj"), &gate, n)?,
            );
        }
        let h = normalized(&h, self.vec("norm.weight"));
        self.readout(&h, n, options)
    }

    fn attention(&self, p: &str, x: &[f32], n: usize) -> Result<Vec<f32>> {
        let mut q = self.linear(&format!("{p}.q_proj"), x, n)?;
        let mut k = self.linear(&format!("{p}.k_proj"), x, n)?;
        let v = self.linear(&format!("{p}.v_proj"), x, n)?;
        let qw = self.vec(&format!("{p}.q_norm.weight"));
        let kw = self.vec(&format!("{p}.k_norm.weight"));
        for (i, key) in k.as_chunks_mut::<256>().0.iter_mut().enumerate() {
            rms(key, kw);
            rope(key, i / 4)
        }
        let mut y = vec![0.; n * D];
        y.par_chunks_mut(256)
            .zip(q.par_chunks_mut(512))
            .enumerate()
            .for_each(|(i, (o, query))| {
                let t = i / 16;
                let h = (i % 16) / 4;
                let (q, g) = query.split_at_mut(256);
                rms(q, qw);
                rope(q, t);
                let mut scores = (0..=t)
                    .map(|j| dot(q, &k[(4 * j + h) * 256..][..256]) / 16.)
                    .collect::<Vec<_>>();
                let max = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                for z in &mut scores {
                    *z = (*z - max).exp();
                }
                let sum = scores.iter().sum::<f32>();
                for (j, s) in scores.iter().enumerate() {
                    let value = &v[(4 * j + h) * 256..][..256];
                    for l in 0..256 {
                        o[l] += s / sum * value[l]
                    }
                }
                for l in 0..256 {
                    o[l] *= sig(g[l])
                }
            });
        self.linear(&format!("{p}.o_proj"), &y, n)
    }

    /// Gated DeltaNet: a linear recurrence instead of attention.
    fn delta(&self, p: &str, x: &[f32], n: usize) -> Result<Vec<f32>> {
        let raw = self.linear(&format!("{p}.in_proj_qkv"), x, n)?;
        let z = self.linear(&format!("{p}.in_proj_z"), x, n)?;
        let a = self.linear(&format!("{p}.in_proj_a"), x, n)?;
        let b = self.linear(&format!("{p}.in_proj_b"), x, n)?;
        let gates = Gates {
            a: &a,
            b: &b,
            decay: self.vec(&format!("{p}.A_log")),
            bias: self.vec(&format!("{p}.dt_bias")),
        };
        let norm = self.vec(&format!("{p}.norm.weight"));
        let qkv = convolve(&raw, self.vec(&format!("{p}.conv1d.weight")));
        let mut heads = vec![0.; n * D];
        heads
            .par_chunks_mut(n * 128)
            .enumerate()
            .for_each(|(h, out)| recur(h, &qkv, &gates, norm, out));
        let mut y = z;
        for (i, head) in y.as_chunks_mut::<128>().0.iter_mut().enumerate() {
            let start = (i % 32 * n + i / 32) * 128;
            for j in 0..128 {
                head[j] *= sig(head[j]) * heads[start + j]
            }
        }
        self.linear(&format!("{p}.out_proj"), &y, n)
    }

    fn embed(&self, ids: &[u32]) -> Vec<f32> {
        let mut x = vec![0.; ids.len() * D];
        for (row, id) in x.as_chunks_mut::<D>().0.iter_mut().zip(ids) {
            let i = *id as usize;
            unpack(
                &self.raw["embed_tokens.weight"][i * 2048..][..2048],
                &self.raw["embed_tokens.scales"][i * 128..],
                &self.raw["embed_tokens.biases"][i * 128..],
                row,
            );
        }
        x
    }

    /// Multiply `n` rows of `x` by a packed matrix.
    fn linear(&self, k: &str, x: &[f32], n: usize) -> Result<Vec<f32>> {
        use ndarray::{ArrayView2, ArrayViewMut2, linalg::general_mat_mul};
        let d = x.len() / n;
        let w = &self.raw[&format!("{k}.weight")];
        let scales = &self.raw[&format!("{k}.scales")];
        let biases = &self.raw[&format!("{k}.biases")];
        let m = w.len() * 2 / d;
        ensure!(
            w.len() * 2 == m * d && scales.len() == m * d / 32 && scales.len() == biases.len(),
            "{k} has an unexpected shape"
        );
        let input = ArrayView2::from_shape((n, d), x)?;
        let mut out = vec![0.; n * m];
        out.par_chunks_mut(TILE * n).enumerate().try_for_each_init(
            || vec![0.; TILE * d],
            |tile, (i, y)| {
                let rows = y.len() / n;
                let start = i * TILE * d;
                unpack(
                    &w[start / 2..][..rows * d / 2],
                    &scales[start / 32..],
                    &biases[start / 32..],
                    &mut tile[..rows * d],
                );
                let mat = ArrayView2::from_shape((rows, d), &tile[..rows * d])?;
                let mut y = ArrayViewMut2::from_shape((rows, n), y)?;
                general_mat_mul(1., &mat, &input.t(), 0., &mut y);
                anyhow::Ok(())
            },
        )?;
        let mut result = vec![0.; m * n];
        for (i, v) in out.chunks_exact(n).enumerate() {
            for (j, a) in v.iter().enumerate() {
                result[j * m + i] = *a
            }
        }
        Ok(result)
    }

    fn pointer(&self, k: &str, x: &[f32]) -> Vec<f32> {
        self.vec(&format!("head.{k}.weight"))
            .as_chunks::<D>()
            .0
            .iter()
            .zip(self.vec(&format!("head.{k}.bias")))
            .map(|(r, b)| dot(r, x) + b)
            .collect()
    }

    /// The probability of "yes" from the last hidden row, which decides, and
    /// the rows of the two options.
    pub(super) fn readout(&self, h: &[f32], n: usize, options: [usize; 2]) -> Result<f32> {
        let q = self.pointer("q", &h[(n - 1) * D..]);
        let [no, yes] = options.map(|i| dot(&q, &self.pointer("k", &h[i * D..][..D])));
        let prob = sig((yes - no) / (16. * Checkpoint::TEMPERATURE as f32));
        ensure!(prob.is_finite(), "the model produced no valid probability");
        Ok(prob)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotary_is_partial() {
        let mut x = [1.; 256];
        let d = dot(&x, &x);
        rope(&mut x, 13);
        assert!((d - dot(&x, &x)).abs() < 0.001);
        assert_eq!(x[64..], [1.; 192]);
    }
}
