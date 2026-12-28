fn main() {
    println!("cargo:rustc-link-lib=framework=Hypervisor");

    // Embed rpaths to Android SDK emulator libraries so dlopen("libgfxstream_backend.dylib")
    // and its @rpath dependencies (libemugl_common, KosmicKrisp Vulkan ICD, etc.) resolve cleanly.
    if let Ok(home) = std::env::var("HOME") {
        let base = format!("{home}/Library/Android/sdk/emulator/lib64");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}/vulkan");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}/gles_angle");
    }
}
