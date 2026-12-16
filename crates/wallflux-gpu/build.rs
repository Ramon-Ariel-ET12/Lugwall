//! Compiles the WGSL effect shaders into one SPIR-V module at build time.
//!
//! Using naga as a build dependency keeps the shader source the single source
//! of truth and avoids requiring glslang/shaderc in the build environment.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=shaders/effects.wgsl");
    let source = std::fs::read_to_string("shaders/effects.wgsl").expect("read shader source");
    let module = naga::front::wgsl::parse_str(&source).expect("parse WGSL");
    // Target the minimum Vulkan 1.1 / SPIR-V 1.0 shader baseline instead of
    // permitting every Naga capability, so a shader that needs f64/int64 or
    // another unsupported feature fails at build time on every machine.
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    );
    let info = validator.validate(&module).expect("validate WGSL");
    // SPIR-V 1.0 / Vulkan 1.1 target (Naga's default). Naga's SPIR-V writer
    // needs its binding map populated for every resource;
    // because the WGSL shader declares explicit @group/@binding assignments,
    // its fallback path emits exactly those declared values. Build-time
    // capability validation above still rejects non-Vulkan-1.1 features, and
    // CI runs spirv-val on the generated module.
    let words =
        naga::back::spv::write_vec(&module, &info, &naga::back::spv::Options::default(), None)
            .expect("compile WGSL to SPIR-V");
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("effects.spv");
    std::fs::write(out, bytes).expect("write SPIR-V");
}
