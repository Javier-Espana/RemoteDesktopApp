fn main() {
    println!("cargo:rerun-if-changed=csrc/capture.c");
    let pw = pkg_config::probe_library("libpipewire-0.3")
        .expect("libpipewire-0.3 development files not found (apt install libpipewire-0.3-dev)");
    cc::Build::new()
        .file("csrc/capture.c")
        .includes(pw.include_paths)
        .flag_if_supported("-std=gnu11")
        // PipeWire's own inline headers trip this one.
        .flag_if_supported("-Wno-missing-field-initializers")
        .compile("screenextend_capture");
    // Link order: after our static library.
    println!("cargo:rustc-link-lib=pipewire-0.3");
}
