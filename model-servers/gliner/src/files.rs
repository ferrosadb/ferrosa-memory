//! Finding a GLiNER export and checking every file the engine will open.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Published checksums of the exports this server was tested with.
const GLINER25: &str = include_str!("../checksums/gliner2.5-multi-v1-fp16.sha256");
const GLINER2: &str = include_str!("../checksums/gliner2-multi-v1-fp16.sha256");

const MANIFEST: &str = "boundary_manifest.json";
const ENCODER: &str = "encoder_fp16.onnx";
/// Only GLiNER2 has this one.
const SPANS: &str = "span_rep_fp16.onnx";
/// The folders published repositories keep the FP16 files in.
const FOLDERS: [&str; 3] = ["", "fp16_25", "fp16_v2"];
const SPAN_FILES: [&str; 9] = [
    ENCODER,
    "classifier_fp16.onnx",
    "count_lstm_fixed_fp16.onnx",
    "count_pred_argmax_fp16.onnx",
    "schema_gather_fp16.onnx",
    "scorer_fp16.onnx",
    SPANS,
    "token_gather_fp16.onnx",
    "tokenizer.json",
];
const BOUNDARY_FILES: [&str; 5] = [
    ENCODER,
    MANIFEST,
    "classifier_fp16.onnx",
    "routed_gather_fp16.onnx",
    "tokenizer.json",
];

/// Which GLiNER generation an export holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Architecture {
    /// GLiNER2.5. Reads long text in overlapping windows.
    Boundary,
    /// GLiNER2. Reads the whole text at once and numbers each relation.
    Span,
}

impl Architecture {
    fn checksums(self) -> &'static str {
        match self {
            Self::Boundary => GLINER25,
            Self::Span => GLINER2,
        }
    }

    /// The published model whose checksums are built in.
    pub fn model_name(self) -> &'static str {
        match self {
            Self::Boundary => "gliner2.5-multi-v1",
            Self::Span => "gliner2-multi-v1",
        }
    }
}

