use embed_manifest::manifest::{DpiAwareness, HeapType};
use embed_manifest::{embed_manifest, new_manifest};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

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
fn embed_setup_resources(root_dir: &Path, target: &str) {
    let ico = root_dir.join("assets").join("macdock.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    if !ico.is_file() {
        return;
    }
    let Some(rc_exe) = find_rc_exe(target) else {
        println!("cargo:warning=rc.exe not found; skipping setup icon embedding");
        return;
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out.join("macdock_setup.rc");
    let res_path = out.join("macdock_setup.res");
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
            VALUE "FileDescription", "MacDock Setup & Uninstaller\0"
            VALUE "FileVersion", "{pkg_ver}.0\0"
            VALUE "InternalName", "MacDock-Setup\0"
            VALUE "OriginalFilename", "MacDock-Setup.exe\0"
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
    fs::write(&rc_path, rc_src).expect("write setup rc");
    let status = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .expect("invoke rc.exe");
    assert!(status.success(), "rc.exe failed for macdock-setup");
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root_dir = manifest_dir.parent().expect("workspace root").to_path_buf();
    let payload_exe = env::var_os("MACDOCK_PAYLOAD_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| root_dir.join("target").join("release").join("winbar-a.exe"));

    println!("cargo:rerun-if-env-changed=MACDOCK_PAYLOAD_EXE");
    println!("cargo:rerun-if-changed={}", payload_exe.display());
    println!("cargo:rerun-if-changed=build.rs");

    let embed_path = if payload_exe.is_file() {
        payload_exe
    } else if env::var("PROFILE").as_deref() != Ok("release") {
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
        let dummy = out.join("macdock-debug-placeholder.bin");
        fs::write(&dummy, b"").expect("write debug placeholder payload");
        println!(
            "cargo:warning=Payload {} missing; using empty debug/test placeholder (release builds require winbar-a.exe)",
            payload_exe.display()
        );
        dummy
    } else {
        panic!(
            "Payload binary not found at {}. Run `cargo build --release` first.",
            payload_exe.display()
        );
    };
    println!("cargo:rustc-env=MACDOCK_EMBED_EXE={}", embed_path.display());

    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let target = env::var("TARGET").unwrap_or_default();
        if !target.starts_with("x86_64-pc-windows-gnu") {
            let manifest = new_manifest("MacDock.Setup")
                .heap_type(HeapType::SegmentHeap)
                .dpi_awareness(DpiAwareness::PerMonitorV2);
            embed_manifest(manifest).expect("embed PerMonitorV2 manifest");
            #[cfg(windows)]
            embed_setup_resources(&root_dir, &target);
        }
    }
}
