//! Which files of a folder are read, decided from names and sizes alone.
//!
//! Every file that is not read has a [`Skip`] reason, and the reasons are
//! counted and shown, so nothing is left out silently.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

/// Largest file read as one document. Logs have no limit: they are read in
/// parts.
pub const MAX_DOCUMENT_BYTES: u64 = 2 * 1024 * 1024;

/// How a file's text is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Cut at headings and paragraphs.
    Markdown,
    /// Prose, cut at blank lines.
    Text,
    /// Cut like prose. What is assigned to a secret-sounding name is mostly an
    /// expression, not a secret.
    Code,
    /// Settings: every value of a secret-sounding key is removed.
    Settings,
    /// Read in parts, and only from where the last read ended.
    Log,
}

/// Why something in the folder is not in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    Hidden,
    Ignored,
    BuildOutput,
    Generated,
    Backup,
    SecretName,
    NotSelected,
    Format,
    NotText,
    TooLarge,
    Link,
    Special,
    Name,
    Unreadable,
    OtherVolume,
    NotDownloaded,
    TooDeep,
}

impl Skip {
    /// The reason as shown to a person, after a count.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Hidden => "hidden (name starts with a dot)",
            Self::Ignored => "ignored by .gitignore or .fmemignore",
            Self::BuildOutput => "build output or installed packages",
            Self::Generated => "generated files",
            Self::Backup => "backup copies made by editors",
            Self::SecretName => "names that usually hold secrets",
            Self::NotSelected => "not matched by --files",
            Self::Format => "a format fmem does not read (PDF, Office, images, archives, ...)",
            Self::NotText => "not UTF-8 text",
            Self::TooLarge => "larger than 2 MiB",
            Self::Link => "links",
            Self::Special => "not regular files",
            Self::Name => "names that are not valid UTF-8",
            Self::Unreadable => "could not be read (kept as it was)",
            Self::OtherVolume => "on another volume",
            Self::NotDownloaded => "not downloaded from the cloud (kept as it was)",
            Self::TooDeep => "nested more than 64 folders deep",
        }
    }

    /// Whether this may pass by itself. What is stored for a file is kept
    /// through a temporary reason and removed for a lasting one.
    #[must_use]
    pub fn is_temporary(self) -> bool {
        matches!(
            self,
            Self::Unreadable | Self::OtherVolume | Self::NotDownloaded
        )
    }
}

const MARKDOWN: &[&str] = &["md", "markdown", "mdx", "mdown", "qmd", "rmd"];
const SETTINGS: &[&str] = &[
    "yaml",
    "yml",
    "toml",
    "ini",
    "cfg",
    "conf",
    "config",
    "properties",
    "json",
    "json5",
    "jsonc",
    "plist",
    "tfvars",
    "xml",
];
const CODE: &[&str] = &[
    "asm", "awk", "bash", "bat", "c", "cc", "cjs", "clj", "cljs", "cmake", "cmd", "cpp", "cs",
    "css", "cxx", "dart", "el", "elm", "erl", "ex", "exs", "fish", "fs", "go", "gradle", "graphql",
    "groovy", "h", "hcl", "hh", "hpp", "hrl", "hs", "htm", "html", "ipynb", "java", "jl", "js",
    "jsx", "kt", "kts", "less", "lisp", "lua", "m", "mjs", "mk", "ml", "mm", "nim", "nix", "php",
    "pl", "pm", "proto", "ps1", "py", "pyi", "r", "rb", "rs", "sass", "scala", "scm", "scss", "sh",
    "sql", "sv", "svelte", "swift", "tcl", "tf", "ts", "tsx", "v", "vhd", "vim", "vue", "zig",
    "zsh",
];
const CODE_NAMES: &[&str] = &[
    "brewfile",
    "cmakelists.txt",
    "containerfile",
    "dockerfile",
    "gemfile",
    "jenkinsfile",
    "justfile",
    "makefile",
    "rakefile",
    "vagrantfile",
];
const LOGS: &[&str] = &["log", "jsonl", "ndjson"];

