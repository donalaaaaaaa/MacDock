use embed_manifest::manifest::{DpiAwareness, HeapType};
use embed_manifest::{embed_manifest, new_manifest};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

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

#[cfg(windows)]
fn find_rc_exe(target: &str) -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let arch = if target.starts_with("aarch64") {
        "arm64"
    } else if target.starts_with("i686") {
        "x86"
    } else {
        "x64"
    };
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for v in versions {
        let cand = v.join(arch).join("rc.exe");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[cfg(windows)]
fn embed_win32_resources(target: &str) {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico = manifest_dir.join("assets").join("macdock.ico");
    println!("cargo:rerun-if-changed=assets/macdock.ico");
    if !ico.is_file() {
        return;
    }
    let Some(rc_exe) = find_rc_exe(target) else {
        println!("cargo:warning=rc.exe not found; skipping icon & version resource embedding");
        return;
    };

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out.join("macdock_app.rc");
    let res_path = out.join("macdock_app.res");
    let ico_escaped = ico.to_string_lossy().replace('\\', "\\\\");
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let nums: Vec<u16> = pkg_ver.split('.').filter_map(|s| s.parse().ok()).collect();
    let (v1, v2, v3) = (
        nums.first().copied().unwrap_or(0),
        nums.get(1).copied().unwrap_or(1),
        nums.get(2).copied().unwrap_or(0),
    );

    let rc_src = format!(
        r#"1 ICON "{ico_escaped}"

1 VERSIONINFO
FILEVERSION {v1},{v2},{v3},0
PRODUCTVERSION {v1},{v2},{v3},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "MacDock\0"
            VALUE "FileDescription", "MacDock - Windows 11 Crystal Liquid Glass Taskbar & Flyouts\0"
            VALUE "FileVersion", "{pkg_ver}.0\0"
            VALUE "InternalName", "MacDock\0"
            VALUE "OriginalFilename", "MacDock.exe\0"
            VALUE "ProductName", "MacDock\0"
            VALUE "ProductVersion", "{pkg_ver}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );
    fs::write(&rc_path, rc_src).expect("write rc file");
    let status = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .expect("invoke rc.exe");
    assert!(status.success(), "rc.exe failed to compile app resources");
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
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
            #[cfg(windows)]
            embed_win32_resources(&target);
        }
    }
}
