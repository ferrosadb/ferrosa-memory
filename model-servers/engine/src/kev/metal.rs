//! The model on Apple Silicon, through MLX.
//!
//! Weights stay in 4 bits and activations in BF16, as in Kev's own MLX server.
//! A request's state is run once. Its cache is shared by the questions, which
//! run in padded groups, and is dropped with the request.
use super::Row;
use super::cpu::{D, LAYERS};
use super::weights::{Packed, Store, is_f32};
use anyhow::{Context, Result, ensure};
use half::bf16;
use mlx_rs::{
    Array as A, Dtype, error::Result as M, fast::*, ops::*, transforms::compile::compile,
};
use std::collections::HashMap;

/// Attention keys and values, or convolution inputs and recurrent state.
type Cache = (A, A);

const PADDING: u32 = 248_044;
const MAX_ROWS: usize = 8;
/// Padded question tokens in one pass.
const PASS_TOKENS: usize = 1024;

/// Limits for this process, which holds one model.
pub(super) fn limit_memory() -> Result<()> {
    mlx_rs::memory::set_memory_limit(7 << 30).context("limiting MLX memory")?;
    mlx_rs::memory::set_cache_limit(128 << 20).context("limiting the MLX cache")?;
    Ok(())
}

impl Drop for Gpu {
    fn drop(&mut self) {
        self.arrays.clear();
        self.kernels = None;
        if let Err(error) = mlx_rs::memory::clear_cache() {
            tracing::warn!(%error, "MLX kept its buffer cache");
        }
    }
}

fn silu(x: &A) -> M<A> {
    x.multiply(sigmoid(x)?)
}
fn swiglu((x, y): (&A, &A)) -> M<A> {
    silu(x)?.multiply(y)
}
fn precise((z, y): (&A, &A)) -> M<A> {
    silu(&z.as_type::<f32>()?)?
        .multiply(y.as_type::<f32>()?)?
        .as_type::<bf16>()
}
fn decay((log, a, bias): (&A, &A, &A)) -> M<A> {
    let u = a.add(bias)?;
    log.exp()?
        .negative()?
        .multiply(logaddexp(u, A::from_f32(0.).as_type::<bf16>()?)?)?
        .exp()
}
fn expand(x: &A, b: i32) -> Result<A> {
    let mut shape = x.shape().to_vec();
    shape[0] = b;
    Ok(broadcast_to(x, &shape)?)
}
fn width(x: &A) -> Result<usize> {
    let last = x.shape().last().context("a scalar has no width")?;
    Ok(usize::try_from(*last)?)
}

type UnaryOp = Box<dyn FnMut(&A) -> M<A>>;
type PairOp = Box<dyn for<'a> FnMut((&'a A, &'a A)) -> M<A>>;
type TripleOp = Box<dyn for<'a> FnMut((&'a A, &'a A, &'a A)) -> M<A>>;

/// Compiled functions, reused by every request.
struct Kernels {
    recurrent: MetalKernel,
    silu: UnaryOp,
    decay: TripleOp,
    swiglu: PairOp,
    precise: PairOp,
}

impl Kernels {
    fn new() -> Result<Self> {
        let recurrent = MetalKernel::new(
            "kev_delta",
            &["q", "k", "v", "decay", "beta", "initial", "steps"],
            &["y", "final_state"],
            include_str!("recurrent.metal"),
            MetalKernelOptions {
                ensure_row_contiguous: true,
                ..Default::default()
            },
        )?;
        Ok(Self {
            recurrent,
            silu: Box::new(compile(silu, true)),
            decay: Box::new(compile(decay, true)),
            swiglu: Box::new(compile(swiglu, true)),
            precise: Box::new(compile(precise, true)),
        })
    }

