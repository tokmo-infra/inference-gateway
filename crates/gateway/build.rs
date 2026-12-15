fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=SHIM_ZSTD_LIB_DIR");
    if std::env::var_os("CARGO_FEATURE_WAN_ZSTD").is_some() {
        let dir = std::env::var("SHIM_ZSTD_LIB_DIR")
            .unwrap_or_else(|_| "/usr/lib/x86_64-linux-gnu".into());
        let archive = std::path::Path::new(&dir).join("libzstd.a");
        assert!(
            archive.is_file(),
            "Set SHIM_ZSTD_LIB_DIR to the static libzstd directory"
        );
        println!("cargo::rerun-if-changed={}", archive.display());
        println!("cargo::rustc-link-search=native={dir}");
    }
}
