//! Pure-Rust virtualized Windows file system engine for MacExplorer:
//! - Fast directory enumeration via `FindFirstFileExW` (`FIND_FIRST_EX_LARGE_FETCH`)
//! - Virtual "此电脑 (This PC)" logical drive enumeration + disk space telemetry
//! - Known-folder Quick Access resolution + Recycle Bin launch
//! - Overlapped `ReadDirectoryChangesW` live folder watcher (zero leaked threads)
//! - Pure-Rust zero-dependency ZIP central directory archive previewer
//! - Real Windows file operations (`SHFileOperationW`, `ShellExecuteW`, `ShellExecuteExW`,
//!   `SHOpenFolderAndSelectItems`, Terminal here, native Explorer fallback)

use std::cmp::Ordering;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, FILETIME, HANDLE, HGLOBAL, HWND,
    INVALID_HANDLE_VALUE, LPARAM, SYSTEMTIME, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileTimeToLocalFileTime, FindClose, FindFirstFileExW, FindNextFileW, FindExInfoBasic,
    FindExSearchNameMatch, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
    MoveFileW, ReadDirectoryChangesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FIND_FIRST_EX_LARGE_FETCH, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows::Win32::System::Time::FileTimeToSystemTime;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures, FOLDERID_Profile,
    ILCreateFromPathW, ILFree, SHFileOperationW, SHGetKnownFolderPath, SHOpenFolderAndSelectItems, ShellExecuteExW,
    ShellExecuteW, FOF_ALLOWUNDO, FOF_RENAMEONCOLLISION, FOF_WANTNUKEWARNING, FO_COPY, FO_DELETE, FO_MOVE,
    KF_FLAG_DEFAULT, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW, SHFILEOPSTRUCTW,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL};

/// Windows drive type constants (`GetDriveTypeW`).
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;
const DRIVE_RAMDISK: u32 = 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    ThisPc,
    RecycleBin,
    Dir(PathBuf),
    ZipArchive(PathBuf),
}

impl Location {
    pub fn title(&self) -> String {
        match self {
            Self::ThisPc => "此电脑".to_string(),
            Self::RecycleBin => "回收站".to_string(),
            Self::Dir(p) => {
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if !name.is_empty() {
                        return name.to_string();
                    }
                }
                let raw = p.to_string_lossy();
                let trimmed = raw.trim_end_matches('\\');
                if trimmed.len() == 2 && trimmed.ends_with(':') {
                    format!("本地磁盘 ({trimmed})")
                } else if trimmed.is_empty() {
                    raw.to_string()
                } else {
                    trimmed.to_string()
                }
            }
            Self::ZipArchive(p) => {
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("压缩包");
                format!("{name} [预览]")
            }
        }
    }

    pub fn display_path(&self) -> String {
        match self {
            Self::ThisPc => "此电脑".to_string(),
            Self::RecycleBin => "回收站".to_string(),
            Self::Dir(p) => p.to_string_lossy().to_string(),
            Self::ZipArchive(p) => p.to_string_lossy().to_string(),
        }
    }

    pub fn parent(&self) -> Option<Location> {
        match self {
            Self::ThisPc => None,
            Self::RecycleBin => Some(Location::ThisPc),
            Self::ZipArchive(p) => Some(match p.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => Location::Dir(parent.to_path_buf()),
                _ => Location::ThisPc,
            }),
            Self::Dir(p) => {
                let cleaned = normalize_dir_path(p);
                match cleaned.parent() {
                    Some(parent) if parent != cleaned && !parent.as_os_str().is_empty() => {
                        Some(Location::Dir(parent.to_path_buf()))
                    }
                    _ => Some(Location::ThisPc),
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Modified,
    Type,
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DriveKind {
    Fixed,
    Removable,
    Network,
    CdRom,
    RamDisk,
    Other,
}

impl DriveKind {
    pub fn icon_glyph(self) -> &'static str {
        match self {
            Self::Fixed => "\u{EDA2}",     // HardDrive
            Self::Removable => "\u{E88E}", // USB / Media
            Self::Network => "\u{E968}",   // Network drive
            Self::CdRom => "\u{E958}",     // Disc
            Self::RamDisk => "\u{E964}",   // Memory chip
            Self::Other => "\u{EDA2}",
        }
    }

    pub fn default_label(self) -> &'static str {
        match self {
            Self::Fixed => "本地磁盘",
            Self::Removable => "可移动磁盘",
            Self::Network => "网络驱动器",
            Self::CdRom => "光盘驱动器",
            Self::RamDisk => "内存盘",
            Self::Other => "驱动器",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DriveInfo {
    pub root: String,
    pub letter: String,
    pub display_name: String,
    pub fs_name: String,
    pub kind: DriveKind,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_pct: f32,
}

#[derive(Clone, Debug)]
pub struct QuickPlace {
    pub label: String,
    pub icon_glyph: &'static str,
    pub accent: [u8; 3],
    pub target: QuickTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickTarget {
    Location(Location),
}

#[derive(Clone, Debug)]
pub struct FsEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub size: u64,
    pub modified_filetime: u64,
    pub modified_str: String,
    pub type_label: String,
    pub icon_glyph: &'static str,
    pub icon_accent: [u8; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardMode {
    Copy,
    Cut,
}

#[derive(Clone, Debug)]
pub struct FileClipboard {
    pub mode: ClipboardMode,
    pub paths: Vec<PathBuf>,
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn wide_zz_paths(paths: &[PathBuf]) -> Vec<u16> {
    let mut out = Vec::new();
    for p in paths {
        out.extend(p.to_string_lossy().encode_utf16());
        out.push(0);
    }
    out.push(0);
    out
}

pub fn normalize_dir_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        return PathBuf::from(format!("{trimmed}\\"));
    }
    if trimmed.len() > 3 {
        let stripped = trimmed.trim_end_matches(['\\', '/']);
        if stripped.len() == 2 && stripped.as_bytes()[1] == b':' {
            return PathBuf::from(format!("{stripped}\\"));
        }
        return PathBuf::from(stripped);
    }
    PathBuf::from(trimmed)
}

/// Strict bounds for pure-Rust ZIP central directory preview to prevent OOM/hang on crafted archives.
pub const MAX_ZIP_PREVIEW_ENTRIES: usize = 10_000;
pub const MAX_ZIP_CENTRAL_DIR_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ZIP_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Returns `true` for remote UNC paths (`\\server\share`, `//server/share`) and Win32/NT device paths
/// (`\\?\...`, `\\.\...`, `\??\...`) that could trigger involuntary SMB/NTLM authentication or device probing.
pub fn is_unc_or_device_str(raw: &str) -> bool {
    let s = raw.trim().trim_matches('"');
    let bytes = s.as_bytes();
    if bytes.len() >= 2 {
        let b0 = bytes[0];
        let b1 = bytes[1];
        if (b0 == b'\\' || b0 == b'/') && (b1 == b'\\' || b1 == b'/') {
            return true;
        }
    }
    if s.starts_with(r"\??\") || s.starts_with("/??/") {
        return true;
    }
    false
}

/// Returns `true` if `path` is a remote UNC or Win32/NT device path.
pub fn is_unc_or_device_path(path: &Path) -> bool {
    is_unc_or_device_str(&path.to_string_lossy())
}

/// Parse user-entered path text into a `Location` (supports `%USERPROFILE%`, `~`, `此电脑`, `回收站`, drive letters, dirs, `.zip`).
/// Rejects remote UNC and device paths before probing the filesystem to prevent SMB/NTLM credential leaks.
pub fn resolve_user_location(raw: &str) -> Option<Location> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("this pc") || trimmed == "此电脑" {
        return Some(Location::ThisPc);
    }
    if trimmed == "回收站"
        || trimmed.eq_ignore_ascii_case("recycle")
        || trimmed.eq_ignore_ascii_case("shell:RecycleBinFolder")
    {
        return Some(Location::RecycleBin);
    }
    if is_unc_or_device_str(trimmed) {
        return None;
    }
    let expanded = if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let home = std::env::var("USERPROFILE").ok()?;
        if trimmed.len() == 1 {
            home
        } else {
            format!("{home}{}", &trimmed[1..])
        }
    } else if trimmed.starts_with('%') && trimmed.len() > 2 {
        if let Some(end) = trimmed[1..].find('%') {
            let var = &trimmed[1..1 + end];
            let rest = &trimmed[2 + end..];
            let val = std::env::var(var).unwrap_or_default();
            format!("{val}{rest}")
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };

    if is_unc_or_device_str(&expanded) {
        return None;
    }

    let candidate = normalize_dir_path(Path::new(&expanded));
    if is_unc_or_device_path(&candidate) {
        return None;
    }
    if candidate.is_dir() {
        return Some(Location::Dir(candidate));
    }
    if candidate.is_file() {
        if is_zip_path(&candidate) {
            return Some(Location::ZipArchive(candidate));
        }
        if let Some(parent) = candidate.parent() {
            if !is_unc_or_device_path(parent) && parent.is_dir() {
                return Some(Location::Dir(parent.to_path_buf()));
            }
        }
    }
    None
}

pub fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

pub fn classify_file(is_dir: bool, ext_upper: &str) -> (&'static str, [u8; 3], String) {
    if is_dir {
        return ("\u{E8B7}", [246, 196, 83], "文件夹".to_string());
    }
    match ext_upper {
        "PNG" | "JPG" | "JPEG" | "WEBP" | "GIF" | "BMP" | "SVG" | "ICO" | "TIF" | "TIFF" | "HEIC" | "AVIF" => {
            ("\u{EB9F}", [86, 204, 242], format!("{ext_upper} 图像"))
        }
        "MP4" | "MKV" | "MOV" | "AVI" | "WEBM" | "WMV" | "FLV" | "M4V" => {
            ("\u{E714}", [187, 134, 252], format!("{ext_upper} 视频"))
        }
        "MP3" | "FLAC" | "WAV" | "AAC" | "OGG" | "M4A" | "OPUS" | "WMA" => {
            ("\u{E8D6}", [244, 143, 177], format!("{ext_upper} 音频"))
        }
        "ZIP" | "7Z" | "RAR" | "TAR" | "GZ" | "TGZ" | "BZ2" | "XZ" | "ISO" | "CAB" | "ZST" => {
            ("\u{F012}", [192, 148, 255], format!("{ext_upper} 压缩包"))
        }
        "EXE" | "MSI" | "MSIX" | "BAT" | "CMD" | "PS1" | "COM" => {
            ("\u{E756}", [100, 181, 246], "应用程序".to_string())
        }
        "DLL" | "SYS" | "DRV" | "OCX" => ("\u{E713}", [148, 163, 184], "系统库文件".to_string()),
        "PDF" => ("\u{EA90}", [248, 113, 113], "PDF 文档".to_string()),
        "DOC" | "DOCX" | "RTF" | "ODT" => ("\u{E8A5}", [96, 165, 250], "Word 文档".to_string()),
        "XLS" | "XLSX" | "CSV" | "ODS" => ("\u{E9F9}", [74, 222, 128], "电子表格".to_string()),
        "PPT" | "PPTX" | "ODP" => ("\u{E8A5}", [251, 146, 60], "演示文稿".to_string()),
        "RS" | "PY" | "JS" | "TS" | "TSX" | "JSX" | "C" | "CPP" | "H" | "HPP" | "GO" | "JAVA" | "CS" | "KT"
        | "SWIFT" | "HTML" | "CSS" | "SCSS" | "SQL" | "SH" | "HLSL" | "GLSL" | "NSS" => {
            ("\u{E943}", [52, 211, 153], format!("{ext_upper} 代码"))
        }
        "JSON" | "TOML" | "YAML" | "YML" | "XML" | "INI" | "CFG" | "CONF" | "LOCK" => {
            ("\u{E943}", [129, 140, 248], format!("{ext_upper} 配置"))
        }
        "MD" | "TXT" | "LOG" | "TEX" => ("\u{E8A5}", [203, 213, 225], format!("{ext_upper} 文档")),
        "LNK" | "URL" => ("\u{E71B}", [56, 189, 248], "快捷方式".to_string()),
        "" => ("\u{E7C3}", [186, 198, 216], "文件".to_string()),
        _ => ("\u{E7C3}", [186, 198, 216], format!("{ext_upper} 文件")),
    }
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", (b / KB).max(1.0))
    } else {
        format!("{bytes} B")
    }
}

pub fn format_drive_gb(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else {
        format_size(bytes)
    }
}

fn format_filetime(ft: FILETIME) -> (u64, String) {
    let raw = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    if raw == 0 {
        return (0, String::new());
    }
    unsafe {
        let mut local_ft = FILETIME::default();
        if FileTimeToLocalFileTime(&ft, &mut local_ft).is_ok() {
            let mut st = SYSTEMTIME::default();
            if FileTimeToSystemTime(&local_ft, &mut st).is_ok() {
                return (
                    raw,
                    format!(
                        "{:04}/{:02}/{:02} {:02}:{:02}",
                        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute
                    ),
                );
            }
        }
    }
    (raw, String::new())
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let pw: PWSTR = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        if pw.0.is_null() {
            return None;
        }
        let s = pw.to_string().ok();
        CoTaskMemFree(Some(pw.0 as *const c_void));
        s.map(PathBuf::from).filter(|p| p.is_dir())
    }
}

pub fn quick_places() -> Vec<QuickPlace> {
    let mut places = vec![QuickPlace {
        label: "此电脑".to_string(),
        icon_glyph: "\u{E7F4}",
        accent: [96, 185, 255],
        target: QuickTarget::Location(Location::ThisPc),
    }];

    let profile = known_folder(&FOLDERID_Profile)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from));

    let candidates: [(&str, &'static str, [u8; 3], Option<PathBuf>); 5] = [
        (
            "桌面",
            "\u{E8FC}",
            [56, 189, 248],
            known_folder(&FOLDERID_Desktop).or_else(|| profile.as_ref().map(|p| p.join("Desktop"))),
        ),
        (
            "下载",
            "\u{E896}",
            [74, 222, 128],
            known_folder(&FOLDERID_Downloads).or_else(|| profile.as_ref().map(|p| p.join("Downloads"))),
        ),
        (
            "文档",
            "\u{E8A5}",
            [250, 204, 21],
            known_folder(&FOLDERID_Documents).or_else(|| profile.as_ref().map(|p| p.join("Documents"))),
        ),
        (
            "图片",
            "\u{EB9F}",
            [192, 132, 252],
            known_folder(&FOLDERID_Pictures).or_else(|| profile.as_ref().map(|p| p.join("Pictures"))),
        ),
        ("用户目录", "\u{E77B}", [251, 146, 60], profile),
    ];

    for (label, glyph, accent, path_opt) in candidates {
        if let Some(p) = path_opt {
            if p.is_dir() {
                places.push(QuickPlace {
                    label: label.to_string(),
                    icon_glyph: glyph,
                    accent,
                    target: QuickTarget::Location(Location::Dir(p)),
                });
            }
        }
    }

    places.push(QuickPlace {
        label: "回收站".to_string(),
        icon_glyph: "\u{E74D}",
        accent: [148, 163, 184],
        target: QuickTarget::Location(Location::RecycleBin),
    });

    places
}

/// Enumerate logical Windows drives with volume label, filesystem, and free/total capacity.
pub fn enumerate_drives() -> Vec<DriveInfo> {
    let mut buf = [0u16; 512];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
    if len == 0 {
        return Vec::new();
    }
    let slice = &buf[..len.min(buf.len())];
    let mut drives = Vec::new();
    for part in slice.split(|&c| c == 0) {
        if part.is_empty() {
            continue;
        }
        let root = String::from_utf16_lossy(part);
        let wroot = wide_z(&root);
        let dtype = unsafe { GetDriveTypeW(PCWSTR(wroot.as_ptr())) };
        let kind = match dtype {
            DRIVE_FIXED => DriveKind::Fixed,
            DRIVE_REMOVABLE => DriveKind::Removable,
            DRIVE_REMOTE => DriveKind::Network,
            DRIVE_CDROM => DriveKind::CdRom,
            DRIVE_RAMDISK => DriveKind::RamDisk,
            _ => DriveKind::Other,
        };

        let mut vol_buf = [0u16; 128];
        let mut fs_buf = [0u16; 64];
        let _ = unsafe {
            GetVolumeInformationW(
                PCWSTR(wroot.as_ptr()),
                Some(&mut vol_buf),
                None,
                None,
                None,
                Some(&mut fs_buf),
            )
        };
        let vlen = vol_buf.iter().position(|&c| c == 0).unwrap_or(0);
        let flen = fs_buf.iter().position(|&c| c == 0).unwrap_or(0);
        let raw_label = String::from_utf16_lossy(&vol_buf[..vlen]).trim().to_string();
        let fs_name = String::from_utf16_lossy(&fs_buf[..flen]).trim().to_string();

        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let _ = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wroot.as_ptr()),
                Some(&mut avail),
                Some(&mut total),
                Some(&mut free),
            )
        };
        let used = total.saturating_sub(free);
        let used_pct = if total > 0 {
            ((used as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };

        let letter = root.trim_end_matches('\\').to_string();
        let label = if raw_label.is_empty() {
            kind.default_label().to_string()
        } else {
            raw_label
        };
        let display_name = format!("{label} ({letter})");

        drives.push(DriveInfo {
            root,
            letter,
            display_name,
            fs_name,
            kind,
            total_bytes: total,
            free_bytes: free,
            used_pct,
        });
    }
    drives
}

