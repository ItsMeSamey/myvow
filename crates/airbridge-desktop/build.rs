fn main() {
    println!("cargo:rustc-check-cfg=cfg(vow_pipewire_graph)");
    println!("cargo:rerun-if-changed=native/pipewire_graph.c");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    println!("cargo:rerun-if-changed=native/artwork.c");
    cc::Build::new()
        .std("gnu11")
        .file("native/artwork.c")
        .compile("vow_artwork");
    println!("cargo:rustc-link-lib=dl");

    // Only use the SDK headers. The desktop loads the client library on
    // demand when the selected audio server identifies itself as PipeWire.
    let Ok(sdk) = pkg_config::Config::new()
        .cargo_metadata(false)
        .atleast_version("0.3.19")
        .probe("libpipewire-0.3")
    else {
        return;
    };
    cc::Build::new()
        .std("gnu11")
        .includes(sdk.include_paths)
        .file("native/pipewire_graph.c")
        .compile("vow_pipewire_graph");
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-cfg=vow_pipewire_graph");
}