    /// The recurrence over `t` tokens of `b` rows: outputs and final state.
    fn recur(&self, inputs: [&A; 6], b: i32, t: i32) -> Result<Cache> {
        let [q, k, v, g, beta, state] = inputs;
        ensure!(
            q.shape() == [b, t, 16, 128]
                && k.shape() == q.shape()
                && v.shape() == [b, t, 32, 128]
                && g.shape() == [b, t, 32]
                && beta.shape() == g.shape()
                && state.shape() == [b, 32, 128, 128],
            "unexpected recurrent shapes"
        );
        let outputs = [v, state].map(|x| MetalKernelOutput {
            shape: x.shape().to_vec(),
            dtype: x.dtype(),
        });
        let steps = A::from_int(t);
        // SAFETY: the shapes were checked above and MLX makes the inputs
        // contiguous. The 32 lanes of a group cover all 128 state columns,
        // and only lane zero writes an output element.
        let result = unsafe {
            self.recurrent.apply(
                &[q, k, v, g, beta, state, &steps],
                &outputs,
                (32, 128, b * 32),
                (32, 4, 1),
                Default::default(),
            )?
        };
        let [y, state] = result
            .try_into()
            .map_err(|_| anyhow::anyhow!("the kernel returned another number of arrays"))?;
        Ok((y, state))
    }
}

/// Weights MLX holds, and the compiled functions.
#[derive(Default)]
pub(super) struct Gpu {
    arrays: HashMap<String, A>,
    kernels: Option<Kernels>,
}

/// Hand a packed tensor to MLX without copying it, where MLX can use it in
/// place. MLX calls `release` once: when the last array using the bytes is
/// gone, or at once if it had to copy them.
fn import(data: Packed, shape: [i32; 2], ty: Dtype) -> Result<A> {
    use std::ffi::c_void;
    unsafe extern "C" fn release(payload: *mut c_void) {
        // SAFETY: `payload` is the `Box::into_raw` below, and MLX passes it
        // here exactly once.
        unsafe {
            drop(Box::from_raw(payload.cast::<Packed>()));
        }
    }
    let size = match ty {
        Dtype::Uint32 => 4,
        Dtype::Bfloat16 => 2,
        _ => anyhow::bail!("unexpected dtype"),
    };
    ensure!(
        shape.iter().all(|&d| d > 0) && data.len() == shape[0] as usize * shape[1] as usize * size,
        "a packed tensor has an unexpected size"
    );
    let ptr = data.as_ptr().cast_mut();
    ensure!((ptr as usize).is_multiple_of(size), "unaligned tensor");
    let payload = Box::into_raw(Box::new(data));
    // SAFETY: `ptr` is aligned and covers the shape, both checked above. The
    // payload keeps those bytes alive and unchanged until `release`, and MLX
    // never writes to an input array.
    let handle = unsafe {
        mlx_sys::mlx_array_new_data_managed_payload(
            ptr.cast(),
            shape.as_ptr(),
            2,
            ty.into(),
            payload.cast(),
            Some(release),
        )
    };
    ensure!(!handle.ctx.is_null(), "MLX refused a weight tensor");
    // SAFETY: the handle is new, not null, and owned by nobody else.
    Ok(unsafe { A::from_ptr(handle) })
}

impl Store {
    /// The three arrays of a packed matrix with `d` columns. The first use
    /// moves them from `raw` to MLX.
    fn packed(&mut self, k: &str, d: usize) -> Result<[A; 3]> {
        let keys = ["weight", "scales", "biases"].map(|part| format!("{k}.{part}"));
        if !self.metal.arrays.contains_key(&keys[0]) {
            let first = self.tensors.raw.get(&keys[0]);
            let rows = first.with_context(|| format!("missing {k}"))?.len() * 2 / d;
            for (i, name) in keys.iter().enumerate() {
                let data = self.tensors.raw.remove(name);
                let data = data.with_context(|| format!("missing {name}"))?;
                let (columns, ty) = if i == 0 {
                    (d / 8, Dtype::Uint32)
                } else {
                    (d / 64, Dtype::Bfloat16)
                };
                let shape = [i32::try_from(rows)?, i32::try_from(columns)?];
                let array = import(data, shape, ty).with_context(|| name.clone())?;
                self.metal.arrays.insert(name.clone(), array);
            }
        }
        let get = |name: &String| {
            let array = self.metal.arrays.get(name);
            array.cloned().with_context(|| format!("missing {name}"))
        };
        Ok([get(&keys[0])?, get(&keys[1])?, get(&keys[2])?])
    }