/// Fast Win32 directory enumeration using `FindFirstFileExW` + `FIND_FIRST_EX_LARGE_FETCH`.
pub fn enumerate_dir(dir: &Path) -> Result<Vec<FsEntry>, String> {
    let clean = normalize_dir_path(dir);
    let mut pattern = clean.to_string_lossy().to_string();
    if !pattern.ends_with('\\') {
        pattern.push('\\');
    }
    pattern.push('*');
    let wpat = wide_z(&pattern);

    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(wpat.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut WIN32_FIND_DATAW as *mut c_void,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    }
    .map_err(|e| format!("无法读取目录: {e}"))?;

    let mut entries = Vec::with_capacity(64);
    loop {
        let name_len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
        let name = String::from_utf16_lossy(&data.cFileName[..name_len]);
        if name != "." && name != ".." && !name.is_empty() {
            let attrs = data.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_hidden = (attrs & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0)) != 0;
            let size = if is_dir {
                0
            } else {
                ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64)
            };
            let (modified_filetime, modified_str) = format_filetime(data.ftLastWriteTime);
            let path = clean.join(&name);
            let ext_upper = if is_dir {
                String::new()
            } else {
                Path::new(&name)
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_default()
            };
            let (icon_glyph, icon_accent, type_label) = classify_file(is_dir, &ext_upper);

            entries.push(FsEntry {
                name,
                path,
                is_dir,
                is_hidden,
                size,
                modified_filetime,
                modified_str,
                type_label,
                icon_glyph,
                icon_accent,
            });
        }

        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            break;
        }
    }
    unsafe {
        let _ = FindClose(handle);
    }
    Ok(entries)
}

/// Returns `true` if a ZIP central directory entry represents a Unix symlink or special file
/// (FIFO, char/block device, socket) based on `version_made_by` OS byte and external attributes.
pub fn is_zip_symlink_or_special(version_made_by_os: u8, external_attrs: u32) -> bool {
    // 3 = Unix, 19 = macOS (OSX)
    if matches!(version_made_by_os, 3 | 19) {
        let mode = (external_attrs >> 16) & 0o170000;
        // Reject symlinks (0o120000), FIFOs (0o010000), char/block devs (0o020000/0o060000), sockets (0o140000).
        if matches!(mode, 0o120000 | 0o010000 | 0o020000 | 0o060000 | 0o140000) {
            return true;
        }
    }
    false
}

/// Pure-Rust zero-dependency ZIP central directory reader for instant archive preview.
pub fn enumerate_zip_entries(zip_path: &Path) -> Result<Vec<FsEntry>, String> {
    scan_zip_central_directory(zip_path).map(|(entries, _)| entries)
}

