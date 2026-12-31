use embed_manifest::manifest::{DpiAwareness, HeapType};
use embed_manifest::{embed_manifest, new_manifest};
use std::{env, fs, path::PathBuf};

#[cfg(windows)]
fn compile_shaders() {
    use windows::{core::s, Win32::Graphics::Direct3D::Fxc::D3DCompile};
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let src = include_bytes!("src/glass.hlsl");
    for (entry, profile, name) in [
        (s!("vs_plate"), s!("vs_4_0"), "glass_plate.vs"),
        (s!("ps_plate"), s!("ps_4_0"), "glass_plate.ps"),
        (s!("vs_sprite"), s!("vs_4_0"), "glass_sprite.vs"),
        (s!("ps_sprite"), s!("ps_4_0"), "glass_sprite.ps"),
        (s!("ps_text_ct"), s!("ps_4_0"), "glass_text_ct.ps"),
    ] {
        unsafe {
            let mut code = None;
            let mut err = None;
            if let Err(e) = D3DCompile(
                src.as_ptr().cast(),
                src.len(),
                None,
                None,
                None,
                entry,
                profile,
                0,
                0,
                &mut code,
                Some(&mut err),
            ) {
                let msg = err
                    .map(|b| {
                        String::from_utf8_lossy(std::slice::from_raw_parts(
                            b.GetBufferPointer().cast::<u8>(),
                            b.GetBufferSize(),
                        ))
                        .into_owned()
                    })
                    .unwrap_or_default();
                panic!("compile glass.hlsl ({name}): {e}: {msg}");
            }
            let blob = code.expect("shader bytecode");
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            fs::write(out.join(name), bytes).expect("write shader bytecode");
        }
    }
    println!("cargo:rustc-cfg=glass_embedded");
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(glass_embedded)");
    println!("cargo:rerun-if-changed=src/glass.hlsl");
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    compile_shaders();

    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let target = env::var("TARGET").unwrap_or_default();
        if !target.starts_with("x86_64-pc-windows-gnu") {
            let manifest = new_manifest("WinBarA.BalancedLiquidGlass")
                .heap_type(HeapType::SegmentHeap)
                .dpi_awareness(DpiAwareness::PerMonitorV2);
            embed_manifest(manifest).expect("embed PerMonitorV2 manifest");
        }
    }
}
