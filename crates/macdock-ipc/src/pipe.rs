//! Single-instance Win32 Named Pipe IPC for MacDock, MacTaskMgr, and MacExplorer.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE,
    ERROR_INVALID_NAME, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    FALSE, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_ANONYMOUS,
    SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken, ResetEvent, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject, INFINITE, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetPropW};

use crate::restore::wide_z;

const READ_CHUNK_SIZE: usize = 4096;
const MAX_IPC_MESSAGE_BYTES: usize = 64 * 1024;
const PIPE_CREATE_MAX_RETRIES: usize = 20;
const PIPE_CREATE_RETRY_DELAY_MS: u32 = 100;
const FALLBACK_POLL_SLICE_MS: u32 = 200;
const READ_TIMEOUT_MS: u32 = 2000;
const CONN_TOTAL_TIMEOUT_MS: u64 = 5000;
const CONNECT_BURST_BACKOFF_THRESHOLD: u32 = 3;
const CONNECT_BURST_BACKOFF_MS: u32 = 10;

// A successful pipe write alone does not indicate that an older Explorer understood
// the command. The same capability name is embedded in the companion's resources.
pub const EXPLORER_RECYCLE_BIN: PCWSTR = w!("MACDOCK_OPEN_RECYCLE_BIN");

pub fn running_explorer_supports_recycle_bin() -> Option<bool> {
    unsafe {
        let hwnd = FindWindowW(w!("MacExplorerGlassWnd"), None).ok()?;
        Some(GetPropW(hwnd, EXPLORER_RECYCLE_BIN).0 == hwnd.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum IpcCommand {
    Ping,
    Activate,
    OpenPath { path: String, new_tab: bool },
    OpenRecycleBin { new_tab: bool },
    ThemeSync { dark_mode: bool },
    Shutdown,
    ShutdownIfHidden,
}

impl IpcCommand {
    pub fn to_json_line(&self) -> String {
        let val = match self {
            Self::Ping => serde_json::json!({ "op": "ping" }),
            Self::Activate => serde_json::json!({ "op": "activate" }),
            Self::OpenPath { path, new_tab } => {
                serde_json::json!({ "op": "open_path", "path": path, "new_tab": new_tab })
            }
            Self::OpenRecycleBin { new_tab } => {
                serde_json::json!({ "op": "open_recycle_bin", "new_tab": new_tab })
            }
            Self::ThemeSync { dark_mode } => {
                serde_json::json!({ "op": "theme_sync", "dark_mode": dark_mode })
            }
            Self::Shutdown => serde_json::json!({ "op": "shutdown" }),
            Self::ShutdownIfHidden => serde_json::json!({ "op": "shutdown_if_hidden" }),
        };
        format!("{val}\n")
    }

    pub fn from_json_line(line: &str) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        match v.get("op")?.as_str()? {
            "ping" => Some(Self::Ping),
            "activate" => Some(Self::Activate),
            "open_path" => {
                let path = v.get("path")?.as_str()?;
                if path.chars().any(|c| c == '\0' || c == '\r' || c == '\n') {
                    return None;
                }
                Some(Self::OpenPath {
                    path: path.to_string(),
                    new_tab: v.get("new_tab").and_then(|b| b.as_bool()).unwrap_or(true),
                })
            }
            "open_recycle_bin" => Some(Self::OpenRecycleBin {
                new_tab: v.get("new_tab").and_then(|b| b.as_bool()).unwrap_or(true),
            }),
            "theme_sync" => Some(Self::ThemeSync {
                dark_mode: v.get("dark_mode").and_then(|b| b.as_bool()).unwrap_or(false),
            }),
            "shutdown" => Some(Self::Shutdown),
            "shutdown_if_hidden" => Some(Self::ShutdownIfHidden),
            _ => None,
        }
    }
}

const SECURITY_MANDATORY_LOW_RID: u32 = 0x1000;
const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;
const SYSTEM_SID: &str = "S-1-5-18";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IntegrityLevel {
    Low,
    Medium,
    High,
    System,
}

impl IntegrityLevel {
    fn from_rid(rid: u32) -> Self {
        if rid >= SECURITY_MANDATORY_SYSTEM_RID {
            Self::System
        } else if rid >= SECURITY_MANDATORY_HIGH_RID {
            Self::High
        } else if rid >= SECURITY_MANDATORY_MEDIUM_RID {
            Self::Medium
        } else {
            Self::Low
        }
    }

    fn min_rid(self) -> u32 {
        match self {
            Self::Low => SECURITY_MANDATORY_LOW_RID,
            Self::Medium => SECURITY_MANDATORY_MEDIUM_RID,
            Self::High => SECURITY_MANDATORY_HIGH_RID,
            Self::System => SECURITY_MANDATORY_SYSTEM_RID,
        }
    }

    fn sddl_label(self) -> &'static str {
        match self {
            Self::Low => "LW",
            Self::Medium => "ME",
            Self::High => "HI",
            Self::System => "SI",
        }
    }
}

unsafe fn token_user_sid_string(token: HANDLE) -> Option<String> {
    let mut needed = 0u32;
    let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
    if needed == 0 {
        return None;
    }
    let words = (needed as usize).div_ceil(size_of::<usize>());
    let mut buf = vec![0usize; words];
    GetTokenInformation(
        token,
        TokenUser,
        Some(buf.as_mut_ptr() as *mut c_void),
        needed,
        &mut needed,
    )
    .ok()?;
    let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
    let mut sid_pwstr = PWSTR::null();
    if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr).is_err() || sid_pwstr.is_null() {
        return None;
    }
    let sid_str = sid_pwstr.to_string().ok();
    let _ = LocalFree(HLOCAL(sid_pwstr.0 as *mut c_void));
    sid_str.filter(|s| !s.is_empty())
}