    fn project(&mut self, k: &str, x: &A) -> Result<A> {
        let [w, s, b] = self.packed(k, width(x)?)?;
        let options = QuantizedMatmulOptions {
            transpose: true,
            bits: Some(4),
            group_size: Some(64),
            ..Default::default()
        };
        Ok(quantized_matmul(x, &w, &s, &b, options)?)
    }

    fn weight(&mut self, k: &str) -> Result<A> {
        if let Some(array) = self.metal.arrays.get(k) {
            return Ok(array.clone());
        }
        let w = self.tensors.vec(k);
        let x = A::from_slice(w, &[i32::try_from(w.len())?]);
        let x = if is_f32(k) { x } else { x.as_type::<bf16>()? };
        self.metal.arrays.insert(k.into(), x.clone());
        Ok(x)
    }

    fn norm(&mut self, k: &str, x: &A) -> Result<A> {
        let weight = self.weight(k)?;
        if self.options.mlx_rounding || weight.dtype() != Dtype::Bfloat16 {
            return Ok(rms_norm(x, Some(&weight), 1e-6)?);
        }
        let wide = rms_norm(x.as_type::<f32>()?, Some(&weight.as_type::<f32>()?), 1e-6)?;
        Ok(wide.as_type::<bf16>()?)
    }

    /// Causal convolution of the projected input, split into unit-length
    /// queries and keys, and values. Also returns the inputs the next token
    /// needs.
    fn convolve(&mut self, ops: &mut Kernels, p: &str, x: &A, window: A) -> Result<([A; 3], A)> {
        let (b, t) = (x.shape()[0], x.shape()[1]);
        let raw = self.project(&format!("{p}.in_proj_qkv"), x)?;
        let input = concatenate(&[window, raw], 1)?;
        let tail = input.split_at_indices(&[t], 1)?.pop();
        let next = tail.context("no convolution history")?.contiguous()?;
        let kernel = self
            .weight(&format!("{p}.conv1d.weight"))?
            .reshape(&[8192, 4, 1])?;
        let conv = conv1d(input, kernel, 1, 0, 1, 8192)?;
        let parts = (ops.silu)(&conv)?.split_at_indices(&[2048, 4096], 2)?;
        let unit = |i: usize| rms_norm(parts[i].reshape(&[b, t, 16, 128])?, None, 1e-6);
        // The factors are BF16. An FP32 factor would widen the whole product
        // and change later decisions.
        let q = unit(0)?.multiply(A::from_f32(1. / 128.).as_type::<bf16>()?)?;
        let k = unit(1)?.multiply(A::from_f32(128f32.sqrt().recip()).as_type::<bf16>()?)?;
        let v = parts[2].reshape(&[b, t, 32, 128])?;
        Ok(([q, k, v], next))
    }

