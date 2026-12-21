use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/media/ffmpeg_shim.c");
    println!("cargo:rerun-if-changed=src/media/ffmpeg_shim.h");
    println!("cargo:rerun-if-changed=src/media/mp4_demux.c");
    println!("cargo:rerun-if-changed=src/media/mp4_demux.h");
    // Distro CFLAGS commonly enable GCC LTO. The shim is linked by the Rust
    // toolchain's linker (typically lld), which cannot consume GCC LTO
    // bytecode, so strip LTO flags for this C translation unit.
    for (key, value) in std::env::vars() {
        if key == "CFLAGS" || key.starts_with("CFLAGS_") {
            let cleaned: Vec<&str> = value
                .split_whitespace()
                .filter(|flag| {
                    *flag != "-flto" && !flag.starts_with("-flto=") && *flag != "-ffat-lto-objects"
                })
                .collect();
            std::env::set_var(key, cleaned.join(" "));
        }
    }
    // FFmpeg headers are needed for the ABI structs and constants, but the
    // shared libraries are opened lazily with dlopen() on first media use.
    // Never emit `cargo:rustc-link-lib` here: linking libavformat at startup
    // would map FFmpeg and its large transitive codec dependencies into every
    // daemon process, including static-only sessions.
    let output = Command::new("pkg-config")
        .args([
            "--cflags",
            "libavformat",
            "libavcodec",
            "libavutil",
            "libswscale",
        ])
        .output()
        .expect("pkg-config is required to locate FFmpeg headers");
    if !output.status.success() {
        panic!(
            "native multimedia requires FFmpeg development headers: pkg-config failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let cflags = String::from_utf8_lossy(&output.stdout);
    let mut build = cc::Build::new();
    build.file("src/media/ffmpeg_shim.c");
    build.file("src/media/mp4_demux.c");
    for flag in cflags.split_whitespace() {
        if let Some(path) = flag.strip_prefix("-I") {
            build.include(path);
        }
    }
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    build
        .include(&out_dir)
        // Distro CFLAGS commonly enable GCC LTO; the shim is linked by the Rust
        // toolchain's linker and must stay plain object code.
        .flag("-fno-lto")
        .warnings(true)
        .compile("lugwall_ffmpeg_shim");
}
