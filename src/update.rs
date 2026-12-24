//! The helper owns its own UI thread, outlives this executable during replacement,
//! and can only ask the normal message loop to quit after user confirmation.
use std::{
    io::{BufRead, BufReader},
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
    time::Duration,
};
use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT},
};

// Public fork tags are independent of the upstream Cargo package version.
pub const VERSION: &str = "v49.8";
const HELPER: &str = concat!(
    include_str!("update/package.ps1"), "\n",
    include_str!("update/window.ps1"), "\n",
    include_str!("update/run.ps1")
);
static MAIN: AtomicU32 = AtomicU32::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);

pub fn start(enabled: bool) {
    MAIN.store(unsafe { GetCurrentThreadId() }, SeqCst);
    ENABLED.store(enabled, SeqCst);
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        loop {
            if ENABLED.load(SeqCst) { check(false); }
            std::thread::sleep(Duration::from_secs(6 * 3600));
        }
    });
}

pub fn enable(on: bool) {
    if !ENABLED.swap(on, SeqCst) && on {
        check(true);
    }
}

fn helper() -> std::io::Result<Command> {
    let root = std::env::var_os("SystemRoot").ok_or(std::io::ErrorKind::NotFound)?;
    let sys = std::path::PathBuf::from(root).join("System32");
    let mut cmd = Command::new(sys.join(r"WindowsPowerShell\v1.0\powershell.exe"));
    cmd.current_dir(sys)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW, WPF supplies the UI
        .args(["-NoLogo","-NoProfile","-NonInteractive","-STA","-Command"]);
    Ok(cmd)
}

fn run(manual: bool) -> std::io::Result<()> {
    let mut child = helper()?
        .env("MD_EXE", std::env::current_exe()?)
        .env("MD_PARENT", std::process::id().to_string())
        .env("MD_VERSION", VERSION)
        .env("MD_MANUAL", if manual {"1"} else {"0"})
        .env("MD_ZH", if crate::i18n::lang()==crate::i18n::Lang::ZhCn {"1"} else {"0"})
        .env("MD_STATE", crate::config::dir())
        .arg(HELPER)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        if line? == "MD_READY" {
            unsafe {
                let _ = PostThreadMessageW(MAIN.load(SeqCst), WM_QUIT, WPARAM(0), LPARAM(0));
            }
            break;
        }
    }
    if !child.wait()?.success() { return Err(std::io::ErrorKind::Other.into()); }
    Ok(())
}

pub fn check(manual: bool) {
    if BUSY.swap(true, SeqCst) {return;}
    std::thread::spawn(move || {
        if run(manual).is_err() && manual {
            use windows::Win32::UI::WindowsAndMessaging::*;
            let msg=crate::i18n::fmt!("Cannot open the updater. See github.com/Yuniuy/MacDock/releases", "更新窗口无法打开，请访问 github.com/Yuniuy/MacDock/releases");
            let wide=crate::shell::wide(&msg);
            unsafe { MessageBoxW(windows::Win32::Foundation::HWND::default(),windows::core::PCWSTR(wide.as_ptr()),windows::core::w!("MacDock"),MB_OK|MB_ICONWARNING); }
        }
        BUSY.store(false,SeqCst);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_helper_works_in_windows_powershell() {
        // Use the exact same quoting/command length as shipping. No UI or network.
        let script = format!("{}\n{}", HELPER.split("# START UPDATER").next().unwrap(), include_str!("update/test.ps1"));
        assert!(HELPER.encode_utf16().count()<30000);
        let out=helper().unwrap().arg(script).output().unwrap();
        assert!(out.status.success(), "{}",String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("TEST_OK"));
    }
}
