use std::path::Path;

fn main() {
    let vendor = Path::new("vendor/liblc3");
    let mut build = cc::Build::new();
    build
        .include(vendor.join("include"))
        .include(vendor.join("src"))
        .std("c11")
        .define("LC3_PLUS", "0")
        .define("LC3_PLUS_HR", "0")
        .flag_if_supported("-ffast-math")
        .warnings(false);
    for unit in [
        "attdet", "bits", "bwdet", "energy", "ltpf", "mdct", "plc", "sns", "spec", "tables", "tns",
    ] {
        build.file(vendor.join("src").join(format!("{unit}.c")));
    }
    build.file("native/lc3_syntax.c");
    build.file("native/lc3_transition.c");
    build.compile("vow_lc3");
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rerun-if-changed=vendor/liblc3/src");
    println!("cargo:rerun-if-changed=vendor/liblc3/include");
    println!("cargo:rerun-if-changed=native/lc3_syntax.c");
    println!("cargo:rerun-if-changed=native/lc3_transition.c");
    println!("cargo:rerun-if-changed=build.rs");
}
