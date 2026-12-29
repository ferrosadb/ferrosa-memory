//! The model on an NVIDIA GPU, Ampere or newer.
//!
//! One stream owns the packed weights and all activations. Only token ids and
//! three hidden rows per question cross the bus. The kernels in
//! `native/q4.cu` use BF16 tensor cores for large products, FP32 for short
//! ones, and round where MLX rounds.
use super::Row;
use super::cpu::{D, LAYERS, VOCABULARY};
use super::weights::Store;
use anyhow::{Context, Result, ensure};
use cudarc::{
    driver::{CudaContext, CudaFunction, CudaSlice, CudaStream, LaunchConfig, PushKernelArg},
    nvrtc::Ptx,
};
use std::{collections::HashMap, sync::Arc};

type Buf = CudaSlice<f32>;
/// Attention keys and values, or convolution inputs and recurrent state.
type Cache = (Buf, Buf);

const PADDING: u32 = 248_044;
const MAX_ROWS: usize = 8;
const MAX_TOKENS: usize = 1024;

pub(super) struct Gpu {
    stream: Arc<CudaStream>,
    functions: HashMap<&'static str, CudaFunction>,
    packed: HashMap<String, CudaSlice<u8>>,
    small: HashMap<String, Buf>,
    /// Cosine and sine of each position and rotary frequency.
    angles: Buf,
    /// 1 to round like stock MLX. See `Options::mlx_rounding`.
    compat: i32,
}

/// `x` blocks of 256 lanes.
fn grid(x: usize) -> LaunchConfig {
    LaunchConfig {
        grid_dim: (x as u32, 1, 1),
        block_dim: (256, 1, 1),
        shared_mem_bytes: 0,
    }
}

macro_rules! launch {
    ($gpu:expr, $name:literal, $cfg:expr, $($arg:expr),+ $(,)?) => {{
        let mut call = $gpu.stream.launch_builder(&$gpu.functions[$name]);
        $(call.arg($arg);)+
        // SAFETY: the arguments match the kernel's signature in native/q4.cu.
        // Token counts and matrix sizes were checked, so each grid covers its
        // buffers exactly. The stream keeps the buffers alive.
        unsafe { call.launch($cfg)?; }
    }};
}

impl Store {
    pub(super) fn cuda_scores(&mut self, prefix: &[u32], rows: &[Row]) -> Result<Vec<f32>> {
        let gpu = match self.cuda.take() {
            Some(gpu) => gpu,
            None => Gpu::load(self)?,
        };
        let result = self.run(&gpu, prefix, rows);
        self.cuda = Some(gpu);
        result
    }

    fn run(&self, gpu: &Gpu, prefix: &[u32], rows: &[Row]) -> Result<Vec<f32>> {
        let mut scores = Vec::new();
        let width = rows.iter().map(|row| row.ids.len()).max().unwrap_or(0);
        ensure!(
            width > 0 && width + prefix.len() <= MAX_TOKENS,
            "invalid token rows"
        );
        let (_, cache) = gpu.pass(prefix, 1, 0, &[])?;
        for group in rows.chunks((MAX_TOKENS / width).clamp(1, MAX_ROWS)) {
            let mut ids = vec![PADDING; width * group.len()];
            let mut ix = Vec::with_capacity(group.len() * 3);
            for (i, row) in group.iter().enumerate() {
                let [no, yes] = row.options;
                ensure!(no < yes && yes < row.ids.len(), "invalid options");
                ids[i * width..][..row.ids.len()].copy_from_slice(&row.ids);
                ix.extend([no, yes, row.ids.len() - 1].map(|j| (i * width + j) as u32));
            }
            let (h, _) = gpu.pass(&ids, group.len(), prefix.len(), &cache)?;
            let mut picked = gpu.zeros(ix.len() * D)?;
            let indices = gpu.stream.clone_htod(&ix)?;
            let blocks = grid(ix.len() * 16);
            launch!(gpu, "gather", blocks, &h, &indices, &mut picked);
            for row in gpu.stream.clone_dtoh(&picked)?.as_chunks::<{ 3 * D }>().0 {
                scores.push(self.tensors.readout(row, 3, [0, 1])?);
            }
        }
        Ok(scores)
    }
}

/// How many partial sums MLX 0.32 splits a product into, whose rounding the
/// kernels repeat. Only this model's widths are known.
fn parts(d: usize, m: usize, n: usize) -> Result<usize> {
    let rows = n.next_power_of_two();
    let parts = match m {
        32 => (16384 / rows).clamp(1, 64),
        12288 => 1,
        1024 | 4096 | 8192 => (524288 / (m * rows.max(32))).max(1).next_power_of_two(),
        _ => anyhow::bail!("unexpected projection width {m}"),
    };
    ensure!(d.is_multiple_of(64 * parts), "unexpected input width {d}");
    Ok(parts)
}