/// Formats that hold no plain text, so opening each file to find out is waste.
const FORMATS: &[&str] = &[
    "7z",
    "a",
    "aac",
    "aiff",
    "ai",
    "apk",
    "avi",
    "avif",
    "bin",
    "bmp",
    "br",
    "bz2",
    "class",
    "dat",
    "db",
    "deb",
    "dll",
    "dmg",
    "doc",
    "docx",
    "dylib",
    "ear",
    "eot",
    "epub",
    "exe",
    "flac",
    "gguf",
    "gif",
    "gz",
    "heic",
    "ico",
    "icns",
    "ipa",
    "iso",
    "jar",
    "jpeg",
    "jpg",
    "key",
    "lz4",
    "m4a",
    "m4v",
    "mkv",
    "mov",
    "mp3",
    "mp4",
    "msi",
    "npy",
    "npz",
    "numbers",
    "o",
    "obj",
    "odp",
    "ods",
    "odt",
    "ogg",
    "onnx",
    "otf",
    "pages",
    "parquet",
    "pdb",
    "pdf",
    "pkg",
    "pkl",
    "png",
    "ppt",
    "pptx",
    "psd",
    "pt",
    "pth",
    "pyc",
    "rar",
    "rlib",
    "rpm",
    "rtf",
    "safetensors",
    "so",
    "sqlite",
    "sqlite3",
    "tar",
    "tgz",
    "tif",
    "tiff",
    "ttf",
    "war",
    "wasm",
    "wav",
    "webm",
    "webp",
    "whl",
    "wmv",
    "woff",
    "woff2",
    "xls",
    "xlsx",
    "xz",
    "zip",
    "zst",
];

const GENERATED_NAMES: &[&str] = &[
    "cargo.lock",
    "composer.lock",
    "flake.lock",
    "gemfile.lock",
    "go.sum",
    "npm-shrinkwrap.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "poetry.lock",
    "uv.lock",
    "yarn.lock",
];
const GENERATED_ENDINGS: &[&str] = &[".min.js", ".min.css", ".map", ".svg", ".pb.go", ".snap"];

/// What editors leave beside a file: its text before the last edit, which
/// would be found beside the text after it.
fn is_backup(name: &str) -> bool {
    name.ends_with('~')
        || (name.starts_with('#') && name.ends_with('#') && name.len() > 1)
        || matches!(extension(name), "bak" | "orig" | "swo" | "swp")
}

const SECRET_EXTENSIONS: &[&str] = &[
    "pem", "p12", "pfx", "jks", "keystore", "kdbx", "ovpn", "ppk", "asc", "gpg", "tfstate", "age",
];
const SECRET_NAMES: &[&str] = &[
    "credentials",
    "secrets",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
];

fn extension(name: &str) -> &str {
    name.rsplit_once('.').map_or("", |(_, ext)| ext)
}

fn holds_secrets(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    SECRET_EXTENSIONS.contains(&extension(name))
        // `server.key` is a private key; Keynote's `.key` is not text either.
        || extension(name) == "key"
        || SECRET_NAMES.contains(&stem)
        || name.ends_with(".env")
        || name.starts_with("env.")
        || name.contains(".tfstate.")
}

/// `app.log`, `app.log.3`, `events.jsonl`.
fn is_log(name: &str) -> bool {
    LOGS.contains(&extension(name))
        || name.rsplit_once('.').is_some_and(|(rest, number)| {
            rest.ends_with(".log") && number.bytes().all(|b| b.is_ascii_digit())
        })
}

/// The `--files` patterns of one folder.
#[derive(Debug, Clone)]
pub struct Selection {
    /// `None` when every readable file is wanted.
    names: Option<GlobSet>,
    paths: GlobSet,
}

impl Selection {
    /// Patterns without a `/` match a file's name in any subfolder; patterns
    /// with one match the path from the monitored folder.
    ///
    /// # Errors
    ///
    /// A pattern that is not a valid glob, named in the message.
    pub fn new(patterns: &[String]) -> anyhow::Result<Self> {
        let (mut names, mut paths) = (GlobSetBuilder::new(), GlobSetBuilder::new());
        for pattern in patterns {
            let glob = GlobBuilder::new(pattern.trim_start_matches("./"))
                .literal_separator(true)
                .case_insensitive(true)
                .build()?;
            if pattern.contains('/') {
                paths.add(glob);
            } else {
                names.add(glob);
            }
        }
        Ok(Self {
            names: (!patterns.is_empty()).then(|| names.build()).transpose()?,
            paths: paths.build()?,
        })
    }

    fn wants(&self, path: &str, name: &str) -> bool {
        self.names
            .as_ref()
            .is_none_or(|names| names.is_match(name) || self.paths.is_match(path))
    }

    /// Whether the regular file at `path` is read, and how.
    ///
    /// # Errors
    ///
    /// The reason it is not.
    pub fn classify(&self, path: &str, size: u64) -> Result<Kind, Skip> {
        let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
        if holds_secrets(&name) {
            return Err(Skip::SecretName);
        }
        if !self.wants(path, &name) {
            return Err(Skip::NotSelected);
        }
        if is_backup(&name) {
            return Err(Skip::Backup);
        }
        if is_log(&name) {
            return Ok(Kind::Log);
        }
        if FORMATS.contains(&extension(&name)) {
            return Err(Skip::Format);
        }
        if GENERATED_NAMES.contains(&name.as_str())
            || GENERATED_ENDINGS.iter().any(|end| name.ends_with(end))
        {
            return Err(Skip::Generated);
        }
        if size > MAX_DOCUMENT_BYTES {
            return Err(Skip::TooLarge);
        }
        Ok(match extension(&name) {
            ext if MARKDOWN.contains(&ext) => Kind::Markdown,
            ext if SETTINGS.contains(&ext) => Kind::Settings,
            ext if CODE.contains(&ext) || CODE_NAMES.contains(&name.as_str()) => Kind::Code,
            _ => Kind::Text,
        })
    }
}

