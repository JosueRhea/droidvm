use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=objc/cocoa_window.m");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj_path = out_dir.join("cocoa_window.o");
    let lib_path = out_dir.join("libcocoa_window.a");

    let status = Command::new("clang")
        .args([
            "-fobjc-arc",
            "-O2",
            "-arch",
            "arm64",
            "-c",
            "objc/cocoa_window.m",
            "-o",
        ])
        .arg(&obj_path)
        .status()
        .expect("Failed to invoke clang for objc/cocoa_window.m");
    assert!(status.success(), "clang failed compiling objc/cocoa_window.m");

    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("Failed to invoke ar");
    assert!(ar_status.success(), "ar failed creating libcocoa_window.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=cocoa_window");
    println!("cargo:rustc-link-lib=framework=Hypervisor");
    println!("cargo:rustc-link-lib=framework=Cocoa");
    println!("cargo:rustc-link-lib=framework=QuartzCore");
    println!("cargo:rustc-link-lib=framework=IOSurface");

    // Embed rpaths to Android SDK emulator libraries so dlopen("libgfxstream_backend.dylib")
    // and its @rpath dependencies (libemugl_common, KosmicKrisp Vulkan ICD, ANGLE Metal, etc.) resolve cleanly.
    if let Ok(home) = env::var("HOME") {
        let base = format!("{home}/Library/Android/sdk/emulator/lib64");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}/vulkan");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}/gles_angle");
    }
}