impl Gpu {
    fn load(store: &mut Store) -> Result<Self> {
        let ctx = CudaContext::new(0).context("opening the first CUDA device")?;
        let module = ctx.load_module(Ptx::from_src(include_str!("../../native/q4.ptx")))?;
        let mut functions = HashMap::new();
        for name in [
            "vector4", "combine", "embed", "norm", "residual", "swiglu", "q4", "conv", "gates",
            "delta", "gated", "rotate", "attend", "gather",
        ] {
            functions.insert(name, module.load_function(name)?);
        }
        let stream = ctx.default_stream();
        let mut table = Vec::with_capacity(MAX_TOKENS * 64);
        for pos in 0..MAX_TOKENS {
            for j in 0..32 {
                let (s, c) = (pos as f32 * 1e7_f32.powf(-(j as f32) / 32.)).sin_cos();
                table.extend([c, s]);
            }
        }
        let angles = stream.clone_htod(&table)?;
        let mut small = HashMap::new();
        for (k, v) in &store.tensors.floats {
            if !k.starts_with("head.") {
                small.insert(k.clone(), stream.clone_htod(&v[..])?);
            }
        }
        let mut packed = HashMap::new();
        for (k, v) in &store.tensors.raw {
            packed.insert(k.clone(), stream.clone_htod(&v[..])?);
        }
        stream.synchronize()?;
        store.tensors.raw.clear();
        Ok(Self {
            stream,
            functions,
            packed,
            small,
            angles,
            compat: i32::from(store.options.mlx_rounding),
        })
    }

    fn zeros(&self, n: usize) -> Result<Buf> {
        Ok(self.stream.alloc_zeros(n)?)
    }

    fn weights(&self, k: &str) -> [&CudaSlice<u8>; 3] {
        ["weight", "scales", "biases"].map(|s| &self.packed[&format!("{k}.{s}")])
    }

    /// Multiply `n` rows by a packed matrix with `m` outputs.
    fn project(&self, k: &str, x: &Buf, n: usize, m: usize) -> Result<Buf> {
        let [w, s, b] = self.weights(k);
        let d = x.len() / n;
        ensure!(
            n <= MAX_TOKENS
                && d.is_multiple_of(64)
                && d <= 12288
                && m.is_multiple_of(32)
                && m <= 12288
                && x.len() == d * n
                && w.len() * 2 == m * d
                && s.len() == m * d / 32
                && b.len() == s.len(),
            "{k} has an unexpected shape"
        );
        let [di, mi, ni] = [d as i32, m as i32, n as i32];
        // Below these row counts MLX multiplies in FP32.
        if n <= if d == 4096 && m <= 4096 { 24 } else { 12 } {
            let mut out = self.zeros(m * n)?;
            let cfg = LaunchConfig {
                grid_dim: ((m / 8) as u32, n.div_ceil(4) as u32, 1),
                ..grid(1)
            };
            launch!(self, "vector4", cfg, x, w, s, b, &mut out, &di, &mi, &ni);
            return Ok(out);
        }
        let parts = parts(d, m, n)?;
        let mut partial = self.zeros(m * n * parts)?;
        let cfg = LaunchConfig {
            grid_dim: ((m / 32) as u32, n.div_ceil(32) as u32, parts as u32),
            block_dim: (32, 1, 1),
            shared_mem_bytes: 0,
        };
        launch!(self, "q4", cfg, x, w, s, b, &mut partial, &di, &mi, &ni);
        if parts == 1 {
            return Ok(partial);
        }
        let mut out = self.zeros(m * n)?;
        let (size, count) = ((m * n) as i32, parts as i32);
        let blocks = grid((m * n).div_ceil(256));
        launch!(self, "combine", blocks, &partial, &mut out, &size, &count);
        Ok(out)
    }

    fn norm(&self, k: &str, x: &Buf) -> Result<Buf> {
        let mut out = self.zeros(x.len())?;
        let (blocks, w) = (grid(x.len() / D), &self.small[k]);
        launch!(self, "norm", blocks, x, w, &mut out, &self.compat);
        Ok(out)
    }

