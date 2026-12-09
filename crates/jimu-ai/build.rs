fn main() {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| "unknown".to_string());
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=JIMU_TARGET_OS={os}");
    println!("cargo:rustc-env=JIMU_TARGET_ARCH={arch}");
    println!("cargo:rerun-if-changed=build.rs");
}