unsafe fn token_integrity_rid(token: HANDLE) -> Option<u32> {
    let mut needed = 0u32;
    let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
    if needed == 0 {
        return None;
    }
    let words = (needed as usize).div_ceil(size_of::<usize>());
    let mut buf = vec![0usize; words];
    GetTokenInformation(
        token,
        TokenIntegrityLevel,
        Some(buf.as_mut_ptr() as *mut c_void),
        needed,
        &mut needed,
    )
    .ok()?;
    let tml = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
    if tml.Label.Sid.0.is_null() {
        return None;
    }
    let count_ptr = GetSidSubAuthorityCount(tml.Label.Sid);
    if count_ptr.is_null() {
        return None;
    }
    let count = *count_ptr;
    if count == 0 {
        return None;
    }
    let rid_ptr = GetSidSubAuthority(tml.Label.Sid, (count - 1) as u32);
    if rid_ptr.is_null() {
        return None;
    }
    Some(*rid_ptr)
}

/// Query the current process token user SID string (e.g. `S-1-5-21-...`) via
/// `GetTokenInformation(TokenUser)` + `ConvertSidToStringSidW`.
/// Cached for the lifetime of the process since the process token user SID is immutable.
fn current_user_sid_string() -> Option<String> {
    static CACHED_SID: OnceLock<Option<String>> = OnceLock::new();
    CACHED_SID
        .get_or_init(|| unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return None;
            }
            let sid = token_user_sid_string(token);
            let _ = CloseHandle(token);
            sid
        })
        .clone()
}

fn current_process_integrity_rid() -> Option<u32> {
    static CACHED_IL: OnceLock<Option<u32>> = OnceLock::new();
    *CACHED_IL.get_or_init(|| unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let rid = token_integrity_rid(token);
        let _ = CloseHandle(token);
        rid
    })
}

fn current_process_integrity_level() -> IntegrityLevel {
    current_process_integrity_rid()
        .map(IntegrityLevel::from_rid)
        .unwrap_or(IntegrityLevel::Medium)
}

/// Return the current process token user SID string (e.g. `S-1-5-21-...`), if available.
pub fn current_user_sid() -> Option<String> {
    current_user_sid_string()
}

fn format_pipe_path(app_id: &str, user_scope: &str) -> String {
    let clean_app: String = app_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean_scope: String = user_scope
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let scope = if clean_scope.is_empty() {
        "user"
    } else {
        clean_scope.as_str()
    };
    format!(r"\\.\pipe\MacDock.{clean_app}.{scope}")
}

/// Build a user-scoped Win32 Named Pipe path (e.g. `\\.\pipe\MacDock.MacTaskMgr.S-1-5-21-...`),
/// derived from the current process token user SID (falling back cleanly to `USERNAME` if unavailable).
pub fn pipe_path(app_id: &str) -> String {
    let scope = current_user_sid_string()
        .or_else(|| std::env::var("USERNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "user".to_string());
    format_pipe_path(app_id, &scope)
}

fn is_valid_sid_literal(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let Some(authority) = parts.next() else {
        return false;
    };
    if authority.is_empty() || !authority.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut has_subauthority = false;
    for sub in parts {
        if sub.is_empty() || !sub.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        has_subauthority = true;
    }
    // Allow well-known S-1-<authority> (e.g. S-1-5-18) or standard S-1-5-21-...
    has_subauthority || authority.len() == 1
}

/// Build a protected SDDL granting `GA` exclusively to SYSTEM (`SY`) and the current user SID
/// (or Owner Rights `OW` if SID lookup failed), paired with a dynamic Mandatory Integrity Label
/// (`S:(ML;;NW;;;{LW|ME|HI|SI})`) matching the server token's integrity level to prevent UIPI bypass.
fn build_pipe_sddl(user_sid: Option<&str>, integrity: Option<IntegrityLevel>) -> String {
    let owner = user_sid.filter(|s| is_valid_sid_literal(s)).unwrap_or("OW");
    match integrity {
        Some(il) => format!("D:P(A;;GA;;;SY)(A;;GA;;;{owner})S:(ML;;NW;;;{})", il.sddl_label()),
        None => format!("D:P(A;;GA;;;SY)(A;;GA;;;{owner})"),
    }
}

/// Pure peer identity & UIPI predicate for verifying a connected pipe client against the server.
fn is_trusted_peer_identity(
    server_sid: Option<&str>,
    server_il_rid: u32,
    client_sid: Option<&str>,
    client_il_rid: Option<u32>,
) -> bool {
    let Some(csid) = client_sid else {
        return false;
    };
    let sid_ok = csid.eq_ignore_ascii_case(SYSTEM_SID)
        || server_sid.is_some_and(|ssid| csid.eq_ignore_ascii_case(ssid));
    if !sid_ok {
        return false;
    }
    let Some(cil) = client_il_rid else {
        return false;
    };
    cil >= server_il_rid
}

unsafe fn verify_connected_client(
    pipe: HANDLE,
    server_sid: Option<&str>,
    server_il_rid: u32,
) -> bool {
    let mut client_pid = 0u32;
    if GetNamedPipeClientProcessId(pipe, &mut client_pid).is_err() || client_pid == 0 {
        return false;
    }
    match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, client_pid) {
        Ok(hproc) => {
            let mut token = HANDLE::default();
            let allowed = if OpenProcessToken(hproc, TOKEN_QUERY, &mut token).is_ok() {
                let csid = token_user_sid_string(token);
                let cil = token_integrity_rid(token);
                let _ = CloseHandle(token);
                is_trusted_peer_identity(server_sid, server_il_rid, csid.as_deref(), cil)
            } else {
                false
            };
            let _ = CloseHandle(hproc);
            allowed
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            // A lower-IL server cannot open a higher-IL client (e.g. elevated installer sending
            // Shutdown to a Medium-IL companion) and a High-IL server cannot open SYSTEM/PPL;
            // the kernel DACL + dynamic IL SACL already blocked unauthorized or lower-IL clients.
            true
        }
        Err(_) => false,
    }
}

unsafe fn verify_pipe_server_identity(pipe: HANDLE, my_sid: Option<&str>) -> bool {
    let mut server_pid = 0u32;
    if GetNamedPipeServerProcessId(pipe, &mut server_pid).is_err() || server_pid == 0 {
        return false;
    }
    match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) {
        Ok(hproc) => {
            let mut token = HANDLE::default();
            let allowed = if OpenProcessToken(hproc, TOKEN_QUERY, &mut token).is_ok() {
                let ssid = token_user_sid_string(token);
                let _ = CloseHandle(token);
                match ssid.as_deref() {
                    Some(s) => {
                        s.eq_ignore_ascii_case(SYSTEM_SID)
                            || my_sid.is_some_and(|ms| s.eq_ignore_ascii_case(ms))
                    }
                    None => false,
                }
            } else {
                false
            };
            let _ = CloseHandle(hproc);
            allowed
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            // Client cannot open a higher-IL / SYSTEM server process; legitimate elevated peer.
            true
        }
        Err(_) => false,
    }
}

