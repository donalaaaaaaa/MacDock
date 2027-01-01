use embed_manifest::manifest::{DpiAwareness, HeapType};
use embed_manifest::{embed_manifest, new_manifest};
use std::env;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;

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
    let ico = manifest_dir.join("..").join("..").join("assets").join("mactaskmgr.ico");
    println!("cargo:rerun-if-changed=../../assets/mactaskmgr.ico");
    if !ico.is_file() {
        return;
    }
    let Some(rc_exe) = find_rc_exe(target) else {
        println!("cargo:warning=rc.exe not found; skipping icon embedding");
        return;
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out.join("mactaskmgr_app.rc");
    let res_path = out.join("mactaskmgr_app.res");
    let ico_escaped = ico.canonicalize().unwrap_or(ico).to_string_lossy().replace("\\\\?\\", "").replace('\\', "\\\\");
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let ver_parts: Vec<u16> = pkg_ver
        .split(['.', '-', '+'])
        .take(3)
        .map(|s| s.parse::<u16>().unwrap_or(0))
        .collect();
    let v_major = ver_parts.first().copied().unwrap_or(0);
    let v_minor = ver_parts.get(1).copied().unwrap_or(1);
    let v_patch = ver_parts.get(2).copied().unwrap_or(0);
    let ver_commas = format!("{v_major},{v_minor},{v_patch},0");
    let rc_src = format!(
        r#"1 ICON "{ico_escaped}"

1 VERSIONINFO
FILEVERSION {ver_commas}
PRODUCTVERSION {ver_commas}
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
            VALUE "FileDescription", "MacTaskMgr - Crystal Liquid Glass Task Manager\0"
            VALUE "FileVersion", "{pkg_ver}.0\0"
            VALUE "InternalName", "MacTaskMgr\0"
            VALUE "OriginalFilename", "MacTaskMgr.exe\0"
            VALUE "ProductName", "MacTaskMgr\0"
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
    fs::write(&rc_path, rc_src).expect("write rc");
    let status = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .expect("invoke rc.exe");
    assert!(status.success(), "rc.exe failed");
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let target = env::var("TARGET").unwrap_or_default();
        if !target.starts_with("x86_64-pc-windows-gnu") {
            let manifest = new_manifest("MacDock.TaskManager")
                .heap_type(HeapType::SegmentHeap)
                .dpi_awareness(DpiAwareness::PerMonitorV2);
            embed_manifest(manifest).expect("embed PerMonitorV2 manifest");
            #[cfg(windows)]
            embed_win32_resources(&target);
        }
    }
}