    /// Gated DeltaNet: a linear recurrence instead of attention.
    fn gated(
        &mut self,
        ops: &mut Kernels,
        p: &str,
        x: &A,
        cache: Option<&Cache>,
    ) -> Result<(A, Cache)> {
        let (b, t) = (x.shape()[0], x.shape()[1]);
        let (window, state) = match cache {
            Some((c, s)) => (expand(c, b)?, expand(s, b)?),
            None => (
                A::zeros::<bf16>(&[b, 3, 8192])?,
                A::zeros::<f32>(&[b, 32, 128, 128])?,
            ),
        };
        let ([q, k, v], next) = self.convolve(ops, p, x, window)?;
        let z = self
            .project(&format!("{p}.in_proj_z"), x)?
            .reshape(&[b, t, 32, 128])?;
        let a = self.project(&format!("{p}.in_proj_a"), x)?;
        let beta = sigmoid(self.project(&format!("{p}.in_proj_b"), x)?)?;
        let g = (ops.decay)((
            &self.weight(&format!("{p}.A_log"))?,
            &a,
            &self.weight(&format!("{p}.dt_bias"))?,
        ))?;
        let (out, state) = ops.recur([&q, &k, &v, &g, &beta, &state], b, t)?;
        let y = self
            .norm(&format!("{p}.norm.weight"), &out)?
            .as_type::<f32>()?;
        let y = (ops.precise)((&z, &y))?.reshape(&[b, t, 4096])?;
        Ok((self.project(&format!("{p}.out_proj"), &y)?, (next, state)))
    }

    fn attend(&mut self, p: &str, x: &A, cache: Option<&Cache>) -> Result<(A, Cache)> {
        let (b, t) = (x.shape()[0], x.shape()[1]);
        let qg = self
            .project(&format!("{p}.q_proj"), x)?
            .reshape(&[b, t, 16, 512])?
            .split_equal(2, -1)?;
        let k = self
            .project(&format!("{p}.k_proj"), x)?
            .reshape(&[b, t, 4, 256])?;
        let v = self
            .project(&format!("{p}.v_proj"), x)?
            .reshape(&[b, t, 4, 256])?
            .transpose_axes(&[0, 2, 1, 3])?;
        let offset = cache.map_or(0, |c| c.0.shape()[2]);
        let rotate = |a: A| {
            let a = a.transpose_axes(&[0, 2, 1, 3])?;
            rope(a, 64, false, 1e7, 1., offset, None)
        };
        let q = rotate(self.norm(&format!("{p}.q_norm.weight"), &qg[0])?)?;
        let k = rotate(self.norm(&format!("{p}.k_norm.weight"), &k)?)?;
        let (k, v) = match cache {
            Some((ck, cv)) => (
                concatenate(&[expand(ck, b)?, k], 2)?,
                concatenate(&[expand(cv, b)?, v], 2)?,
            ),
            None => (k, v),
        };
        let mask;
        let mode = if offset == 0 {
            ScaledDotProductAttentionMask::Causal
        } else {
            let idx = A::from_slice(&(0..offset + t).collect::<Vec<_>>(), &[1, t + offset]);
            let pos = A::from_slice(&(offset..offset + t).collect::<Vec<_>>(), &[t, 1]);
            mask = broadcast_to(pos.ge(idx)?, &[b, 1, t, t + offset])?;
            ScaledDotProductAttentionMask::Array(&mask)
        };
        let y = scaled_dot_product_attention(&q, &k, &v, 1. / 16., mode, None)?
            .transpose_axes(&[0, 2, 1, 3])?
            .multiply(sigmoid(&qg[1])?)?
            .reshape(&[b, t, 4096])?;
        Ok((self.project(&format!("{p}.o_proj"), &y)?, (k, v)))
    }

    fn embedded(&mut self, ids: &[u32], b: i32, t: i32) -> Result<A> {
        let ix = A::from_slice(ids, &[b, t]);
        let [w, s, bias] = self.packed("embed_tokens", D)?;
        let options = DequantizeOptions {
            bits: Some(4),
            group_size: Some(64),
            ..Default::default()
        };
        let [w, s, bias] = [
            w.take_axis(&ix, 0)?,
            s.take_axis(&ix, 0)?,
            bias.take_axis(&ix, 0)?,
        ];
        Ok(dequantize(w, s, &bias, options)?)
    }

