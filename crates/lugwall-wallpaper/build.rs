use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=src/media/ffmpeg_shim.c");
    println!("cargo:rerun-if-changed=src/media/ffmpeg_shim.h");
    // Distro CFLAGS commonly enable GCC LTO. The shim is linked by the Rust
    // toolchain's linker (typically lld), which cannot consume GCC LTO
    // bytecode, so strip LTO flags for this C translation unit.
    for (key, value) in std::env::vars() {
        if key == "CFLAGS" || key.starts_with("CFLAGS_") {
            let cleaned: Vec<&str> = value
                .split_whitespace()
                .filter(|flag| {
                    *flag != "-flto"
                        && !flag.starts_with("-flto=")
                        && *flag != "-ffat-lto-objects"
                })
                .collect();
            std::env::set_var(key, cleaned.join(" "));
        }
    }
    let mut build = cc::Build::new();
    build.file("src/media/ffmpeg_shim.c");
    for library in ["libavformat", "libavcodec", "libavutil", "libswscale"] {
        match pkg_config::probe_library(library) {
            Ok(lib) => {
                for path in lib.include_paths {
                    build.include(path);
                }
            }
            Err(err) => {
                panic!(
                    "native multimedia requires FFmpeg development libraries ({library}): {err}"
                );
            }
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
