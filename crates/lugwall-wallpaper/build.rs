use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=src/media/ffmpeg_shim.c");
    println!("cargo:rerun-if-changed=src/media/ffmpeg_shim.h");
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
        .warnings(true)
        .compile("lugwall_ffmpeg_shim");
}