fn scan_zip_central_directory(zip_path: &Path) -> Result<(Vec<FsEntry>, bool), String> {
    if is_unc_or_device_path(zip_path) {
        return Err("已阻止访问远程 UNC 或设备路径".to_string());
    }
    let mut file = File::open(zip_path).map_err(|e| format!("无法打开压缩包: {e}"))?;
    let file_len = file.metadata().map_err(|e| e.to_string())?.len();
    if file_len < 22 {
        return Err("无效的 ZIP 文件".to_string());
    }
    if file_len > MAX_ZIP_FILE_BYTES {
        return Err("ZIP 文件过大，请使用外部程序打开".to_string());
    }

    let tail_len = file_len.min(65_557) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).map_err(|e| e.to_string())?;

    // Locate End of Central Directory (PK\x05\x06) scanning backwards
    let mut eocd_pos = None;
    for i in (0..=tail_len.saturating_sub(22)).rev() {
        if tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| "未找到 ZIP 目录索引（可能为分卷或非标准格式）".to_string())?;
    let total_entries = u16::from_le_bytes([tail[eocd + 10], tail[eocd + 11]]);
    let cd_size = u32::from_le_bytes([tail[eocd + 12], tail[eocd + 13], tail[eocd + 14], tail[eocd + 15]]) as usize;
    let cd_offset = u32::from_le_bytes([tail[eocd + 16], tail[eocd + 17], tail[eocd + 18], tail[eocd + 19]]) as u64;
    if total_entries == 0xFFFF || cd_offset == 0xFFFF_FFFF || cd_size == 0xFFFF_FFFF {
        return Err("ZIP64 压缩包暂请使用外部程序打开".to_string());
    }
    if cd_size > MAX_ZIP_CENTRAL_DIR_BYTES {
        return Err("ZIP 目录索引过大，请使用外部程序打开".to_string());
    }
    if cd_offset.saturating_add(cd_size as u64) > file_len {
        return Err("ZIP 目录索引越界".to_string());
    }

    file.seek(SeekFrom::Start(cd_offset)).map_err(|e| e.to_string())?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd).map_err(|e| e.to_string())?;

    let mut entries = Vec::with_capacity((total_entries as usize).min(MAX_ZIP_PREVIEW_ENTRIES).min(1024));
    let mut has_symlink_or_special = false;
    let mut pos = 0usize;
    while pos + 46 <= cd.len() && entries.len() < MAX_ZIP_PREVIEW_ENTRIES {
        if cd[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            break;
        }
        let version_made_by_os = cd[pos + 5];
        let gp_flags = u16::from_le_bytes([cd[pos + 8], cd[pos + 9]]);
        let mod_time = u16::from_le_bytes([cd[pos + 12], cd[pos + 13]]);
        let mod_date = u16::from_le_bytes([cd[pos + 14], cd[pos + 15]]);
        let comp_size = u32::from_le_bytes([cd[pos + 20], cd[pos + 21], cd[pos + 22], cd[pos + 23]]) as u64;
        let uncomp_size = u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]) as u64;
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let external_attrs = u32::from_le_bytes([cd[pos + 38], cd[pos + 39], cd[pos + 40], cd[pos + 41]]);
        if is_zip_symlink_or_special(version_made_by_os, external_attrs) {
            has_symlink_or_special = true;
        }
        let Some(name_start) = pos.checked_add(46) else { break };
        let Some(name_end) = name_start.checked_add(name_len) else { break };
        let Some(next_pos) = name_end.checked_add(extra_len).and_then(|v| v.checked_add(comment_len)) else {
            break;
        };
        if name_end > cd.len() || next_pos > cd.len() {
            break;
        }
        let raw_name = &cd[name_start..name_end];
        let is_utf8 = (gp_flags & 0x0800) != 0;
        let name = if is_utf8 {
            String::from_utf8_lossy(raw_name).into_owned()
        } else if let Ok(s) = std::str::from_utf8(raw_name) {
            s.to_string()
        } else {
            decode_ansi_dropfiles_bytes(raw_name)
        };
        let is_dir = name.ends_with('/') || name.ends_with('\\');
        let clean_name = name.trim_end_matches(['/', '\\']).to_string();

        let year = ((mod_date >> 9) & 0x7F) as u32 + 1980;
        let month = ((mod_date >> 5) & 0x0F).clamp(1, 12) as u32;
        let day = (mod_date & 0x1F).clamp(1, 31) as u32;
        let hour = ((mod_time >> 11) & 0x1F).min(23) as u32;
        let min = ((mod_time >> 5) & 0x3F).min(59) as u32;
        let modified_str = format!("{year:04}/{month:02}/{day:02} {hour:02}:{min:02}");
        let modified_filetime = ((mod_date as u64) << 16) | (mod_time as u64);

        let ext_upper = if is_dir {
            String::new()
        } else {
            Path::new(&clean_name)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_default()
        };
        let (icon_glyph, icon_accent, mut type_label) = classify_file(is_dir, &ext_upper);
        if !is_dir {
            type_label = format!("{type_label} (压缩 {})", format_size(comp_size));
        }

        entries.push(FsEntry {
            name: if clean_name.is_empty() { name } else { clean_name },
            path: zip_path.to_path_buf(),
            is_dir,
            is_hidden: false,
            size: uncomp_size,
            modified_filetime,
            modified_str,
            type_label,
            icon_glyph,
            icon_accent,
        });

        pos = next_pos;
    }

    Ok((entries, has_symlink_or_special))
}

/// Zero-allocation ASCII case-insensitive ordering (identical to `a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())`).
#[inline]
pub fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must already be ASCII-lowercased).
#[inline]
pub fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    let hb = haystack.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    let first = nb[0];
    let last_start = hb.len() - nb.len();
    for i in 0..=last_start {
        if hb[i].to_ascii_lowercase() == first
            && hb[i + 1..i + nb.len()]
                .iter()
                .zip(&nb[1..])
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            return true;
        }
    }
    false
}

/// Filter & sort indices into `entries` (always keeping folders first!).
pub fn filter_and_sort(
    entries: &[FsEntry],
    show_hidden: bool,
    query: &str,
    sort_key: SortKey,
    sort_desc: bool,
) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    let mut indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            if !show_hidden && e.is_hidden {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            contains_ascii_ci(&e.name, &q) || contains_ascii_ci(&e.type_label, &q)
        })
        .map(|(i, _)| i)
        .collect();

    indices.sort_by(|&a, &b| {
        let ea = &entries[a];
        let eb = &entries[b];
        // Always sort folders before files
        match (ea.is_dir, eb.is_dir) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let ord = match sort_key {
            SortKey::Name => cmp_ascii_ci(&ea.name, &eb.name),
            SortKey::Modified => ea.modified_filetime.cmp(&eb.modified_filetime),
            SortKey::Type => cmp_ascii_ci(&ea.type_label, &eb.type_label),
            SortKey::Size => ea.size.cmp(&eb.size),
        };
        let ord = if sort_desc { ord.reverse() } else { ord };
        ord.then_with(|| cmp_ascii_ci(&ea.name, &eb.name))
    });

    indices
}

/// Split a directory path into clickable breadcrumb segments `(label, Location)`.
pub fn breadcrumbs(loc: &Location) -> Vec<(String, Location)> {
    let mut crumbs = vec![("此电脑".to_string(), Location::ThisPc)];
    match loc {
        Location::ThisPc => {}
        Location::RecycleBin => {
            crumbs.push(("回收站".to_string(), Location::RecycleBin));
        }
        Location::Dir(p) => {
            let clean = normalize_dir_path(p);
            let mut acc = PathBuf::new();
            for comp in clean.components() {
                use std::path::Component;
                match comp {
                    Component::Prefix(pre) => {
                        let s = pre.as_os_str().to_string_lossy().to_string();
                        acc.push(format!("{s}\\"));
                        crumbs.push((s, Location::Dir(acc.clone())));
                    }
                    Component::RootDir => {
                        if acc.as_os_str().is_empty() {
                            acc.push("\\");
                        }
                    }
                    Component::Normal(seg) => {
                        acc.push(seg);
                        crumbs.push((seg.to_string_lossy().to_string(), Location::Dir(acc.clone())));
                    }
                    _ => {}
                }
            }
        }
        Location::ZipArchive(p) => {
            if let Some(parent) = p.parent() {
                crumbs = breadcrumbs(&Location::Dir(parent.to_path_buf()));
            }
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("压缩包")
                .to_string();
            crumbs.push((name, Location::ZipArchive(p.clone())));
        }
    }
    crumbs
}

/// Background live directory watcher using overlapped `ReadDirectoryChangesW` with clean instant cancellation.
pub struct DirWatcher {
    stop_flag: Arc<AtomicBool>,
    stop_event: isize,
    worker: Option<JoinHandle<()>>,
    pub watched_dir: PathBuf,
}

impl DirWatcher {
    pub fn start(dir: PathBuf, notify_hwnd: HWND, notify_msg: u32) -> Option<Self> {
        let stop_event = unsafe { CreateEventW(None, true, false, None).ok()? };
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_bg = stop_flag.clone();
        let stop_ev_raw = stop_event.0 as isize;
        let hwnd_raw = notify_hwnd.0 as isize;
        let dir_bg = dir.clone();

        let worker = thread::Builder::new()
            .name("macexplorer-watch".into())
            .spawn(move || unsafe {
                let wdir = wide_z(&dir_bg.to_string_lossy());
                let Ok(dir_h) = CreateFileW(
                    PCWSTR(wdir.as_ptr()),
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    None,
                ) else {
                    return;
                };
                if dir_h == INVALID_HANDLE_VALUE || dir_h.0.is_null() {
                    return;
                }
                let Ok(io_ev) = CreateEventW(None, true, false, None) else {
                    let _ = CloseHandle(dir_h);
                    return;
                };

                let mut buf = [0u8; 16384];
                let stop_h = HANDLE(stop_ev_raw as *mut c_void);
                let filter = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE;

                while !stop_flag_bg.load(AtomicOrdering::Acquire) {
                    let _ = ResetEvent(io_ev);
                    let mut ov = OVERLAPPED {
                        hEvent: io_ev,
                        ..Default::default()
                    };
                    let res = ReadDirectoryChangesW(
                        dir_h,
                        buf.as_mut_ptr() as *mut c_void,
                        buf.len() as u32,
                        false,
                        filter,
                        None,
                        Some(&mut ov),
                        None,
                    );
                    if let Err(e) = res {
                        if e.code() == ERROR_NOTIFY_ENUM_DIR.to_hresult() {
                            if !stop_flag_bg.load(AtomicOrdering::Acquire) {
                                let target = HWND(hwnd_raw as *mut c_void);
                                if !target.0.is_null() {
                                    let _ = PostMessageW(target, notify_msg, WPARAM(0), LPARAM(0));
                                }
                            }
                            if WaitForSingleObject(stop_h, 120) == WAIT_OBJECT_0 {
                                break;
                            }
                            continue;
                        }
                        if e.code() != ERROR_IO_PENDING.to_hresult() {
                            break;
                        }
                    }

                    let handles = [stop_h, io_ev];
                    let wait = WaitForMultipleObjects(&handles, false, INFINITE);
                    if wait.0 != WAIT_OBJECT_0.0 + 1 || stop_flag_bg.load(AtomicOrdering::Acquire) {
                        let _ = CancelIoEx(dir_h, Some(&ov));
                        // Wait until the kernel finishes cancelling the async IRP before
                        // dropping stack-allocated `ov` and `buf` (prevents stack UAF).
                        let mut ignored = 0u32;
                        let _ = GetOverlappedResult(dir_h, &ov, &mut ignored, true);
                        break;
                    }
                    let mut bytes = 0u32;
                    let ov_res = GetOverlappedResult(dir_h, &ov, &mut bytes, false);
                    // On buffer overflow, Windows signals either `Ok(())` with `bytes == 0`
                    // or `ERROR_NOTIFY_ENUM_DIR`; still post a refresh so updates are never dropped.
                    let should_notify = match ov_res {
                        Ok(()) => true,
                        Err(ref e) if e.code() == ERROR_NOTIFY_ENUM_DIR.to_hresult() => true,
                        Err(_) => false,
                    };
                    if should_notify && !stop_flag_bg.load(AtomicOrdering::Acquire) {
                        let target = HWND(hwnd_raw as *mut c_void);
                        if !target.0.is_null() {
                            let _ = PostMessageW(target, notify_msg, WPARAM(0), LPARAM(0));
                        }
                        // Coalesce burst writes briefly while remaining instantly cancellable on drop.
                        if WaitForSingleObject(stop_h, 120) == WAIT_OBJECT_0 {
                            break;
                        }
                    }
                }

                let _ = CloseHandle(io_ev);
                let _ = CloseHandle(dir_h);
            });

        let Ok(worker) = worker else {
            unsafe {
                let _ = CloseHandle(stop_event);
            }
            return None;
        };

        Some(Self {
            stop_flag,
            stop_event: stop_ev_raw,
            worker: Some(worker),
            watched_dir: dir,
        })
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        self.stop_flag.store(true, AtomicOrdering::Release);
        unsafe {
            let h = HANDLE(self.stop_event as *mut c_void);
            if !h.0.is_null() {
                let _ = SetEvent(h);
            }
        }
        if let Some(j) = self.worker.take() {
            let _ = j.join();
        }
        unsafe {
            let h = HANDLE(self.stop_event as *mut c_void);
            if !h.0.is_null() {
                let _ = CloseHandle(h);
            }
        }
    }
}

// =============================================================================
// Real Windows File & Shell Operations
// =============================================================================