/// An export on disk and the checksums its files must have.
#[derive(Debug)]
pub struct Export {
    root: PathBuf,
    architecture: Architecture,
    checksums: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Buckets {
    length_buckets: Vec<u32>,
}

impl Export {
    /// Find the FP16 export in `dir`. `checksums` names a list in the format
    /// `sha256sum` writes and replaces the built-in one.
    ///
    /// # Errors
    ///
    /// `dir` holds no FP16 export or a part of one, or the list cannot be read.
    pub fn find(dir: &Path, checksums: Option<&Path>) -> Result<Self> {
        let root = FOLDERS
            .iter()
            .map(|folder| dir.join(folder))
            .find(|root| root.join(ENCODER).is_file())
            .with_context(|| {
                format!(
                    "{} holds no FP16 GLiNER export: {ENCODER} is not in it",
                    dir.display()
                )
            })?;
        let architecture = if root.join(MANIFEST).is_file() {
            Architecture::Boundary
        } else if root.join(SPANS).is_file() {
            Architecture::Span
        } else {
            bail!(
                "{} is not a whole export: GLiNER2.5 has {MANIFEST} and GLiNER2 has {SPANS}",
                root.display()
            );
        };
        let checksums = match checksums {
            None => parse(architecture.checksums())?,
            Some(path) => std::fs::read_to_string(path)
                .map_err(anyhow::Error::from)
                .and_then(|list| parse(&list))
                .with_context(|| format!("checksum list {}", path.display()))?,
        };
        Ok(Self {
            root,
            architecture,
            checksums,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn architecture(&self) -> Architecture {
        self.architecture
    }

    /// Check every file the engine opens. Returns one digest over all of
    /// them, which changes when any file does.
    ///
    /// # Errors
    ///
    /// Names the first file that is missing, is not in the list, or has
    /// another checksum.
    pub fn verify(&self) -> Result<String> {
        let mut revision = Sha256::new();
        for name in self.files()? {
            let path = self.root.join(&name);
            let expected = self
                .checksums
                .get(&name)
                .with_context(|| format!("{} has no entry in the checksum list", path.display()))?;
            let actual = digest(&path).with_context(|| path.display().to_string())?;
            ensure!(
                actual == *expected,
                "{} is damaged or a different version: its SHA-256 is {actual}, expected {expected}",
                path.display()
            );
            revision.update(format!("{actual}  {name}\n"));
        }
        Ok(hex(&revision.finalize()))
    }

    /// The files the engine opens, in a fixed order.
    fn files(&self) -> Result<Vec<String>> {
        let mut files: Vec<String> = match self.architecture {
            Architecture::Span => SPAN_FILES.map(String::from).into(),
            Architecture::Boundary => {
                let path = self.root.join(MANIFEST);
                let buckets: Buckets = std::fs::read(&path)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| Ok(serde_json::from_slice(&json)?))
                    .with_context(|| path.display().to_string())?;
                let heads = buckets.length_buckets.iter();
                BOUNDARY_FILES
                    .map(String::from)
                    .into_iter()
                    .chain(heads.map(|n| format!("boundary_head_L{n}_fp16.onnx")))
                    .collect()
            }
        };
        // ONNX Runtime opens a graph's weight file by itself when it has one.
        let weights: Vec<_> = files
            .iter()
            .map(|name| format!("{name}.data"))
            .filter(|name| self.root.join(name).exists())
            .collect();
        files.extend(weights);
        files.sort_unstable();
        files.dedup();
        Ok(files)
    }
}

/// Read a `sha256sum` list: 64 hexadecimal digits, two characters, a name.
fn parse(list: &str) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    for (index, line) in list.lines().enumerate() {
        let entry = line
            .split_once("  ")
            .or_else(|| line.split_once(" *"))
            .filter(|(sum, name)| {
                sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()) && !name.is_empty()
            });
        let Some((sum, name)) = entry else {
            bail!("line {} is not `<sha256>  <file>`", index + 1);
        };
        let known = files.insert(name.to_owned(), sum.to_ascii_lowercase());
        ensure!(known.is_none(), "{name} is listed twice");
    }
    ensure!(!files.is_empty(), "is empty");
    Ok(files)
}

fn digest(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut block = vec![0; 1 << 20];
    loop {
        let count = file.read(&mut block)?;
        if count == 0 {
            return Ok(hex(&hash.finalize()));
        }
        hash.update(&block[..count]);
    }
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A boundary export of one bucket whose files hold their own names.
    fn export(folder: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(folder);
        std::fs::create_dir_all(&root).unwrap();
        for name in BOUNDARY_FILES {
            std::fs::write(root.join(name), name).unwrap();
        }
        std::fs::write(root.join(MANIFEST), r#"{"length_buckets":[64]}"#).unwrap();
        std::fs::write(root.join("boundary_head_L64_fp16.onnx"), "head").unwrap();
        (dir, root)
    }

    fn list(root: &Path) -> PathBuf {
        let mut list = String::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            list += &format!("{}  {name}\n", digest(&path).unwrap());
        }
        let path = root.join("SHA256SUMS");
        std::fs::write(&path, list).unwrap();
        path
    }

    #[test]
    fn a_whole_export_verifies_wherever_its_files_are() {
        let mut revisions = Vec::new();
        for folder in FOLDERS {
            let (dir, root) = export(folder);
            let list = list(&root);
            let export = Export::find(dir.path(), Some(&list)).unwrap();
            assert_eq!(export.architecture(), Architecture::Boundary);
            assert_eq!(export.root(), root);
            revisions.push(export.verify().unwrap());
        }
        revisions.dedup();
        assert_eq!(revisions.len(), 1, "the same files are the same revision");
    }

    #[test]
    fn a_bad_file_is_named() {
        let (dir, root) = export("");
        let list = list(&root);
        let verify = || {
            let export = Export::find(dir.path(), Some(&list)).unwrap();
            format!("{:#}", export.verify().unwrap_err())
        };
        let head = root.join("boundary_head_L64_fp16.onnx");
        std::fs::write(&head, "HEAD").unwrap();
        let changed = verify();
        assert!(
            changed.contains("boundary_head_L64_fp16.onnx is damaged"),
            "{changed}"
        );
        std::fs::remove_file(&head).unwrap();
        assert!(verify().contains("boundary_head_L64_fp16.onnx"));
        std::fs::write(&head, "head").unwrap();
        std::fs::write(root.join("encoder_fp16.onnx.data"), "weights").unwrap();
        let extra = verify();
        assert!(
            extra.contains("encoder_fp16.onnx.data has no entry"),
            "{extra}"
        );
    }

    #[test]
    fn other_weights_do_not_pass_the_built_in_list() {
        let (dir, _root) = export("");
        let export = Export::find(dir.path(), None).unwrap();
        assert!(export.verify().is_err());
    }

    #[test]
    fn a_directory_without_an_export_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let error = Export::find(dir.path(), None).unwrap_err().to_string();
        assert!(error.contains(ENCODER), "{error}");

        let (dir, root) = export("");
        std::fs::remove_file(root.join(MANIFEST)).unwrap();
        let error = Export::find(dir.path(), None).unwrap_err().to_string();
        assert!(error.contains(MANIFEST), "{error}");
        std::fs::write(root.join(SPANS), "spans").unwrap();
        let export = Export::find(dir.path(), None).unwrap();
        assert_eq!(export.architecture(), Architecture::Span);
    }

    #[test]
    fn built_in_lists_cover_every_file() {
        let span = parse(GLINER2).unwrap();
        assert!(SPAN_FILES.iter().all(|name| span.contains_key(*name)));
        let boundary = parse(GLINER25).unwrap();
        assert!(
            BOUNDARY_FILES
                .iter()
                .all(|name| boundary.contains_key(*name))
        );
        assert_eq!(boundary.len(), BOUNDARY_FILES.len() + 4);
    }

    #[test]
    fn malformed_lists_are_refused() {
        let sum = "a".repeat(64);
        assert!(parse("").is_err());
        assert!(parse("nonsense").is_err());
        assert!(parse(&format!("{sum}  a\n{sum}  a")).is_err());
        assert_eq!(parse(&format!("{sum} *a")).unwrap()["a"], sum);
    }
}
