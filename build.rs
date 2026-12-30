use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/shaders/convert.comp");
    println!("cargo:rerun-if-changed=src/c/pw_capture.c");
    println!("cargo:rerun-if-changed=src/c/pw_audio.c");
    println!("cargo:rerun-if-changed=src/c/gpu_enc.c");
    println!("cargo:rerun-if-changed=src/c/kde_dbus.c");
    println!("cargo:rerun-if-changed=src/c/tray_logo.h");
    println!("cargo:rerun-if-changed=src/c/media_ff.c");
    println!("cargo:rerun-if-changed=src/c/video_player.c");
    println!("cargo:rerun-if-changed=src/c/mpv_player.c");
    println!("cargo:rerun-if-changed=src/c/gl_present.c");

    // 1. Compile Vulkan compute shader (BGRA/RGBA -> NV12 + 4-tap area downscale) to SPIR-V
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let spv_out = out_dir.join("convert.spv");
    let status = Command::new("glslc")
        .args(["-O", "-fshader-stage=compute", "src/shaders/convert.comp", "-o"])
        .arg(&spv_out)
        .status()
        .or_else(|_| {
            Command::new("glslangValidator")
                .args(["-V", "-S", "comp", "src/shaders/convert.comp", "-o"])
                .arg(&spv_out)
                .status()
        })
        .expect("glslc or glslangValidator is required to compile src/shaders/convert.comp");
    assert!(status.success(), "Failed to compile src/shaders/convert.comp to SPIR-V");

    // 2. Discover native Linux libraries via pkg-config
    let libs = [
        "libpipewire-0.3",
        "libsystemd",
        "libavcodec",
        "libavformat",
        "libavutil",
        "libavfilter",
        "libswscale",
        "libswresample",
        "libva",
        "libva-drm",
        "libdrm",
        "x11",
        "xext",
        "egl",
        "mpv",
    ];

    let mut build = cc::Build::new();
    build
        .file("src/c/pw_capture.c")
        .file("src/c/pw_audio.c")
        .file("src/c/gpu_enc.c")
        .file("src/c/kde_dbus.c")
        .file("src/c/media_ff.c")
        .file("src/c/video_player.c")
        .file("src/c/mpv_player.c")
        .file("src/c/gl_present.c")
        .flag_if_supported("-O2")
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-deprecated-declarations");

    for lib in libs {
        let probe = pkg_config::Config::new()
            .cargo_metadata(true)
            .probe(lib)
            .unwrap_or_else(|e| panic!("pkg-config failed for {lib}: {e}"));
        for inc in probe.include_paths {
            build.include(inc);
        }
        for (k, v) in probe.defines {
            build.define(&k, v.as_deref());
        }
    }

    build.compile("quantize_native");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=m");
}
