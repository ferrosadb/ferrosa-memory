//! Whole tensors borrowed from a verified private copy of a shard.
//!
//! MLX can use a packed tensor in place when it is aligned, and the export's
//! JSON headers have arbitrary lengths. So each shard is copied to an unlinked
//! temporary file, shifted by up to seven bytes. The copy is hashed, not the
//! source: nobody else can write to it afterwards.
use crate::{Stage, manifest, matches};
use anyhow::{Context, Result, ensure};
use memmap2::Mmap;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufWriter, Read, Seek, Write},
    ops::{Deref, Range},
    sync::Arc,
};

/// A tensor's bytes. The mapping lives as long as any tensor of its shard.
pub struct MappedTensor {
    owner: Arc<Mmap>,
    range: Range<usize>,
}

impl Deref for MappedTensor {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.owner[self.range.clone()]
    }
}

/// Copy `src` to a temporary file, with padding in front that aligns the data.
fn copy(mut src: &File) -> std::io::Result<(Mmap, usize)> {
    let mut file = BufWriter::with_capacity(1 << 20, tempfile::tempfile()?);
    let mut header = [0; 8];
    src.read_exact(&mut header)?;
    let pad = (8 - (u64::from_le_bytes(header) % 8) as usize) % 8;
    file.write_all(&[0; 8][..pad])?;
    file.write_all(&header)?;
    std::io::copy(&mut src, &mut file)?;
    let file = file.into_inner().map_err(|e| e.into_error())?;
    // SAFETY: the file has no name and this is its only handle, dropped when
    // this function returns. Nothing can write to it while it is mapped.
    let map = unsafe { Mmap::map(&file)? };
    Ok((map, pad))
}

/// Stage a shard from a private copy. `false` means there was no room for one
/// and nothing was staged: read the shard into memory instead.
pub(crate) fn try_stage(mut src: &File, digest: &str, stage: &mut impl Stage) -> Result<bool> {
    let (map, pad) = match copy(src) {
        Ok(copy) => copy,
        Err(error) => {
            tracing::warn!(%error, "no temporary copy of a shard; reading it into memory instead");
            src.rewind()?;
            return Ok(false);
        }
    };
    matches(&Sha256::digest(&map[pad..]), digest)?;
    let owner = Arc::new(map);
    for t in manifest::shard(&mut &owner[pad..], (owner.len() - pad) as u64)? {
        let start = usize::try_from(t.start)? + pad;
        let end = start
            .checked_add(usize::try_from(t.bytes)?)
            .context("range overflow")?;
        ensure!(end <= owner.len(), "truncated tensor");
        let data = MappedTensor {
            owner: owner.clone(),
            range: start..end,
        };
        stage.mapped(&t, data)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Tensor, hex};

    /// Keeps the mappings, as a backend does.
    #[derive(Default)]
    struct Keep(Vec<MappedTensor>);

    impl Stage for Keep {
        type Output = Self;
        fn write(&mut self, _: &Tensor, _: u64, _: &[u8]) -> Result<()> {
            anyhow::bail!("expected a mapping")
        }
        fn mapped(&mut self, _: &Tensor, data: MappedTensor) -> Result<()> {
            self.0.push(data);
            Ok(())
        }
        fn commit(self) -> Result<Self> {
            Ok(self)
        }
    }

    #[test]
    fn a_mapped_tensor_is_aligned_verified_and_outlives_its_source() -> Result<()> {
        let json = br#"{"t":{"dtype":"U32","shape":[2],"data_offsets":[0,8]}}"#;
        assert_ne!(json.len() % 8, 0);
        let mut bytes = (json.len() as u64).to_le_bytes().to_vec();
        bytes.extend(json);
        bytes.extend(*b"DATADATA");
        let digest = hex(&Sha256::digest(&bytes));
        let mut src = tempfile::tempfile()?;
        src.write_all(&bytes)?;

        src.rewind()?;
        let mut kept = Keep::default();
        assert!(try_stage(&src, &digest, &mut kept)?);
        src.set_len(0)?;
        assert_eq!(&*kept.0[0], b"DATADATA");
        assert_eq!(kept.0[0].as_ptr() as usize % 8, 0);

        bytes[20] ^= 1;
        src.rewind()?;
        src.write_all(&bytes)?;
        src.rewind()?;
        let mut kept = Keep::default();
        let error = try_stage(&src, &digest, &mut kept).unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"));
        assert!(kept.0.is_empty());
        Ok(())
    }
}