struct PipeSecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
}

impl PipeSecurityDescriptor {
    fn from_sddl(sddl: &str) -> Option<Self> {
        let wsddl = wide_z(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wsddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .ok()?;
        }
        if sd.0.is_null() {
            return None;
        }
        Some(Self { sd })
    }

    fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: FALSE,
        }
    }
}

impl Drop for PipeSecurityDescriptor {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.sd.0));
            }
            self.sd = PSECURITY_DESCRIPTOR::default();
        }
    }
}

/// Accumulates newline-delimited JSON commands across arbitrary read chunks up to `max_bytes`.
/// If incoming bytes exceed `max_bytes`, any complete `\n`-delimited lines strictly within the cap
/// are dispatched, `overflowed` is latched, and any truncated trailing bytes are discarded so
/// `finish()` can never parse an oversized/truncated frame.
struct ChunkedLineAccumulator {
    buf: Vec<u8>,
    total_bytes: usize,
    max_bytes: usize,
    overflowed: bool,
}

impl ChunkedLineAccumulator {
    fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            total_bytes: 0,
            max_bytes,
            overflowed: false,
        }
    }

    fn is_at_limit(&self) -> bool {
        self.overflowed
    }

    fn push_chunk<F>(&mut self, chunk: &[u8], handler: &mut F)
    where
        F: FnMut(IpcCommand),
    {
        if self.overflowed || chunk.is_empty() {
            return;
        }
        let remaining = self.max_bytes.saturating_sub(self.total_bytes);
        let exceeded = chunk.len() > remaining;
        let take = chunk.len().min(remaining);
        if take > 0 {
            self.buf.extend_from_slice(&chunk[..take]);
            self.total_bytes += take;
        }

        let mut start = 0usize;
        while let Some(rel) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            if let Ok(line) = std::str::from_utf8(&self.buf[start..end]) {
                if let Some(cmd) = IpcCommand::from_json_line(line) {
                    handler(cmd);
                }
            }
            start = end + 1;
        }
        if start > 0 {
            self.buf.drain(..start);
        }

        if exceeded {
            self.overflowed = true;
            // Discard any unterminated/truncated trailing fragment so `finish()` cannot mis-parse it.
            self.buf.clear();
        }
    }

    fn finish<F>(&mut self, handler: &mut F)
    where
        F: FnMut(IpcCommand),
    {
        if !self.overflowed && !self.buf.is_empty() {
            if let Ok(line) = std::str::from_utf8(&self.buf) {
                if let Some(cmd) = IpcCommand::from_json_line(line) {
                    handler(cmd);
                }
            }
        }
        self.buf.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitOutcome {
    Ready,
    Stop,
    Timeout,
}

/// Wait for overlapped I/O (`io_ev`) or shutdown (`stop_h` / `stop_bg`).
/// If `stop_h` is null (e.g. `CreateEventW` failed), polls in bounded slices so `PipeServer::drop`
/// can never deadlock waiting on `INFINITE`.
unsafe fn wait_overlapped(
    stop_h: HANDLE,
    io_ev: HANDLE,
    stop_bg: &AtomicBool,
    timeout_ms: Option<u32>,
) -> WaitOutcome {
    if !stop_h.0.is_null() {
        let handles = [stop_h, io_ev];
        let wait = WaitForMultipleObjects(&handles, false, timeout_ms.unwrap_or(INFINITE));
        if wait == WAIT_OBJECT_0 || stop_bg.load(Ordering::Acquire) {
            return WaitOutcome::Stop;
        }
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            return WaitOutcome::Ready;
        }
        if wait == WAIT_TIMEOUT {
            return WaitOutcome::Timeout;
        }
        return WaitOutcome::Stop;
    }

    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms as u64));
    loop {
        if stop_bg.load(Ordering::Acquire) {
            return WaitOutcome::Stop;
        }
        let slice_ms = match deadline {
            Some(dl) => {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    return WaitOutcome::Timeout;
                };
                (rem.as_millis() as u32).clamp(1, FALLBACK_POLL_SLICE_MS)
            }
            None => FALLBACK_POLL_SLICE_MS,
        };
        let wait = WaitForSingleObject(io_ev, slice_ms);
        if stop_bg.load(Ordering::Acquire) {
            return WaitOutcome::Stop;
        }
        if wait == WAIT_OBJECT_0 {
            return WaitOutcome::Ready;
        }
        if wait == WAIT_TIMEOUT {
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    return WaitOutcome::Timeout;
                }
            }
            continue;
        }
        return WaitOutcome::Stop;
    }
}