pub fn open_with_shell(path: &Path) -> bool {
    if is_unc_or_device_path(path) {
        return false;
    }
    let verb = wide_z("open");
    let target = wide_z(&path.to_string_lossy());
    let dir = path
        .parent()
        .filter(|p| !is_unc_or_device_path(p))
        .map(|p| wide_z(&p.to_string_lossy()))
        .unwrap_or_else(|| vec![0]);
    unsafe {
        let h = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR(dir.as_ptr()),
            SW_SHOWNORMAL,
        );
        h.0 as isize > 32
    }
}

fn system_root_path(rel: &str) -> String {
    let root = std::env::var("SystemRoot")
        .ok()
        .filter(|s| !s.is_empty() && !is_unc_or_device_str(s))
        .unwrap_or_else(|| r"C:\Windows".to_string());
    format!("{}\\{}", root.trim_end_matches(['\\', '/']), rel)
}

/// Strictly resolve Windows Terminal (`%LOCALAPPDATA%\Microsoft\WindowsApps\wt.exe`) as a verified
/// existing regular local file, never relying on `PATH` or `lpDirectory` search order.
pub fn resolve_windows_terminal_exe_from(local_app_data: Option<&str>) -> Option<PathBuf> {
    let base = local_app_data?.trim();
    if base.is_empty() || is_unc_or_device_str(base) {
        return None;
    }
    let cand = PathBuf::from(base)
        .join("Microsoft")
        .join("WindowsApps")
        .join("wt.exe");
    if is_unc_or_device_path(&cand) {
        return None;
    }
    if cand.is_file() {
        Some(cand)
    } else {
        None
    }
}

pub fn resolve_windows_terminal_exe() -> Option<PathBuf> {
    let local = std::env::var("LOCALAPPDATA").ok();
    resolve_windows_terminal_exe_from(local.as_deref())
}

/// Format a local path argument for `explorer.exe` without letting drive roots (`C:\`) escape
/// the closing quote (`"C:\"` -> broken in Win32 command-line parsing).
pub fn format_explorer_path_arg(path: &Path) -> String {
    let norm = normalize_dir_path(path);
    let s = norm.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() == 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && trimmed.as_bytes()[2] == b'\\'
    {
        return trimmed.to_string();
    }
    format!("\"{}\"", trimmed.trim_end_matches(['\\', '/']))
}

pub fn open_recycle_bin() {
    let verb = wide_z("open");
    let exe = wide_z(&system_root_path("explorer.exe"));
    let args = wide_z("shell:RecycleBinFolder");
    unsafe {
        let _ = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe.as_ptr()),
            PCWSTR(args.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

pub fn open_terminal_here(dir: &Path) {
    // Reject UNC/device paths and never pass bare `"wt.exe"` to ShellExecuteW with an untrusted
    // browsed directory as `lpDirectory` (prevents planted `wt.exe` hijacking).
    if is_unc_or_device_path(dir) || !dir.is_dir() {
        return;
    }
    let verb = wide_z("open");
    let wdir = wide_z(&dir.to_string_lossy());
    let ok = if let Some(wt_path) = resolve_windows_terminal_exe() {
        let wt = wide_z(&wt_path.to_string_lossy());
        let wt_args = wide_z("-d .");
        unsafe {
            ShellExecuteW(
                HWND::default(),
                PCWSTR(verb.as_ptr()),
                PCWSTR(wt.as_ptr()),
                PCWSTR(wt_args.as_ptr()),
                PCWSTR(wdir.as_ptr()),
                SW_SHOWNORMAL,
            )
            .0 as isize
                > 32
        }
    } else {
        false
    };
    if !ok {
        let cmd = wide_z(&system_root_path(r"System32\cmd.exe"));
        unsafe {
            let _ = ShellExecuteW(
                HWND::default(),
                PCWSTR(verb.as_ptr()),
                PCWSTR(cmd.as_ptr()),
                PCWSTR::null(),
                PCWSTR(wdir.as_ptr()),
                SW_SHOWNORMAL,
            );
        }
    }
}

/// Reveal a specific item in native Windows Explorer (`SHOpenFolderAndSelectItems`) or open a folder.
pub fn open_in_native_explorer(target: Option<&Path>, fallback_dir: Option<&Path>) {
    if target.is_some_and(is_unc_or_device_path) || fallback_dir.is_some_and(is_unc_or_device_path) {
        return;
    }
    if let Some(item) = target {
        let wpath = wide_z(&item.to_string_lossy());
        unsafe {
            let pidl = ILCreateFromPathW(PCWSTR(wpath.as_ptr()));
            if !pidl.is_null() {
                let ok = SHOpenFolderAndSelectItems(pidl, None, 0).is_ok();
                ILFree(Some(pidl));
                if ok {
                    return;
                }
            }
        }
    }
    let verb = wide_z("open");
    let exe = wide_z(&system_root_path("explorer.exe"));
    let arg_str = fallback_dir
        .or(target)
        .map(format_explorer_path_arg)
        .unwrap_or_default();
    let wargs = wide_z(&arg_str);
    unsafe {
        let _ = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe.as_ptr()),
            if arg_str.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(wargs.as_ptr())
            },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open the native Windows Properties sheet for a file or folder.
pub fn show_properties(hwnd: HWND, path: &Path) -> bool {
    if is_unc_or_device_path(path) {
        return false;
    }
    let verb = wide_z("properties");
    let target = wide_z(&path.to_string_lossy());
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        hwnd,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(target.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut sei).is_ok() }
}

/// Delete files/folders safely to Recycle Bin (`allow_undo = true`) or permanently (`allow_undo = false`).
pub fn delete_items(hwnd: HWND, paths: &[PathBuf], allow_undo: bool) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    if paths.iter().any(|p| is_unc_or_device_path(p) || has_control_chars(p)) {
        return Err("已阻止删除远程 UNC、设备或非法路径".to_string());
    }
    let from = wide_zz_paths(paths);
    let flags = if allow_undo {
        (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING).0 as u16
    } else {
        FOF_WANTNUKEWARNING.0 as u16
    };
    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: flags,
        ..Default::default()
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc == 0 && !op.fAnyOperationsAborted.as_bool() {
        Ok(())
    } else if op.fAnyOperationsAborted.as_bool() {
        Err("已取消删除操作".to_string())
    } else {
        Err(format!("删除失败 (错误码 {rc})"))
    }
}

/// Windows `CREATE_NO_WINDOW` process creation flag for silent background CLI tools (`tar.exe`).
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Windows `FILE_ATTRIBUTE_REPARSE_POINT` bitmask.
const FILE_ATTR_REPARSE_POINT: u32 = 0x0400;

/// Returns `true` if `path` exists as a Windows reparse point (symlink / NTFS junction).
pub fn is_reparse_point(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTR_REPARSE_POINT) != 0)
        .unwrap_or(false)
}

pub(crate) fn has_control_chars(path: &Path) -> bool {
    path.to_string_lossy().chars().any(|c| c.is_control())
}

/// Format a relative member filename for Windows `tar.exe` (bsdtar):
/// bsdtar interprets `@file` as an archive-inclusion directive even after `--`, so prefix
/// names starting with `@` or `-` with `./` to force literal member path handling.
pub fn format_tar_member_arg(name: &str) -> String {
    if name.starts_with('@') || name.starts_with('-') {
        format!("./{name}")
    } else {
        name.to_string()
    }
}

/// Validate that all ZIP entry paths are strictly relative and free of zip-slip (`..`),
/// rooted slashes, drive prefixes, UNC/device prefixes, reserved Windows device names,
/// and control characters.
pub fn validate_zip_extract_safe(entry_names: &[&str]) -> Result<(), String> {
    for &raw in entry_names {
        if raw.is_empty() || raw.chars().any(|c| c.is_control()) {
            return Err("压缩包包含空路径或非法控制字符，已中止解压".to_string());
        }
        if is_unc_or_device_str(raw) {
            return Err(format!("压缩包包含危险 UNC/设备路径「{raw}」，已中止解压"));
        }
        if raw.starts_with('/') || raw.starts_with('\\') {
            return Err(format!("压缩包包含绝对路径「{raw}」，已中止解压"));
        }
        if raw.contains(':') {
            return Err(format!("压缩包包含盘符或流路径「{raw}」，已中止解压"));
        }
        for comp in raw.split(['/', '\\']) {
            if comp == ".." {
                return Err(format!("检测到目录穿越路径（Zip-Slip）「{raw}」，已中止解压"));
            }
            if !comp.is_empty() {
                let stem = comp.split('.').next().unwrap_or(comp).trim_end();
                if is_reserved_windows_device_name(stem) {
                    return Err(format!("压缩包包含 Windows 保留设备名「{raw}」，已中止解压"));
                }
            }
        }
    }
    Ok(())
}

/// Choose a non-colliding directory path `<parent>\<stem>` (or `<stem> (2)`, ...) for ZIP extraction.
pub fn next_available_dir_path(parent: &Path, raw_stem: &str) -> Result<PathBuf, String> {
    if is_unc_or_device_path(parent) || has_control_chars(parent) {
        return Err("已阻止在远程 UNC 或设备路径下解压".to_string());
    }
    let trimmed = raw_stem.trim().trim_end_matches(['.', ' ']);
    let base = if !trimmed.is_empty() && validate_windows_filename(trimmed).is_ok() {
        trimmed
    } else {
        "解压文件"
    };
    let first = parent.join(base);
    if !first.exists() {
        return Ok(first);
    }
    for n in 2..=999 {
        let cand = parent.join(format!("{base} ({n})"));
        if !cand.exists() {
            return Ok(cand);
        }
    }
    Err("目标解压文件夹重名数量已达上限".to_string())
}

/// Choose a non-colliding `.zip` output path inside `dest_dir`:
/// `<single_stem>.zip` when compressing 1 item, else `归档.zip` / `归档 (2).zip`.
pub fn next_available_zip_path(dest_dir: &Path, paths: &[PathBuf]) -> Result<PathBuf, String> {
    if is_unc_or_device_path(dest_dir) || has_control_chars(dest_dir) {
        return Err("已阻止在远程 UNC 或设备路径下创建压缩包".to_string());
    }
    let candidate_base = if paths.len() == 1 {
        paths[0]
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.trim().trim_end_matches(['.', ' ']))
            .filter(|s| !s.is_empty() && validate_windows_filename(s).is_ok())
            .unwrap_or("归档")
    } else {
        "归档"
    };
    let first = dest_dir.join(format!("{candidate_base}.zip"));
    if !first.exists() {
        return Ok(first);
    }
    for n in 2..=999 {
        let cand = dest_dir.join(format!("{candidate_base} ({n}).zip"));
        if !cand.exists() {
            return Ok(cand);
        }
    }
    Err("目标压缩包重名数量已达上限".to_string())
}

/// Only a successful exclusive create gives us a directory we may clean up on failure.
fn create_extract_temp_dir(dest_dir: &Path) -> Result<PathBuf, String> {
    for n in 0..1000 {
        let temp = dest_dir.with_file_name(format!(".macexplorer-extract-{}-{n}.tmp", std::process::id()));
        if temp.as_os_str().eq_ignore_ascii_case(dest_dir.as_os_str()) {
            continue;
        }
        match std::fs::create_dir(&temp) {
            Ok(()) => return Ok(temp),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建临时解压目录失败: {e}")),
        }
    }
    Err("无法分配唯一的临时解压目录".to_string())
}

