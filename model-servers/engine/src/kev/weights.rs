//! The model's tensors: packed 4-bit weights and a few small float vectors.
use anyhow::{Context, Result, ensure};
use half::bf16;
use kev_loader::{MappedTensor, Stage, Tensor};
use std::collections::HashMap;

/// Bytes of a packed tensor.
pub(super) enum Packed {
    Owned(Vec<u8>),
    Mapped(MappedTensor),
}

impl std::ops::Deref for Packed {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Mapped(bytes) => bytes,
        }
    }
}

/// Tensors in main memory, by name.
#[derive(Default)]
pub(super) struct Tensors {
    /// The 4-bit weights. A GPU backend empties this.
    pub raw: HashMap<String, Packed>,
    pub floats: HashMap<String, Vec<f32>>,
}

/// The tensors, and what a GPU backend made of them.
pub(super) struct Store {
    pub options: super::Options,
    pub tensors: Tensors,
    #[cfg(all(target_os = "macos", feature = "metal"))]
    pub metal: super::metal::Gpu,
    #[cfg(all(target_os = "linux", feature = "cuda"))]
    pub cuda: Option<super::cuda::Gpu>,
}

/// The name without the export's prefix. `None` for the language-model output,
/// which a decision model does not use.
fn short(name: &str) -> Option<&str> {
    if name.starts_with("language_model.lm_head.") {
        return None;
    }
    Some(name.trim_start_matches("language_model.model."))
}

/// Tensors small enough to keep as floats.
fn is_float(name: &str) -> bool {
    name.starts_with("head.")
        || name.contains("norm.")
        || name.ends_with("A_log")
        || name.ends_with("dt_bias")
        || name.ends_with("conv1d.weight")
}

/// Whether a float tensor is stored in 32 bits. The others are BF16.
pub(super) fn is_f32(name: &str) -> bool {
    name.starts_with("head.")
        || name.ends_with("A_log")
        || name.ends_with("linear_attn.norm.weight")
}

impl Stage for Tensors {
    type Output = Self;

    fn accepts_mapping(&self) -> bool {
        true
    }

    fn mapped(&mut self, tensor: &Tensor, data: MappedTensor) -> Result<()> {
        if let Some(name) = short(&tensor.name) {
            let old = self.raw.insert(name.into(), Packed::Mapped(data));
            ensure!(old.is_none(), "duplicate tensor {name}");
        }
        Ok(())
    }

    fn write(&mut self, tensor: &Tensor, offset: u64, data: &[u8]) -> Result<()> {
        let Some(name) = short(&tensor.name) else {
            return Ok(());
        };
        let slot = self
            .raw
            .entry(name.into())
            .or_insert_with(|| Packed::Owned(Vec::new()));
        let Packed::Owned(bytes) = slot else {
            anyhow::bail!("duplicate tensor {name}")
        };
        ensure!(bytes.len() as u64 == offset, "duplicate tensor {name}");
        if offset == 0 {
            bytes.try_reserve_exact(usize::try_from(tensor.bytes)?)?;
        }
        bytes.extend_from_slice(data);
        Ok(())
    }

    fn commit(mut self) -> Result<Self> {
        let names: Vec<_> = self.raw.keys().filter(|k| is_float(k)).cloned().collect();
        for name in names {
            let raw = self.raw.remove(&name).context("a listed tensor")?;
            let values = if is_f32(&name) {
                let (words, _) = raw.as_chunks::<4>();
                words.iter().map(|w| f32::from_le_bytes(*w)).collect()
            } else {
                as_bf16(&raw).map(f32::from).collect()
            };
            self.floats.insert(name, values);
        }
        Ok(self)
    }
}

impl Tensors {
    pub fn vec(&self, name: &str) -> &[f32] {
        &self.floats[name]
    }
}

impl Store {
    pub fn new(options: super::Options, tensors: Tensors) -> Self {
        Self {
            options,
            tensors,
            #[cfg(all(target_os = "macos", feature = "metal"))]
            metal: Default::default(),
            #[cfg(all(target_os = "linux", feature = "cuda"))]
            cuda: None,
        }
    }

    /// Score on this build's GPU.
    pub fn gpu_scores(&mut self, prefix: &[u32], rows: &[super::Row]) -> Result<Vec<f32>> {
        ensure!(!self.options.cpu, "the model was loaded for the CPU");
        #[cfg(all(target_os = "macos", feature = "metal"))]
        return self.metal_scores(prefix, rows);
        #[cfg(all(target_os = "linux", feature = "cuda"))]
        return self.cuda_scores(prefix, rows);
        #[cfg(not(any(
            all(target_os = "macos", feature = "metal"),
            all(target_os = "linux", feature = "cuda")
        )))]
        anyhow::bail!(
            "no GPU backend for {} tokens and {} rows",
            prefix.len(),
            rows.len()
        )
    }
}

fn as_bf16(bytes: &[u8]) -> impl Iterator<Item = bf16> + '_ {
    bytes.as_chunks().0.iter().map(|x| bf16::from_le_bytes(*x))
}

/// Expand 4-bit values. Each group of 64 has its own scale and bias.
pub(super) fn unpack(data: &[u8], scales: &[u8], biases: &[u8], out: &mut [f32]) {
    for (((src, dst), scale), bias) in data
        .as_chunks::<32>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<64>().0.iter_mut())
        .zip(as_bf16(scales))
        .zip(as_bf16(biases))
    {
        let scale = f32::from(scale);
        let bias = f32::from(bias);
        for (&p, d) in src.iter().zip(dst.as_chunks_mut::<2>().0.iter_mut()) {
            d[0] = (p & 15) as f32 * scale + bias;
            d[1] = (p >> 4) as f32 * scale + bias;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_order_and_group_bias() {
        let mut v = [0.; 128];
        unpack(
            &[0x51; 64],
            &[0x80, 0x3f, 0x00, 0x40],
            &[0, 0, 0x80, 0xbf],
            &mut v,
        );
        assert_eq!(&v[..2], &[1., 5.]);
        assert_eq!(&v[64..66], &[1., 9.]);
    }
}
