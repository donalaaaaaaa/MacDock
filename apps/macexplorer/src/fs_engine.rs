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
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, ERROR_PATH_NOT_FOUND,
    FILETIME, HANDLE, HGLOBAL, HWND, INVALID_HANDLE_VALUE, LPARAM, SYSTEMTIME, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, DeleteFileW, FileTimeToLocalFileTime, FindClose, FindFirstFileExW, FindNextFileW, FindExInfoBasic,
    FindExSearchNameMatch, GetDiskFreeSpaceExW, GetDriveTypeW, GetFileAttributesW, GetLogicalDriveStringsW,
    GetVolumeInformationW, MoveFileW, ReadDirectoryChangesW, RemoveDirectoryW, SetFileAttributesW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FIND_FIRST_EX_LARGE_FETCH,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, WIN32_FIND_DATAW,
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
pub(crate) enum Location {
    ThisPc,
    RecycleBin,
    Dir(PathBuf),
    ZipArchive(PathBuf),
}

impl Location {
    pub(crate) fn title(&self) -> String {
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

    pub(crate) fn display_path(&self) -> String {
        match self {
            Self::ThisPc => "此电脑".to_string(),
            Self::RecycleBin => "回收站".to_string(),
            Self::Dir(p) => p.to_string_lossy().to_string(),
            Self::ZipArchive(p) => p.to_string_lossy().to_string(),
        }
    }

    pub(crate) fn parent(&self) -> Option<Location> {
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
pub(crate) enum SortKey {
    Name,
    Modified,
    Type,
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DriveKind {
    Fixed,
    Removable,
    Network,
    CdRom,
    RamDisk,
    Other,
}

impl DriveKind {
    pub(crate) fn icon_glyph(self) -> &'static str {
        match self {
            Self::Fixed => "\u{EDA2}",     // HardDrive
            Self::Removable => "\u{E88E}", // USB / Media
            Self::Network => "\u{E968}",   // Network drive
            Self::CdRom => "\u{E958}",     // Disc
            Self::RamDisk => "\u{E964}",   // Memory chip
            Self::Other => "\u{EDA2}",
        }
    }

    fn default_label(self) -> &'static str {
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
pub(crate) struct DriveInfo {
    pub(crate) root: String,
    pub(crate) letter: String,
    pub(crate) display_name: String,
    pub(crate) fs_name: String,
    pub(crate) kind: DriveKind,
    pub(crate) total_bytes: u64,
    pub(crate) free_bytes: u64,
    pub(crate) used_pct: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct QuickPlace {
    pub(crate) label: String,
    pub(crate) icon_glyph: &'static str,
    pub(crate) accent: [u8; 3],
    pub(crate) target: QuickTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QuickTarget {
    Location(Location),
}

#[derive(Clone, Debug)]
pub(crate) struct FsEntry {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
    pub(crate) is_hidden: bool,
    pub(crate) size: u64,
    pub(crate) modified_filetime: u64,
    pub(crate) modified_str: String,
    pub(crate) type_label: String,
    pub(crate) icon_glyph: &'static str,
    pub(crate) icon_accent: [u8; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardMode {
    Copy,
    Cut,
}

#[derive(Clone, Debug)]
pub(crate) struct FileClipboard {
    pub(crate) mode: ClipboardMode,
    pub(crate) paths: Vec<PathBuf>,
}

pub(crate) fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Convert a local drive-letter path string into a NUL-terminated UTF-16 buffer, automatically
/// adding the Win32 `\\?\` extended-length prefix when the path approaches `MAX_PATH` (>= 240 UTF-16
/// code units) so `FindFirstFileExW`, `GetFileAttributesW`, `DeleteFileW`, `RemoveDirectoryW`, and
/// `MoveFileExW` work reliably on deep/long paths. Callers MUST still run `is_unc_or_device_path`
/// on the original user-facing path BEFORE calling this helper.
pub(crate) fn win32_long_path_wide_z(raw: &str) -> Vec<u16> {
    let utf16_len = raw.encode_utf16().count();
    let bytes = raw.as_bytes();
    let is_local_drive_path = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    if utf16_len >= 240 && is_local_drive_path && !raw.starts_with(r"\\?\") {
        let mut normalized = String::with_capacity(raw.len() + 4);
        normalized.push_str(r"\\?\");
        for ch in raw.chars() {
            normalized.push(if ch == '/' { '\\' } else { ch });
        }
        return wide_z(&normalized);
    }
    wide_z(raw)
}

/// RAII guard for Win32 `FindFirstFileExW` search handles so `FindClose` is never leaked on early return or panic.
pub(crate) struct FindHandleGuard(pub(crate) HANDLE);

impl Drop for FindHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = FindClose(self.0);
            }
        }
    }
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

fn normalize_dir_path(p: &Path) -> PathBuf {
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

/// Strict bounds for pure-Rust ZIP central directory preview & extraction to prevent OOM/zip-bomb DoS.
const MAX_ZIP_PREVIEW_ENTRIES: usize = 10_000;
const MAX_ZIP_CENTRAL_DIR_BYTES: usize = 8 * 1024 * 1024;
const MAX_ZIP_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum number of entries allowed during ZIP extraction.
const MAX_ZIP_EXTRACT_ENTRIES: usize = 10_000;
/// Maximum uncompressed size allowed for a single extracted ZIP entry (512 MiB).
const MAX_ZIP_EXTRACT_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum total uncompressed size across all entries in a single ZIP extraction (2 GiB).
const MAX_ZIP_EXTRACT_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Maximum allowed uncompressed/compressed ratio for entries >= `ZIP_RATIO_CHECK_MIN_UNCOMP_BYTES`.
const MAX_ZIP_COMPRESSION_RATIO: u64 = 100;
/// Minimum uncompressed entry size before enforcing the compression ratio cap (1 MiB).
const ZIP_RATIO_CHECK_MIN_UNCOMP_BYTES: u64 = 1024 * 1024;
/// Maximum `.lnk` shortcut file size inspected for remote/UNC targets (256 KiB).
const MAX_LNK_INSPECT_BYTES: usize = 256 * 1024;

/// Returns `true` for remote UNC paths (`\\server\share`, `//server/share`) and Win32/NT device paths
/// (`\\?\...`, `\\.\...`, `\??\...`) that could trigger involuntary SMB/NTLM authentication or device probing.
pub(crate) fn is_unc_or_device_str(raw: &str) -> bool {
    let s = raw.trim().trim_matches('"');
    let bytes = s.as_bytes();
    if bytes.len() >= 2 {
        let b0 = bytes[0];
        let b1 = bytes[1];
        if (b0 == b'\\' || b0 == b'/') && (b1 == b'\\' || b1 == b'/') {
            return true;
        }
    }
    s.starts_with(r"\??\") || s.starts_with("/??/")
}

/// Returns `true` if `path` is a remote UNC or Win32/NT device path.
pub(crate) fn is_unc_or_device_path(path: &Path) -> bool {
    is_unc_or_device_str(&path.to_string_lossy())
}

fn contains_ascii_ci_bytes(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() || needle_lower.len() > haystack.len() {
        return false;
    }
    let first = needle_lower[0];
    for i in 0..=(haystack.len() - needle_lower.len()) {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i + 1..i + needle_lower.len()]
                .iter()
                .zip(&needle_lower[1..])
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            return true;
        }
    }
    false
}

fn contains_utf16le_ci_ascii(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let need_bytes = needle_lower.len() * 2;
    if need_bytes == 0 || need_bytes > haystack.len() {
        return false;
    }
    let first = needle_lower[0];
    for i in 0..=(haystack.len() - need_bytes) {
        if haystack[i].to_ascii_lowercase() == first && haystack[i + 1] == 0 {
            let mut matched = true;
            for (k, &n) in needle_lower.iter().enumerate().skip(1) {
                let off = i + k * 2;
                if haystack[off].to_ascii_lowercase() != n || haystack[off + 1] != 0 {
                    matched = false;
                    break;
                }
            }
            if matched {
                return true;
            }
        }
    }
    false
}

fn is_unc_host_start_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'?' | b'[' | b'_')
}

fn payload_has_unc_or_remote_uri(payload: &[u8]) -> bool {
    // Check explicit remote URI schemes and NT device prefix in both ASCII and UTF-16LE.
    for pat in [
        &b"\\??\\"[..],
        &b"/??/"[..],
        &b"http://"[..],
        &b"https://"[..],
        &b"file://"[..],
        &b"dav://"[..],
        &b"ftp://"[..],
    ] {
        if contains_ascii_ci_bytes(payload, pat) || contains_utf16le_ci_ascii(payload, pat) {
            return true;
        }
    }
    // Check UNC / Win32 device prefixes (`\\host`, `//host`, `\\?\`, `\\.\`) in ASCII.
    for w in payload.windows(3) {
        if ((w[0] == b'\\' && w[1] == b'\\') || (w[0] == b'/' && w[1] == b'/')) && is_unc_host_start_byte(w[2]) {
            return true;
        }
    }
    // Check UNC / Win32 device prefixes in UTF-16LE (6 bytes: slash, 0, slash, 0, host_char, 0).
    for w in payload.windows(6) {
        if w[1] == 0
            && w[3] == 0
            && w[5] == 0
            && ((w[0] == b'\\' && w[2] == b'\\') || (w[0] == b'/' && w[2] == b'/'))
            && is_unc_host_start_byte(w[4])
        {
            return true;
        }
    }
    false
}

/// Inspect raw `.lnk` (MS-SHLLINK) bytes without invoking Windows Shell/COM.
/// Returns `true` if the shortcut is malformed/oversized or references any UNC, network share,
/// device path, or remote URI that could trigger outbound SMB/NTLM authentication.
fn lnk_bytes_reference_remote_path(bytes: &[u8]) -> bool {
    // MS-SHLLINK fixed header is 76 bytes: HeaderSize == 0x4C + ShellLink CLSID.
    const LNK_HEADER_SIZE: usize = 76;
    const LNK_CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
    ];
    if bytes.len() < LNK_HEADER_SIZE || bytes.len() > MAX_LNK_INSPECT_BYTES {
        return true;
    }
    let header_size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if header_size != LNK_HEADER_SIZE as u32 || bytes[4..20] != LNK_CLSID {
        return true;
    }
    let link_flags = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let mut off = LNK_HEADER_SIZE;

    // HasLinkTargetIDList (0x01)
    if (link_flags & 0x01) != 0 {
        if off + 2 > bytes.len() {
            return true;
        }
        let idlist_size = u16::from_le_bytes([bytes[off], bytes[off + 1]]) as usize;
        let Some(next) = off.checked_add(2).and_then(|v| v.checked_add(idlist_size)) else {
            return true;
        };
        if next > bytes.len() {
            return true;
        }
        off = next;
    }

    // HasLinkInfo (0x02): check CommonNetworkRelativeLinkAndPathSuffix (bit 1 = 0x02)
    if (link_flags & 0x02) != 0 {
        if off + 12 > bytes.len() {
            return true;
        }
        let link_info_size = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as usize;
        let link_info_flags = u32::from_le_bytes([bytes[off + 8], bytes[off + 9], bytes[off + 10], bytes[off + 11]]);
        if link_info_size < 12 || off.checked_add(link_info_size).is_none_or(|end| end > bytes.len()) {
            return true;
        }
        if (link_info_flags & 0x02) != 0 {
            return true;
        }
    }

    // Scan everything after the fixed 76-byte header for UNC/device/remote URI patterns
    // (covers LinkTargetIDList, LinkInfo, StringData IconLocation/WorkingDir, and ExtraData blocks).
    payload_has_unc_or_remote_uri(&bytes[LNK_HEADER_SIZE..])
}

/// Returns `true` only if `path` is a regular local `.lnk` file (not UNC/device, not a reparse point)
/// whose binary Shell Link payload does not reference remote/UNC/network paths.
pub(crate) fn is_safe_local_lnk(path: &Path) -> bool {
    if is_unc_or_device_path(path) || has_control_chars(path) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file()
        || (meta.file_attributes() & FILE_ATTR_REPARSE_POINT) != 0
        || meta.len() == 0
        || meta.len() > MAX_LNK_INSPECT_BYTES as u64
    {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    !lnk_bytes_reference_remote_path(&bytes)
}

/// Parse user-entered path text into a `Location` (supports `%USERPROFILE%`, `~`, `此电脑`, `回收站`, drive letters, dirs, `.zip`).
/// Rejects remote UNC and device paths before probing the filesystem to prevent SMB/NTLM credential leaks.
pub(crate) fn resolve_user_location(raw: &str) -> Option<Location> {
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
    let expanded = if let Some(rest) = trimmed
        .strip_prefix('~')
        .filter(|r| r.is_empty() || r.starts_with('/') || r.starts_with('\\'))
    {
        let home = std::env::var("USERPROFILE").ok()?;
        if rest.is_empty() {
            home
        } else {
            format!("{home}{rest}")
        }
    } else if let Some(after_pct) = trimmed.strip_prefix('%').filter(|r| r.len() > 1) {
        if let Some((var, rest)) = after_pct.split_once('%') {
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

pub(crate) fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

pub(crate) fn classify_file(is_dir: bool, ext_upper: &str) -> (&'static str, [u8; 3], String) {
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

pub(crate) fn format_size(bytes: u64) -> String {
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

pub(crate) fn format_drive_gb(bytes: u64) -> String {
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

pub(crate) fn quick_places() -> Vec<QuickPlace> {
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
pub(crate) fn enumerate_drives() -> Vec<DriveInfo> {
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
pub(crate) fn enumerate_dir(dir: &Path) -> Result<Vec<FsEntry>, String> {
    let clean = normalize_dir_path(dir);
    let mut pattern = clean.to_string_lossy().to_string();
    if !pattern.ends_with('\\') {
        pattern.push('\\');
    }
    pattern.push('*');
    let wpat = win32_long_path_wide_z(&pattern);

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
    let _find_guard = FindHandleGuard(handle);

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
    Ok(entries)
}

/// Returns `true` if a ZIP central directory entry represents a Unix symlink or special file
/// (FIFO, char/block device, socket) based on `version_made_by` OS byte and external attributes.
fn is_zip_symlink_or_special(version_made_by_os: u8, external_attrs: u32) -> bool {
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

/// Validate per-entry and cumulative uncompressed size + compression ratio limits (zip-bomb DoS guard).
fn validate_zip_entry_sizes(
    comp_size: u64,
    uncomp_size: u64,
    total_uncomp: &mut u64,
) -> Result<(), String> {
    if comp_size == 0 && uncomp_size > 0 {
        return Err("压缩包包含异常零压缩体积条目（疑似压缩炸弹），已中止解压".to_string());
    }
    if uncomp_size > MAX_ZIP_EXTRACT_ENTRY_BYTES {
        return Err("压缩包单个条目解压体积超限，已中止解压".to_string());
    }
    if uncomp_size >= ZIP_RATIO_CHECK_MIN_UNCOMP_BYTES && uncomp_size / comp_size > MAX_ZIP_COMPRESSION_RATIO {
        return Err("压缩包压缩比异常（疑似压缩炸弹），已中止解压".to_string());
    }
    let Some(next_total) = total_uncomp.checked_add(uncomp_size) else {
        return Err("压缩包总解压体积溢出，已中止解压".to_string());
    };
    if next_total > MAX_ZIP_EXTRACT_TOTAL_BYTES {
        return Err("压缩包总解压体积超限，已中止解压".to_string());
    }
    *total_uncomp = next_total;
    Ok(())
}

/// Pure-Rust zero-dependency ZIP central directory reader for instant archive preview.
pub(crate) fn enumerate_zip_entries(zip_path: &Path) -> Result<Vec<FsEntry>, String> {
    scan_zip_central_directory(zip_path, false).map(|(entries, _)| entries)
}

/// Strict pre-extraction ZIP validation: rejects TAR-ZIP polyglots, truncated/malformed CD records,
/// LFH/CD mismatches, symlinks/special files, zip-slip paths, and zip-bomb size/count/ratio bombs.
fn validate_zip_archive_for_extract(zip_path: &Path) -> Result<(), String> {
    let (entries, has_symlink_or_special) = scan_zip_central_directory(zip_path, true)?;
    if has_symlink_or_special {
        return Err("压缩包包含符号链接或特殊文件条目，已中止解压".to_string());
    }
    if entries.len() > MAX_ZIP_EXTRACT_ENTRIES {
        return Err("压缩包条目过多，无法完成安全预检，请使用外部程序解压".to_string());
    }
    let entry_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    validate_zip_extract_safe(&entry_names)?;
    Ok(())
}

fn scan_zip_central_directory(zip_path: &Path, strict_extract: bool) -> Result<(Vec<FsEntry>, bool), String> {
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

    // Read leading 4 bytes at offset 0 to guard against offset-0 TAR-ZIP polyglots and non-ZIP stubs.
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|e| e.to_string())?;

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
    let disk_num = u16::from_le_bytes([tail[eocd + 4], tail[eocd + 5]]);
    let cd_disk = u16::from_le_bytes([tail[eocd + 6], tail[eocd + 7]]);
    let disk_entries = u16::from_le_bytes([tail[eocd + 8], tail[eocd + 9]]);
    let total_entries = u16::from_le_bytes([tail[eocd + 10], tail[eocd + 11]]);
    let cd_size = u32::from_le_bytes([tail[eocd + 12], tail[eocd + 13], tail[eocd + 14], tail[eocd + 15]]) as usize;
    let cd_offset = u32::from_le_bytes([tail[eocd + 16], tail[eocd + 17], tail[eocd + 18], tail[eocd + 19]]) as u64;

    if disk_num != 0 || cd_disk != 0 || disk_entries != total_entries {
        return Err("不支持分卷或多磁盘 ZIP 压缩包".to_string());
    }
    let has_zip64_locator = eocd >= 20 && tail[eocd - 20..eocd - 16] == [0x50, 0x4b, 0x06, 0x07];
    if has_zip64_locator || total_entries == 0xFFFF || cd_offset == 0xFFFF_FFFF || cd_size == 0xFFFF_FFFF {
        return Err("ZIP64 压缩包暂请使用外部程序打开".to_string());
    }
    if strict_extract && (total_entries as usize) > MAX_ZIP_EXTRACT_ENTRIES {
        return Err("压缩包条目过多，无法完成安全预检，请使用外部程序解压".to_string());
    }
    if cd_size > MAX_ZIP_CENTRAL_DIR_BYTES {
        return Err("ZIP 目录索引过大，请使用外部程序打开".to_string());
    }
    let eocd_file_offset = file_len - tail_len as u64 + eocd as u64;
    if cd_offset.saturating_add(cd_size as u64) > eocd_file_offset {
        return Err("ZIP 目录索引越界".to_string());
    }

    // Reject offset-0 TAR-ZIP polyglots and arbitrary prepended payloads:
    // any archive with data before CD (or any non-empty archive in strict extract mode) must begin with PK\x03\x04.
    let is_empty_zip = total_entries == 0 && cd_size == 0 && cd_offset == 0;
    if strict_extract {
        if is_empty_zip {
            if magic != [0x50, 0x4b, 0x05, 0x06] {
                return Err("无效的空 ZIP 文件头（疑似伪装或多格式文件）".to_string());
            }
        } else if magic != [0x50, 0x4b, 0x03, 0x04] {
            return Err("ZIP 文件头无效（已阻止 TAR-ZIP 多格式伪装文件）".to_string());
        }
    } else if cd_offset > 0 && magic != [0x50, 0x4b, 0x03, 0x04] {
        return Err("ZIP 文件头无效（已阻止非标准或多格式文件）".to_string());
    }

    file.seek(SeekFrom::Start(cd_offset)).map_err(|e| e.to_string())?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd).map_err(|e| e.to_string())?;

    let cap = if strict_extract {
        (total_entries as usize).min(MAX_ZIP_EXTRACT_ENTRIES)
    } else {
        (total_entries as usize).min(MAX_ZIP_PREVIEW_ENTRIES)
    };
    let mut entries = Vec::with_capacity(cap.min(1024));
    let mut has_symlink_or_special = false;
    let mut total_uncomp: u64 = 0;
    let mut pos = 0usize;
    let entry_limit = if strict_extract {
        MAX_ZIP_EXTRACT_ENTRIES
    } else {
        MAX_ZIP_PREVIEW_ENTRIES
    };

    while pos < cd.len() && entries.len() < entry_limit {
        if pos + 46 > cd.len() {
            return Err("ZIP 目录索引截断或损坏".to_string());
        }
        if cd[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err("ZIP 目录索引签名损坏".to_string());
        }
        let version_made_by_os = cd[pos + 5];
        let gp_flags = u16::from_le_bytes([cd[pos + 8], cd[pos + 9]]);
        let comp_method = u16::from_le_bytes([cd[pos + 10], cd[pos + 11]]);
        let mod_time = u16::from_le_bytes([cd[pos + 12], cd[pos + 13]]);
        let mod_date = u16::from_le_bytes([cd[pos + 14], cd[pos + 15]]);
        let comp_size = u32::from_le_bytes([cd[pos + 20], cd[pos + 21], cd[pos + 22], cd[pos + 23]]) as u64;
        let uncomp_size = u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]) as u64;
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let external_attrs = u32::from_le_bytes([cd[pos + 38], cd[pos + 39], cd[pos + 40], cd[pos + 41]]);
        let local_header_offset = u32::from_le_bytes([cd[pos + 42], cd[pos + 43], cd[pos + 44], cd[pos + 45]]) as u64;

        if is_zip_symlink_or_special(version_made_by_os, external_attrs) {
            has_symlink_or_special = true;
        }
        let name_start = pos.checked_add(46).ok_or_else(|| "ZIP 目录索引偏移溢出".to_string())?;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "ZIP 文件名长度溢出".to_string())?;
        let next_pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| "ZIP 扩展字段长度溢出".to_string())?;
        if name_end > cd.len() || next_pos > cd.len() {
            return Err("ZIP 目录索引条目截断或越界".to_string());
        }
        let raw_name = &cd[name_start..name_end];

        if strict_extract {
            validate_zip_entry_sizes(comp_size, uncomp_size, &mut total_uncomp)?;

            // Cross-check Local File Header against Central Directory record to prevent LFH/CD desync attacks.
            let lfh_end = local_header_offset
                .checked_add(30)
                .ok_or_else(|| "ZIP 本地文件头偏移溢出".to_string())?;
            if lfh_end > cd_offset {
                return Err("ZIP 本地文件头越界".to_string());
            }
            file.seek(SeekFrom::Start(local_header_offset))
                .map_err(|e| format!("无法读取 ZIP 本地文件头: {e}"))?;
            let mut lfh = [0u8; 30];
            file.read_exact(&mut lfh)
                .map_err(|e| format!("ZIP 本地文件头截断: {e}"))?;
            if lfh[0..4] != [0x50, 0x4b, 0x03, 0x04] {
                return Err("ZIP 本地文件头签名无效".to_string());
            }
            let lfh_flags = u16::from_le_bytes([lfh[6], lfh[7]]);
            let lfh_method = u16::from_le_bytes([lfh[8], lfh[9]]);
            let lfh_comp = u32::from_le_bytes([lfh[18], lfh[19], lfh[20], lfh[21]]) as u64;
            let lfh_uncomp = u32::from_le_bytes([lfh[22], lfh[23], lfh[24], lfh[25]]) as u64;
            let lfh_name_len = u16::from_le_bytes([lfh[26], lfh[27]]) as usize;
            if lfh_flags != gp_flags || lfh_method != comp_method {
                return Err("ZIP 本地文件头与目录索引标志不一致，已中止解压".to_string());
            }
            if (gp_flags & 0x0008) == 0 && (lfh_comp != comp_size || lfh_uncomp != uncomp_size) {
                return Err("ZIP 本地文件头与目录索引体积不一致，已中止解压".to_string());
            }
            if lfh_name_len != name_len {
                return Err("ZIP 本地文件头与目录索引路径不一致，已中止解压".to_string());
            }
            let lfh_name_end = lfh_end
                .checked_add(lfh_name_len as u64)
                .ok_or_else(|| "ZIP 本地文件名长度溢出".to_string())?;
            if lfh_name_end > cd_offset {
                return Err("ZIP 本地文件名越界".to_string());
            }
            let mut lfh_name = vec![0u8; lfh_name_len];
            file.read_exact(&mut lfh_name)
                .map_err(|e| format!("ZIP 本地文件名截断: {e}"))?;
            if lfh_name.as_slice() != raw_name {
                return Err("ZIP 本地文件头与目录索引路径不匹配，已中止解压".to_string());
            }
        }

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

    // Verify full expected entry count and exact central directory consumption
    // (in preview mode, only when the archive does not exceed the preview cap).
    if (strict_extract || (total_entries as usize) <= MAX_ZIP_PREVIEW_ENTRIES)
        && (entries.len() != total_entries as usize || pos != cd.len())
    {
        return Err("ZIP 目录索引条目数量与 EOCD 声明不一致或存在未解析尾部数据".to_string());
    }

    Ok((entries, has_symlink_or_special))
}

/// Zero-allocation ASCII case-insensitive ordering (identical to `a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())`).
#[inline]
pub(crate) fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must already be ASCII-lowercased).
#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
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
pub(crate) fn filter_and_sort(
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
pub(crate) fn breadcrumbs(loc: &Location) -> Vec<(String, Location)> {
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

/// Maximum concurrent `DirWatcher` worker threads allowed at once (prevents thread accumulation
/// if rapid folder/tab switching occurs across slow or unresponsive drives).
const MAX_CONCURRENT_WATCHERS: usize = 4;
static ACTIVE_WATCHER_THREADS: AtomicUsize = AtomicUsize::new(0);

/// Atomically acquire a watcher slot if `counter < max`.
fn try_acquire_watcher_slot(counter: &AtomicUsize, max: usize) -> bool {
    let mut cur = counter.load(AtomicOrdering::Acquire);
    while cur < max {
        match counter.compare_exchange_weak(
            cur,
            cur + 1,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        ) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
    false
}

/// RAII guard that releases a watcher thread slot on worker exit or spawn failure.
struct WatcherSlotGuard(&'static AtomicUsize);

impl WatcherSlotGuard {
    fn try_acquire() -> Option<Self> {
        if try_acquire_watcher_slot(&ACTIVE_WATCHER_THREADS, MAX_CONCURRENT_WATCHERS) {
            Some(Self(&ACTIVE_WATCHER_THREADS))
        } else {
            None
        }
    }
}

impl Drop for WatcherSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

/// Reference-countable RAII wrapper for a Win32 manual-reset event `HANDLE`.
/// Shared via `Arc` between `DirWatcher` and its worker thread so `Drop` can signal and detach
/// without blocking the UI thread or causing a handle use-after-close.
struct EventHandle(isize);

impl EventHandle {
    fn raw(&self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }

    fn signal(&self) {
        let h = self.raw();
        if !h.0.is_null() {
            unsafe {
                let _ = SetEvent(h);
            }
        }
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        let h = self.raw();
        if !h.0.is_null() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlappedWatchOutcome {
    Notify,
    Stop,
}

/// Classify the result of `GetOverlappedResult` for `ReadDirectoryChangesW`.
/// On buffer overflow Windows may signal either `Ok(())` (with 0 bytes) or `ERROR_NOTIFY_ENUM_DIR`;
/// both should trigger a refresh, while fatal errors (e.g. deleted/unmounted directory) stop watching.
fn classify_overlapped_watch_result(res: &windows::core::Result<()>) -> OverlappedWatchOutcome {
    match res {
        Ok(()) => OverlappedWatchOutcome::Notify,
        Err(e) if e.code() == ERROR_NOTIFY_ENUM_DIR.to_hresult() => OverlappedWatchOutcome::Notify,
        Err(_) => OverlappedWatchOutcome::Stop,
    }
}

/// Background live directory watcher using overlapped `ReadDirectoryChangesW` with clean instant cancellation.
pub(crate) struct DirWatcher {
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<EventHandle>,
    worker: Option<JoinHandle<()>>,
    pub(crate) watched_dir: PathBuf,
}

impl DirWatcher {
    pub(crate) fn start(dir: PathBuf, notify_hwnd: HWND, notify_msg: u32) -> Option<Self> {
        let slot_guard = WatcherSlotGuard::try_acquire()?;
        let stop_event_raw = unsafe { CreateEventW(None, true, false, None).ok()? };
        let stop_event = Arc::new(EventHandle(stop_event_raw.0 as isize));
        let stop_event_bg = stop_event.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_bg = stop_flag.clone();
        let hwnd_raw = notify_hwnd.0 as isize;
        let dir_bg = dir.clone();

        let worker = thread::Builder::new()
            .name("macexplorer-watch".into())
            .spawn(move || unsafe {
                let _slot_guard = slot_guard;
                if stop_flag_bg.load(AtomicOrdering::Acquire) {
                    return;
                }
                let wdir = win32_long_path_wide_z(&dir_bg.to_string_lossy());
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
                if stop_flag_bg.load(AtomicOrdering::Acquire) {
                    let _ = CloseHandle(dir_h);
                    return;
                }
                let Ok(io_ev) = CreateEventW(None, true, false, None) else {
                    let _ = CloseHandle(dir_h);
                    return;
                };

                let mut buf = [0u8; 16384];
                let stop_h = stop_event_bg.raw();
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
                    match classify_overlapped_watch_result(&ov_res) {
                        OverlappedWatchOutcome::Notify => {
                            if !stop_flag_bg.load(AtomicOrdering::Acquire) {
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
                        OverlappedWatchOutcome::Stop => break,
                    }
                }

                let _ = CloseHandle(io_ev);
                let _ = CloseHandle(dir_h);
            })
            .ok()?;

        Some(Self {
            stop_flag,
            stop_event,
            worker: Some(worker),
            watched_dir: dir,
        })
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        self.stop_flag.store(true, AtomicOrdering::Release);
        self.stop_event.signal();
        if let Some(j) = self.worker.take() {
            // Never block the UI thread waiting on a stalled drive or exit shutdown:
            // join immediately only if already finished; otherwise detach cleanly while
            // the worker retains its Arc<EventHandle> and WatcherSlotGuard until exit.
            if j.is_finished() {
                let _ = j.join();
            }
        }
    }
}

// =============================================================================
// Real Windows File & Shell Operations
// =============================================================================

/// Maximum bytes captured from `tar.exe` stderr (remaining pipe output is drained without allocating).
const MAX_TAR_STDERR_BYTES: usize = 16 * 1024;

/// Win32 `ShellExecuteW` returns an `HINSTANCE` value strictly greater than `32` on success.
fn shell_execute_succeeded(code: isize) -> bool {
    code > 32
}

/// Pinned system working directory (`%SystemRoot%\System32`) used when invoking system binaries
/// (`explorer.exe`, `wt.exe`, `tar.exe`) or shell properties so untrusted CWD/reparse dirs are never inherited.
fn safe_system_working_dir() -> PathBuf {
    PathBuf::from(system_root_path("System32"))
}

/// Returns `true` when `trimmed` starts with a local Windows drive prefix (`C:`, `C:\`, or `C:/`).
fn is_local_drive_rooted(trimmed: &str) -> bool {
    let b = trimmed.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/')
}

/// Validates that `path` is non-empty, not a UNC/device path, and free of control characters.
fn is_safe_local_shell_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let trimmed = s.trim();
    !trimmed.is_empty() && !is_unc_or_device_str(trimmed) && !has_control_chars(path)
}

pub(crate) fn open_with_shell(path: &Path) -> bool {
    if !is_safe_local_shell_path(path) {
        return false;
    }
    let verb = wide_z("open");
    let target = wide_z(&path.to_string_lossy());
    let work_dir = path
        .parent()
        .filter(|p| is_safe_local_shell_path(p) && !is_reparse_point(p) && p.is_dir())
        .map(|p| wide_z(&p.to_string_lossy()))
        .unwrap_or_else(|| wide_z(&safe_system_working_dir().to_string_lossy()));
    unsafe {
        let h = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR(work_dir.as_ptr()),
            SW_SHOWNORMAL,
        );
        shell_execute_succeeded(h.0 as isize)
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
fn resolve_windows_terminal_exe_from(local_app_data: Option<&str>) -> Option<PathBuf> {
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

fn resolve_windows_terminal_exe() -> Option<PathBuf> {
    let local = std::env::var("LOCALAPPDATA").ok();
    resolve_windows_terminal_exe_from(local.as_deref())
}

/// Format a local path argument for `explorer.exe` without letting drive roots (`C:\`) escape
/// the closing quote (`"C:\"` -> broken in Win32 command-line parsing), while rejecting UNC/device
/// paths, control characters, embedded quotes, and switch-injection prefixes (`/`, `-`).
fn format_explorer_path_arg(path: &Path) -> String {
    if !is_safe_local_shell_path(path) {
        return String::new();
    }
    let norm = normalize_dir_path(path);
    let s = norm.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty()
        || !is_local_drive_rooted(trimmed)
        || trimmed.contains('"')
        || trimmed.chars().any(|c| c.is_control())
    {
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

/// Format `-d <dir>` arguments for Windows Terminal (`wt.exe`) while pinning `lpDirectory` to System32.
/// Returns `None` if `dir` is not a clean local drive path or contains characters (`"`, `;`, control
/// chars) that could break quoting or trigger `wt.exe` semicolon subcommand injection (caller falls back to `cmd.exe`).
fn format_wt_dir_args(dir: &Path) -> Option<String> {
    if !is_safe_local_shell_path(dir) {
        return None;
    }
    let norm = normalize_dir_path(dir);
    let s = norm.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty()
        || !is_local_drive_rooted(trimmed)
        || trimmed.contains('"')
        || trimmed.contains(';')
        || trimmed.chars().any(|c| c.is_control())
    {
        return None;
    }
    if trimmed.len() == 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && trimmed.as_bytes()[2] == b'\\'
    {
        return Some(format!("-d {trimmed}"));
    }
    Some(format!("-d \"{}\"", trimmed.trim_end_matches(['\\', '/'])))
}

pub(crate) fn open_recycle_bin() -> bool {
    let verb = wide_z("open");
    let exe = wide_z(&system_root_path("explorer.exe"));
    let args = wide_z("shell:RecycleBinFolder");
    let work_dir = wide_z(&safe_system_working_dir().to_string_lossy());
    unsafe {
        let h = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe.as_ptr()),
            PCWSTR(args.as_ptr()),
            PCWSTR(work_dir.as_ptr()),
            SW_SHOWNORMAL,
        );
        shell_execute_succeeded(h.0 as isize)
    }
}

pub(crate) fn open_terminal_here(dir: &Path) -> bool {
    // Reject UNC/device paths, control chars, reparse points, and non-directories; never pass
    // bare `"wt.exe"` or an untrusted/reparse working directory to ShellExecuteW.
    if !is_safe_local_shell_path(dir) || is_reparse_point(dir) || !dir.is_dir() {
        return false;
    }
    let verb = wide_z("open");
    let ok = if let (Some(wt_path), Some(wt_args_str)) =
        (resolve_windows_terminal_exe(), format_wt_dir_args(dir))
    {
        let wt = wide_z(&wt_path.to_string_lossy());
        let wt_args = wide_z(&wt_args_str);
        let sys_dir = wide_z(&safe_system_working_dir().to_string_lossy());
        unsafe {
            let h = ShellExecuteW(
                HWND::default(),
                PCWSTR(verb.as_ptr()),
                PCWSTR(wt.as_ptr()),
                PCWSTR(wt_args.as_ptr()),
                PCWSTR(sys_dir.as_ptr()),
                SW_SHOWNORMAL,
            );
            shell_execute_succeeded(h.0 as isize)
        }
    } else {
        false
    };
    if ok {
        return true;
    }
    // Fallback to absolute System32\cmd.exe with NULL parameters (zero cmd metacharacter parsing)
    // and the validated non-UNC, non-reparse local directory as lpDirectory.
    let cmd = wide_z(&system_root_path(r"System32\cmd.exe"));
    let wdir = wide_z(&normalize_dir_path(dir).to_string_lossy());
    unsafe {
        let h = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(cmd.as_ptr()),
            PCWSTR::null(),
            PCWSTR(wdir.as_ptr()),
            SW_SHOWNORMAL,
        );
        shell_execute_succeeded(h.0 as isize)
    }
}

/// Reveal a specific item in native Windows Explorer (`SHOpenFolderAndSelectItems`) or open a folder.
pub(crate) fn open_in_native_explorer(target: Option<&Path>, fallback_dir: Option<&Path>) -> bool {
    if target.is_some_and(|p| !is_safe_local_shell_path(p))
        || fallback_dir.is_some_and(|p| !is_safe_local_shell_path(p))
    {
        return false;
    }
    if let Some(item) = target {
        let wpath = wide_z(&item.to_string_lossy());
        unsafe {
            let pidl = ILCreateFromPathW(PCWSTR(wpath.as_ptr()));
            if !pidl.is_null() {
                let ok = SHOpenFolderAndSelectItems(pidl, None, 0).is_ok();
                ILFree(Some(pidl));
                if ok {
                    return true;
                }
            }
        }
    }
    let requested = fallback_dir.or(target);
    let arg_str = match requested {
        Some(p) => {
            let formatted = format_explorer_path_arg(p);
            if formatted.is_empty() {
                return false;
            }
            formatted
        }
        None => String::new(),
    };
    let verb = wide_z("open");
    let exe = wide_z(&system_root_path("explorer.exe"));
    let wargs = wide_z(&arg_str);
    let work_dir = wide_z(&safe_system_working_dir().to_string_lossy());
    unsafe {
        let h = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe.as_ptr()),
            if arg_str.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(wargs.as_ptr())
            },
            PCWSTR(work_dir.as_ptr()),
            SW_SHOWNORMAL,
        );
        shell_execute_succeeded(h.0 as isize)
    }
}

/// Open the native Windows Properties sheet for a file or folder.
pub(crate) fn show_properties(hwnd: HWND, path: &Path) -> bool {
    if !is_safe_local_shell_path(path) {
        return false;
    }
    let verb = wide_z("properties");
    let target = wide_z(&path.to_string_lossy());
    let work_dir = wide_z(&safe_system_working_dir().to_string_lossy());
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        hwnd,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(target.as_ptr()),
        lpDirectory: PCWSTR(work_dir.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut sei).is_ok() }
}

/// Delete files/folders safely to Recycle Bin (`allow_undo = true`) or permanently (`allow_undo = false`).
pub(crate) fn delete_items(hwnd: HWND, paths: &[PathBuf], allow_undo: bool) -> Result<(), String> {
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
pub(crate) fn is_reparse_point(path: &Path) -> bool {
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
fn format_tar_member_arg(name: &str) -> String {
    if name.starts_with('@') || name.starts_with('-') {
        format!("./{name}")
    } else {
        name.to_string()
    }
}

/// Validate that all ZIP entry paths are strictly relative and free of zip-slip (`..`),
/// rooted slashes, drive prefixes, UNC/device prefixes, reserved Windows device names,
/// and control characters.
fn validate_zip_extract_safe(entry_names: &[&str]) -> Result<(), String> {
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
fn next_available_dir_path(parent: &Path, raw_stem: &str) -> Result<PathBuf, String> {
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
    if std::fs::symlink_metadata(&first).is_err() {
        return Ok(first);
    }
    for n in 2..=999 {
        let cand = parent.join(format!("{base} ({n})"));
        if std::fs::symlink_metadata(&cand).is_err() {
            return Ok(cand);
        }
    }
    Err("目标解压文件夹重名数量已达上限".to_string())
}

/// Choose a non-colliding `.zip` output path inside `dest_dir`:
/// `<single_stem>.zip` when compressing 1 item, else `归档.zip` / `归档 (2).zip`.
fn next_available_zip_path(dest_dir: &Path, paths: &[PathBuf]) -> Result<PathBuf, String> {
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
    if std::fs::symlink_metadata(&first).is_err() {
        return Ok(first);
    }
    for n in 2..=999 {
        let cand = dest_dir.join(format!("{candidate_base} ({n}).zip"));
        if std::fs::symlink_metadata(&cand).is_err() {
            return Ok(cand);
        }
    }
    Err("目标压缩包重名数量已达上限".to_string())
}

/// Action classification for reparse-point-safe recursive removal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SafeRemoveAction {
    UnlinkReparseDir,
    UnlinkReparseFile,
    RecurseDir,
    DeleteRegularFile,
}

/// Classify a Win32 file attribute bitmask before any recursion so junctions and symlinks are never traversed.
fn classify_safe_remove_attrs(attrs: u32) -> SafeRemoveAction {
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
    match (is_reparse, is_dir) {
        (true, true) => SafeRemoveAction::UnlinkReparseDir,
        (true, false) => SafeRemoveAction::UnlinkReparseFile,
        (false, true) => SafeRemoveAction::RecurseDir,
        (false, false) => SafeRemoveAction::DeleteRegularFile,
    }
}

/// Recursively remove a file or directory safely:
/// Checks `FILE_ATTRIBUTE_REPARSE_POINT` BEFORE recursing into any directory so symlinks and
/// junctions are unlinked directly via `RemoveDirectoryW` / `DeleteFileW` without ever touching their target.
pub(crate) fn safe_remove_path(path: &Path) -> Result<(), String> {
    let wpath = win32_long_path_wide_z(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wpath.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        let err = std::io::Error::last_os_error();
        let code = err.raw_os_error().unwrap_or(0) as u32;
        if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
            return Ok(());
        }
        return Err(format!("无法访问 {}: {err}", path.display()));
    }

    match classify_safe_remove_attrs(attrs) {
        SafeRemoveAction::UnlinkReparseDir => {
            // NEVER recurse into a symlink/junction and NEVER call SetFileAttributesW on it!
            unsafe { RemoveDirectoryW(PCWSTR(wpath.as_ptr())) }
                .map_err(|e| format!("无法删除符号链接目录 {}: {e}", path.display()))?;
        }
        SafeRemoveAction::UnlinkReparseFile => {
            unsafe { DeleteFileW(PCWSTR(wpath.as_ptr())) }
                .map_err(|e| format!("无法删除符号链接文件 {}: {e}", path.display()))?;
        }
        SafeRemoveAction::RecurseDir => {
            let mut pat = path.to_string_lossy().to_string();
            if !pat.ends_with('\\') {
                pat.push('\\');
            }
            pat.push('*');
            let wpat = win32_long_path_wide_z(&pat);
            let mut data = WIN32_FIND_DATAW::default();
            if let Ok(handle) = unsafe {
                FindFirstFileExW(
                    PCWSTR(wpat.as_ptr()),
                    FindExInfoBasic,
                    &mut data as *mut WIN32_FIND_DATAW as *mut c_void,
                    FindExSearchNameMatch,
                    None,
                    FIND_FIRST_EX_LARGE_FETCH,
                )
            } {
                let _find_guard = FindHandleGuard(handle);
                let mut child_err: Option<String> = None;
                loop {
                    let nlen = data
                        .cFileName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(data.cFileName.len());
                    let cname = String::from_utf16_lossy(&data.cFileName[..nlen]);
                    if cname != "." && cname != ".." && !cname.is_empty() {
                        if let Err(e) = safe_remove_path(&path.join(&cname)) {
                            child_err = Some(e);
                            break;
                        }
                    }
                    if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
                        break;
                    }
                }
                if let Some(e) = child_err {
                    return Err(e);
                }
            }

            if (attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
                let cleared = attrs & !FILE_ATTRIBUTE_READONLY.0;
                unsafe {
                    let _ = SetFileAttributesW(PCWSTR(wpath.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(cleared));
                }
            }
            unsafe { RemoveDirectoryW(PCWSTR(wpath.as_ptr())) }
                .map_err(|e| format!("无法删除目录 {}: {e}", path.display()))?;
        }
        SafeRemoveAction::DeleteRegularFile => {
            if (attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
                let cleared = attrs & !FILE_ATTRIBUTE_READONLY.0;
                unsafe {
                    let _ = SetFileAttributesW(PCWSTR(wpath.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(cleared));
                }
            }
            unsafe { DeleteFileW(PCWSTR(wpath.as_ptr())) }
                .map_err(|e| format!("无法删除文件 {}: {e}", path.display()))?;
        }
    }

    Ok(())
}

/// Only a successful exclusive create gives us a directory we may clean up on failure.
fn create_exclusive_temp_dir(parent: &Path, prefix: &str, avoid: Option<&Path>) -> Result<PathBuf, String> {
    for n in 0..1000 {
        let temp = parent.join(format!("{prefix}-{}-{n}.tmp", std::process::id()));
        if avoid.is_some_and(|d| temp.as_os_str().eq_ignore_ascii_case(d.as_os_str())) {
            continue;
        }
        match std::fs::create_dir(&temp) {
            Ok(()) => return Ok(temp),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建临时目录失败: {e}")),
        }
    }
    Err("无法分配唯一的临时目录".to_string())
}

fn create_extract_temp_dir(dest_dir: &Path) -> Result<PathBuf, String> {
    let parent = dest_dir.parent().unwrap_or_else(|| Path::new("."));
    create_exclusive_temp_dir(parent, ".macexplorer-extract", Some(dest_dir))
}

/// Recursively scan a directory tree (without following symlinks/junctions) and reject if any
/// nested reparse point is present, preventing `tar.exe` from packing external targets.
const MAX_ZIP_COMPRESS_SCAN_DEPTH: usize = 128;
const MAX_ZIP_COMPRESS_SCAN_ENTRIES: usize = 200_000;

fn reject_reparse_points_in_tree(root: &Path) -> Result<(), String> {
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_ZIP_COMPRESS_SCAN_DEPTH {
            return Err("待压缩目录层级过深，已中止压缩".to_string());
        }
        let mut pat = dir.to_string_lossy().to_string();
        if !pat.ends_with('\\') && !pat.ends_with('/') {
            pat.push('\\');
        }
        pat.push('*');
        let wpat = win32_long_path_wide_z(&pat);
        let mut data = WIN32_FIND_DATAW::default();
        let Ok(handle) = (unsafe {
            FindFirstFileExW(
                PCWSTR(wpat.as_ptr()),
                FindExInfoBasic,
                &mut data as *mut WIN32_FIND_DATAW as *mut c_void,
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        }) else {
            continue;
        };
        let _find_guard = FindHandleGuard(handle);
        loop {
            let nlen = data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.cFileName.len());
            let cname = String::from_utf16_lossy(&data.cFileName[..nlen]);
            if cname != "." && cname != ".." && !cname.is_empty() {
                visited += 1;
                if visited > MAX_ZIP_COMPRESS_SCAN_ENTRIES {
                    return Err("待压缩目录包含过多条目，已中止压缩".to_string());
                }
                if (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    return Err(format!("已阻止压缩包含符号链接或重解析点的目录树（「{cname}」）"));
                }
                if (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                    stack.push((dir.join(&cname), depth + 1));
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
                break;
            }
        }
    }
    Ok(())
}

/// Capture at most `max_bytes` from `reader` while draining any remaining bytes into a fixed stack
/// scratch buffer so child processes never deadlock on a full OS pipe and never OOM the parent.
fn read_bounded_output<R: Read>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(captured.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    captured.extend_from_slice(&buf[..take]);
                    if n > take {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (captured, truncated)
}

/// Format bounded stderr output into a trimmed user-facing diagnostic string.
fn format_bounded_stderr(bytes: &[u8], truncated: bool) -> String {
    let trimmed = String::from_utf8_lossy(bytes).trim().to_string();
    if truncated {
        if trimmed.is_empty() {
            "(输出已截断)".to_string()
        } else {
            format!("{trimmed}… (输出已截断)")
        }
    } else {
        trimmed
    }
}

/// Run `%SystemRoot%\System32\tar.exe` with `CREATE_NO_WINDOW`, pinned System32 working directory,
/// null stdin/stdout, and bounded stderr capture (prevents OOM if `tar.exe` emits millions of lines).
fn run_tar_bounded(cmd: &mut Command) -> Result<(ExitStatus, String), std::io::Error> {
    cmd.creation_flags(CREATE_NO_WINDOW)
        .current_dir(safe_system_working_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let (stderr_bytes, truncated) = match child.stderr.take() {
        Some(stderr) => read_bounded_output(stderr, MAX_TAR_STDERR_BYTES),
        None => (Vec::new(), false),
    };
    let status = child.wait()?;
    Ok((status, format_bounded_stderr(&stderr_bytes, truncated)))
}

/// Extract a local `.zip` archive into a non-colliding sibling folder using Windows' built-in
/// `%SystemRoot%\System32\tar.exe` after strict pre-scan against polyglots, Zip-Slip, symlinks, and zip bombs.
pub(crate) fn extract_zip_to_folder(zip_path: &Path) -> Result<PathBuf, String> {
    if !is_safe_local_shell_path(zip_path) {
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
    if !is_safe_local_shell_path(parent) || is_reparse_point(parent) || !parent.is_dir() {
        return Err("压缩包所在目录无效或为受限路径".to_string());
    }

    // Strict pre-scan BEFORE invoking tar.exe: rejects TAR-ZIP polyglots, truncated CD,
    // LFH/CD mismatches, symlinks/special files, zip-slip paths, and zip-bomb size/count/ratio bombs.
    validate_zip_archive_for_extract(zip_path)?;

    let stem = zip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("解压文件");
    let dest_dir = next_available_dir_path(parent, stem)?;
    let temp_dir = create_extract_temp_dir(&dest_dir)?;

    let tar_exe = system_root_path(r"System32\tar.exe");
    let mut cmd = Command::new(&tar_exe);
    cmd.arg("-xf")
        .arg(zip_path)
        .arg("-C")
        .arg(&temp_dir);

    let result = match run_tar_bounded(&mut cmd) {
        Ok((status, _)) if status.success() => {
            // MoveFileW also refuses a destination created while tar was running.
            unsafe { MoveFileW(&HSTRING::from(temp_dir.as_path()), &HSTRING::from(dest_dir.as_path())) }
                .map_err(|e| format!("解压目录重命名失败: {e}"))
        }
        Ok((status, err_txt)) => {
            if err_txt.is_empty() {
                Err(format!("解压失败（退出码 {:?}）", status.code()))
            } else {
                Err(format!("解压失败: {err_txt}"))
            }
        }
        Err(e) => Err(format!("无法启动系统解压工具 tar.exe: {e}")),
    };
    if let Err(err) = result {
        if let Err(e) = safe_remove_path(&temp_dir) {
            return Err(format!("临时解压目录「{}」清理失败: {e}。{err}", temp_dir.display()));
        }
        return Err(err);
    }
    Ok(dest_dir)
}

/// Compress one or more local files/folders inside `dest_dir` into a non-colliding `.zip` archive
/// using Windows' built-in `%SystemRoot%\System32\tar.exe`.
pub(crate) fn compress_paths_to_zip(paths: &[PathBuf], dest_dir: &Path) -> Result<PathBuf, String> {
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
        if meta.is_dir() {
            reject_reparse_points_in_tree(p)?;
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
        if fname.is_empty()
            || fname == "."
            || fname == ".."
            || fname.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
        {
            return Err("待压缩项目名称无效".to_string());
        }
        rel_names.push(fname.to_string());
    }

    let out_zip = next_available_zip_path(dest_dir, paths)?;
    let temp_dir = create_exclusive_temp_dir(dest_dir, ".macexplorer-zip", Some(&out_zip))?;
    let stage_zip = temp_dir.join("archive.zip");
    let tar_exe = system_root_path(r"System32\tar.exe");
    let mut cmd = Command::new(&tar_exe);
    cmd.arg("-a")
        .arg("-cf")
        .arg(&stage_zip)
        .arg("-C")
        .arg(dest_dir)
        .arg("--");
    for name in &rel_names {
        cmd.arg(format_tar_member_arg(name));
    }

    let res = match run_tar_bounded(&mut cmd) {
        Ok((status, _)) if status.success() => {
            // MoveFileW atomically moves the staged archive and refuses to overwrite a competing target.
            unsafe { MoveFileW(&HSTRING::from(stage_zip.as_path()), &HSTRING::from(out_zip.as_path())) }
                .map_err(|e| format!("压缩包写入目标失败: {e}"))
        }
        Ok((status, err_txt)) => {
            if err_txt.is_empty() {
                Err(format!("压缩失败（退出码 {:?}）", status.code()))
            } else {
                Err(format!("压缩失败: {err_txt}"))
            }
        }
        Err(e) => Err(format!("无法启动系统压缩工具 tar.exe: {e}")),
    };
    let _ = safe_remove_path(&temp_dir);
    res.map(|()| out_zip)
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
pub(crate) fn paths_on_same_drive(paths: &[PathBuf], dest_dir: &Path) -> bool {
    let Some(dest_drv) = drive_letter_ascii(dest_dir) else {
        return false;
    };
    !paths.is_empty() && paths.iter().all(|p| drive_letter_ascii(p) == Some(dest_drv))
}

/// Lexically normalize `.` and `..` components, unify separators, and lowercase for
/// case-insensitive Windows path prefix comparisons (used by drag-drop and transfer guards).
pub(crate) fn transfer_path_key(path: &Path) -> PathBuf {
    use std::path::Component;
    let clean = normalize_dir_path(path);
    let mut out = PathBuf::new();
    let mut normal_depth = 0usize;
    for comp in clean.components() {
        match comp {
            Component::Prefix(p) => {
                out.push(p.as_os_str().to_string_lossy().to_lowercase());
            }
            Component::RootDir => {
                out.push("\\");
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                }
            }
            Component::Normal(seg) => {
                out.push(seg.to_string_lossy().to_lowercase());
                normal_depth += 1;
            }
        }
    }
    out
}

/// Returns `true` if `dest` is the same path as `src` or a descendant of `src`, checking both
/// lexically normalized paths (catching `..` traversal) and canonicalized paths when both exist
/// on disk (catching NTFS junction/symlink cycles).
fn is_ancestor_or_same_path(src: &Path, dest: &Path) -> bool {
    let src_key = transfer_path_key(src);
    let dest_key = transfer_path_key(dest);
    if !src_key.as_os_str().is_empty() && dest_key.starts_with(&src_key) {
        return true;
    }
    if let (Ok(canon_src), Ok(canon_dest)) = (std::fs::canonicalize(src), std::fs::canonicalize(dest)) {
        let cs = PathBuf::from(canon_src.to_string_lossy().to_lowercase());
        let cd = PathBuf::from(canon_dest.to_string_lossy().to_lowercase());
        if !cs.as_os_str().is_empty() && cd.starts_with(&cs) {
            return true;
        }
    }
    false
}

/// Compare the source's parent without probing the source after a move.
pub(crate) fn is_already_in_dir(path: &Path, dest_dir: &Path) -> bool {
    path.parent()
        .is_some_and(|parent| transfer_path_key(parent) == transfer_path_key(dest_dir))
}

/// Return the number of items submitted to the shell, skipping same-directory moves.
pub(crate) fn transfer_items_to_dir(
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
    if is_unc_or_device_path(dest_dir) || has_control_chars(dest_dir) || !dest_dir.is_dir() {
        return Err("目标文件夹无效或为受限路径".to_string());
    }
    let mut valid_paths = Vec::with_capacity(paths.len());
    for p in paths {
        if is_unc_or_device_path(p) || has_control_chars(p) {
            return Err("已阻止传输远程 UNC、设备或非法路径".to_string());
        }
        if is_ancestor_or_same_path(p, dest_dir) {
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
pub(crate) fn paste_items(hwnd: HWND, clip: &FileClipboard, dest_dir: &Path) -> Result<usize, String> {
    transfer_items_to_dir(hwnd, &clip.paths, dest_dir, clip.mode == ClipboardMode::Cut)
}

/// Returns `true` if `stem` (case-insensitively) matches a reserved Windows DOS device name.
pub(crate) fn is_reserved_windows_device_name(stem: &str) -> bool {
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
fn validate_windows_filename(name: &str) -> Result<(), String> {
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
fn is_case_only_rename(old_path: &Path, new_name: &str) -> bool {
    old_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|old_name| old_name != new_name && old_name.to_lowercase() == new_name.to_lowercase())
}

/// Create a named folder inside `dir` after validating the directory and folder name.
fn create_named_folder(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if is_unc_or_device_path(dir) || has_control_chars(dir) {
        return Err("已阻止在远程 UNC、设备或非法路径下创建文件夹".to_string());
    }
    validate_windows_filename(name)?;
    let cand = dir.join(name);
    if std::fs::symlink_metadata(&cand).is_ok() {
        return Err(format!("目标文件夹「{name}」已存在"));
    }
    std::fs::create_dir(&cand).map_err(|e| format!("创建文件夹失败: {e}"))?;
    Ok(cand)
}

/// Create a uniquely named new folder inside `dir` and return its path.
pub(crate) fn create_new_folder(dir: &Path) -> Result<PathBuf, String> {
    if is_unc_or_device_path(dir) || has_control_chars(dir) {
        return Err("已阻止在远程 UNC、设备或非法路径下创建文件夹".to_string());
    }
    let base = "新建文件夹";
    if std::fs::symlink_metadata(dir.join(base)).is_err() {
        return create_named_folder(dir, base);
    }
    for n in 2..=999 {
        let cand_name = format!("{base} ({n})");
        if std::fs::symlink_metadata(dir.join(&cand_name)).is_err() {
            return create_named_folder(dir, &cand_name);
        }
    }
    Err("新建文件夹数量已达上限".to_string())
}

/// Rename a file or folder safely within its parent directory (supporting NTFS case-only renames).
pub(crate) fn rename_item(old_path: &Path, new_name: &str) -> Result<PathBuf, String> {
    if is_unc_or_device_path(old_path) || has_control_chars(old_path) {
        return Err("已阻止重命名远程 UNC、设备或非法路径".to_string());
    }
    validate_windows_filename(new_name)?;
    let parent = old_path.parent().ok_or_else(|| "无法重命名根目录".to_string())?;
    let dest = parent.join(new_name);
    if dest == old_path {
        return Ok(dest);
    }
    // On case-insensitive NTFS, `foo.txt` -> `Foo.txt` reports `dest` as existing
    // because it refers to the same file; allow case-only renames to proceed directly.
    if !is_case_only_rename(old_path, new_name) && std::fs::symlink_metadata(&dest).is_ok() {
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
const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIPBOARD_PATHS: usize = 10_000;
/// Shell `DROPEFFECT_COPY` (1) vs `DROPEFFECT_MOVE` (2) for `Preferred DropEffect`.
const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;

/// Serialize paths into a Win32 `DROPFILES` wide-string (`fWide = 1`) byte buffer.
fn serialize_dropfiles_wide(paths: &[PathBuf]) -> Vec<u8> {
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
fn deserialize_dropfiles_wide(buf: &[u8]) -> Option<Vec<PathBuf>> {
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
pub(crate) fn has_system_clipboard_files() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_HDROP_FMT).is_ok() }
}

/// Returns the monotonically increasing Win32 clipboard sequence number to detect external clipboard changes.
pub(crate) fn clipboard_sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Publish file paths to the Windows clipboard (`CF_HDROP` + `Preferred DropEffect` for Copy=1 / Move=2).
pub(crate) fn write_system_clipboard_files(hwnd: HWND, mode: ClipboardMode, paths: &[PathBuf]) -> bool {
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
pub(crate) fn read_system_clipboard_files(hwnd: HWND) -> Option<FileClipboard> {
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
pub(crate) fn clear_system_clipboard_if_cut(hwnd: HWND) {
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

        let archive = compress_paths_to_zip(&[f1, sub], &dir)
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

    fn build_single_entry_zip(
        lfh_name: &[u8],
        cd_name: &[u8],
        lfh_flags: u16,
        cd_flags: u16,
        comp_size: u32,
        uncomp_size: u32,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut zip = Vec::new();
        // Local File Header
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&lfh_flags.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // store
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&comp_size.to_le_bytes());
        zip.extend_from_slice(&uncomp_size.to_le_bytes());
        zip.extend_from_slice(&(lfh_name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(lfh_name);
        zip.extend_from_slice(payload);

        let cd_offset = zip.len() as u32;
        // Central Directory Header
        zip.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&cd_flags.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&comp_size.to_le_bytes());
        zip.extend_from_slice(&uncomp_size.to_le_bytes());
        zip.extend_from_slice(&(cd_name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes()); // local_header_offset = 0
        zip.extend_from_slice(cd_name);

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
        zip
    }

    #[test]
    fn zip_prescan_rejects_truncated_and_malformed_central_directory() {
        let valid = build_single_entry_zip(b"ok.txt", b"ok.txt", 0, 0, 2, 2, b"hi");
        let tmp_ok = std::env::temp_dir().join(format!("macexplorer_zip_ok_{}.zip", std::process::id()));
        std::fs::write(&tmp_ok, &valid).unwrap();
        assert!(validate_zip_archive_for_extract(&tmp_ok).is_ok());
        let _ = std::fs::remove_file(&tmp_ok);

        // Corrupt CD signature (PK\x01\x02 -> PK\x99\x99): must return Err, never silently break
        let mut bad_sig = valid.clone();
        let cd_off = 30 + b"ok.txt".len() + 2;
        bad_sig[cd_off + 2] = 0x99;
        let tmp_sig = std::env::temp_dir().join(format!("macexplorer_zip_badsig_{}.zip", std::process::id()));
        std::fs::write(&tmp_sig, &bad_sig).unwrap();
        assert!(enumerate_zip_entries(&tmp_sig).is_err());
        assert!(validate_zip_archive_for_extract(&tmp_sig).is_err());
        let _ = std::fs::remove_file(&tmp_sig);

        // EOCD declares 2 entries while CD only contains 1 entry: must return Err
        let mut mismatch_cnt = valid.clone();
        let eocd_off = mismatch_cnt.len() - 22;
        mismatch_cnt[eocd_off + 8..eocd_off + 10].copy_from_slice(&2u16.to_le_bytes());
        mismatch_cnt[eocd_off + 10..eocd_off + 12].copy_from_slice(&2u16.to_le_bytes());
        let tmp_cnt = std::env::temp_dir().join(format!("macexplorer_zip_cnt_{}.zip", std::process::id()));
        std::fs::write(&tmp_cnt, &mismatch_cnt).unwrap();
        assert!(enumerate_zip_entries(&tmp_cnt).is_err());
        assert!(validate_zip_archive_for_extract(&tmp_cnt).is_err());
        let _ = std::fs::remove_file(&tmp_cnt);

        // Truncated CD record (name_len larger than remaining CD bytes): must return Err
        let mut trunc_cd = valid;
        trunc_cd[cd_off + 28..cd_off + 30].copy_from_slice(&999u16.to_le_bytes());
        let tmp_trunc = std::env::temp_dir().join(format!("macexplorer_zip_trunc_{}.zip", std::process::id()));
        std::fs::write(&tmp_trunc, &trunc_cd).unwrap();
        assert!(enumerate_zip_entries(&tmp_trunc).is_err());
        assert!(validate_zip_archive_for_extract(&tmp_trunc).is_err());
        let _ = std::fs::remove_file(&tmp_trunc);
    }

    #[test]
    fn zip_prescan_rejects_tar_zip_polyglot_at_offset_zero() {
        // Construct a 512-byte ustar TAR header followed by a valid ZIP with adjusted offsets.
        let mut polyglot = vec![0u8; 512];
        polyglot[0..8].copy_from_slice(b"evil.txt");
        polyglot[257..263].copy_from_slice(b"ustar\0");
        let zip_base = polyglot.len() as u32;
        let fname = b"safe.txt";
        let payload = b"ok";
        // Local file header at offset 512
        polyglot.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        polyglot.extend_from_slice(&20u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u32.to_le_bytes());
        polyglot.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        polyglot.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        polyglot.extend_from_slice(&(fname.len() as u16).to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(fname);
        polyglot.extend_from_slice(payload);

        let cd_offset = polyglot.len() as u32;
        polyglot.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        polyglot.extend_from_slice(&20u16.to_le_bytes());
        polyglot.extend_from_slice(&20u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u32.to_le_bytes());
        polyglot.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        polyglot.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        polyglot.extend_from_slice(&(fname.len() as u16).to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u32.to_le_bytes());
        polyglot.extend_from_slice(&zip_base.to_le_bytes());
        polyglot.extend_from_slice(fname);

        let cd_size = (polyglot.len() as u32) - cd_offset;
        polyglot.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());
        polyglot.extend_from_slice(&1u16.to_le_bytes());
        polyglot.extend_from_slice(&1u16.to_le_bytes());
        polyglot.extend_from_slice(&cd_size.to_le_bytes());
        polyglot.extend_from_slice(&cd_offset.to_le_bytes());
        polyglot.extend_from_slice(&0u16.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!("macexplorer_polyglot_{}.zip", std::process::id()));
        std::fs::write(&tmp, &polyglot).unwrap();
        assert!(enumerate_zip_entries(&tmp).is_err());
        assert!(validate_zip_archive_for_extract(&tmp).is_err());
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn zip_prescan_rejects_lfh_cd_path_and_flags_mismatch() {
        // LFH claims "../evil.txt" while CD claims "innocent.txt"
        let mismatch_name = build_single_entry_zip(b"../evil.txt", b"innocent.txt", 0, 0, 2, 2, b"hi");
        let tmp1 = std::env::temp_dir().join(format!("macexplorer_lfh_name_{}.zip", std::process::id()));
        std::fs::write(&tmp1, &mismatch_name).unwrap();
        assert!(validate_zip_archive_for_extract(&tmp1).is_err());
        let _ = std::fs::remove_file(&tmp1);

        // LFH UTF-8 flag differs from CD flag
        let mismatch_flags = build_single_entry_zip(b"same.txt", b"same.txt", 0x0800, 0x0000, 2, 2, b"hi");
        let tmp2 = std::env::temp_dir().join(format!("macexplorer_lfh_flags_{}.zip", std::process::id()));
        std::fs::write(&tmp2, &mismatch_flags).unwrap();
        assert!(validate_zip_archive_for_extract(&tmp2).is_err());
        let _ = std::fs::remove_file(&tmp2);
    }

    #[test]
    fn zip_prescan_enforces_zip_bomb_size_count_and_ratio_caps() {
        // Normal entry passes
        let mut total = 0u64;
        assert!(validate_zip_entry_sizes(100_000, 2_000_000, &mut total).is_ok());
        assert_eq!(total, 2_000_000);

        // Zero compressed size with non-zero uncompressed size is rejected
        assert!(validate_zip_entry_sizes(0, 1024, &mut total).is_err());

        // Single entry exceeding MAX_ZIP_EXTRACT_ENTRY_BYTES is rejected
        let mut t2 = 0u64;
        assert!(validate_zip_entry_sizes(MAX_ZIP_EXTRACT_ENTRY_BYTES, MAX_ZIP_EXTRACT_ENTRY_BYTES + 1, &mut t2).is_err());

        // High compression ratio (>100x for >= 1 MiB entry) is rejected
        let mut t3 = 0u64;
        assert!(validate_zip_entry_sizes(1024, 10 * 1024 * 1024, &mut t3).is_err());

        // Cumulative total exceeding MAX_ZIP_EXTRACT_TOTAL_BYTES is rejected
        let mut t4 = MAX_ZIP_EXTRACT_TOTAL_BYTES - 100;
        assert!(validate_zip_entry_sizes(200, 200, &mut t4).is_err());

        // Synthetic archive claiming 200 MiB uncompressed from 1 KiB compressed is rejected by full pre-scan
        let bomb = build_single_entry_zip(b"bomb.bin", b"bomb.bin", 0, 0, 1024, 200 * 1024 * 1024, b"xx");
        let tmp = std::env::temp_dir().join(format!("macexplorer_zip_bomb_{}.zip", std::process::id()));
        std::fs::write(&tmp, &bomb).unwrap();
        assert!(validate_zip_archive_for_extract(&tmp).is_err());
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn reparse_safe_remove_classifies_reparse_points_without_recursion() {
        assert_eq!(
            classify_safe_remove_attrs(FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0),
            SafeRemoveAction::UnlinkReparseDir
        );
        assert_eq!(
            classify_safe_remove_attrs(FILE_ATTRIBUTE_REPARSE_POINT.0),
            SafeRemoveAction::UnlinkReparseFile
        );
        assert_eq!(
            classify_safe_remove_attrs(FILE_ATTRIBUTE_DIRECTORY.0),
            SafeRemoveAction::RecurseDir
        );
        assert_eq!(
            classify_safe_remove_attrs(FILE_ATTRIBUTE_READONLY.0),
            SafeRemoveAction::DeleteRegularFile
        );

        // Functional smoke test on a nested temp directory
        let dir = std::env::temp_dir().join(format!("macexplorer_safe_rm_{}", std::process::id()));
        let nested = dir.join("sub");
        let _ = safe_remove_path(&dir);
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("a.txt"), b"hello").unwrap();
        safe_remove_path(&dir).expect("safe_remove_path should remove regular nested tree");
        assert!(!dir.exists());
    }

    #[test]
    fn lnk_inspector_rejects_unc_network_uri_and_malformed_shortcuts() {
        let make_lnk = |link_flags: u32, payload: &[u8]| -> Vec<u8> {
            let mut buf = vec![0u8; 76];
            buf[0..4].copy_from_slice(&76u32.to_le_bytes());
            buf[4..20].copy_from_slice(&[
                0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
            ]);
            buf[20..24].copy_from_slice(&link_flags.to_le_bytes());
            buf.extend_from_slice(payload);
            buf
        };

        // Clean local .lnk (ASCII and UTF-16LE local path)
        let mut local_u16 = Vec::new();
        for u in r"C:\Program Files\App\app.exe".encode_utf16() {
            local_u16.extend_from_slice(&u.to_le_bytes());
        }
        assert!(!lnk_bytes_reference_remote_path(&make_lnk(0x80, &local_u16)));

        // Malformed / truncated header rejected
        assert!(lnk_bytes_reference_remote_path(&[]));
        assert!(lnk_bytes_reference_remote_path(&[0u8; 76]));

        // ASCII UNC path in payload rejected
        assert!(lnk_bytes_reference_remote_path(&make_lnk(0, br"\\attacker.local\share\evil.ico")));

        // UTF-16LE UNC path in IconLocation rejected
        let mut unc_u16 = Vec::new();
        for u in r"\\10.0.0.99\share\icon.ico".encode_utf16() {
            unc_u16.extend_from_slice(&u.to_le_bytes());
        }
        assert!(lnk_bytes_reference_remote_path(&make_lnk(0xC0, &unc_u16)));

        // Remote URI (http://, file://) rejected
        assert!(lnk_bytes_reference_remote_path(&make_lnk(0, b"https://evil.example/a.ico")));
        assert!(lnk_bytes_reference_remote_path(&make_lnk(0, b"file://server/share/a.ico")));

        // LinkInfo with CommonNetworkRelativeLinkAndPathSuffix (flag 0x02) rejected even without string
        let mut link_info = vec![0u8; 28];
        link_info[0..4].copy_from_slice(&28u32.to_le_bytes());
        link_info[4..8].copy_from_slice(&28u32.to_le_bytes());
        link_info[8..12].copy_from_slice(&0x02u32.to_le_bytes());
        assert!(lnk_bytes_reference_remote_path(&make_lnk(0x02, &link_info)));
    }

    #[test]
    fn win32_long_path_wide_z_prefixes_only_long_local_drive_paths() {
        let short = r"C:\Users\Demo\file.txt";
        assert_eq!(win32_long_path_wide_z(short), wide_z(short));

        let long_local = format!(r"C:\Users\Demo\{}/中文.txt", "nested_folder_".repeat(20));
        let encoded = win32_long_path_wide_z(&long_local);
        let decoded = String::from_utf16_lossy(&encoded[..encoded.len() - 1]);
        assert!(decoded.starts_with(r"\\?\C:\Users\Demo\"));
        assert!(!decoded.contains('/'));
        assert!(decoded.ends_with(r"\中文.txt"));

        // Relative or already-prefixed paths are not double-prefixed
        let rel = "sub\\".repeat(80);
        assert_eq!(win32_long_path_wide_z(&rel), wide_z(&rel));
        let already = format!(r"\\?\{}", long_local.replace('/', "\\"));
        assert_eq!(win32_long_path_wide_z(&already), wide_z(&already));
    }

    #[test]
    fn windows_reserved_device_names_trailing_chars_and_controls_rejected_in_rename_and_new_folder() {
        let reserved = [
            "CON", "PRN", "AUX", "NUL",
            "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
            "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        for dev in reserved {
            assert!(validate_windows_filename(dev).is_err(), "{dev} should be rejected");
            assert!(
                validate_windows_filename(&dev.to_ascii_lowercase()).is_err(),
                "{dev} lowercase should be rejected"
            );
            assert!(
                validate_windows_filename(&format!("{dev}.txt")).is_err(),
                "{dev}.txt should be rejected"
            );
            assert!(
                validate_windows_filename(&format!("{dev}.tar.gz")).is_err(),
                "{dev}.tar.gz should be rejected"
            );
            assert!(
                validate_windows_filename(&format!("{dev} .log")).is_err(),
                "{dev} .log (space before dot) should be rejected"
            );
        }
        // Valid lookalikes must be allowed
        for ok_name in ["COM0", "COM10", "LPT0", "LPT10", "CONSOLE.txt", "NULLED", "report.pdf"] {
            assert!(validate_windows_filename(ok_name).is_ok(), "{ok_name} should be allowed");
        }
        // Trailing dots/spaces, control chars, ADS, and illegal chars rejected
        for bad in ["", "   ", ".", "..", "name.", "name ", "a\0b", "a\nb", "a\tb", "a:b", "a/b", "a\\b", "a|b"] {
            assert!(validate_windows_filename(bad).is_err(), "{bad:?} should be rejected");
            assert!(create_named_folder(Path::new(r"C:\Temp"), bad).is_err());
            assert!(rename_item(Path::new(r"C:\Temp\old.txt"), bad).is_err());
        }
        // Control chars in parent/old path rejected
        assert!(create_named_folder(Path::new("C:\\Temp\nBad"), "valid").is_err());
        assert!(create_new_folder(Path::new("C:\\Temp\rBad")).is_err());
        assert!(rename_item(Path::new("C:\\Temp\nBad\\old.txt"), "new.txt").is_err());
    }

    #[test]
    fn ancestor_into_descendant_guard_handles_parent_traversal_mixed_slashes_and_siblings() {
        let src = Path::new(r"C:\Workspace\Foo");
        // Direct self and descendant
        assert!(is_ancestor_or_same_path(src, Path::new(r"C:\Workspace\Foo")));
        assert!(is_ancestor_or_same_path(src, Path::new(r"C:\Workspace\Foo\Sub")));
        assert!(is_ancestor_or_same_path(src, Path::new("c:/workspace/foo/./sub/deep")));
        // Lexical `..` traversal resolving back into `Foo\Sub` MUST be blocked
        assert!(is_ancestor_or_same_path(src, Path::new(r"C:\Workspace\Other\..\Foo\Sub")));
        assert!(is_ancestor_or_same_path(src, Path::new(r"C:\Workspace\Other\..\Foo")));
        // Sibling with shared prefix (`FooBar`) MUST be allowed
        assert!(!is_ancestor_or_same_path(src, Path::new(r"C:\Workspace\FooBar")));
        assert!(!is_ancestor_or_same_path(src, Path::new(r"C:\Workspace\Foo\..\FooBar")));

        // `transfer_items_with` rejects empty/UNC/control chars without invoking shell
        let mut called = false;
        let err = transfer_items_with(
            HWND::default(),
            &[PathBuf::from("C:\\Bad\nPath\\a.txt")],
            Path::new(r"C:\"),
            true,
            |_| {
                called = true;
                0
            },
        );
        assert!(err.is_err());
        assert!(!called);
    }

    #[test]
    fn compress_paths_to_zip_rejects_empty_unc_and_formats_special_member_args() {
        assert!(compress_paths_to_zip(&[], Path::new(r"C:\Temp")).is_err());
        assert!(compress_paths_to_zip(&[PathBuf::from(r"\\evil\share\a.txt")], Path::new(r"C:\Temp")).is_err());
        assert!(compress_paths_to_zip(&[PathBuf::from(r"C:\Temp\a.txt")], Path::new(r"\\evil\share")).is_err());
        assert_eq!(format_tar_member_arg("@manifest.txt"), "./@manifest.txt");
        assert_eq!(format_tar_member_arg("-rf"), "./-rf");
        assert_eq!(format_tar_member_arg("file with spaces & (1).txt"), "file with spaces & (1).txt");
    }

    #[test]
    fn resolve_user_location_handles_unicode_tilde_and_percent_without_panicking() {
        assert_eq!(resolve_user_location("此电脑"), Some(Location::ThisPc));
        assert_eq!(resolve_user_location("回收站"), Some(Location::RecycleBin));
        // Multi-byte Chinese / emoji after '~' or '%' must never panic on UTF-8 boundaries
        let _ = resolve_user_location("~中文🎉");
        let _ = resolve_user_location("~/不存在的中文目录🎉");
        let _ = resolve_user_location("%中文环境变量%\\子目录🎉");
        let _ = resolve_user_location("%");
        let _ = resolve_user_location("%%");
        let _ = resolve_user_location("%未闭合变量🎉");
        assert_eq!(resolve_user_location(r"\\attacker\share\中文"), None);
    }

    #[test]
    fn dir_watcher_slot_cap_and_overlapped_result_transitions() {
        // Bounded watcher slot acquisition prevents unbounded thread accumulation on rapid switches
        let counter = AtomicUsize::new(0);
        for expected in 1..=MAX_CONCURRENT_WATCHERS {
            assert!(try_acquire_watcher_slot(&counter, MAX_CONCURRENT_WATCHERS));
            assert_eq!(counter.load(AtomicOrdering::Acquire), expected);
        }
        // Further acquisitions are rejected once cap is reached
        assert!(!try_acquire_watcher_slot(&counter, MAX_CONCURRENT_WATCHERS));
        assert_eq!(counter.load(AtomicOrdering::Acquire), MAX_CONCURRENT_WATCHERS);

        // Releasing one slot allows a subsequent acquisition
        counter.fetch_sub(1, AtomicOrdering::AcqRel);
        assert!(try_acquire_watcher_slot(&counter, MAX_CONCURRENT_WATCHERS));
        assert_eq!(counter.load(AtomicOrdering::Acquire), MAX_CONCURRENT_WATCHERS);

        // Overlapped watch result classification
        assert_eq!(
            classify_overlapped_watch_result(&Ok(())),
            OverlappedWatchOutcome::Notify
        );
        let overflow_err: windows::core::Result<()> =
            Err(windows::core::Error::from(ERROR_NOTIFY_ENUM_DIR.to_hresult()));
        assert_eq!(
            classify_overlapped_watch_result(&overflow_err),
            OverlappedWatchOutcome::Notify
        );
        let fatal_err: windows::core::Result<()> =
            Err(windows::core::Error::from(ERROR_PATH_NOT_FOUND.to_hresult()));
        assert_eq!(
            classify_overlapped_watch_result(&fatal_err),
            OverlappedWatchOutcome::Stop
        );
    }

    #[test]
    fn shell_execute_return_code_requires_strictly_greater_than_32() {
        assert!(!shell_execute_succeeded(-1));
        assert!(!shell_execute_succeeded(0));
        assert!(!shell_execute_succeeded(2)); // ERROR_FILE_NOT_FOUND
        assert!(!shell_execute_succeeded(5)); // SE_ERR_ACCESSDENIED
        assert!(!shell_execute_succeeded(31)); // SE_ERR_NOASSOC
        assert!(!shell_execute_succeeded(32)); // boundary: <= 32 is failure
        assert!(shell_execute_succeeded(33)); // boundary: > 32 is success
        assert!(shell_execute_succeeded(42));
    }

    #[test]
    fn shell_path_and_argument_validation_blocks_injection_controls_and_unc() {
        // Safe local working dir is rooted in System32 and never UNC/device
        let sys_dir = safe_system_working_dir();
        assert!(is_safe_local_shell_path(&sys_dir));
        assert!(sys_dir.to_string_lossy().ends_with("System32"));

        // Windows Terminal (-d) argument formatting
        assert_eq!(format_wt_dir_args(Path::new(r"C:\")).as_deref(), Some(r"-d C:\"));
        assert_eq!(format_wt_dir_args(Path::new("D:")).as_deref(), Some(r"-d D:\"));
        assert_eq!(
            format_wt_dir_args(Path::new(r"C:\Users\Alice\My Project\")).as_deref(),
            Some(r#"-d "C:\Users\Alice\My Project""#)
        );
        // Reject semicolon command chaining, embedded quotes, control chars, UNC, device, and relative paths
        for bad in [
            r"C:\Users\Alice\a;calc.exe",
            r#"C:\Users\Alice\bad"quote"#,
            "C:\\Users\\Alice\\line\nbreak",
            "C:\\Users\\Alice\\nul\0byte",
            r"\\attacker\share\dir",
            r"\\?\C:\Users\Alice",
            r"\\.\PhysicalDrive0",
            "relative\\dir",
            "",
        ] {
            assert_eq!(
                format_wt_dir_args(Path::new(bad)),
                None,
                "wt args should reject {bad:?}"
            );
        }

        // Native Explorer argument formatting blocks switch injection, quotes, controls, and UNC
        for bad in [
            r"/select,C:\Windows\System32\calc.exe",
            r"/root,C:\Temp",
            r"-e",
            r#"C:\Temp\bad"quote"#,
            "C:\\Temp\\bad\r\nline",
            r"\\evil\share",
            r"\\.\CON",
            "relative\\path",
            "",
        ] {
            assert_eq!(
                format_explorer_path_arg(Path::new(bad)),
                "",
                "explorer arg should reject {bad:?}"
            );
        }

        // Entry-point guards fail fast without invoking ShellExecuteW/ExW on invalid inputs
        assert!(!open_with_shell(Path::new("")));
        assert!(!open_with_shell(Path::new("C:\\Temp\\bad\nfile.txt")));
        assert!(!open_with_shell(Path::new(r"\\attacker\share\payload.exe")));
        assert!(!open_terminal_here(Path::new("C:\\Temp\\bad\rdir")));
        assert!(!open_terminal_here(Path::new(r"\\attacker\share")));
        assert!(!open_in_native_explorer(Some(Path::new("C:\\Temp\\bad\0x")), None));
        assert!(!open_in_native_explorer(None, Some(Path::new("/select,calc.exe"))));
        assert!(!show_properties(HWND::default(), Path::new("")));
        assert!(!show_properties(HWND::default(), Path::new("C:\\Temp\\bad\nx")));
    }

    #[test]
    fn bounded_output_reader_caps_memory_drains_stream_and_marks_truncation() {
        use std::io::Cursor;

        // Under limit: full content, not truncated
        let (bytes, trunc) = read_bounded_output(Cursor::new(b"tar: short error\n"), 64);
        assert_eq!(bytes, b"tar: short error\n");
        assert!(!trunc);
        assert_eq!(format_bounded_stderr(&bytes, trunc), "tar: short error");

        // Exact limit: full content, not truncated
        let exact = vec![b'x'; 32];
        let (bytes, trunc) = read_bounded_output(Cursor::new(&exact), 32);
        assert_eq!(bytes.len(), 32);
        assert!(!trunc);

        // Over limit (large multi-chunk stream): capped strictly at max_bytes, fully drained, truncated=true
        let huge = vec![b'A'; 100_000];
        let mut cursor = Cursor::new(&huge);
        let (bytes, trunc) = read_bounded_output(&mut cursor, 128);
        assert_eq!(bytes.len(), 128);
        assert!(trunc);
        assert_eq!(cursor.position() as usize, huge.len(), "entire stream must be drained");
        let formatted = format_bounded_stderr(&bytes, trunc);
        assert!(formatted.contains("输出已截断"));

        // Zero-byte cap still drains and reports truncation only if non-empty
        let (bytes_empty, trunc_empty) = read_bounded_output(Cursor::new(b""), 0);
        assert!(bytes_empty.is_empty());
        assert!(!trunc_empty);
        let (bytes_zero, trunc_zero) = read_bounded_output(Cursor::new(b"noise"), 0);
        assert!(bytes_zero.is_empty());
        assert!(trunc_zero);
        assert_eq!(format_bounded_stderr(&bytes_zero, trunc_zero), "(输出已截断)");
    }
}
