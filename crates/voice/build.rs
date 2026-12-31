//! Stops a build that has only the Git LFS pointers of the noise models.
//! `src/lib.rs` builds the models in with `include_bytes!`, which takes a
//! pointer as readily: the program builds, and noise suppression fails when
//! it is used.

use std::{env, fs::File, io::Read, path::Path};

fn main() {
    let models = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../vendor/deep_filter/models");
    for name in ["DeepFilterNet3_onnx.tar.gz", "DeepFilterNet3_ll_onnx.tar.gz"] {
        let model = models.join(name);
        println!("cargo:rerun-if-changed={}", model.display());
        let mut head = [0; 42];
        if File::open(&model).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head.starts_with(b"version https://git-lfs.github.com/spec/v1") {
            // (Without the install, `git lfs pull` leaves the pointers.)
            panic!("vendor/deep_filter/models/{name} is a Git LFS pointer, not the noise model. Run `git lfs install --local`, then `git lfs pull --include=vendor/deep_filter/models`.");
        }
    }
}
