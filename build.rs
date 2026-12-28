use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let lib_path = out_dir.join("libdroidvm_objc.a");
    let _ = std::fs::remove_file(&lib_path);

    let mut objects = Vec::new();
    for file in ["cocoa_window.m", "shader_cache.m", "buffer_storage.c", "render_channel.cpp"] {
        let src = format!("objc/{file}");
        println!("cargo:rerun-if-changed={src}");
        let obj = out_dir.join(format!("{file}.o"));
        let status = Command::new("clang")
            .args(match file.rsplit('.').next() {
                Some("m") => &["-fobjc-arc"][..],
                Some("cpp") => &["-std=c++17", "-fno-rtti"][..],
                _ => &[],
            })
            .args(["-O2", "-arch", "arm64", "-c", &src, "-o"])
            .arg(&obj)
            .status()
            .expect("Failed to invoke clang");
        assert!(status.success(), "clang failed compiling {src}");
        objects.push(obj);
    }

    let ar_status = Command::new("ar")
        .arg("rcs")
        .arg(&lib_path)
        .args(&objects)
        .status()
        .expect("Failed to invoke ar");
    assert!(ar_status.success(), "ar failed creating libdroidvm_objc.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=droidvm_objc");
    // Embed a bundle identifier. macOS keys its on-disk Metal shader cache on it; without one,
    // droidvm competes for one cache shared by every unbundled tool. See objc/shader_cache.m.
    println!("cargo:rerun-if-changed=Info.plist");
    let plist = env::current_dir().expect("cwd").join("Info.plist");
    println!(
        "cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        plist.display()
    );
    println!("cargo:rustc-link-lib=c++");
    println!("cargo:rustc-link-lib=framework=Hypervisor");
    println!("cargo:rustc-link-lib=framework=Cocoa");
    println!("cargo:rustc-link-lib=framework=QuartzCore");
    println!("cargo:rustc-link-lib=framework=Metal");

    // Embed rpaths to Android SDK emulator libraries so dlopen("libgfxstream_backend.dylib")
    // and its @rpath dependencies (libemugl_common, KosmicKrisp Vulkan ICD, ANGLE Metal, etc.) resolve cleanly.
    if let Ok(home) = env::var("HOME") {
        let base = format!("{home}/Library/Android/sdk/emulator/lib64");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}/vulkan");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{base}/gles_angle");
    }
}