/// Extract a local `.zip` archive into a non-colliding sibling folder using Windows' built-in
/// `%SystemRoot%\System32\tar.exe` after pre-scanning central directory entries against Zip-Slip.
pub fn extract_zip_to_folder(zip_path: &Path) -> Result<PathBuf, String> {
    if is_unc_or_device_path(zip_path) || has_control_chars(zip_path) {
        return Err("已阻止解压远程 UNC、设备或非法路径".to_string());
    }
    if !is_zip_path(zip_path) {
        return Err("仅支持解压 .zip 压缩包".to_string());
    }
    let meta = std::fs::symlink_metadata(zip_path).map_err(|e| format!("无法访问压缩包: {e}"))?;
    if (meta.file_attributes() & FILE_ATTR_REPARSE_POINT) != 0 {
        return Err("已阻止解压符号链接或重解析点文件".to_string());
    }
    if !meta.is_file() {
        return Err("目标不是有效的 ZIP 文件".to_string());
    }
    let parent = zip_path
        .parent()
        .ok_or_else(|| "无法定位压缩包所在目录".to_string())?;
    if is_unc_or_device_path(parent) || is_reparse_point(parent) || !parent.is_dir() {
        return Err("压缩包所在目录无效或为受限路径".to_string());
    }

    // Pre-scan entries to reject zip-slip / symlinks / absolute / UNC paths BEFORE invoking tar.exe
    let (entries, has_symlink_or_special) = scan_zip_central_directory(zip_path)?;
    if has_symlink_or_special {
        return Err("压缩包包含符号链接或特殊文件条目，已中止解压".to_string());
    }
    if entries.len() >= MAX_ZIP_PREVIEW_ENTRIES {
        return Err("压缩包条目过多，无法完成安全预检，请使用外部程序解压".to_string());
    }
    let entry_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    validate_zip_extract_safe(&entry_names)?;

    let stem = zip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("解压文件");
    let dest_dir = next_available_dir_path(parent, stem)?;
    let temp_dir = create_extract_temp_dir(&dest_dir)?;

    let tar_exe = system_root_path(r"System32\tar.exe");
    let output = Command::new(&tar_exe)
        .creation_flags(CREATE_NO_WINDOW)
        .arg("-xf")
        .arg(zip_path)
        .arg("-C")
        .arg(&temp_dir)
        .output();

    let result = match output {
        Ok(out) if out.status.success() => {
            // MoveFileW also refuses a destination created while tar was running.
            unsafe { MoveFileW(&HSTRING::from(temp_dir.as_path()), &HSTRING::from(dest_dir.as_path())) }
                .map_err(|e| format!("解压目录重命名失败: {e}"))
        }
        Ok(out) => {
            let err_txt = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if err_txt.is_empty() {
                Err(format!("解压失败（退出码 {:?}）", out.status.code()))
            } else {
                Err(format!("解压失败: {err_txt}"))
            }
        }
        Err(e) => Err(format!("无法启动系统解压工具 tar.exe: {e}")),
    };
    if let Err(err) = result {
        if let Err(e) = std::fs::remove_dir_all(&temp_dir) {
            return Err(format!("临时解压目录「{}」清理失败: {e}。{err}", temp_dir.display()));
        }
        return Err(err);
    }
    Ok(dest_dir)
}

/// Compress one or more local files/folders inside `dest_dir` into a non-colliding `.zip` archive
/// using Windows' built-in `%SystemRoot%\System32\tar.exe`.
pub fn compress_paths_to_zip(paths: &[PathBuf], dest_dir: &Path) -> Result<PathBuf, String> {
    if paths.is_empty() {
        return Err("请先选择要压缩的文件或文件夹".to_string());
    }
    if is_unc_or_device_path(dest_dir) || has_control_chars(dest_dir) {
        return Err("已阻止在远程 UNC、设备或非法目录中压缩".to_string());
    }
    if !dest_dir.is_dir() || is_reparse_point(dest_dir) {
        return Err("目标目录无效或为重解析点目录".to_string());
    }

    let norm_dest = normalize_dir_path(dest_dir)
        .to_string_lossy()
        .to_lowercase();
    let mut rel_names: Vec<String> = Vec::with_capacity(paths.len());
    for p in paths {
        if is_unc_or_device_path(p) || has_control_chars(p) {
            return Err("已阻止压缩远程 UNC、设备或包含控制字符的路径".to_string());
        }
        let meta = std::fs::symlink_metadata(p).map_err(|e| format!("无法访问待压缩项: {e}"))?;
        if (meta.file_attributes() & FILE_ATTR_REPARSE_POINT) != 0 {
            return Err("已阻止压缩符号链接或重解析点".to_string());
        }
        let Some(parent) = p.parent() else {
            return Err("无法压缩驱动器根目录".to_string());
        };
        let norm_parent = normalize_dir_path(parent).to_string_lossy().to_lowercase();
        if norm_parent != norm_dest {
            return Err("待压缩项目必须位于当前目录内".to_string());
        }
        let fname = p
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| "待压缩项目文件名无效".to_string())?;
        if fname.is_empty() || fname == "." || fname == ".." || fname.chars().any(|c| c.is_control()) {
            return Err("待压缩项目名称无效".to_string());
        }
        rel_names.push(fname.to_string());
    }

    let out_zip = next_available_zip_path(dest_dir, paths)?;
    let tar_exe = system_root_path(r"System32\tar.exe");
    let mut cmd = Command::new(&tar_exe);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .arg("-a")
        .arg("-cf")
        .arg(&out_zip)
        .arg("-C")
        .arg(dest_dir)
        .arg("--");
    for name in &rel_names {
        cmd.arg(format_tar_member_arg(name));
    }

    match cmd.output() {
        Ok(out) if out.status.success() => Ok(out_zip),
        Ok(out) => {
            let _ = std::fs::remove_file(&out_zip);
            let err_txt = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if err_txt.is_empty() {
                Err(format!("压缩失败（退出码 {:?}）", out.status.code()))
            } else {
                Err(format!("压缩失败: {err_txt}"))
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&out_zip);
            Err(format!("无法启动系统压缩工具 tar.exe: {e}"))
        }
    }
}

/// Extract ASCII drive letter (`'A'..='Z'`) from a local path like `C:\Foo`.
fn drive_letter_ascii(path: &Path) -> Option<u8> {
    let s = path.to_string_lossy();
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        Some(b[0].to_ascii_uppercase())
    } else {
        None
    }
}

/// Returns `true` when `dest_dir` and every non-empty path in `paths` share the same local drive letter.
pub fn paths_on_same_drive(paths: &[PathBuf], dest_dir: &Path) -> bool {
    let Some(dest_drv) = drive_letter_ascii(dest_dir) else {
        return false;
    };
    !paths.is_empty() && paths.iter().all(|p| drive_letter_ascii(p) == Some(dest_drv))
}

pub(crate) fn transfer_path_key(path: &Path) -> PathBuf {
    PathBuf::from(normalize_dir_path(path).to_string_lossy().to_lowercase())
}

/// Compare the source's parent without probing the source after a move.
pub fn is_already_in_dir(path: &Path, dest_dir: &Path) -> bool {
    path.parent()
        .is_some_and(|parent| transfer_path_key(parent) == transfer_path_key(dest_dir))
}

/// Return the number of items submitted to the shell, skipping same-directory moves.
pub fn transfer_items_to_dir(
    hwnd: HWND,
    paths: &[PathBuf],
    dest_dir: &Path,
    is_move: bool,
) -> Result<usize, String> {
    transfer_items_with(hwnd, paths, dest_dir, is_move, |op| unsafe { SHFileOperationW(op) })
}

fn transfer_items_with(
    hwnd: HWND,
    paths: &[PathBuf],
    dest_dir: &Path,
    is_move: bool,
    submit: impl FnOnce(&mut SHFILEOPSTRUCTW) -> i32,
) -> Result<usize, String> {
    if paths.is_empty() {
        return Ok(0);
    }
    if is_unc_or_device_path(dest_dir) || !dest_dir.is_dir() {
        return Err("目标文件夹无效或为受限路径".to_string());
    }
    let norm_dest = transfer_path_key(dest_dir);
    let mut valid_paths = Vec::with_capacity(paths.len());
    for p in paths {
        if is_unc_or_device_path(p) {
            return Err("已阻止传输远程 UNC 或设备路径".to_string());
        }
        if norm_dest.starts_with(transfer_path_key(p)) {
            return Err("无法将文件夹复制或移动到自身或其子文件夹内".to_string());
        }
        if is_move && is_already_in_dir(p, dest_dir) {
            continue;
        }
        valid_paths.push(p.clone());
    }
    if valid_paths.is_empty() {
        return Ok(0);
    }
    let from = wide_zz_paths(&valid_paths);
    let to = wide_zz_paths(&[dest_dir.to_path_buf()]);
    let func = if is_move { FO_MOVE } else { FO_COPY };
    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: func,
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR(to.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_RENAMEONCOLLISION).0 as u16,
        ..Default::default()
    };
    let rc = submit(&mut op);
    if rc == 0 && !op.fAnyOperationsAborted.as_bool() {
        Ok(valid_paths.len())
    } else if op.fAnyOperationsAborted.as_bool() {
        Err("已取消文件传输".to_string())
    } else {
        Err(format!("操作失败 (错误码 {rc})"))
    }
}

/// Copy or move files/folders into `dest_dir` via `SHFileOperationW` with Undo & collision auto-rename.
pub fn paste_items(hwnd: HWND, clip: &FileClipboard, dest_dir: &Path) -> Result<usize, String> {
    transfer_items_to_dir(hwnd, &clip.paths, dest_dir, clip.mode == ClipboardMode::Cut)
}

