//! The reader commits only complete, verified files, read forwards once.
use super::*;
use std::{cell::Cell, io::Cursor};

/// Records the blocks it gets and whether it was committed.
struct Sink<'a> {
    calls: Vec<(u64, usize)>,
    stop: bool,
    committed: &'a Cell<bool>,
}

impl<'a> Sink<'a> {
    fn new(committed: &'a Cell<bool>) -> Self {
        Self {
            calls: vec![],
            stop: false,
            committed,
        }
    }
}

impl Stage for Sink<'_> {
    type Output = Vec<(u64, usize)>;
    fn write(&mut self, _: &Tensor, offset: u64, b: &[u8]) -> Result<()> {
        ensure!(!self.stop, "cancelled");
        self.calls.push((offset, b.len()));
        Ok(())
    }
    fn commit(self) -> Result<Self::Output> {
        self.committed.set(true);
        Ok(self.calls)
    }
}

/// `Checkpoint::load` for a made-up manifest and any reader.
fn load_files<S: Stage, R: Read>(
    manifest: &str,
    mut stage: S,
    mut open: impl FnMut(&str) -> (R, u64),
) -> Result<S::Output> {
    for line in manifest.lines() {
        let (digest, name) = entry(line)?;
        let (r, size) = open(name);
        stream_file(r, size, name, digest, &mut stage)?;
    }
    stage.commit()
}

/// One shard with one tensor, one block and four bytes long.
fn fixture() -> Vec<u8> {
    let h = br#"{"t":{"dtype":"U32","shape":[65537],"data_offsets":[0,262148]}}"#;
    let mut v = (h.len() as u64).to_le_bytes().to_vec();
    v.extend(h);
    v.resize(v.len() + BLOCK + 4, 42);
    v
}

fn manifest_of(shard: &[u8]) -> String {
    format!(
        "{}  model.safetensors\n{}  config.json",
        hex(&Sha256::digest(shard)),
        hex(&Sha256::digest(b"ok"))
    )
}

#[test]
fn forward_only_and_late_corruption() {
    let committed = Cell::new(false);
    let mut input = fixture();
    let manifest = manifest_of(&input);
    let run = |data: &[u8], last: &[u8]| {
        load_files(&manifest, Sink::new(&committed), |name| {
            let bytes = if name == "config.json" { last } else { data };
            (Cursor::new(bytes.to_owned()), bytes.len() as u64)
        })
    };
    assert!(run(&input, b"no").is_err());
    assert!(!committed.get());
    assert_eq!(run(&input, b"ok").unwrap(), [(0, BLOCK), (BLOCK as u64, 4)]);
    assert!(committed.replace(false));
    *input.last_mut().unwrap() ^= 1;
    assert!(run(&input, b"ok").is_err());
    assert!(!committed.get());
}

#[test]
fn cancel_does_not_read_next_block() {
    let committed = Cell::new(false);
    let input = fixture();
    let mut reader = Cursor::new(&input);
    let mut sink = Sink::new(&committed);
    sink.stop = true;
    let size = input.len() as u64;
    assert!(stream_file(&mut reader, size, "model.safetensors", "", &mut sink).is_err());
    assert_eq!(reader.position(), size - 4);
    assert!(!committed.get());
}

/// Cannot seek and returns short reads. The digest must cover exactly the
/// bytes returned.
struct Short<'a>(&'a [u8]);

impl Read for Short<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(113);
        self.0.read(&mut buf[..n])
    }
}

#[test]
fn one_open_per_file_even_with_short_reads() {
    let committed = Cell::new(false);
    let data = fixture();
    let mut names = Vec::new();
    let calls = load_files(&manifest_of(&data), Sink::new(&committed), |name| {
        names.push(name.to_owned());
        let bytes: &[u8] = if name == "config.json" { b"ok" } else { &data };
        (Short(bytes), bytes.len() as u64)
    })
    .unwrap();
    assert_eq!(names, ["model.safetensors", "config.json"]);
    assert_eq!(calls, [(0, BLOCK), (BLOCK as u64, 4)]);
    assert!(committed.get());
}

#[test]
fn growing_or_truncated_file_never_commits() {
    let data = fixture();
    let committed = Cell::new(false);
    let size = data.len() as u64;
    for bytes in [
        &data[..data.len() - 1],
        &[data.as_slice(), b"x"].concat()[..],
    ] {
        let open = |_: &str| (Short(bytes), size);
        assert!(load_files(&manifest_of(&data), Sink::new(&committed), open).is_err());
        assert!(!committed.get());
    }
}

#[test]
fn a_missing_or_wrong_file_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let committed = Cell::new(false);
    let error = Checkpoint::load(dir.path(), Sink::new(&committed)).unwrap_err();
    assert!(format!("{error:#}").contains("config.json"), "{error:#}");
    std::fs::write(dir.path().join("config.json"), "{}").unwrap();
    let error = Checkpoint::load(dir.path(), Sink::new(&committed)).unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("config.json") && text.contains("checksum mismatch"),
        "{text}"
    );
    assert!(!committed.get());
}

#[test]
fn the_manifest_is_ten_digests() {
    assert_eq!(FILES.lines().count(), 10);
    for line in FILES.lines() {
        let (digest, name) = entry(line).unwrap();
        assert_eq!(digest.len(), 64, "{name}");
    }
    assert_eq!(Checkpoint::revision().len(), 32);
}
