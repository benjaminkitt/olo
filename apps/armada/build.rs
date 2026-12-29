fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    elevation_payloads();

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    // Bind the `libm` functions whose newer symbol versions would keep
    // the standalone AppImage from starting on older Linux distributions
    // (Ubuntu 24.04 has glibc 2.39, Debian 13 has 2.41, Ubuntu 25.10 has 2.42).
    // Scoped to `olo-armada` on x86_64 GNU Linux only; `src/glibc_compat.rs`
    // forwards each `__wrap_*` symbol to `NAME@GLIBC_2.2.5`.
    if target_os == "linux" && target_arch == "x86_64" && target_env == "gnu" {
        for sym in ["acosf", "acoshf", "asinf", "atan2f", "coshf", "sinhf", "cosh", "sinh"] {
            println!("cargo:rustc-link-arg=-Wl,--wrap={sym}");
        }
    }
}

fn elevation_payloads() {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::path::PathBuf;
    let mut output = String::new();
    let dir = std::env::var_os("OLO_ARMADA_ELEVATION_PAYLOADS").map(PathBuf::from);
    println!("cargo:rerun-if-env-changed=OLO_ARMADA_ELEVATION_PAYLOADS");
    if let Some(dir) = dir {
        output.push_str("pub const PAYLOAD: Option<Payload> = Some(Payload {\n");
        for (name, file) in [("helper", "olo-armada-elevation"), ("plugin", "libolo_elevation_group.so")] {
            let path = dir.join(file).canonicalize().expect("find the elevation release artifact");
            println!("cargo:rerun-if-changed={}", path.display());
            let bytes = std::fs::read(&path).expect("read the elevation release artifact");
            writeln!(output, "{name}: include_bytes!({:?}),", path).unwrap();
            let digest: String = Sha256::digest(bytes).into_iter().map(|byte| format!("{byte:02x}")).collect();
            writeln!(output, "{name}_sha256: {digest:?},").unwrap();
        }
        output.push_str("});\n");
    } else {
        output.push_str("pub const PAYLOAD: Option<Payload> = None;\n");
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("build output folder"));
    std::fs::write(out.join("elevation_payload.rs"), output).expect("write embedded elevation metadata");
}
