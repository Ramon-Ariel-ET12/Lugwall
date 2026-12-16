//! Prints the graphics capabilities visible to this session without painting.

#[cfg(all(feature = "live", feature = "gpu"))]
fn main() {
    match wallflux_wallpaper::live::WaylandBackend::connect() {
        Ok(wayland) => {
            let modifiers = wayland.dmabuf_modifiers(wallflux_gpu::DRM_FORMAT_ARGB8888);
            println!("wayland: connected");
            println!("compositor ARGB8888 modifiers: {modifiers:#x?}");
            println!(
                "explicit sync supported: {}",
                wayland.explicit_sync_supported()
            );
            match wallflux_gpu::Gpu::new() {
                Ok(gpu) => {
                    println!("gpu: {:?}", gpu.info());
                    let common: Vec<u64> = gpu
                        .info()
                        .dmabuf_modifiers
                        .iter()
                        .copied()
                        .filter(|m| modifiers.contains(m))
                        .collect();
                    println!("common modifiers: {common:#x?}");
                }
                Err(e) => println!("gpu unavailable: {e}"),
            }
        }
        Err(e) => println!("wayland unavailable: {e}"),
    }
}

#[cfg(not(all(feature = "live", feature = "gpu")))]
fn main() {
    eprintln!("build with --features live,gpu");
}
