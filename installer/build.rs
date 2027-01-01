use embed_manifest::manifest::{DpiAwareness, HeapType};
use embed_manifest::{embed_manifest, new_manifest};
use std::env;
#[cfg(windows)]
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;

fn parse_pkg_version() -> (String, u16, u16, u16) {
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let nums: Vec<u16> = pkg_ver
        .split(['.', '-', '+'])
        .take(3)
        .filter_map(|s| s.parse().ok())
        .collect();
    let (v1, v2, v3) = (
        nums.first().copied().unwrap_or(0),
        nums.get(1).copied().unwrap_or(1),
        nums.get(2).copied().unwrap_or(0),
    );
    (pkg_ver, v1, v2, v3)
}

fn resolve_target_dir(root_dir: &Path) -> PathBuf {
    match env::var_os("CARGO_TARGET_DIR") {
        Some(dir) if !dir.is_empty() => {
            let p = PathBuf::from(dir);
            if p.is_absolute() {
                p
            } else {
                root_dir.join(p)
            }
        }
        _ => root_dir.join("target"),
    }
}

fn resolve_payload_exe(root_dir: &Path, env_var: &str, default_bin: &str) -> PathBuf {
    if let Some(explicit) = env::var_os(env_var) {
        let p = PathBuf::from(explicit);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    resolve_target_dir(root_dir).join("release").join(default_bin)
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
    let (pkg_ver, v1, v2, v3) = parse_pkg_version();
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

    const PAYLOADS: [(&str, &str, &str); 4] = [
        ("MACDOCK_PAYLOAD_EXE", "winbar-a.exe", "MACDOCK_EMBED_EXE"),
        (
            "MACDOCK_PAYLOAD_TASKMGR_EXE",
            "mactaskmgr.exe",
            "MACDOCK_EMBED_TASKMGR_EXE",
        ),
        (
            "MACDOCK_PAYLOAD_EXPLORER_EXE",
            "macexplorer.exe",
            "MACDOCK_EMBED_EXPLORER_EXE",
        ),
        (
            "MACDOCK_PAYLOAD_IFEO_SHIM_EXE",
            "macdock-ifeo-shim.exe",
            "MACDOCK_EMBED_IFEO_SHIM_EXE",
        ),
    ];

    println!("cargo:rerun-if-env-changed=CARGO_TARGET_DIR");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-changed=build.rs");

    // Cargo shares this build script between normal builds and unit tests.
    // The release pipeline supplies explicit paths to exercise the real payloads in tests.
    println!("cargo:rustc-check-cfg=cfg(macdock_supplied_payloads)");
    let supplied = PAYLOADS.iter().any(|(key, _, _)| {
        env::var_os(key).is_some_and(|path| !path.is_empty())
    });
    if supplied {
        println!("cargo:rustc-cfg=macdock_supplied_payloads");
    }
    for (env_var, default_bin, emit_var) in PAYLOADS {
        println!("cargo:rerun-if-env-changed={env_var}");
        let payload_exe = resolve_payload_exe(&root_dir, env_var, default_bin);
        if supplied {
            assert!(payload_exe.is_file(), "Missing payload {default_bin}: {}", payload_exe.display());
        }
        // include_bytes! tracks the files in every build that actually embeds them.
        println!("cargo:rustc-env={emit_var}={}", payload_exe.display());
    }

    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let target = env::var("TARGET").unwrap_or_default();
        if !target.starts_with("x86_64-pc-windows-gnu") {
            let (_, v1, v2, v3) = parse_pkg_version();
            let manifest = new_manifest("MacDock.Setup")
                .version(v1, v2, v3, 0)
                .heap_type(HeapType::SegmentHeap)
                .dpi_awareness(DpiAwareness::PerMonitorV2);
            embed_manifest(manifest).expect("embed PerMonitorV2 manifest");
            #[cfg(windows)]
            embed_setup_resources(&root_dir, &target);
        }
    }
}
