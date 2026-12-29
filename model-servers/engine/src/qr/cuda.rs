//! QRRanker's truncated Qwen3 decoder on an NVIDIA GPU.
//!
//! One stream owns weights and activations. Matrix products go to cuBLAS in
//! FP32. The other steps are the kernels in `native/qr.cu`, compiled when the
//! model loads, and round to BF16 where the model does.
use super::{LAYERS, heads};
use anyhow::{Context, Result, ensure};
use cudarc::{
    cublas::{
        CudaBlas, Gemm, GemmConfig,
        sys::cublasOperation_t::{CUBLAS_OP_N, CUBLAS_OP_T},
    },
    driver::{CudaContext, CudaFunction, CudaSlice, CudaStream, LaunchConfig, PushKernelArg},
    nvrtc::compile_ptx,
};
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) const NAME: &str = "cuda";

const WIDTH: usize = 2560;
const HEADS: i32 = 32;
const KV_HEADS: i32 = 8;
const HEAD_DIM: usize = 128;
const FEED_FORWARD: usize = 9728;
const THETA: f32 = 5e6;
const HEADER_BYTES: u64 = 1 << 20;

type Buf = CudaSlice<f32>;

pub(super) struct Backend {
    stream: Arc<CudaStream>,
    blas: CudaBlas,
    weights: HashMap<String, Buf>,
    functions: HashMap<&'static str, CudaFunction>,
}

macro_rules! launch {
    ($m:expr, $name:literal, $blocks:expr, $lanes:expr, $($arg:expr),+) => {{
        let mut call = $m.stream.launch_builder(&$m.functions[$name]);
        $(call.arg($arg);)+
        let config = LaunchConfig {
            grid_dim: ($blocks as u32, 1, 1),
            block_dim: ($lanes, 1, 1),
            shared_mem_bytes: 0,
        };
        // SAFETY: the arguments match the kernel's signature in native/qr.cu.
        // Widths and row counts were checked, and give a grid that covers the
        // buffers exactly. The stream keeps the buffers alive.
        unsafe { call.launch(config)?; }
    }};
}

/// Copy one safetensors file to the GPU, widening BF16 to FP32.
fn read_weights(path: &Path, stream: &Arc<CudaStream>) -> Result<HashMap<String, Buf>> {
    let mut file = std::fs::File::open(path)?;
    let mut len = [0; 8];
    file.read_exact(&mut len)?;
    let size = u64::from_le_bytes(len);
    ensure!(size <= HEADER_BYTES, "oversize header");
    let mut header = vec![0; size as usize];
    file.read_exact(&mut header)?;
    let tensors: HashMap<String, serde_json::Value> = serde_json::from_slice(&header)?;
    let available = file.metadata()?.len().saturating_sub(8 + size);
    let mut raw = vec![0; 2 << 20];
    let mut floats = vec![0f32; raw.len() / 2];
    let mut weights = HashMap::new();
    for (name, tensor) in tensors {
        if name == "__metadata__" {
            continue;
        }
        ensure!(tensor["dtype"] == "BF16", "{name} is not BF16");
        let offset = |i: usize| tensor["data_offsets"][i].as_u64().context("missing offset");
        let (start, end) = (offset(0)?, offset(1)?);
        ensure!(
            start < end && end <= available && (end - start).is_multiple_of(2),
            "{name} has invalid offsets"
        );
        file.seek(SeekFrom::Start(8 + size + start))?;
        let n = (end - start) as usize / 2;
        let mut buffer = stream.alloc_zeros::<f32>(n)?;
        for pos in (0..n).step_by(floats.len()) {
            let count = (n - pos).min(floats.len());
            file.read_exact(&mut raw[..count * 2])?;
            let (pairs, _) = raw[..count * 2].as_chunks::<2>();
            for (v, x) in floats.iter_mut().zip(pairs) {
                *v = f32::from_le_bytes([0, 0, x[0], x[1]]);
            }
            stream.memcpy_htod(&floats[..count], &mut buffer.slice_mut(pos..pos + count))?;
        }
        weights.insert(name, buffer);
    }
    Ok(weights)
}

impl Backend {
    pub(super) fn load(shards: &[PathBuf]) -> Result<Self> {
        let ctx = CudaContext::new(0).context("opening the first CUDA device")?;
        let stream = ctx.default_stream();
        let blas = CudaBlas::new(stream.clone())?;
        let ptx = compile_ptx(include_str!("../../native/qr.cu")).context("compiling qr.cu")?;
        let module = ctx.load_module(ptx)?;
        let mut functions = HashMap::new();
        for name in [
            "gather",
            "qr_norm",
            "rotary",
            "attend",
            "residual",
            "gate",
            "qr_capture",
        ] {
            functions.insert(name, module.load_function(name)?);
        }
        let mut weights = HashMap::new();
        for shard in shards {
            weights.extend(read_weights(shard, &stream)?);
        }
        Ok(Self {
            stream,
            blas,
            weights,
            functions,
        })
    }

