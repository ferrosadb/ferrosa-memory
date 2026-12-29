//! Replaces the build script of `mlx-sys` 0.7.0 in `with-mlx.sh`.
//!
//! The original downloads MLX and compiles it with CMake, Metal shaders
//! included. This one compiles only the C interface that ships in the crate
//! and links the MLX library found in `MLX_ROOT`.
#[path = "src/bindgen_config.rs"]
mod bindgen_config;
use std::{env, error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed=MLX_ROOT");
    let root = env::var_os("MLX_ROOT").ok_or("run this build through with-mlx.sh")?;
    let root = PathBuf::from(root).canonicalize()?;
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("no OUT_DIR")?);
    let dir = PathBuf::from("src/mlx-c");
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++20")
        .include(&dir)
        .include(root.join("include"))
        .warnings(false);
    for file in fs::read_dir(dir.join("mlx/c"))? {
        let path = file?.path();
        if path.extension().is_some_and(|e| e == "cpp") {
            build.file(path);
        }
    }
    build.compile("mlxc");
    println!("cargo:rustc-link-search=native={}/lib", root.display());
    println!("cargo:rustc-link-lib=dylib=mlx");

    let headers = bindgen_config::discover_headers(&dir)?;
    for file in &headers {
        let relative = bindgen_config::relative_header(&dir, file)?;
        println!("cargo:rerun-if-changed={}", dir.join(relative).display());
    }
    bindgen_config::builder(&dir, &headers)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()?
        .write_to_file(out.join("bindings.rs"))?;
    Ok(())
}