/// Returns `true` if `stem` (case-insensitively) matches a reserved Windows DOS device name.
pub fn is_reserved_windows_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Validate a single Windows file or folder name (rejecting reserved device names, control chars,
/// illegal path characters, `.` / `..`, and trailing dots or spaces).
pub fn validate_windows_filename(name: &str) -> Result<(), String> {
    if name.is_empty() || name.trim().is_empty() {
        return Err("文件名不能为空".to_string());
    }
    if name == "." || name == ".." {
        return Err("文件名无效".to_string());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("文件名不能以空格或句点结尾".to_string());
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err("文件名包含非法字符或控制字符".to_string());
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    if is_reserved_windows_device_name(stem) {
        return Err(format!("「{name}」是 Windows 保留设备名，无法使用"));
    }
    Ok(())
}

/// Returns `true` when `old_path`'s filename and `new_name` differ only in letter case (NTFS case-only rename).
pub fn is_case_only_rename(old_path: &Path, new_name: &str) -> bool {
    old_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|old_name| old_name != new_name && old_name.to_lowercase() == new_name.to_lowercase())
}

/// Create a named folder inside `dir` after validating the directory and folder name.
pub fn create_named_folder(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if is_unc_or_device_path(dir) {
        return Err("已阻止在远程 UNC 或设备路径下创建文件夹".to_string());
    }
    validate_windows_filename(name)?;
    let cand = dir.join(name);
    if cand.exists() {
        return Err(format!("目标文件夹「{name}」已存在"));
    }
    std::fs::create_dir(&cand).map_err(|e| format!("创建文件夹失败: {e}"))?;
    Ok(cand)
}

/// Create a uniquely named new folder inside `dir` and return its path.
pub fn create_new_folder(dir: &Path) -> Result<PathBuf, String> {
    if is_unc_or_device_path(dir) {
        return Err("已阻止在远程 UNC 或设备路径下创建文件夹".to_string());
    }
    let base = "新建文件夹";
    if !dir.join(base).exists() {
        return create_named_folder(dir, base);
    }
    for n in 2..=999 {
        let cand_name = format!("{base} ({n})");
        if !dir.join(&cand_name).exists() {
            return create_named_folder(dir, &cand_name);
        }
    }
    Err("新建文件夹数量已达上限".to_string())
}

/// Rename a file or folder safely within its parent directory (supporting NTFS case-only renames).
pub fn rename_item(old_path: &Path, new_name: &str) -> Result<PathBuf, String> {
    if is_unc_or_device_path(old_path) {
        return Err("已阻止重命名远程 UNC 或设备路径".to_string());
    }
    validate_windows_filename(new_name)?;
    let parent = old_path.parent().ok_or_else(|| "无法重命名根目录".to_string())?;
    let dest = parent.join(new_name);
    if dest == old_path {
        return Ok(dest);
    }
    // On case-insensitive NTFS, `foo.txt` -> `Foo.txt` reports `dest.exists() == true`
    // because it refers to the same file; allow case-only renames to proceed directly.
    if !is_case_only_rename(old_path, new_name) && dest.exists() {
        return Err(format!("目标名称「{new_name}」已存在"));
    }
    std::fs::rename(old_path, &dest).map_err(|e| format!("重命名失败: {e}"))?;
    Ok(dest)
}

// =============================================================================
// Real Windows CF_HDROP + Preferred DropEffect Clipboard Interop
// =============================================================================

/// Standard Win32 `CF_HDROP` clipboard format ID.
const CF_HDROP_FMT: u32 = 15;
/// Standard Win32 `DROPFILES` struct size (`pFiles: u32`, `pt: POINT`, `fNC: BOOL`, `fWide: BOOL`).
const DROPFILES_HEADER_SIZE: usize = 20;
/// Defensive caps on untrusted `CF_HDROP` clipboard payloads to prevent OOM.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CLIPBOARD_PATHS: usize = 10_000;
/// Shell `DROPEFFECT_COPY` (1) vs `DROPEFFECT_MOVE` (2) for `Preferred DropEffect`.
pub const DROPEFFECT_COPY: u32 = 1;
pub const DROPEFFECT_MOVE: u32 = 2;

/// Serialize paths into a Win32 `DROPFILES` wide-string (`fWide = 1`) byte buffer.
pub fn serialize_dropfiles_wide(paths: &[PathBuf]) -> Vec<u8> {
    let mut wide_units: Vec<u16> = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if s.is_empty() {
            continue;
        }
        wide_units.extend(s.encode_utf16());
        wide_units.push(0);
    }
    if wide_units.is_empty() {
        return Vec::new();
    }
    wide_units.push(0); // double-NUL terminator

    let mut out = Vec::with_capacity(DROPFILES_HEADER_SIZE + wide_units.len() * 2);
    out.extend_from_slice(&(DROPFILES_HEADER_SIZE as u32).to_le_bytes()); // pFiles
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide = TRUE
    for unit in wide_units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn decode_ansi_dropfiles_bytes(part: &[u8]) -> String {
    if part.is_empty() {
        return String::new();
    }
    if part.is_ascii() {
        return String::from_utf8_lossy(part).into_owned();
    }
    unsafe {
        let needed = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), part, None);
        if needed > 0 {
            let mut wide = vec![0u16; needed as usize];
            let written = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), part, Some(&mut wide));
            if written > 0 {
                return String::from_utf16_lossy(&wide[..written as usize]);
            }
        }
    }
    String::from_utf8_lossy(part).into_owned()
}

/// Deserialize a Win32 `DROPFILES` byte buffer (wide UTF-16LE or legacy ANSI) into paths.
pub fn deserialize_dropfiles_wide(buf: &[u8]) -> Option<Vec<PathBuf>> {
    if buf.len() < DROPFILES_HEADER_SIZE || buf.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    let p_files = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let f_wide = i32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
    if p_files < DROPFILES_HEADER_SIZE || p_files >= buf.len() {
        return None;
    }
    let payload = &buf[p_files..];
    let mut paths = Vec::new();

    if f_wide != 0 {
        let mut units = Vec::new();
        let mut idx = 0usize;
        while idx + 1 < payload.len() && paths.len() < MAX_CLIPBOARD_PATHS {
            let u = u16::from_le_bytes([payload[idx], payload[idx + 1]]);
            idx += 2;
            if u == 0 {
                if units.is_empty() {
                    break; // double-NUL terminator
                }
                let s = String::from_utf16_lossy(&units);
                if !s.is_empty() {
                    paths.push(PathBuf::from(s));
                }
                units.clear();
            } else {
                units.push(u);
            }
        }
        if !units.is_empty() && paths.len() < MAX_CLIPBOARD_PATHS {
            let s = String::from_utf16_lossy(&units);
            if !s.is_empty() {
                paths.push(PathBuf::from(s));
            }
        }
    } else {
        for part in payload.split(|&b| b == 0) {
            if part.is_empty() || paths.len() >= MAX_CLIPBOARD_PATHS {
                break;
            }
            let s = decode_ansi_dropfiles_bytes(part);
            if !s.is_empty() {
                paths.push(PathBuf::from(s));
            }
        }
    }

    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

struct ClipboardGuard;
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

unsafe fn alloc_global_bytes(data: &[u8]) -> Option<HGLOBAL> {
    if data.is_empty() {
        return None;
    }
    let hglobal = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, data.len()).ok()?;
    let ptr = GlobalLock(hglobal);
    if ptr.is_null() {
        let _ = GlobalFree(hglobal);
        return None;
    }
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
    let _ = GlobalUnlock(hglobal);
    Some(hglobal)
}

/// Fast O(1) check for whether the Windows clipboard currently holds `CF_HDROP` file paths.
pub fn has_system_clipboard_files() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_HDROP_FMT).is_ok() }
}

/// Returns the monotonically increasing Win32 clipboard sequence number to detect external clipboard changes.
pub fn clipboard_sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Publish file paths to the Windows clipboard (`CF_HDROP` + `Preferred DropEffect` for Copy=1 / Move=2).
pub fn write_system_clipboard_files(hwnd: HWND, mode: ClipboardMode, paths: &[PathBuf]) -> bool {
    let drop_bytes = serialize_dropfiles_wide(paths);
    if drop_bytes.is_empty() {
        return false;
    }
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return false;
        }
        let _guard = ClipboardGuard;
        if EmptyClipboard().is_err() {
            return false;
        }
        let Some(h_drop) = alloc_global_bytes(&drop_bytes) else {
            return false;
        };
        if SetClipboardData(CF_HDROP_FMT, HANDLE(h_drop.0)).is_err() {
            let _ = GlobalFree(h_drop);
            return false;
        }

        let fmt_effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        if fmt_effect != 0 {
            let effect = match mode {
                ClipboardMode::Copy => DROPEFFECT_COPY,
                ClipboardMode::Cut => DROPEFFECT_MOVE,
            };
            if let Some(h_eff) = alloc_global_bytes(&effect.to_le_bytes()) {
                if SetClipboardData(fmt_effect, HANDLE(h_eff.0)).is_err() {
                    let _ = GlobalFree(h_eff);
                }
            }
        }
        true
    }
}

/// Read `CF_HDROP` paths and `Preferred DropEffect` (Copy vs Cut) from the Windows clipboard.
pub fn read_system_clipboard_files(hwnd: HWND) -> Option<FileClipboard> {
    if !has_system_clipboard_files() {
        return None;
    }
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return None;
        }
        let _guard = ClipboardGuard;
        let h_drop = GetClipboardData(CF_HDROP_FMT).ok()?;
        if h_drop.0.is_null() {
            return None;
        }
        let hg = HGLOBAL(h_drop.0);
        let sz = GlobalSize(hg);
        if !(DROPFILES_HEADER_SIZE..=MAX_CLIPBOARD_BYTES).contains(&sz) {
            return None;
        }
        let ptr = GlobalLock(hg);
        if ptr.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr as *const u8, sz);
        let paths = deserialize_dropfiles_wide(slice);
        let _ = GlobalUnlock(hg);
        let paths = paths?;

        let mut mode = ClipboardMode::Copy;
        let fmt_effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        if fmt_effect != 0 {
            if let Ok(h_eff) = GetClipboardData(fmt_effect) {
                if !h_eff.0.is_null() {
                    let hg_eff = HGLOBAL(h_eff.0);
                    if GlobalSize(hg_eff) >= 4 {
                        let p_eff = GlobalLock(hg_eff);
                        if !p_eff.is_null() {
                            let bytes = std::slice::from_raw_parts(p_eff as *const u8, 4);
                            let effect = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                            if (effect & DROPEFFECT_MOVE) != 0 && (effect & DROPEFFECT_COPY) == 0 {
                                mode = ClipboardMode::Cut;
                            }
                            let _ = GlobalUnlock(hg_eff);
                        }
                    }
                }
            }
        }
        Some(FileClipboard { mode, paths })
    }
}