    /// Run `b` equally long rows. Without a prefix, also returns the caches.
    fn pass(
        &mut self,
        ops: &mut Kernels,
        ids: &[u32],
        b: i32,
        prefix: Option<&[Cache]>,
    ) -> Result<(A, Vec<Cache>)> {
        let t = i32::try_from(ids.len())? / b;
        let mut h = self.embedded(ids, b, t)?;
        let mut caches = Vec::new();
        for i in 0..LAYERS {
            let p = format!("layers.{i}");
            let x = self.norm(&format!("{p}.input_layernorm.weight"), &h)?;
            let cache = prefix.map(|caches| &caches[i]);
            let (y, next) = if i % 4 == 3 {
                self.attend(&format!("{p}.self_attn"), &x, cache)?
            } else {
                self.gated(ops, &format!("{p}.linear_attn"), &x, cache)?
            };
            if prefix.is_none() {
                caches.push(next);
            }
            h = h.add(y)?;
            let x = self.norm(&format!("{p}.post_attention_layernorm.weight"), &h)?;
            let gate = self.project(&format!("{p}.mlp.gate_proj"), &x)?;
            let up = self.project(&format!("{p}.mlp.up_proj"), &x)?;
            let y = self.project(&format!("{p}.mlp.down_proj"), &(ops.swiglu)((&gate, &up))?)?;
            h = h.add(y)?;
        }
        Ok((self.norm("norm.weight", &h)?, caches))
    }

    pub(super) fn metal_scores(&mut self, prefix: &[u32], rows: &[Row]) -> Result<Vec<f32>> {
        ensure!(!rows.is_empty(), "no questions");
        let mut ops = self.metal.kernels.take().map_or_else(Kernels::new, Ok)?;
        let result = self.run(&mut ops, prefix, rows);
        self.metal.kernels = Some(ops);
        result
    }

    fn run(&mut self, ops: &mut Kernels, prefix: &[u32], rows: &[Row]) -> Result<Vec<f32>> {
        let (_, cache) = self.pass(ops, prefix, 1, None)?;
        mlx_rs::transforms::eval(cache.iter().flat_map(|(a, b)| [a, b]))?;
        let mut scores = Vec::new();
        // One width for all groups, so a question's score does not depend on
        // its group. The group size bounds the copies of the recurrent state.
        let width = rows.iter().map(|row| row.ids.len()).max().unwrap_or(1);
        for group in rows.chunks((PASS_TOKENS / width).clamp(1, MAX_ROWS)) {
            let mut ids = vec![PADDING; width * group.len()];
            for (slot, row) in ids.chunks_mut(width).zip(group) {
                slot[..row.ids.len()].copy_from_slice(&row.ids);
            }
            let (h, _) = self.pass(ops, &ids, i32::try_from(group.len())?, Some(&cache))?;
            let ix = group
                .iter()
                .enumerate()
                .flat_map(|(i, row)| {
                    let [no, yes] = row.options;
                    [no, yes, row.ids.len() - 1].map(|j| (i * width + j) as i32)
                })
                .collect::<Vec<_>>();
            let picked = h
                .reshape(&[-1, 4096])?
                .take_axis(A::from_slice(&ix, &[i32::try_from(ix.len())?]), 0)?
                .as_type::<f32>()?
                .contiguous()?;
            for row in picked.try_as_slice::<f32>()?.as_chunks::<{ 3 * D }>().0 {
                scores.push(self.tensors.readout(row, 3, [0, 1])?);
            }
        }
        Ok(scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_imported_weight_lives_as_long_as_its_array() -> Result<()> {
        let data = vec![7_u8; 65536];
        let array = import(Packed::Owned(data), [64, 256], Dtype::Uint32)?;
        let retained = array.clone();
        drop(array);
        assert_eq!(retained.try_as_slice::<u32>()?[16383], 0x07070707);
        assert!(import(Packed::Owned(vec![0; 3]), [1, 1], Dtype::Uint32).is_err());
        Ok(())
    }
}