unsafe fn create_named_pipe_with_dacl(
    wname: &[u16],
    sd_with_ml: Option<&PipeSecurityDescriptor>,
    sd_dacl_only: Option<&PipeSecurityDescriptor>,
) -> (HANDLE, windows::Win32::Foundation::WIN32_ERROR) {
    let try_create = |sd: Option<&PipeSecurityDescriptor>| -> HANDLE {
        let sa = sd.map(|s| s.as_security_attributes());
        CreateNamedPipeW(
            PCWSTR(wname.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            READ_CHUNK_SIZE as u32,
            READ_CHUNK_SIZE as u32,
            0,
            sa.as_ref().map(|s| s as *const SECURITY_ATTRIBUTES),
        )
    };

    let mut first_err = None;
    if let Some(sd) = sd_with_ml {
        let h = try_create(Some(sd));
        if h != INVALID_HANDLE_VALUE && !h.0.is_null() {
            return (h, windows::Win32::Foundation::ERROR_SUCCESS);
        }
        let err = GetLastError();
        if err == ERROR_ACCESS_DENIED || err == ERROR_PIPE_BUSY {
            return (INVALID_HANDLE_VALUE, err);
        }
        first_err = Some(err);
    }

    // Fail closed: never create a Named Pipe with a default/null DACL if SDDL parsing failed.
    let Some(sd) = sd_dacl_only else {
        return (INVALID_HANDLE_VALUE, first_err.unwrap_or(ERROR_ACCESS_DENIED));
    };
    let h = try_create(Some(sd));
    if h != INVALID_HANDLE_VALUE && !h.0.is_null() {
        return (h, windows::Win32::Foundation::ERROR_SUCCESS);
    }
    (INVALID_HANDLE_VALUE, GetLastError())
}

fn pipe_win32_error_to_io(err: WIN32_ERROR, pipe_name: &str) -> io::Error {
    let kind = match err {
        ERROR_ACCESS_DENIED => io::ErrorKind::PermissionDenied,
        ERROR_PIPE_BUSY => io::ErrorKind::AddrInUse,
        ERROR_INVALID_NAME => io::ErrorKind::InvalidInput,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(
        kind,
        format!("CreateNamedPipeW failed for {pipe_name} (win32 error {})", err.0),
    )
}

/// Create the exclusive pipe instance with owner-only DACL and dynamic IL SACL matching the
/// server token's integrity level, retrying boundedly on transient `ERROR_ACCESS_DENIED` /
/// `ERROR_PIPE_BUSY` (e.g. during UAC elevation handover).
unsafe fn create_hardened_pipe_with_retry(
    pipe_name: &str,
    wname: &[u16],
    stop_h: HANDLE,
    stop_bg: &AtomicBool,
) -> io::Result<HANDLE> {
    let sid = current_user_sid_string();
    let il = current_process_integrity_level();
    let sddl_with_ml = build_pipe_sddl(sid.as_deref(), Some(il));
    let sd_with_ml = PipeSecurityDescriptor::from_sddl(&sddl_with_ml);
    // For High/System IL servers, never strip the mandatory label (fail closed against UIPI bypass).
    let sd_dacl_only = if il <= IntegrityLevel::Medium {
        let sddl_dacl_only = build_pipe_sddl(sid.as_deref(), None);
        PipeSecurityDescriptor::from_sddl(&sddl_dacl_only)
    } else {
        None
    };

    let mut last_err = ERROR_ACCESS_DENIED;
    for attempt in 0..=PIPE_CREATE_MAX_RETRIES {
        if stop_bg.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("pipe server startup cancelled for {pipe_name}"),
            ));
        }
        let (h, err) =
            create_named_pipe_with_dacl(wname, sd_with_ml.as_ref(), sd_dacl_only.as_ref());
        if h != INVALID_HANDLE_VALUE && !h.0.is_null() {
            return Ok(h);
        }
        last_err = err;
        if (err == ERROR_ACCESS_DENIED || err == ERROR_PIPE_BUSY)
            && attempt < PIPE_CREATE_MAX_RETRIES
        {
            if !stop_h.0.is_null() {
                let wait = WaitForSingleObject(stop_h, PIPE_CREATE_RETRY_DELAY_MS);
                if wait == WAIT_OBJECT_0 || stop_bg.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        format!("pipe server startup cancelled for {pipe_name}"),
                    ));
                }
            } else {
                thread::sleep(Duration::from_millis(PIPE_CREATE_RETRY_DELAY_MS as u64));
            }
            continue;
        }
        break;
    }
    Err(pipe_win32_error_to_io(last_err, pipe_name))
}

/// Attempt to send one JSON command to an already-running instance via Named Pipe.
/// Uses the fast-path `CreateFileW` first and retries `ERROR_PIPE_BUSY` with `WaitNamedPipeW`
/// until `timeout_ms` elapses so concurrent clients do not race and fail spuriously.
pub fn try_send(pipe_name: &str, cmd: &IpcCommand, timeout_ms: u32) -> io::Result<()> {
    let wname = wide_z(pipe_name);
    let payload = cmd.to_json_line();
    let bytes = payload.as_bytes();
    if bytes.len() > MAX_IPC_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "IPC message exceeds maximum size ({} > {} bytes)",
                bytes.len(),
                MAX_IPC_MESSAGE_BYTES
            ),
        ));
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    unsafe {
        let h = loop {
            match CreateFileW(
                PCWSTR(wname.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                // Prevent a rogue pipe server from impersonating an elevated client.
                FILE_FLAGS_AND_ATTRIBUTES(SECURITY_SQOS_PRESENT.0 | SECURITY_ANONYMOUS.0),
                None,
            ) {
                Ok(handle) => break handle,
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, e.to_string()));
                    };
                    let wait_ms = (rem.as_millis() as u32).max(1);
                    if !WaitNamedPipeW(PCWSTR(wname.as_ptr()), wait_ms).as_bool() {
                        // Avoid a tight CPU spin if WaitNamedPipeW fails before the deadline.
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, e.to_string()));
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                Err(e) => {
                    return Err(io::Error::new(io::ErrorKind::NotConnected, e.to_string()));
                }
            }
        };

        // Verify peer server identity to prevent sending commands to a squatted pipe.
        let my_sid = current_user_sid_string();
        if !verify_pipe_server_identity(h, my_sid.as_deref()) {
            let _ = CloseHandle(h);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "named pipe server identity verification failed",
            ));
        }

        let mut offset = 0usize;
        let mut write_err = None;
        while offset < bytes.len() {
            let mut written = 0u32;
            match WriteFile(h, Some(&bytes[offset..]), Some(&mut written), None) {
                Ok(()) => {
                    if written == 0 {
                        write_err = Some(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "named pipe wrote 0 bytes",
                        ));
                        break;
                    }
                    offset += written as usize;
                }
                Err(e) => {
                    write_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()));
                    break;
                }
            }
        }
        let _ = CloseHandle(h);
        match write_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

pub struct PipeServer {
    stop: Arc<AtomicBool>,
    listening: Arc<AtomicBool>,
    startup_error: Arc<Mutex<Option<String>>>,
    stop_event: isize,
    worker: Option<JoinHandle<()>>,
}

