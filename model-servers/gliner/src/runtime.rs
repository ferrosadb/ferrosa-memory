//! Finding and loading the ONNX Runtime shared library.
//!
//! The library is not part of this program. It is loaded by path before the
//! server takes its port, so a missing one stops the start with instructions.
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

/// The library reads its device from this variable, and without it tries CUDA
/// first and silently runs on the CPU when that fails.
const DEVICE: &str = "GLINER2_DEVICE";

#[cfg(target_os = "macos")]
const USUAL_PLACES: &[&str] = &[
    "/opt/homebrew/lib/libonnxruntime.dylib",
    "/usr/local/lib/libonnxruntime.dylib",
];
#[cfg(not(target_os = "macos"))]
const USUAL_PLACES: &[&str] = &[
    "/usr/local/lib/libonnxruntime.so",
    "/usr/lib/libonnxruntime.so",
    "/usr/lib64/libonnxruntime.so",
    "/usr/lib/x86_64-linux-gnu/libonnxruntime.so",
    "/usr/lib/aarch64-linux-gnu/libonnxruntime.so",
];

const HELP: &str = "ONNX Runtime 1.17 or newer is needed and is installed separately. \
On macOS run `brew install onnxruntime`. On Linux unpack an archive from \
https://github.com/microsoft/onnxruntime/releases and give its \
lib/libonnxruntime.so with --onnxruntime";

/// Keep inference on the CPU, the one device this server is tested with.
///
/// # Safety
///
/// Call this first in `main`. No other thread may exist.
pub unsafe fn use_cpu() {
    // SAFETY: the caller guarantees that no other thread runs, so none can
    // read the environment while it changes.
    unsafe { std::env::set_var(DEVICE, "cpu") };
}

/// Refuse to load a model that would not run where `/healthz` says it does.
pub(crate) fn check_device() -> Result<()> {
    let device = std::env::var(DEVICE);
    ensure!(device.as_deref() == Ok("cpu"), "{DEVICE} is not cpu");
    Ok(())
}

/// Load the library from `path`, or from where package managers put it.
/// Returns the path that was used.
///
/// # Errors
///
/// There is no library, it is older than 1.17, or it does not load.
pub fn load(path: Option<&Path>) -> Result<PathBuf> {
    let path = locate(path, USUAL_PLACES)?;
    let committed = ort::init_from(&path)
        .with_context(|| format!("{}. {HELP}", path.display()))?
        .with_name("gliner")
        .with_telemetry(false)
        .commit();
    ensure!(committed, "ONNX Runtime was already set up");
    Ok(path)
}

fn locate(path: Option<&Path>, usual: &[&str]) -> Result<PathBuf> {
    if let Some(path) = path {
        // An absolute path: the loader looks beside this program first
        // for a relative one.
        return path
            .canonicalize()
            .with_context(|| format!("ONNX Runtime library {}. {HELP}", path.display()));
    }
    usual
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .with_context(|| format!("no ONNX Runtime library was found. {HELP}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_library_says_how_to_get_one() {
        for given in [None, Some(Path::new("/nonexistent/libonnxruntime.so"))] {
            let error = format!("{:#}", locate(given, &["/nonexistent/a"]).unwrap_err());
            assert!(error.contains("brew install onnxruntime"), "{error}");
            assert!(error.contains("--onnxruntime"), "{error}");
        }
    }

    #[test]
    fn a_file_that_is_not_the_library_is_named() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let error = format!("{:#}", load(Some(file.path())).unwrap_err());
        let name = file.path().file_name().unwrap().to_str().unwrap();
        assert!(error.contains(name), "{error}");
        assert!(error.contains("1.17"), "{error}");
    }
}