/// Clear the Windows clipboard after completing a Cut/Move paste so subsequent pastes don't fail.
pub fn clear_system_clipboard_if_cut(hwnd: HWND) {
    unsafe {
        if OpenClipboard(hwnd).is_ok() {
            let _guard = ClipboardGuard;
            let _ = EmptyClipboard();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_and_userprofile_enumerate_cleanly() {
        let drives = enumerate_drives();
        assert!(!drives.is_empty(), "expected at least one logical drive");
        assert!(drives.iter().any(|d| d.root.contains(':')));

        let home = std::env::var("USERPROFILE").expect("USERPROFILE");
        let entries = enumerate_dir(Path::new(&home)).expect("enumerate USERPROFILE");
        assert!(!entries.is_empty(), "expected entries in USERPROFILE");
    }

    #[test]
    fn filter_and_sort_keeps_folders_first_and_respects_hidden() {
        let make = |name: &str, is_dir: bool, is_hidden: bool, size: u64| FsEntry {
            name: name.into(),
            path: PathBuf::from(name),
            is_dir,
            is_hidden,
            size,
            modified_filetime: size,
            modified_str: String::new(),
            type_label: if is_dir { "文件夹".into() } else { "文件".into() },
            icon_glyph: "\u{E7C3}",
            icon_accent: [200, 200, 200],
        };
        let list = vec![
            make("zeta.txt", false, false, 500),
            make("alpha_dir", true, false, 0),
            make(".secret", false, true, 10),
            make("beta.txt", false, false, 100),
            make("gamma_dir", true, false, 0),
        ];

        let vis = filter_and_sort(&list, false, "", SortKey::Name, false);
        let names: Vec<&str> = vis.iter().map(|&i| list[i].name.as_str()).collect();
        assert_eq!(names, vec!["alpha_dir", "gamma_dir", "beta.txt", "zeta.txt"]);

        let vis_desc = filter_and_sort(&list, true, "", SortKey::Size, true);
        let names_desc: Vec<&str> = vis_desc.iter().map(|&i| list[i].name.as_str()).collect();
        assert_eq!(names_desc[0], "alpha_dir");
        assert_eq!(names_desc[1], "gamma_dir");
        assert_eq!(names_desc[2], "zeta.txt");
        assert_eq!(names_desc[4], ".secret");

        let searched = filter_and_sort(&list, true, "ZET", SortKey::Name, false);
        assert_eq!(searched.len(), 1);
        assert_eq!(list[searched[0]].name, "zeta.txt");
    }

    #[test]
    fn breadcrumbs_and_parent_navigation_work() {
        let loc = Location::Dir(PathBuf::from(r"C:\Users\Demo"));
        let crumbs = breadcrumbs(&loc);
        assert_eq!(crumbs.len(), 4);
        assert_eq!(crumbs[0].0, "此电脑");
        assert_eq!(crumbs[1].0, "C:");
        assert_eq!(crumbs[2].0, "Users");
        assert_eq!(crumbs[3].0, "Demo");

        assert_eq!(loc.parent(), Some(Location::Dir(PathBuf::from(r"C:\Users"))));
        assert_eq!(
            Location::Dir(PathBuf::from(r"C:\")).parent(),
            Some(Location::ThisPc)
        );
        assert_eq!(Location::ThisPc.parent(), None);
        assert_eq!(Location::RecycleBin.title(), "回收站");
        assert_eq!(Location::RecycleBin.display_path(), "回收站");
        assert_eq!(Location::RecycleBin.parent(), Some(Location::ThisPc));
        let rb_crumbs = breadcrumbs(&Location::RecycleBin);
        assert_eq!(rb_crumbs.len(), 2);
        assert_eq!(rb_crumbs[1], ("回收站".to_string(), Location::RecycleBin));
        assert_eq!(resolve_user_location("回收站"), Some(Location::RecycleBin));
        assert_eq!(resolve_user_location("recycle"), Some(Location::RecycleBin));
        assert_eq!(
            resolve_user_location("shell:RecycleBinFolder"),
            Some(Location::RecycleBin)
        );
        assert_eq!(
            resolve_user_location("SHELL:RECYCLEBINFOLDER"),
            Some(Location::RecycleBin)
        );
    }

    #[test]
    fn pure_rust_zip_preview_reads_minimal_valid_zip() {
        // Construct a minimal stored (method 0) ZIP archive with 1 file "hello.txt" ("hi!")
        let fname = b"hello.txt";
        let payload = b"hi!";
        let mut zip = Vec::new();
        // Local file header (30 + fname + payload)
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes()); // version
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // method=store
        zip.extend_from_slice(&0u16.to_le_bytes()); // mod time
        zip.extend_from_slice(&((46u16 << 9) | (3u16 << 5) | 15u16).to_le_bytes()); // 2026-03-15
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(fname.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(fname);
        zip.extend_from_slice(payload);

        let cd_offset = zip.len() as u32;
        // Central directory header
        zip.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&((46u16 << 9) | (3u16 << 5) | 15u16).to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(fname.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra
        zip.extend_from_slice(&0u16.to_le_bytes()); // comment
        zip.extend_from_slice(&0u16.to_le_bytes()); // disk
        zip.extend_from_slice(&0u16.to_le_bytes()); // int attr
        zip.extend_from_slice(&0u32.to_le_bytes()); // ext attr
        zip.extend_from_slice(&0u32.to_le_bytes()); // local hdr offset
        zip.extend_from_slice(fname);

        let cd_size = (zip.len() as u32) - cd_offset;
        // EOCD
        zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!("macexplorer_zip_test_{}.zip", std::process::id()));
        std::fs::write(&tmp, &zip).expect("write test zip");
        let parsed = enumerate_zip_entries(&tmp).expect("parse test zip");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "hello.txt");
        assert_eq!(parsed[0].size, 3);
        assert_eq!(parsed[0].modified_str, "2026/03/15 00:00");
    }

    #[test]
    fn cut_paste_skips_same_directory_and_counts_only_submitted_paths() {
        let dir = std::env::temp_dir().join(format!("macexplorer_paste_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let local = dir.join("memo.txt");
        std::fs::write(&local, b"keep").unwrap();
        let mut clip = FileClipboard {
            mode: ClipboardMode::Cut,
            paths: vec![local.clone()],
        };
        let hwnd = HWND::default();
        assert_eq!(paste_items(hwnd, &clip, &dir), Ok(0));
        assert_eq!(std::fs::read(&local).unwrap(), b"keep");
        assert!(is_already_in_dir(Path::new(r"C:\Docs\memo.txt"), Path::new("c:/docs/")));
        assert!(is_already_in_dir(Path::new(r"D:\memo.txt"), Path::new("D:")));

        let other = dir.join("source");
        std::fs::create_dir(&other).unwrap();
        let incoming = other.join("incoming.txt");
        std::fs::write(&incoming, b"move").unwrap();
        clip.paths.push(incoming.clone());
        let moved = transfer_items_with(hwnd, &clip.paths, &dir, true, |op| {
            let (func, from) = (op.wFunc, op.pFrom);
            assert_eq!(func, FO_MOVE);
            // The shell receives a NUL-terminated source list for the duration of this call.
            assert_eq!(unsafe { from.to_string() }.unwrap(), incoming.to_string_lossy());
            0
        });
        assert_eq!(moved, Ok(1));
        assert_eq!(transfer_items_with(hwnd, &clip.paths, &dir, false, |_| 0), Ok(2));
        clip.paths.retain(|p| is_already_in_dir(p, &dir));
        assert_eq!(clip.paths, [local]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transfer_rejects_invalid_targets_and_propagates_shell_failures() {
        let dir = std::env::temp_dir().join(format!("macexplorer_transfer_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let hwnd = HWND::default();
        let paths = [dir.join("memo.txt")];
        assert_eq!(transfer_items_to_dir(hwnd, &[], &dir, true), Ok(0));
        let invalid = transfer_items_with(hwnd, std::slice::from_ref(&dir), &dir, true, |_| {
            panic!("a move into itself must not reach the shell")
        });
        assert!(invalid.is_err());
        assert!(transfer_items_with(hwnd, &paths, &dir, false, |_| 5).is_err());
        let cancelled = transfer_items_with(hwnd, &paths, &dir, false, |op| {
            op.fAnyOperationsAborted = true.into();
            0
        });
        assert_eq!(cancelled.unwrap_err(), "已取消文件传输");
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn dropfiles_wide_roundtrip_handles_multiple_and_unicode_paths() {
        let input = vec![
            PathBuf::from(r"C:\Users\Demo\文档\报告 2026.pdf"),
            PathBuf::from(r"D:\Projects\MacDock\README.md"),
        ];
        let bytes = serialize_dropfiles_wide(&input);
        assert!(bytes.len() > DROPFILES_HEADER_SIZE);
        // Header: pFiles == 20, fWide == 1
        assert_eq!(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]), 20);
        assert_eq!(i32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]), 1);
        // Ends with double-NUL UTF-16LE (4 zero bytes)
        assert_eq!(&bytes[bytes.len() - 4..], &[0, 0, 0, 0]);

        let parsed = deserialize_dropfiles_wide(&bytes).expect("parse wide DROPFILES");
        assert_eq!(parsed, input);
    }

    #[test]
    fn dropfiles_deserialize_rejects_invalid_and_supports_ansi_fallback() {
        assert!(serialize_dropfiles_wide(&[]).is_empty());
        assert_eq!(deserialize_dropfiles_wide(&[]), None);
        assert_eq!(deserialize_dropfiles_wide(&[0u8; 19]), None);

        // Invalid pFiles offset past buffer end
        let mut bad = vec![0u8; 24];
        bad[0..4].copy_from_slice(&999u32.to_le_bytes());
        assert_eq!(deserialize_dropfiles_wide(&bad), None);

        // Legacy ANSI DROPFILES (fWide == 0)
        let mut ansi = Vec::new();
        ansi.extend_from_slice(&(DROPFILES_HEADER_SIZE as u32).to_le_bytes());
        ansi.extend_from_slice(&0i32.to_le_bytes());
        ansi.extend_from_slice(&0i32.to_le_bytes());
        ansi.extend_from_slice(&0i32.to_le_bytes());
        ansi.extend_from_slice(&0i32.to_le_bytes()); // fWide = 0
        ansi.extend_from_slice(b"C:\\Temp\\a.txt\0C:\\Temp\\b.txt\0\0");
        let parsed = deserialize_dropfiles_wide(&ansi).expect("parse ANSI DROPFILES");
        assert_eq!(
            parsed,
            vec![PathBuf::from(r"C:\Temp\a.txt"), PathBuf::from(r"C:\Temp\b.txt")]
        );
    }

    #[test]
    fn wt_exe_resolution_requires_verified_local_windowsapps_file() {
        assert_eq!(resolve_windows_terminal_exe_from(None), None);
        assert_eq!(resolve_windows_terminal_exe_from(Some("")), None);
        assert_eq!(resolve_windows_terminal_exe_from(Some(r"\\evil-server\share")), None);
        assert_eq!(resolve_windows_terminal_exe_from(Some(r"\\?\C:\LocalAppData")), None);

        let root = std::env::temp_dir().join(format!("macexplorer_wt_test_{}", std::process::id()));
        let apps_dir = root.join("Microsoft").join("WindowsApps");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&apps_dir).expect("create fake WindowsApps");

        // Absent wt.exe returns None (never falls back to bare "wt.exe")
        assert_eq!(resolve_windows_terminal_exe_from(root.to_str()), None);

        // Directory named wt.exe is rejected (must be a regular file)
        let wt_path = apps_dir.join("wt.exe");
        std::fs::create_dir(&wt_path).expect("create wt.exe dir");
        assert_eq!(resolve_windows_terminal_exe_from(root.to_str()), None);
        std::fs::remove_dir(&wt_path).expect("remove wt.exe dir");

        // Regular file wt.exe resolves to exact absolute path
        std::fs::write(&wt_path, b"MZ").expect("create wt.exe file");
        assert_eq!(resolve_windows_terminal_exe_from(root.to_str()), Some(wt_path));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unc_and_device_paths_are_rejected_before_fs_probe() {
        for bad in [
            r"\\server\share",
            r"\\10.0.0.1\c$\secret",
            "//server/share",
            r"\/mixed\share",
            r"\\?\C:\Windows",
            r"\\.\PhysicalDrive0",
            r"\??\C:\Windows",
        ] {
            assert!(is_unc_or_device_str(bad), "expected UNC/device rejection for {bad}");
            assert!(is_unc_or_device_path(Path::new(bad)));
            assert_eq!(resolve_user_location(bad), None);
        }

        assert!(!is_unc_or_device_str(r"C:\Users\Demo"));
        assert!(!is_unc_or_device_str(r"D:\"));
        assert_eq!(format_explorer_path_arg(Path::new(r"C:\")), r"C:\");
        assert_eq!(format_explorer_path_arg(Path::new("C:")), r"C:\");
        assert_eq!(
            format_explorer_path_arg(Path::new(r"C:\Program Files\App\")),
            r#""C:\Program Files\App""#
        );
    }

    #[test]
    fn windows_filename_validation_rejects_reserved_devices_controls_and_trailing_dots_spaces() {
        for reserved in [
            "CON", "con", "PRN", "AUX", "NUL", "COM1", "COM9", "LPT1", "LPT9", "con.txt", "nul.tar.gz", "LPT3.log",
        ] {
            assert!(
                validate_windows_filename(reserved).is_err(),
                "expected reserved device name rejection for {reserved}"
            );
        }
        for invalid in ["", "   ", ".", "..", "foo.", "foo ", "a\x00b", "a\nb", "a\tb", "bad:name", "a/b", "a\\b"] {
            assert!(
                validate_windows_filename(invalid).is_err(),
                "expected invalid filename rejection for {invalid:?}"
            );
        }
        for valid in ["notes.txt", "COM0.txt", "CON1.txt", "LPT0", "新建文件夹 (2)", ".gitignore"] {
            assert!(
                validate_windows_filename(valid).is_ok(),
                "expected valid filename acceptance for {valid}"
            );
        }
    }

    #[test]
    fn ntfs_case_only_rename_detection_and_execution() {
        assert!(is_case_only_rename(Path::new(r"C:\Docs\foo.txt"), "Foo.txt"));
        assert!(is_case_only_rename(Path::new(r"C:\Docs\README.md"), "readme.MD"));
        assert!(!is_case_only_rename(Path::new(r"C:\Docs\foo.txt"), "foo.txt"));
        assert!(!is_case_only_rename(Path::new(r"C:\Docs\foo.txt"), "bar.txt"));

        let dir = std::env::temp_dir().join(format!("macexplorer_rename_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create rename test dir");
        let orig = dir.join("foo.txt");
        std::fs::write(&orig, b"hello").expect("write orig");

        let renamed = rename_item(&orig, "Foo.txt").expect("case-only rename should succeed");
        assert_eq!(renamed, dir.join("Foo.txt"));
        assert!(renamed.exists());

        // Reserved device name in rename_item and create_named_folder must fail
        assert!(rename_item(&renamed, "CON.txt").is_err());
        assert!(create_named_folder(&dir, "NUL").is_err());
        assert!(create_named_folder(&dir, "trailing.").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_preview_enforces_entry_cap_and_cd_size_bounds() {
        // Build a synthetic ZIP central directory with MAX_ZIP_PREVIEW_ENTRIES + 25 entries
        let total_crafted = MAX_ZIP_PREVIEW_ENTRIES + 25;
        let mut zip = Vec::with_capacity(total_crafted * 50 + 64);
        let cd_offset = 0u32;
        let fname = b"a";
        for _ in 0..total_crafted {
            zip.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            zip.extend_from_slice(&20u16.to_le_bytes());
            zip.extend_from_slice(&20u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&(fname.len() as u16).to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(fname);
        }
        let cd_size = (zip.len() as u32) - cd_offset;
        zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&(total_crafted as u16).to_le_bytes());
        zip.extend_from_slice(&(total_crafted as u16).to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!("macexplorer_zip_cap_{}.zip", std::process::id()));
        std::fs::write(&tmp, &zip).expect("write crafted zip");
        let parsed = enumerate_zip_entries(&tmp).expect("capped zip preview should succeed");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(parsed.len(), MAX_ZIP_PREVIEW_ENTRIES);
    }

    #[test]
    fn zip_slip_validator_rejects_traversal_absolute_drive_and_unc_entries() {
        assert!(validate_zip_extract_safe(&["hello.txt", "sub/dir/file.rs", "a\\b\\c.png"]).is_ok());

        for bad in [
            "../evil.txt",
            "sub/../../evil.txt",
            "..\\evil.txt",
            "a\\..\\..\\evil.txt",
            "/etc/passwd",
            "\\Windows\\System32\\cmd.exe",
            "C:\\Windows\\win.ini",
            "C:relative.txt",
            "file.txt:ads",
            "\\\\server\\share\\file.txt",
            "//server/share/file.txt",
            "bad\0name.txt",
            "bad\nname.txt",
            "",
        ] {
            assert!(
                validate_zip_extract_safe(&[bad]).is_err(),
                "expected zip-slip rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn non_colliding_zip_and_extract_folder_naming_increments_cleanly() {
        let dir = std::env::temp_dir().join(format!("macexplorer_zip_naming_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        // Extract folder naming
        let d1 = next_available_dir_path(&dir, "bundle").expect("d1");
        assert_eq!(d1, dir.join("bundle"));
        std::fs::create_dir(&d1).expect("mkdir d1");
        let d2 = next_available_dir_path(&dir, "bundle").expect("d2");
        assert_eq!(d2, dir.join("bundle (2)"));
        std::fs::create_dir(&d2).expect("mkdir d2");
        let d3 = next_available_dir_path(&dir, "bundle").expect("d3");
        assert_eq!(d3, dir.join("bundle (3)"));

        // Reserved/invalid stem falls back to 解压文件
        let fallback = next_available_dir_path(&dir, "CON").expect("fallback");
        assert_eq!(fallback, dir.join("解压文件"));

        // Single-item archive naming uses stem
        let single = vec![dir.join("report.pdf")];
        let z1 = next_available_zip_path(&dir, &single).expect("z1");
        assert_eq!(z1, dir.join("report.zip"));
        std::fs::write(&z1, b"PK").expect("write z1");
        let z2 = next_available_zip_path(&dir, &single).expect("z2");
        assert_eq!(z2, dir.join("report (2).zip"));

        // Multi-item archive naming uses 归档.zip -> 归档 (2).zip
        let multi = vec![dir.join("a.txt"), dir.join("b.txt")];
        let m1 = next_available_zip_path(&dir, &multi).expect("m1");
        assert_eq!(m1, dir.join("归档.zip"));
        std::fs::write(&m1, b"PK").expect("write m1");
        let m2 = next_available_zip_path(&dir, &multi).expect("m2");
        assert_eq!(m2, dir.join("归档 (2).zip"));

        // Same-drive check
        assert!(paths_on_same_drive(
            &[PathBuf::from(r"C:\A\1.txt"), PathBuf::from(r"c:\B\2.txt")],
            Path::new(r"C:\Dest")
        ));
        assert!(!paths_on_same_drive(
            &[PathBuf::from(r"C:\A\1.txt"), PathBuf::from(r"D:\B\2.txt")],
            Path::new(r"C:\Dest")
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_zip_discards_partial_output_and_retry_uses_original_name() {
        let dir = std::env::temp_dir().join(format!("macexplorer_damaged_zip_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let paths = ["first.txt", "second.txt", "third.txt"].map(|name| dir.join(name));
        for path in &paths {
            std::fs::write(path, b"test payload").unwrap();
        }
        let archive = compress_paths_to_zip(&paths, &dir).unwrap();
        let dest = archive.with_extension("");
        let reserved = create_extract_temp_dir(&dest).unwrap();
        std::fs::write(reserved.join("keep"), b"unrelated").unwrap();
        let before = std::fs::read_dir(&dir).unwrap().count();

        // Corrupt only the second payload, leaving the central directory readable.
        let intact = std::fs::read(&archive).unwrap();
        let mut damaged = intact.clone();
        let (second, _) = damaged
            .windows(4)
            .enumerate()
            .filter(|(_, sig)| *sig == b"PK\x03\x04")
            .nth(1)
            .unwrap();
        let header = &damaged[second..];
        let name_len = u16::from_le_bytes([header[26], header[27]]) as usize;
        let extra_len = u16::from_le_bytes([header[28], header[29]]) as usize;
        damaged[second + 30 + name_len + extra_len + 1] ^= 1;
        std::fs::write(&archive, damaged).unwrap();
        assert_eq!(enumerate_zip_entries(&archive).unwrap().len(), 3);
        let err = extract_zip_to_folder(&archive).unwrap_err();
        assert!(err.starts_with("解压失败"), "{err}");
        assert!(!dest.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), before);
        assert_eq!(std::fs::read(reserved.join("keep")).unwrap(), b"unrelated");

        std::fs::write(&archive, intact).unwrap();
        assert_eq!(extract_zip_to_folder(&archive).unwrap(), dest);
        assert_eq!(std::fs::read(dest.join("second.txt")).unwrap(), b"test payload");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn native_tar_compress_and_extract_roundtrip() {
        let dir = std::env::temp_dir().join(format!("macexplorer_tar_roundtrip_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let f1 = dir.join("hello.txt");
        let sub = dir.join("nested");
        std::fs::create_dir(&sub).expect("create nested");
        let f2 = sub.join("note.md");
        std::fs::write(&f1, b"hello zip world").expect("write f1");
        std::fs::write(&f2, b"# nested markdown").expect("write f2");

        let archive = compress_paths_to_zip(&[f1.clone(), sub.clone()], &dir)
            .expect("compress_paths_to_zip should succeed");
        assert_eq!(archive, dir.join("归档.zip"));
        assert!(archive.is_file());

        let extracted = extract_zip_to_folder(&archive).expect("extract_zip_to_folder should succeed");
        assert_eq!(extracted, dir.join("归档"));
        assert_eq!(std::fs::read(extracted.join("hello.txt")).unwrap(), b"hello zip world");
        assert_eq!(
            std::fs::read(extracted.join("nested").join("note.md")).unwrap(),
            b"# nested markdown"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tar_member_arg_guards_against_bsdtar_at_and_dash_injection() {
        assert_eq!(format_tar_member_arg("normal.txt"), "normal.txt");
        assert_eq!(format_tar_member_arg("中文 文件.docx"), "中文 文件.docx");
        assert_eq!(format_tar_member_arg("@evil.zip"), "./@evil.zip");
        assert_eq!(format_tar_member_arg("-rf"), "./-rf");
        assert_eq!(format_tar_member_arg("--checkpoint-action=exec=calc"), "./--checkpoint-action=exec=calc");
    }

    #[test]
    fn zip_symlink_and_reserved_device_name_guards_work() {
        // Unix symlink (S_IFLNK = 0o120000) and FIFO (0o010000) must be rejected
        assert!(is_zip_symlink_or_special(3, 0o120777 << 16));
        assert!(is_zip_symlink_or_special(19, 0o120755 << 16));
        assert!(is_zip_symlink_or_special(3, 0o010644 << 16));
        // Regular Unix file (0o100644) and directory (0o040755) are allowed
        assert!(!is_zip_symlink_or_special(3, 0o100644 << 16));
        assert!(!is_zip_symlink_or_special(3, 0o040755 << 16));
        // DOS/NTFS made_by (0 / 10) is not interpreted as Unix mode
        assert!(!is_zip_symlink_or_special(0, 0o120777 << 16));

        // Reserved Windows device names inside ZIP paths must be rejected
        for bad in ["CON", "sub/NUL.txt", "a\\COM1.log", "PRN/file.txt", "aux"] {
            assert!(
                validate_zip_extract_safe(&[bad]).is_err(),
                "expected reserved device name rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn ascii_ci_helpers_and_clipboard_caps_work() {
        assert_eq!(cmp_ascii_ci("Alpha.TXT", "alpha.txt"), Ordering::Equal);
        assert_eq!(cmp_ascii_ci("Beta", "alpha"), Ordering::Greater);
        assert_eq!(cmp_ascii_ci("报告A.pdf", "报告a.pdf"), Ordering::Equal);
        assert!(contains_ascii_ci("MacExplorer_Report.PDF", "report.pdf"));
        assert!(contains_ascii_ci("项目文档_Alpha", "alpha"));
        assert!(contains_ascii_ci("项目文档_Alpha", "文档"));
        assert!(!contains_ascii_ci("short", "longer_needle"));

        // Oversized DROPFILES buffer is rejected cleanly
        let huge = vec![0u8; MAX_CLIPBOARD_BYTES + 1];
        assert_eq!(deserialize_dropfiles_wide(&huge), None);
    }
}