impl PipeServer {
    fn failed_startup(err: io::Error) -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(true)),
            listening: Arc::new(AtomicBool::new(false)),
            startup_error: Arc::new(Mutex::new(Some(err.to_string()))),
            stop_event: 0,
            worker: None,
        }
    }

    fn spawn_with_spawner<F, S, C>(
        pipe_name: String,
        mut handler: F,
        startup_tx: Option<mpsc::SyncSender<io::Result<()>>>,
        stop_event: isize,
        spawn_fn: S,
        close_event: C,
    ) -> io::Result<Self>
    where
        F: FnMut(IpcCommand) + Send + 'static,
        S: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> io::Result<JoinHandle<()>>,
        C: FnOnce(isize),
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let listening = Arc::new(AtomicBool::new(false));
        let listening_bg = listening.clone();
        let startup_error = Arc::new(Mutex::new(None));
        let startup_error_bg = startup_error.clone();
        let name_bg = pipe_name;
        let worker = match spawn_fn(Box::new(move || unsafe {
            let report_startup_err = |err: io::Error| {
                if let Ok(mut slot) = startup_error_bg.lock() {
                    *slot = Some(err.to_string());
                }
                if let Some(tx) = startup_tx.as_ref() {
                    let _ = tx.send(Err(err));
                }
            };

            let wname = wide_z(&name_bg);
            let stop_h = HANDLE(stop_event as *mut c_void);
            let io_ev_guard = match CreateEventW(None, true, false, None) {
                Ok(ev) => OwnedHandle(ev),
                Err(e) => {
                    report_startup_err(io::Error::other(format!(
                        "CreateEventW failed for {name_bg}: {e}"
                    )));
                    return;
                }
            };
            let io_ev = io_ev_guard.0;

            let h_guard = match create_hardened_pipe_with_retry(&name_bg, &wname, stop_h, &stop_bg) {
                Ok(handle) => OwnedHandle(handle),
                Err(err) => {
                    report_startup_err(err);
                    return;
                }
            };
            let h = h_guard.0;

            listening_bg.store(true, Ordering::Release);
            if let Some(tx) = startup_tx {
                let _ = tx.send(Ok(()));
            }

            let mut consecutive_connect_errors = 0u32;
            'server: while !stop_bg.load(Ordering::Acquire) {
                let _ = ResetEvent(io_ev);
                let mut conn_ov = OVERLAPPED {
                    hEvent: io_ev,
                    ..Default::default()
                };
                let connected = match ConnectNamedPipe(h, Some(&mut conn_ov)) {
                    Ok(()) => true,
                    Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                        match wait_overlapped(stop_h, io_ev, &stop_bg, None) {
                            WaitOutcome::Ready => {
                                let mut ignored = 0u32;
                                GetOverlappedResult(h, &conn_ov, &mut ignored, true).is_ok()
                            }
                            WaitOutcome::Stop | WaitOutcome::Timeout => {
                                let _ = CancelIoEx(h, Some(&conn_ov));
                                let mut ignored = 0u32;
                                let _ = GetOverlappedResult(h, &conn_ov, &mut ignored, true);
                                break 'server;
                            }
                        }
                    }
                    Err(e) if e.code() == ERROR_INVALID_HANDLE.to_hresult() => {
                        break 'server;
                    }
                    Err(e) => {
                        consecutive_connect_errors = consecutive_connect_errors.saturating_add(1);
                        let backoff_ms = if e.code() == ERROR_NO_DATA.to_hresult() {
                            if consecutive_connect_errors >= CONNECT_BURST_BACKOFF_THRESHOLD {
                                CONNECT_BURST_BACKOFF_MS
                            } else {
                                0
                            }
                        } else {
                            25
                        };
                        if backoff_ms > 0 {
                            if !stop_h.0.is_null() {
                                if WaitForSingleObject(stop_h, backoff_ms) == WAIT_OBJECT_0 {
                                    break 'server;
                                }
                            } else {
                                thread::sleep(Duration::from_millis(backoff_ms as u64));
                            }
                        }
                        false
                    }
                };

                if connected && !stop_bg.load(Ordering::Acquire) {
                    consecutive_connect_errors = 0;
                    let server_sid = current_user_sid_string();
                    let server_il_rid = current_process_integrity_rid()
                        .unwrap_or_else(|| current_process_integrity_level().min_rid());
                    if !verify_connected_client(h, server_sid.as_deref(), server_il_rid) {
                        let _ = DisconnectNamedPipe(h);
                        continue;
                    }
                    let mut acc = ChunkedLineAccumulator::new(MAX_IPC_MESSAGE_BYTES);
                    let mut chunk = [0u8; READ_CHUNK_SIZE];
                    let conn_deadline =
                        Instant::now() + Duration::from_millis(CONN_TOTAL_TIMEOUT_MS);
                    while !stop_bg.load(Ordering::Acquire) && !acc.is_at_limit() {
                        let Some(rem_total) = conn_deadline.checked_duration_since(Instant::now())
                        else {
                            break;
                        };
                        let read_timeout_ms = (rem_total.as_millis() as u32)
                            .clamp(1, READ_TIMEOUT_MS);
                        let _ = ResetEvent(io_ev);
                        let mut read_ov = OVERLAPPED {
                            hEvent: io_ev,
                            ..Default::default()
                        };
                        let mut n = 0u32;
                        let read_ok = match ReadFile(h, Some(&mut chunk), None, Some(&mut read_ov))
                        {
                            Ok(()) => GetOverlappedResult(h, &read_ov, &mut n, true).is_ok(),
                            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                                match wait_overlapped(stop_h, io_ev, &stop_bg, Some(read_timeout_ms)) {
                                    WaitOutcome::Ready => {
                                        GetOverlappedResult(h, &read_ov, &mut n, true).is_ok()
                                    }
                                    WaitOutcome::Stop => {
                                        let _ = CancelIoEx(h, Some(&read_ov));
                                        let mut ignored = 0u32;
                                        let _ = GetOverlappedResult(h, &read_ov, &mut ignored, true);
                                        let _ = DisconnectNamedPipe(h);
                                        break 'server;
                                    }
                                    WaitOutcome::Timeout => {
                                        let _ = CancelIoEx(h, Some(&read_ov));
                                        let mut ignored = 0u32;
                                        let _ = GetOverlappedResult(h, &read_ov, &mut ignored, true);
                                        false
                                    }
                                }
                            }
                            Err(_) => false,
                        };
                        if !read_ok || n == 0 {
                            break;
                        }
                        acc.push_chunk(&chunk[..n as usize], &mut handler);
                    }
                    acc.finish(&mut handler);
                }
                let _ = DisconnectNamedPipe(h);
            }

            listening_bg.store(false, Ordering::Release);
            drop(h_guard);
            drop(io_ev_guard);
        })) {
            Ok(handle) => handle,
            Err(err) => {
                if stop_event != 0 {
                    close_event(stop_event);
                }
                return Err(err);
            }
        };
        Ok(Self {
            stop,
            listening,
            startup_error,
            stop_event,
            worker: Some(worker),
        })
    }

    fn spawn_inner<F>(
        pipe_name: String,
        handler: F,
        startup_tx: Option<mpsc::SyncSender<io::Result<()>>>,
    ) -> io::Result<Self>
    where
        F: FnMut(IpcCommand) + Send + 'static,
    {
        let stop_event = unsafe { CreateEventW(None, true, false, None) }
            .map(|h| h.0 as isize)
            .unwrap_or(0);
        Self::spawn_with_spawner(
            pipe_name,
            handler,
            startup_tx,
            stop_event,
            |work| {
                thread::Builder::new()
                    .name("macdock-ipc-pipe".into())
                    .spawn(work)
            },
            |raw| unsafe {
                let h = HANDLE(raw as *mut c_void);
                if !h.0.is_null() {
                    let _ = CloseHandle(h);
                }
            },
        )
    }

    /// Start a background Named Pipe listener delivering parsed `IpcCommand`s to `handler`.
    /// Uses an owner-only DACL (`SECURITY_ATTRIBUTES`), `FILE_FLAG_FIRST_PIPE_INSTANCE`,
    /// `PIPE_REJECT_REMOTE_CLIENTS`, bounded UAC handover retry, chunked reading up to 64 KB,
    /// and overlapped I/O paired with a stop event so shutdown never races or deadlocks.
    ///
    /// Callers that want synchronous bind error propagation should prefer [`PipeServer::try_start`];
    /// callers using `start` can inspect [`PipeServer::is_listening`] and [`PipeServer::last_error`].
    pub fn start<F>(pipe_name: String, handler: F) -> Self
    where
        F: FnMut(IpcCommand) + Send + 'static,
    {
        match Self::spawn_inner(pipe_name, handler, None) {
            Ok(server) => server,
            Err(err) => Self::failed_startup(err),
        }
    }

    /// Start a background Named Pipe listener and wait for the pipe bind handshake to complete,
    /// surfacing fatal pipe-creation, thread-spawn, or DACL/bind failures directly to the caller as `io::Error`.
    pub fn try_start<F>(pipe_name: String, handler: F) -> io::Result<Self>
    where
        F: FnMut(IpcCommand) + Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel(1);
        let server = Self::spawn_inner(pipe_name, handler, Some(tx))?;
        match rx.recv() {
            Ok(Ok(())) => Ok(server),
            Ok(Err(err)) => Err(err),
            Err(_) => {
                let msg = server
                    .last_error()
                    .unwrap_or_else(|| "pipe server worker exited before binding".to_string());
                Err(io::Error::other(msg))
            }
        }
    }

    /// Returns `true` while the Named Pipe is bound and actively accepting client connections.
    pub fn is_listening(&self) -> bool {
        self.listening.load(Ordering::Acquire)
    }

    /// Returns the fatal startup/bind error message if pipe creation failed.
    pub fn last_error(&self) -> Option<String> {
        self.startup_error.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for PipeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn ipc_command_roundtrips_json() {
        let cmds = [
            IpcCommand::Ping,
            IpcCommand::Activate,
            IpcCommand::OpenPath {
                path: r"C:\Users\Demo\文档".into(),
                new_tab: true,
            },
            IpcCommand::OpenRecycleBin { new_tab: true },
            IpcCommand::OpenRecycleBin { new_tab: false },
            IpcCommand::ThemeSync { dark_mode: true },
            IpcCommand::Shutdown,
            IpcCommand::ShutdownIfHidden,
        ];
        for c in cmds {
            let line = c.to_json_line();
            assert_eq!(IpcCommand::from_json_line(&line), Some(c));
        }
        assert_eq!(
            IpcCommand::from_json_line(r#"{"op":"open_recycle_bin"}"#),
            Some(IpcCommand::OpenRecycleBin { new_tab: true })
        );
    }

    #[test]
    fn sid_based_pipe_naming_and_owner_only_sddl() {
        let sid = "S-1-5-21-3623811015-3361044348-30300820-1013";
        assert_eq!(
            format_pipe_path("MacTaskMgr", sid),
            format!(r"\\.\pipe\MacDock.MacTaskMgr.{sid}")
        );
        assert_eq!(
            format_pipe_path("MacExplorer", "bad/user\\name"),
            r"\\.\pipe\MacDock.MacExplorer.bad_user_name"
        );
        assert_eq!(
            format_pipe_path("MacDock", ""),
            r"\\.\pipe\MacDock.MacDock.user"
        );

        let live = pipe_path("MacTaskMgr");
        assert!(live.starts_with(r"\\.\pipe\MacDock.MacTaskMgr."));
        if let Some(actual_sid) = current_user_sid_string() {
            assert!(
                live.ends_with(&actual_sid),
                "expected pipe_path ({live}) to use current token SID ({actual_sid})"
            );
        }

        let sddl_me = build_pipe_sddl(Some(sid), Some(IntegrityLevel::Medium));
        assert_eq!(
            sddl_me,
            format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})S:(ML;;NW;;;ME)")
        );
        let sddl_hi = build_pipe_sddl(Some(sid), Some(IntegrityLevel::High));
        assert_eq!(
            sddl_hi,
            format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})S:(ML;;NW;;;HI)")
        );
        let sddl_si = build_pipe_sddl(Some(sid), Some(IntegrityLevel::System));
        assert_eq!(
            sddl_si,
            format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})S:(ML;;NW;;;SI)")
        );
        let sddl_lw = build_pipe_sddl(Some(sid), Some(IntegrityLevel::Low));
        assert_eq!(
            sddl_lw,
            format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})S:(ML;;NW;;;LW)")
        );
        let sddl_dacl = build_pipe_sddl(Some(sid), None);
        assert_eq!(sddl_dacl, format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})"));
        assert_eq!(
            build_pipe_sddl(Some("not-a-sid"), None),
            "D:P(A;;GA;;;SY)(A;;GA;;;OW)"
        );
        // Reject malformed SIDs with extra 'S' or empty dash segments
        for bad_sid in ["S-1-SSSS", "S-1---", "S-1-5-", "S-1-5--18", "S-1-5-21-abc"] {
            assert!(
                !is_valid_sid_literal(bad_sid),
                "expected malformed SID {bad_sid:?} to be rejected"
            );
            assert_eq!(
                build_pipe_sddl(Some(bad_sid), None),
                "D:P(A;;GA;;;SY)(A;;GA;;;OW)"
            );
        }
        assert!(is_valid_sid_literal("S-1-5-18"));
        assert!(is_valid_sid_literal(sid));

        // Verify IntegrityLevel RID mapping
        assert_eq!(IntegrityLevel::from_rid(0x0000), IntegrityLevel::Low);
        assert_eq!(IntegrityLevel::from_rid(0x1000), IntegrityLevel::Low);
        assert_eq!(IntegrityLevel::from_rid(0x2000), IntegrityLevel::Medium);
        assert_eq!(IntegrityLevel::from_rid(0x2100), IntegrityLevel::Medium);
        assert_eq!(IntegrityLevel::from_rid(0x3000), IntegrityLevel::High);
        assert_eq!(IntegrityLevel::from_rid(0x4000), IntegrityLevel::System);

        // Verify peer client identity & UIPI enforcement
        let other_sid = "S-1-5-21-3623811015-3361044348-30300820-1099";
        assert!(is_trusted_peer_identity(
            Some(sid),
            SECURITY_MANDATORY_HIGH_RID,
            Some(sid),
            Some(SECURITY_MANDATORY_HIGH_RID),
        ));
        assert!(is_trusted_peer_identity(
            Some(sid),
            SECURITY_MANDATORY_HIGH_RID,
            Some(SYSTEM_SID),
            Some(SECURITY_MANDATORY_SYSTEM_RID),
        ));
        // Lower-IL client connecting to High-IL server MUST be rejected (UIPI)
        assert!(!is_trusted_peer_identity(
            Some(sid),
            SECURITY_MANDATORY_HIGH_RID,
            Some(sid),
            Some(SECURITY_MANDATORY_MEDIUM_RID),
        ));
        // Different user SID MUST be rejected
        assert!(!is_trusted_peer_identity(
            Some(sid),
            SECURITY_MANDATORY_MEDIUM_RID,
            Some(other_sid),
            Some(SECURITY_MANDATORY_HIGH_RID),
        ));
        // Missing client SID or IL MUST be rejected
        assert!(!is_trusted_peer_identity(
            Some(sid),
            SECURITY_MANDATORY_MEDIUM_RID,
            None,
            Some(SECURITY_MANDATORY_MEDIUM_RID),
        ));
        assert!(!is_trusted_peer_identity(
            Some(sid),
            SECURITY_MANDATORY_MEDIUM_RID,
            Some(sid),
            None,
        ));
    }

    #[test]
    fn create_named_pipe_with_dacl_fails_closed_without_security_descriptor() {
        let wname = wide_z(r"\\.\pipe\MacDock.TestFailClosed");
        let (h, err) = unsafe { create_named_pipe_with_dacl(&wname, None, None) };
        assert_eq!(h, INVALID_HANDLE_VALUE);
        assert_eq!(err, ERROR_ACCESS_DENIED);
    }

    #[test]
    fn chunked_line_accumulator_reassembles_split_messages_and_enforces_cap() {
        let long_path = format!(r"C:\Projects\{}", "segment_".repeat(700)); // > 5600 bytes (> 4096 chunk)
        let cmd1 = IpcCommand::OpenPath {
            path: long_path,
            new_tab: true,
        };
        let cmd2 = IpcCommand::ThemeSync { dark_mode: true };
        let combined = format!("{}{}", cmd1.to_json_line(), cmd2.to_json_line());

        let mut acc = ChunkedLineAccumulator::new(MAX_IPC_MESSAGE_BYTES);
        let mut received = Vec::new();
        for piece in combined.as_bytes().chunks(513) {
            acc.push_chunk(piece, &mut |c| received.push(c));
        }
        acc.finish(&mut |c| received.push(c));
        assert_eq!(received, vec![cmd1, cmd2]);

        // Verify cap enforcement stops accepting bytes past MAX_IPC_MESSAGE_BYTES
        let mut capped = ChunkedLineAccumulator::new(64);
        let mut capped_cmds = Vec::new();
        capped.push_chunk(&[b'a'; 128], &mut |c| capped_cmds.push(c));
        assert!(capped.is_at_limit());
        capped.finish(&mut |c| capped_cmds.push(c));
        assert!(capped_cmds.is_empty());
    }

    #[test]
    fn named_pipe_server_receives_client_commands() {
        let pname = format!(r"\\.\pipe\MacDock.Test.{}", std::process::id());
        let (tx, rx) = mpsc::channel();
        let _srv = PipeServer::start(pname.clone(), move |cmd| {
            let _ = tx.send(cmd);
        });
        std::thread::sleep(std::time::Duration::from_millis(60));
        try_send(
            &pname,
            &IpcCommand::OpenPath {
                path: r"D:\Projects".into(),
                new_tab: false,
            },
            500,
        )
        .expect("send over named pipe");
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("recv command");
        assert_eq!(
            got,
            IpcCommand::OpenPath {
                path: r"D:\Projects".into(),
                new_tab: false,
            }
        );
    }

    #[test]
    fn named_pipe_server_reassembles_multi_chunk_message() {
        let pname = format!(r"\\.\pipe\MacDock.TestChunked.{}", std::process::id());
        let (tx, rx) = mpsc::channel();
        let _srv = PipeServer::start(pname.clone(), move |cmd| {
            let _ = tx.send(cmd);
        });
        std::thread::sleep(std::time::Duration::from_millis(60));

        let large_cmd = IpcCommand::OpenPath {
            path: format!(r"D:\Projects\{}", "nested_dir_".repeat(500)),
            new_tab: true,
        };
        let payload = large_cmd.to_json_line();
        assert!(
            payload.len() > READ_CHUNK_SIZE,
            "test payload must exceed single 4 KB read buffer"
        );

        let wname = wide_z(&pname);
        unsafe {
            let _ = WaitNamedPipeW(PCWSTR(wname.as_ptr()), 500);
            let h = CreateFileW(
                PCWSTR(wname.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(SECURITY_SQOS_PRESENT.0 | SECURITY_ANONYMOUS.0),
                None,
            )
            .expect("open test named pipe");
            for chunk in payload.as_bytes().chunks(777) {
                let mut written = 0u32;
                WriteFile(h, Some(chunk), Some(&mut written), None).expect("write chunk");
                assert_eq!(written as usize, chunk.len());
            }
            let _ = CloseHandle(h);
        }

        let got = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("recv multi-chunk command");
        assert_eq!(got, large_cmd);
    }

    #[test]
    fn pipe_win32_error_mapping_preserves_kind_and_context() {
        let e_denied = pipe_win32_error_to_io(ERROR_ACCESS_DENIED, r"\\.\pipe\Test");
        assert_eq!(e_denied.kind(), io::ErrorKind::PermissionDenied);
        assert!(e_denied.to_string().contains(r"\\.\pipe\Test"));

        let e_busy = pipe_win32_error_to_io(ERROR_PIPE_BUSY, r"\\.\pipe\TestBusy");
        assert_eq!(e_busy.kind(), io::ErrorKind::AddrInUse);

        let e_name = pipe_win32_error_to_io(ERROR_INVALID_NAME, "not_a_pipe");
        assert_eq!(e_name.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn try_start_surfaces_invalid_pipe_name_error_and_reports_listening_on_valid_pipe() {
        let err = PipeServer::try_start("invalid_pipe_without_prefix".into(), |_| {})
            .err()
            .expect("invalid pipe name must fail try_start");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied | io::ErrorKind::Other
            ),
            "unexpected error kind: {err:?}"
        );

        let pname = format!(r"\\.\pipe\MacDock.TestTryStart.{}", std::process::id());
        let srv = PipeServer::try_start(pname, |_| {}).expect("valid pipe should bind");
        assert!(srv.is_listening());
        assert!(srv.last_error().is_none());
    }

    #[test]
    fn accumulator_rejects_oversized_truncated_and_malformed_non_utf8_frames() {
        // 1. Oversized frame split across two chunks MUST discard truncated payload (never execute partial frame)
        let mut acc = ChunkedLineAccumulator::new(32);
        let mut cmds = Vec::new();
        acc.push_chunk(br#"{"op":"ping"}                   "#, &mut |c| cmds.push(c)); // 32 bytes, no '\n'
        assert!(!acc.is_at_limit());
        acc.push_chunk(b"extra", &mut |c| cmds.push(c)); // exceeds 32 bytes -> overflow!
        assert!(acc.is_at_limit());
        acc.finish(&mut |c| cmds.push(c));
        assert!(cmds.is_empty(), "oversized unterminated frame must be discarded");

        // 2. Non-UTF-8 and malformed JSON lines are ignored while neighboring valid lines succeed
        let mut acc2 = ChunkedLineAccumulator::new(4096);
        let mut cmds2 = Vec::new();
        let mut stream = Vec::new();
        stream.extend_from_slice(b"\xff\xfe{\"op\":\"shutdown\"}\n");
        stream.extend_from_slice(b"{{{malformed json\n");
        stream.extend_from_slice(b"12345\n");
        stream.extend_from_slice(br#"{"op":"open_path","path":"C:\\bad\u0000path"}"#);
        stream.push(b'\n');
        stream.extend_from_slice(br#"{"op":"activate"}"#);
        stream.extend_from_slice(b"\r\n");
        stream.extend_from_slice(br#"{"op":"ping"}"#); // valid unterminated final frame within cap
        acc2.push_chunk(&stream, &mut |c| cmds2.push(c));
        acc2.finish(&mut |c| cmds2.push(c));
        assert_eq!(cmds2, vec![IpcCommand::Activate, IpcCommand::Ping]);

        // 3. try_send rejects oversized payloads before touching Win32 named pipe
        let huge = IpcCommand::OpenPath {
            path: "A".repeat(MAX_IPC_MESSAGE_BYTES + 128),
            new_tab: true,
        };
        let err = try_send(r"\\.\pipe\MacDock.NeverOpened", &huge, 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn spawn_failure_closes_stop_event_and_never_panics() {
        let mut closed_handles = Vec::new();
        let fake_event: isize = 0x1234;
        let err = PipeServer::spawn_with_spawner(
            r"\\.\pipe\MacDock.TestSpawnFail".into(),
            |_| {},
            None,
            fake_event,
            |_work| {
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "simulated OS thread exhaustion",
                ))
            },
            |raw| closed_handles.push(raw),
        )
        .err()
        .expect("spawn failure must propagate io::Error");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            closed_handles,
            vec![fake_event],
            "stop_event handle must be closed exactly once on thread spawn failure"
        );

        // Zero stop_event (if CreateEventW itself failed) must not invoke CloseHandle.
        let mut closed_zero = false;
        let err_zero = PipeServer::spawn_with_spawner(
            r"\\.\pipe\MacDock.TestSpawnFailZero".into(),
            |_| {},
            None,
            0,
            |_work| Err(io::Error::other("simulated spawn failure")),
            |_| closed_zero = true,
        )
        .err()
        .expect("spawn failure must propagate io::Error");
        assert!(!closed_zero);

        // Fallback PipeServer produced by `PipeServer::start` on spawn failure is inactive and drop-safe.
        let failed = PipeServer::failed_startup(err_zero);
        assert!(!failed.is_listening());
        assert_eq!(failed.stop_event, 0);
        assert!(failed.worker.is_none());
        assert!(failed
            .last_error()
            .is_some_and(|m| m.contains("simulated spawn failure")));
        drop(failed);
    }
}
