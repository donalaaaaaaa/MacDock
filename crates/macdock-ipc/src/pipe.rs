//! Single-instance Win32 Named Pipe IPC for MacDock, MacTaskMgr, and MacExplorer.

use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_ANONYMOUS,
    SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
};

#[derive(Clone, Debug, PartialEq)]
pub enum IpcCommand {
    Ping,
    Activate,
    OpenPath { path: String, new_tab: bool },
    ThemeSync { dark_mode: bool },
    Shutdown,
}

impl IpcCommand {
    pub fn to_json_line(&self) -> String {
        let val = match self {
            Self::Ping => serde_json::json!({ "op": "ping" }),
            Self::Activate => serde_json::json!({ "op": "activate" }),
            Self::OpenPath { path, new_tab } => {
                serde_json::json!({ "op": "open_path", "path": path, "new_tab": new_tab })
            }
            Self::ThemeSync { dark_mode } => serde_json::json!({ "op": "theme_sync", "dark_mode": dark_mode }),
            Self::Shutdown => serde_json::json!({ "op": "shutdown" }),
        };
        format!("{val}\n")
    }

    pub fn from_json_line(line: &str) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        match v.get("op")?.as_str()? {
            "ping" => Some(Self::Ping),
            "activate" => Some(Self::Activate),
            "open_path" => Some(Self::OpenPath {
                path: v.get("path")?.as_str()?.to_string(),
                new_tab: v.get("new_tab").and_then(|b| b.as_bool()).unwrap_or(true),
            }),
            "theme_sync" => Some(Self::ThemeSync {
                dark_mode: v.get("dark_mode").and_then(|b| b.as_bool()).unwrap_or(false),
            }),
            "shutdown" => Some(Self::Shutdown),
            _ => None,
        }
    }
}

/// Build a user-scoped Win32 Named Pipe path (e.g. `\\.\pipe\MacDock.MacTaskMgr.<user>`).
pub fn pipe_path(app_id: &str) -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    let clean_user: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!(r"\\.\pipe\MacDock.{app_id}.{clean_user}")
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Attempt to send one JSON command to an already-running instance via Named Pipe.
pub fn try_send(pipe_name: &str, cmd: &IpcCommand, timeout_ms: u32) -> io::Result<()> {
    let wname = wide_z(pipe_name);
    let payload = cmd.to_json_line();
    unsafe {
        let _ = WaitNamedPipeW(PCWSTR(wname.as_ptr()), timeout_ms);
        let h = CreateFileW(
            PCWSTR(wname.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            // Prevent a rogue pipe server from impersonating an elevated client.
            FILE_FLAGS_AND_ATTRIBUTES(SECURITY_SQOS_PRESENT.0 | SECURITY_ANONYMOUS.0),
            None,
        )
        .map_err(|e| io::Error::new(io::ErrorKind::NotConnected, e.to_string()))?;
        let mut written = 0u32;
        let res = WriteFile(h, Some(payload.as_bytes()), Some(&mut written), None);
        let _ = CloseHandle(h);
        res.map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))
    }
}

pub struct PipeServer {
    stop: Arc<AtomicBool>,
    stop_event: isize,
    worker: Option<JoinHandle<()>>,
}