    /// Run `b` equally long rows after `offset` cached tokens. Without a
    /// cache, also returns one.
    fn pass(
        &self,
        ids: &[u32],
        b: usize,
        offset: usize,
        cache: &[Cache],
    ) -> Result<(Buf, Vec<Cache>)> {
        let n = ids.len();
        ensure!(
            n > 0
                && n <= MAX_TOKENS
                && n.is_multiple_of(b)
                && offset + n / b <= MAX_TOKENS
                && ids.iter().all(|&x| x < VOCABULARY)
                && ((offset == 0 && b == 1 && cache.is_empty())
                    || (offset > 0 && cache.len() == LAYERS)),
            "invalid token pass"
        );
        let dev = self.stream.clone_htod(ids)?;
        let [w, s, bias] = self.weights("embed_tokens");
        let mut h = self.zeros(n * D)?;
        launch!(self, "embed", grid(n * 16), &dev, w, s, bias, &mut h);
        let mut saved = Vec::new();
        for i in 0..LAYERS {
            let p = format!("layers.{i}");
            let x = self.norm(&format!("{p}.input_layernorm.weight"), &h)?;
            let (y, state) = if i % 4 == 3 {
                self.attention(&format!("{p}.self_attn"), &x, b, offset, cache.get(i))?
            } else {
                self.delta(&format!("{p}.linear_attn"), &x, b, cache.get(i))?
            };
            if offset == 0 {
                saved.push(state);
            }
            launch!(self, "residual", grid(n * 16), &mut h, &y);
            let x = self.norm(&format!("{p}.post_attention_layernorm.weight"), &h)?;
            let mut gate = self.project(&format!("{p}.mlp.gate_proj"), &x, n, 12288)?;
            let up = self.project(&format!("{p}.mlp.up_proj"), &x, n, 12288)?;
            launch!(self, "swiglu", grid(n * 48), &mut gate, &up);
            let y = self.project(&format!("{p}.mlp.down_proj"), &gate, n, D)?;
            launch!(self, "residual", grid(n * 16), &mut h, &y);
        }
        Ok((self.norm("norm.weight", &h)?, saved))
    }

    /// Gated DeltaNet: a linear recurrence instead of attention.
    fn delta(&self, p: &str, x: &Buf, b: usize, cache: Option<&Cache>) -> Result<(Buf, Cache)> {
        let n = x.len() / D;
        let (len, prefix) = ((n / b) as i32, i32::from(cache.is_none()));
        let raw = self.project(&format!("{p}.in_proj_qkv"), x, n, 8192)?;
        let z = self.project(&format!("{p}.in_proj_z"), x, n, D)?;
        let ab = self.gates(p, x, n)?;
        let mut qkv = self.zeros(n * 8192)?;
        let mut y = self.zeros(n * D)?;
        // A question writes no cache and a prefix reads none. The kernels get
        // valid pointers there and do not follow them.
        let size = |full: usize| if prefix == 1 { full } else { 1 };
        let mut next = self.zeros(size(8192 * 3))?;
        let mut state = self.zeros(size(D * 128))?;
        let (history, initial) = cache.map_or((x, x), |(a, b)| (a, b));
        let conv = &self.small[&format!("{p}.conv1d.weight")];
        launch!(
            self,
            "conv",
            grid(n * 32),
            &raw,
            conv,
            history,
            &mut qkv,
            &mut next,
            &len,
            &prefix
        );
        launch!(
            self,
            "delta",
            grid(b * 512),
            &qkv,
            &ab,
            initial,
            &mut state,
            &mut y,
            &len,
            &prefix
        );
        let norm = &self.small[&format!("{p}.norm.weight")];
        launch!(self, "gated", grid(n * 16), &mut y, &z, norm);
        let out = self.project(&format!("{p}.out_proj"), &y, n, D)?;
        Ok((out, (next, state)))
    }

    /// Per token and head: how much state to keep and how much to update.
    fn gates(&self, p: &str, x: &Buf, n: usize) -> Result<Buf> {
        let a = self.project(&format!("{p}.in_proj_a"), x, n, 32)?;
        let beta = self.project(&format!("{p}.in_proj_b"), x, n, 32)?;
        let decay = &self.small[&format!("{p}.A_log")];
        let bias = &self.small[&format!("{p}.dt_bias")];
        let mut out = self.zeros(n * 64)?;
        let cfg = LaunchConfig {
            block_dim: (32, 1, 1),
            ..grid(n)
        };
        launch!(self, "gates", cfg, &a, &beta, decay, bias, &mut out);
        Ok(out)
    }

    fn attention(
        &self,
        p: &str,
        x: &Buf,
        b: usize,
        offset: usize,
        cache: Option<&Cache>,
    ) -> Result<(Buf, Cache)> {
        let n = x.len() / D;
        let (len, offset) = ((n / b) as i32, offset as i32);
        let mut q = self.project(&format!("{p}.q_proj"), x, n, 8192)?;
        let mut k = self.project(&format!("{p}.k_proj"), x, n, 1024)?;
        let v = self.project(&format!("{p}.v_proj"), x, n, 1024)?;
        for (buf, name, heads) in [(&mut q, "q", 16i32), (&mut k, "k", 4i32)] {
            launch!(
                self,
                "rotate",
                grid(n * heads as usize),
                buf,
                &self.small[&format!("{p}.{name}_norm.weight")],
                &self.angles,
                &heads,
                &len,
                &offset,
                &self.compat
            );
        }
        let (pk, pv) = cache.map_or((&k, &v), |(a, b)| (a, b));
        let mut y = self.zeros(n * D)?;
        let blocks = grid(n * 2);
        launch!(
            self, "attend", blocks, &q, &k, &v, pk, pv, &mut y, &len, &offset
        );
        Ok((self.project(&format!("{p}.o_proj"), &y, n, D)?, (k, v)))
    }
}