/// Whether a folder called `name` holds packages or build output, given what
/// `beside` it and `inside` it exists. A folder merely called `build` or
/// `target` is read.
pub fn is_build_output(
    name: &str,
    beside: impl Fn(&str) -> bool,
    inside: impl Fn(&str) -> bool,
) -> bool {
    let named = match name {
        "node_modules" | "bower_components" | "__pycache__" => true,
        "target" => ["Cargo.toml", "pom.xml", "build.sbt"]
            .iter()
            .any(|m| beside(m)),
        "build" | "dist" | "out" => [
            "package.json",
            "pyproject.toml",
            "setup.py",
            "build.gradle",
            "build.gradle.kts",
            "CMakeLists.txt",
        ]
        .iter()
        .any(|m| beside(m)),
        "vendor" => ["go.mod", "composer.json"].iter().any(|m| beside(m)),
        _ => false,
    };
    // The markers that tools write into directories they can rebuild.
    named || inside("CACHEDIR.TAG") || inside("pyvenv.cfg")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(path: &str) -> Result<Kind, Skip> {
        Selection::new(&[]).unwrap().classify(path, 10)
    }

    #[test]
    fn names_decide_how_a_file_is_read() {
        for (path, want) in [
            ("docs/Guide.MD", Ok(Kind::Markdown)),
            ("src/main.rs", Ok(Kind::Code)),
            ("Makefile", Ok(Kind::Code)),
            ("README", Ok(Kind::Text)),
            ("notes.txt", Ok(Kind::Text)),
            ("app/settings.yaml", Ok(Kind::Settings)),
            ("var/app.log", Ok(Kind::Log)),
            ("var/app.log.12", Ok(Kind::Log)),
            ("events.jsonl", Ok(Kind::Log)),
            ("photo.JPG", Err(Skip::Format)),
            ("paper.pdf", Err(Skip::Format)),
            ("app.log.gz", Err(Skip::Format)),
            ("Cargo.lock", Err(Skip::Generated)),
            ("app.min.js", Err(Skip::Generated)),
            ("notes.md~", Err(Skip::Backup)),
            ("#notes.md#", Err(Skip::Backup)),
            ("notes.md.BAK", Err(Skip::Backup)),
            ("merge.rs.orig", Err(Skip::Backup)),
            ("notes.swp", Err(Skip::Backup)),
            ("app.log~", Err(Skip::Backup)),
            ("server.pem", Err(Skip::SecretName)),
            ("server.key", Err(Skip::SecretName)),
            ("prod.env", Err(Skip::SecretName)),
            ("id_ed25519", Err(Skip::SecretName)),
            ("Credentials.json", Err(Skip::SecretName)),
            ("credentials.log", Err(Skip::SecretName)),
        ] {
            assert_eq!(classify(path), want, "{path}");
        }
    }

    #[test]
    fn only_logs_may_be_large() {
        let all = Selection::new(&[]).unwrap();
        let large = MAX_DOCUMENT_BYTES + 1;
        assert_eq!(all.classify("a.txt", large), Err(Skip::TooLarge));
        assert_eq!(all.classify("a.log", large), Ok(Kind::Log));
    }

    #[test]
    fn patterns_select_by_name_anywhere_or_by_path() {
        let some = Selection::new(&["*.md".into(), "src/*.rs".into()]).unwrap();
        for (path, wanted) in [
            ("a.md", true),
            ("deep/er/B.md", true),
            ("src/main.rs", true),
            ("src/sub/main.rs", false),
            ("a.txt", false),
        ] {
            assert_eq!(
                some.classify(path, 1) != Err(Skip::NotSelected),
                wanted,
                "{path}"
            );
        }
        // Asking for everything does not bring in secrets.
        let every = Selection::new(&["*".into()]).unwrap();
        assert_eq!(every.classify("server.pem", 1), Err(Skip::SecretName));
        assert!(Selection::new(&["[".into()]).is_err());
    }

    #[test]
    fn a_folder_is_build_output_only_with_its_marker() {
        let nothing = |_: &str| false;
        assert!(is_build_output("node_modules", nothing, nothing));
        assert!(!is_build_output("target", nothing, nothing));
        assert!(is_build_output("target", |m| m == "Cargo.toml", nothing));
        assert!(!is_build_output("build", nothing, nothing));
        assert!(is_build_output("cache", nothing, |m| m == "CACHEDIR.TAG"));
        assert!(is_build_output("env", nothing, |m| m == "pyvenv.cfg"));
    }
}
