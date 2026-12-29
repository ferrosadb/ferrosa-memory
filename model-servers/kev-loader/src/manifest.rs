//! Tensor names, types and byte ranges inside the files of the export.
use anyhow::{Context, Result, ensure};
use std::io::Read;

/// Largest safetensors header the reader accepts.
const HEADER_BYTES: u64 = 1 << 20;
const MAX_TENSORS: usize = 2048;
const MAX_RANK: usize = 8;

/// One tensor of the export.
#[derive(Debug)]
pub struct Tensor {
    pub name: String,
    /// The safetensors name: `U32`, `BF16` or `F32`.
    pub dtype: String,
    pub shape: Vec<u64>,
    pub bytes: u64,
    /// Where it starts in its file.
    pub(crate) start: u64,
}

/// The decision head.
///
/// `head.pt` is a ZIP archive with uncompressed members, so the four tensors
/// sit at fixed offsets in the one file the digest allows. The pickle inside
/// is never interpreted.
pub(crate) fn head() -> Vec<Tensor> {
    [
        ("q.weight", 3264, 4096),
        ("q.bias", 4197632, 1),
        ("k.weight", 4198720, 4096),
        ("k.bias", 8393088, 1),
    ]
    .into_iter()
    .map(|(name, start, cols)| Tensor {
        name: format!("head.{name}"),
        dtype: "F32".into(),
        shape: if cols == 1 {
            vec![256]
        } else {
            vec![256, cols]
        },
        bytes: 256 * cols * 4,
        start,
    })
    .collect()
}

/// Read a safetensors header. The tensors come back in file order and cover
/// the rest of the file with no gap.
pub(crate) fn shard(f: &mut impl Read, file_len: u64) -> Result<Vec<Tensor>> {
    let mut prefix = [0; 8];
    f.read_exact(&mut prefix)?;
    let size = u64::from_le_bytes(prefix);
    ensure!(size <= HEADER_BYTES, "oversize header");
    let mut header = vec![0; size as usize];
    f.read_exact(&mut header)?;
    let entries: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&header)?;
    ensure!(entries.len() <= MAX_TENSORS, "too many tensors");
    let data = size + 8;
    let mut tensors = entries
        .into_iter()
        .filter(|(name, _)| name != "__metadata__")
        .map(|(name, entry)| tensor(name, &entry, data))
        .collect::<Result<Vec<_>>>()?;
    tensors.sort_unstable_by_key(|t| t.start);
    let mut cursor = data;
    for t in &tensors {
        ensure!(cursor == t.start, "noncontiguous data");
        cursor = cursor.checked_add(t.bytes).context("length overflow")?;
    }
    ensure!(cursor == file_len, "truncated or trailing tensor data");
    Ok(tensors)
}

fn tensor(name: String, entry: &serde_json::Value, data: u64) -> Result<Tensor> {
    let dtype = entry["dtype"].as_str().context("missing dtype")?;
    let width = match dtype {
        "BF16" => 2,
        "U32" | "F32" => 4,
        _ => anyhow::bail!("invalid dtype"),
    };
    let shape: Vec<u64> = serde_json::from_value(entry["shape"].clone())?;
    ensure!(shape.len() <= MAX_RANK, "tensor rank exceeds budget");
    let bytes = shape
        .iter()
        .try_fold(width, |n: u64, x| n.checked_mul(*x))
        .context("shape overflow")?;
    let [start, end]: [u64; 2] = serde_json::from_value(entry["data_offsets"].clone())?;
    ensure!(
        bytes > 0 && start.checked_add(bytes) == Some(end),
        "shape/offset mismatch"
    );
    Ok(Tensor {
        name,
        dtype: dtype.into(),
        shape,
        bytes,
        start: start.checked_add(data).context("offset overflow")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_headers() {
        for json in [
            r#"{"q":{"dtype":"F32","shape":[2],"data_offsets":[0,8]}}"#,
            r#"{"q":{"dtype":"F32","shape":[18446744073709551615],"data_offsets":[0,4]}}"#,
            r#"{"q":{"dtype":"F32","shape":[1],"data_offsets":[1,5]}}"#,
            r#"{"q":{"dtype":"I8","shape":[4],"data_offsets":[0,4]}}"#,
        ] {
            let file = file(json, 4);
            assert!(shard(&mut &file[..], file.len() as u64).is_err(), "{json}");
        }
        let good = file(
            r#"{"q":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}"#,
            4,
        );
        assert_eq!(
            shard(&mut &good[..], good.len() as u64).unwrap()[0].bytes,
            4
        );
    }

    fn file(json: &str, data: usize) -> Vec<u8> {
        let mut file = (json.len() as u64).to_le_bytes().to_vec();
        file.extend(json.as_bytes());
        file.resize(file.len() + data, 0);
        file
    }
}