    /// The attention mass each token gets from tokens `start..`, summed over
    /// the scoring heads and averaged over those tokens.
    pub(super) fn attention(&self, ids: &[u32], start: usize) -> Result<Vec<f32>> {
        let t = i32::try_from(ids.len())?;
        ensure!(start < ids.len(), "the prompt has no query");
        let first = i32::try_from(start)?;
        let mut x = self.gather(ids)?;
        let mut scores = self.stream.alloc_zeros(ids.len())?;
        for i in 0..LAYERS {
            let p = format!("layers.{i}");
            let z = self.norm(&x, &format!("{p}.input_layernorm"))?;
            let q = self.rotated(&z, &p, "q", HEADS, t)?;
            let k = self.rotated(&z, &p, "k", KV_HEADS, t)?;
            for head in heads(i) {
                launch!(
                    self,
                    "qr_capture",
                    t - first,
                    32,
                    &q,
                    &k,
                    &mut scores,
                    &first,
                    &t,
                    head
                );
            }
            // The last layer is there only for its scoring head.
            if i + 1 < LAYERS {
                self.rest(&mut x, &z, &p, &q, &k, t)?;
            }
        }
        Ok(self.stream.clone_dtoh(&scores)?)
    }

    fn weight(&self, name: &str) -> Result<&Buf> {
        let weight = self.weights.get(&format!("{name}.weight"));
        weight.with_context(|| format!("missing {name}"))
    }

    fn gather(&self, ids: &[u32]) -> Result<Buf> {
        let table = self.weight("embed_tokens")?;
        ensure!(
            ids.iter().all(|&i| (i as usize) < table.len() / WIDTH),
            "a token is not in the vocabulary"
        );
        let inputs = self.stream.clone_htod(ids)?;
        let mut x = self.stream.alloc_zeros(WIDTH * ids.len())?;
        let width = WIDTH as i32;
        let blocks = ids.len() * (WIDTH / 256);
        launch!(self, "gather", blocks, 256, table, &inputs, &mut x, &width);
        Ok(x)
    }

    fn norm(&self, x: &Buf, name: &str) -> Result<Buf> {
        let w = self.weight(name)?;
        ensure!(
            w.len() == WIDTH && x.len().is_multiple_of(WIDTH),
            "{name} has an unexpected size"
        );
        let mut z = self.stream.alloc_zeros(x.len())?;
        let width = WIDTH as i32;
        launch!(self, "qr_norm", x.len() / WIDTH, 32, x, w, &mut z, &width);
        Ok(z)
    }

    /// Multiply the rows of `x` by a matrix with `width` outputs.
    fn linear(&self, x: &Buf, name: &str, n: usize, width: usize) -> Result<Buf> {
        let w = self.weight(name)?;
        let inner = x.len() / n;
        ensure!(
            inner * n == x.len() && w.len() == inner * width,
            "{name} has an unexpected size"
        );
        let mut out = self.stream.alloc_zeros(n * width)?;
        let cfg = GemmConfig {
            transa: CUBLAS_OP_T,
            transb: CUBLAS_OP_N,
            m: width as i32,
            n: n as i32,
            k: inner as i32,
            lda: inner as i32,
            ldb: inner as i32,
            ldc: width as i32,
            alpha: 1.,
            beta: 0.,
        };
        // SAFETY: row-major `w` and `x` are column-major transposes, and the
        // sizes checked above make every leading dimension fit its buffer.
        unsafe {
            self.blas.gemm(cfg, w, x, &mut out)?;
        }
        Ok(out)
    }

    /// Normalized queries or keys with rotary positions.
    fn rotated(&self, z: &Buf, p: &str, key: &str, heads: i32, t: i32) -> Result<Buf> {
        let n = z.len() / WIDTH;
        let outputs = heads as usize * HEAD_DIM;
        let raw = self.linear(z, &format!("{p}.self_attn.{key}_proj"), n, outputs)?;
        let w = self.weight(&format!("{p}.self_attn.{key}_norm"))?;
        ensure!(w.len() == HEAD_DIM, "{p}.{key}_norm has an unexpected size");
        let mut out = self.stream.alloc_zeros(raw.len())?;
        let blocks = n * heads as usize;
        launch!(
            self, "rotary", blocks, 32, &raw, w, &mut out, &heads, &t, &THETA
        );
        Ok(out)
    }

    /// The layer's attention output and feed-forward block, added to `x`.
    fn rest(&self, x: &mut Buf, z: &Buf, p: &str, q: &Buf, k: &Buf, t: i32) -> Result<()> {
        let n = x.len() / WIDTH;
        let (row, wide) = (n * (WIDTH / 256), n * (FEED_FORWARD / 256));
        let values = KV_HEADS as usize * HEAD_DIM;
        let v = self.linear(z, &format!("{p}.self_attn.v_proj"), n, values)?;
        let blocks = n * HEADS as usize;
        let mut a = self.stream.alloc_zeros(blocks * HEAD_DIM)?;
        launch!(self, "attend", blocks, 32, q, k, &v, &mut a, &t, &HEADS);
        let y = self.linear(&a, &format!("{p}.self_attn.o_proj"), n, WIDTH)?;
        launch!(self, "residual", row, 256, &mut *x, &y);
        let z = self.norm(x, &format!("{p}.post_attention_layernorm"))?;
        let mut g = self.linear(&z, &format!("{p}.mlp.gate_proj"), n, FEED_FORWARD)?;
        let u = self.linear(&z, &format!("{p}.mlp.up_proj"), n, FEED_FORWARD)?;
        launch!(self, "gate", wide, 256, &mut g, &u);
        let y = self.linear(&g, &format!("{p}.mlp.down_proj"), n, WIDTH)?;
        launch!(self, "residual", row, 256, &mut *x, &y);
        Ok(())
    }
}