impl PipeServer {
    /// Start a background Named Pipe listener delivering parsed `IpcCommand`s to `handler`.
    /// Uses `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`, and overlapped I/O
    /// paired with a dedicated stop event so shutdown never races or deadlocks.
    pub fn start<F>(pipe_name: String, mut handler: F) -> Self
    where
        F: FnMut(IpcCommand) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let stop_event = unsafe { CreateEventW(None, true, false, None) }
            .map(|h| h.0 as isize)
            .unwrap_or(0);
        let name_bg = pipe_name;
        let worker = thread::spawn(move || unsafe {
            let wname = wide_z(&name_bg);
            let stop_h = HANDLE(stop_event as *mut c_void);
            let Ok(io_ev) = CreateEventW(None, true, false, None) else {
                return;
            };
            // Hold a single exclusive pipe instance across the server's lifetime to close
            // any squatting window between client connections.
            let h: HANDLE = CreateNamedPipeW(
                PCWSTR(wname.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                None,
            );
            if h == INVALID_HANDLE_VALUE || h.0.is_null() {
                let _ = CloseHandle(io_ev);
                return;
            }

            while !stop_bg.load(Ordering::Acquire) {
                let _ = ResetEvent(io_ev);
                let mut conn_ov = OVERLAPPED {
                    hEvent: io_ev,
                    ..Default::default()
                };
                let connected = match ConnectNamedPipe(h, Some(&mut conn_ov)) {
                    Ok(()) => true,
                    Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                        let handles = [stop_h, io_ev];
                        let wait = if !stop_h.0.is_null() {
                            WaitForMultipleObjects(&handles, false, INFINITE)
                        } else {
                            WaitForMultipleObjects(&[io_ev], false, INFINITE)
                        };
                        if (!stop_h.0.is_null() && wait == WAIT_OBJECT_0)
                            || stop_bg.load(Ordering::Acquire)
                        {
                            let _ = CancelIoEx(h, Some(&conn_ov));
                            let mut ignored = 0u32;
                            let _ = GetOverlappedResult(h, &conn_ov, &mut ignored, true);
                            break;
                        }
                        let mut ignored = 0u32;
                        GetOverlappedResult(h, &conn_ov, &mut ignored, false).is_ok()
                    }
                    Err(_) => false,
                };

                if connected && !stop_bg.load(Ordering::Acquire) {
                    let _ = ResetEvent(io_ev);
                    let mut buf = [0u8; 4096];
                    let mut read_ov = OVERLAPPED {
                        hEvent: io_ev,
                        ..Default::default()
                    };
                    let mut n = 0u32;
                    let read_ok = match ReadFile(h, Some(&mut buf), None, Some(&mut read_ov)) {
                        Ok(()) => GetOverlappedResult(h, &read_ov, &mut n, false).is_ok(),
                        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                            let handles = [stop_h, io_ev];
                            let wait = if !stop_h.0.is_null() {
                                WaitForMultipleObjects(&handles, false, 2000)
                            } else {
                                WaitForMultipleObjects(&[io_ev], false, 2000)
                            };
                            if (!stop_h.0.is_null() && wait == WAIT_OBJECT_0)
                                || stop_bg.load(Ordering::Acquire)
                            {
                                let _ = CancelIoEx(h, Some(&read_ov));
                                let mut ignored = 0u32;
                                let _ = GetOverlappedResult(h, &read_ov, &mut ignored, true);
                                let _ = DisconnectNamedPipe(h);
                                break;
                            }
                            if GetOverlappedResult(h, &read_ov, &mut n, false).is_ok() {
                                true
                            } else {
                                let _ = CancelIoEx(h, Some(&read_ov));
                                let mut ignored = 0u32;
                                let _ = GetOverlappedResult(h, &read_ov, &mut ignored, true);
                                false
                            }
                        }
                        Err(_) => false,
                    };
                    if read_ok && n > 0 {
                        if let Ok(text) = std::str::from_utf8(&buf[..n as usize]) {
                            for line in text.lines() {
                                if let Some(cmd) = IpcCommand::from_json_line(line) {
                                    handler(cmd);
                                }
                            }
                        }
                    }
                }
                let _ = DisconnectNamedPipe(h);
            }

            let _ = CloseHandle(h);
            let _ = CloseHandle(io_ev);
        });
        Self {
            stop,
            stop_event,
            worker: Some(worker),
        }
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
            IpcCommand::ThemeSync { dark_mode: true },
            IpcCommand::Shutdown,
        ];
        for c in cmds {
            let line = c.to_json_line();
            assert_eq!(IpcCommand::from_json_line(&line), Some(c));
        }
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
        let got = rx.recv_timeout(std::time::Duration::from_secs(2)).expect("recv command");
        assert_eq!(
            got,
            IpcCommand::OpenPath {
                path: r"D:\Projects".into(),
                new_tab: false,
            }
        );
    }
}
