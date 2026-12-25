//! Lightweight on-demand Activity & Windows Memory Takeover Monitor (`flyout::Content`).
//!
//! Zero background memory when closed: samples live CPU, system RAM, MacDock footprint,
//! Windows Shell Takeover status, and top processes strictly while open (every 1.5s).

use std::sync::{mpsc, LazyLock, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::flyout::{white, Cmd, Content, Ui, ACCENT4, WM_FLY_DATA};
use crate::i18n::t;
use crate::win_takeover::{self, SystemSnapshot};

const ID_RECLAIM: u32 = 1;
const ID_TASKMGR: u32 = 2;
const ID_TRIM_BASE: u32 = 200;
const ID_END_BASE: u32 = 400;

const GREEN: (u8, u8, u8, u8) = (0x30, 0xD1, 0x58, 255);
const AMBER: (u8, u8, u8, u8) = (0xFF, 0x9F, 0x0A, 255);
const RED: (u8, u8, u8, u8) = (0xFF, 0x45, 0x3A, 255);

fn is_protected_process(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "system"
            | "smss.exe"
            | "csrss.exe"
            | "wininit.exe"
            | "services.exe"
            | "lsass.exe"
            | "winlogon.exe"
            | "dwm.exe"
            | "explorer.exe"
            | "macdock.exe"
            | "svchost.exe"
            | "memory compression"
    )
}

static LAST_SNAP: LazyLock<Mutex<Option<SystemSnapshot>>> = LazyLock::new(|| Mutex::new(None));

enum SysMonJob {
    Refresh { hwnd: isize, reply: mpsc::Sender<(SystemSnapshot, Option<String>)> },
    Reclaim { hwnd: isize, reply: mpsc::Sender<(SystemSnapshot, Option<String>)> },
    Trim { pid: u32, name: String, hwnd: isize, reply: mpsc::Sender<(SystemSnapshot, Option<String>)> },
    End { pid: u32, name: String, hwnd: isize, reply: mpsc::Sender<(SystemSnapshot, Option<String>)> },
}

fn sysmon_worker() -> &'static mpsc::SyncSender<SysMonJob> {
    static TX: LazyLock<mpsc::SyncSender<SysMonJob>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<SysMonJob>(4);
        let _ = std::thread::Builder::new().name("sysmon-snap".into()).spawn(move || {
            while let Ok(job) = rx.recv() {
                let (hwnd, reply, notice) = match job {
                    SysMonJob::Refresh { hwnd, reply } => (hwnd, reply, None),
                    SysMonJob::Reclaim { hwnd, reply } => {
                        let saved = win_takeover::reclaim_now();
                        let msg = format!("{}: +{:.1} MB", t("Reclaimed"), saved as f64 / (1024.0 * 1024.0));
                        (hwnd, reply, Some(msg))
                    }
                    SysMonJob::Trim { pid, name, hwnd, reply } => {
                        let msg = win_takeover::trim_pid(pid).then(|| format!("{} {}", t("Trimmed"), name));
                        (hwnd, reply, msg)
                    }
                    SysMonJob::End { pid, name, hwnd, reply } => {
                        let msg = (!is_protected_process(&name) && win_takeover::terminate_pid(pid))
                            .then(|| format!("{} {}", t("Ended"), name));
                        (hwnd, reply, msg)
                    }
                };
                let snap = win_takeover::system_snapshot();
                if let Ok(mut g) = LAST_SNAP.lock() {
                    *g = Some(snap.clone());
                }
                let _ = reply.send((snap, notice));
                if hwnd != 0 {
                    unsafe {
                        let _ = PostMessageW(HWND(hwnd as *mut _), WM_FLY_DATA, WPARAM(0), LPARAM(0));
                    }
                }
            }
        });
        tx
    });
    &TX
}

pub struct SysMonFlyout {
    snap: SystemSnapshot,
    notice: Option<String>,
    hwnd: isize,
    tx: mpsc::Sender<(SystemSnapshot, Option<String>)>,
    rx: mpsc::Receiver<(SystemSnapshot, Option<String>)>,
    in_flight: bool,
}

impl SysMonFlyout {
    /// Non-blocking constructor for live UI: renders the last cached snapshot immediately and
    /// refreshes off the UI thread once `opened(hwnd)` fires.
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let snap = LAST_SNAP.lock().ok().and_then(|g| g.clone()).unwrap_or_default();
        Self { snap, notice: None, hwnd: 0, tx, rx, in_flight: false }
    }

    /// Synchronous snapshot constructor for headless `--verify-surfaces` sampling.
    pub fn new_sync() -> Self {
        let (tx, rx) = mpsc::channel();
        let snap = win_takeover::system_snapshot();
        Self { snap, notice: None, hwnd: 0, tx, rx, in_flight: false }
    }

    fn request_refresh(&mut self) {
        if self.in_flight || self.hwnd == 0 {
            return;
        }
        if sysmon_worker()
            .try_send(SysMonJob::Refresh { hwnd: self.hwnd, reply: self.tx.clone() })
            .is_ok()
        {
            self.in_flight = true;
        }
    }
}

impl Content for SysMonFlyout {
    fn width(&self) -> f32 {
        500.0
    }

    fn redraw_on_move(&self) -> bool {
        false
    }

    fn period_ms(&self) -> u32 {
        1500
    }

    fn opened(&mut self, hwnd: isize) {
        self.hwnd = hwnd;
        self.request_refresh();
    }

    fn tick(&mut self) {
        self.request_refresh();
    }

    fn needs_redraw_on_tick(&self) -> bool {
        false
    }

    fn data(&mut self) {
        while let Ok((snap, notice)) = self.rx.try_recv() {
            self.snap = snap;
            if let Some(msg) = notice {
                self.notice = Some(msg);
            }
            self.in_flight = false;
        }
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        let w = ui.w;
        let mut y = 2.0;

        // Title + live takeover status pill
        ui.text(2.0, y, t("Activity & Memory Monitor"), 14.5, 600, white(245), w - 120.0);
        let status_txt = if self.snap.guardian_enabled && self.snap.hotkeys_enabled {
            t("Takeover Active")
        } else if self.snap.guardian_enabled || self.snap.hotkeys_enabled {
            t("Partial Takeover")
        } else {
            t("Takeover Off")
        };
        let sw = ui.text_w(status_txt, 10.5, 600);
        let pill_w = sw + 16.0;
        let pill_col = if self.snap.guardian_enabled && self.snap.hotkeys_enabled {
            (0x30, 0xD1, 0x58, 52)
        } else {
            white(22)
        };
        let txt_col = if self.snap.guardian_enabled && self.snap.hotkeys_enabled {
            GREEN
        } else {
            white(180)
        };
        ui.fill(w - pill_w, y - 1.0, pill_w, 20.0, 10.0, pill_col);
        ui.text(w - pill_w + 8.0, y + 3.0, status_txt, 10.5, 600, txt_col, sw + 4.0);
        y += 28.0;

        // 2x2 live metric cards
        let gap = 8.0;
        let card_w = (w - gap) * 0.5;
        let card_h = 56.0;

        // Card 1: CPU
        let x0 = 0.0;
        let x1 = card_w + gap;
        ui.fill(x0, y, card_w, card_h, 10.0, white(14));
        ui.text(x0 + 11.0, y + 8.0, t("CPU"), 11.0, 500, white(155), card_w - 60.0);
        let cpu_str = format!("{:.0}%", self.snap.cpu_percent);
        let cw = ui.text_w(&cpu_str, 14.0, 600);
        ui.text(x0 + card_w - cw - 11.0, y + 6.0, &cpu_str, 14.0, 600, white(245), 50.0);
        ui.fill(x0 + 11.0, y + 36.0, card_w - 22.0, 6.0, 3.0, white(32));
        let cpu_frac = (self.snap.cpu_percent / 100.0).clamp(0.0, 1.0);
        let cpu_col = if cpu_frac > 0.8 { RED } else if cpu_frac > 0.5 { AMBER } else { ACCENT4 };
        ui.fill(x0 + 11.0, y + 36.0, ((card_w - 22.0) * cpu_frac).max(6.0), 6.0, 3.0, cpu_col);

        // Card 2: System RAM
        ui.fill(x1, y, card_w, card_h, 10.0, white(14));
        ui.text(x1 + 11.0, y + 8.0, t("System Memory"), 11.0, 500, white(155), card_w - 60.0);
        let ram_pct_str = format!("{}%", self.snap.ram_percent);
        let rw = ui.text_w(&ram_pct_str, 14.0, 600);
        ui.text(x1 + card_w - rw - 11.0, y + 6.0, &ram_pct_str, 14.0, 600, white(245), 50.0);
        let ram_sub = format!("{:.1} / {:.1} GB", self.snap.ram_used_gb, self.snap.ram_total_gb);
        ui.text(x1 + 11.0, y + 22.0, &ram_sub, 10.5, 400, white(155), card_w - 22.0);
        ui.fill(x1 + 11.0, y + 40.0, card_w - 22.0, 5.0, 2.5, white(32));
        let ram_frac = (self.snap.ram_percent as f32 / 100.0).clamp(0.0, 1.0);
        let ram_col = if ram_frac > 0.85 { RED } else if ram_frac > 0.65 { AMBER } else { GREEN };
        ui.fill(x1 + 11.0, y + 40.0, ((card_w - 22.0) * ram_frac).max(5.0), 5.0, 2.5, ram_col);
        y += card_h + gap;

        // Card 3: MacDock + Explorer footprint
        ui.fill(x0, y, card_w, card_h, 10.0, white(14));
        ui.text(x0 + 11.0, y + 8.0, t("MacDock Footprint"), 11.0, 500, white(155), card_w - 22.0);
        let self_str = format!("{:.1} MB", self.snap.self_ram_mb);
        ui.text(x0 + 11.0, y + 25.0, &self_str, 15.0, 600, GREEN, card_w - 22.0);
        let exp_str = crate::i18n::fmt!("Explorer: {:.0} MB", "资源管理器: {:.0} MB", self.snap.explorer_ram_mb);
        ui.text(x0 + 11.0, y + 42.0, &exp_str, 10.0, 400, white(135), card_w - 22.0);

        // Card 4: Reclaimed Windows Shell RAM
        ui.fill(x1, y, card_w, card_h, 10.0, (0x30, 0xD1, 0x58, 28));
        ui.text(x1 + 11.0, y + 8.0, t("Reclaimed from Win Shell"), 11.0, 500, white(185), card_w - 22.0);
        let rec_str = format!("+{:.1} MB", self.snap.reclaimed_mb);
        ui.text(x1 + 11.0, y + 25.0, &rec_str, 15.0, 600, GREEN, card_w - 22.0);
        let stat_str = crate::i18n::fmt!(
            "{} hosts · {} trims",
            "已回收 {} 个宿主 · 整理 {} 次",
            self.snap.host_kills,
            self.snap.ws_trims
        );
        ui.text(x1 + 11.0, y + 42.0, &stat_str, 10.0, 400, white(150), card_w - 22.0);
        y += card_h + 12.0;

        // Action Buttons
        let btn_w = (w - gap) * 0.5;
        let rec_hot = ui.hit(ID_RECLAIM, x0, y, btn_w, 30.0);
        ui.fill(
            x0,
            y,
            btn_w,
            30.0,
            8.0,
            if rec_hot { (10, 148, 255, 220) } else { (10, 132, 255, 175) },
        );
        let rl = t("Reclaim & Trim RAM");
        let rlw = ui.text_w(rl, 12.0, 600);
        ui.text(x0 + (btn_w - rlw) * 0.5, y + 7.0, rl, 12.0, 600, white(255), btn_w - 12.0);

        let tm_hot = ui.hit(ID_TASKMGR, x1, y, btn_w, 30.0);
        ui.fill(x1, y, btn_w, 30.0, 8.0, white(if tm_hot { 32 } else { 18 }));
        let tl = t("Open Task Manager");
        let tlw = ui.text_w(tl, 12.0, 500);
        ui.text(x1 + (btn_w - tlw) * 0.5, y + 7.0, tl, 12.0, 500, white(235), btn_w - 12.0);
        y += 38.0;

        if let Some(msg) = &self.notice {
            ui.text(2.0, y, msg, 11.0, 500, GREEN, w - 4.0);
            y += 18.0;
        }

        // Section: Windows Shell Takeover Status
        ui.text(2.0, y, t("Windows Shell Takeover"), 11.5, 600, white(155), w - 4.0);
        y += 20.0;
        for h in &self.snap.hosts {
            ui.fill(0.0, y, w, 26.0, 7.0, white(10));
            ui.text(8.0, y + 5.0, h.name, 11.5, 500, white(235), 175.0);
            ui.text(186.0, y + 6.0, t(h.role), 10.5, 400, white(140), 150.0);
            let (badge, col) = if h.running {
                (format!("{:.0} MB", h.working_set_mb), AMBER)
            } else {
                (t("0 MB").to_string(), GREEN)
            };
            let bw = ui.text_w(&badge, 11.0, 600);
            ui.text(w - 8.0 - bw, y + 5.5, &badge, 11.0, 600, col, 90.0);
            y += 30.0;
        }
        y += 6.0;

        // Section: Top Memory Processes
        ui.text(2.0, y, t("Top Memory Processes"), 11.5, 600, white(155), w - 4.0);
        y += 20.0;

        for (i, p) in self.snap.top_procs.iter().take(7).enumerate() {
            ui.fill(0.0, y, w, 28.0, 7.0, white(10));
            ui.text(8.0, y + 6.0, &p.name, 12.0, 500, white(236), 195.0);
            let mb = format!("{:.0} MB", p.working_set_mb);
            let mbw = ui.text_w(&mb, 11.5, 500);
            ui.text(w - 118.0 - mbw, y + 6.5, &mb, 11.5, 500, white(190), 70.0);

            // Inline Trim button
            let trim_id = ID_TRIM_BASE + i as u32;
            let tx = w - 106.0;
            let thot = ui.hit(trim_id, tx, y + 4.0, 48.0, 20.0);
            ui.fill(tx, y + 4.0, 48.0, 20.0, 5.0, white(if thot { 36 } else { 18 }));
            let trl = t("Trim");
            let trw = ui.text_w(trl, 10.5, 500);
            ui.text(tx + (48.0 - trw) * 0.5, y + 7.0, trl, 10.5, 500, white(230), 44.0);

            // Inline End button (disabled for critical OS processes)
            if !is_protected_process(&p.name) {
                let end_id = ID_END_BASE + i as u32;
                let ex = w - 52.0;
                let ehot = ui.hit(end_id, ex, y + 4.0, 44.0, 20.0);
                ui.fill(
                    ex,
                    y + 4.0,
                    44.0,
                    20.0,
                    5.0,
                    if ehot { (255, 69, 58, 185) } else { (255, 69, 58, 70) },
                );
                let el = t("End");
                let ew = ui.text_w(el, 10.5, 500);
                ui.text(ex + (44.0 - ew) * 0.5, y + 7.0, el, 10.5, 500, white(245), 40.0);
            }
            y += 32.0;
        }

        y + 8.0
    }

    fn click(&mut self, id: u32, _fx: f32) -> Cmd {
        if id == ID_RECLAIM {
            let _ = sysmon_worker().try_send(SysMonJob::Reclaim {
                hwnd: self.hwnd,
                reply: self.tx.clone(),
            });
            self.in_flight = true;
            return Cmd::None;
        }
        if id == ID_TASKMGR {
            return Cmd::Launch("taskmgr.exe".into());
        }
        if id >= ID_END_BASE {
            let idx = (id - ID_END_BASE) as usize;
            if let Some(p) = self.snap.top_procs.get(idx) {
                if !is_protected_process(&p.name) {
                    let _ = sysmon_worker().try_send(SysMonJob::End {
                        pid: p.pid,
                        name: p.name.clone(),
                        hwnd: self.hwnd,
                        reply: self.tx.clone(),
                    });
                    self.in_flight = true;
                }
            }
            return Cmd::None;
        }
        if id >= ID_TRIM_BASE {
            let idx = (id - ID_TRIM_BASE) as usize;
            if let Some(p) = self.snap.top_procs.get(idx) {
                let _ = sysmon_worker().try_send(SysMonJob::Trim {
                    pid: p.pid,
                    name: p.name.clone(),
                    hwnd: self.hwnd,
                    reply: self.tx.clone(),
                });
                self.in_flight = true;
            }
            return Cmd::None;
        }
        Cmd::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_process_guard_and_nonblocking_init() {
        assert!(is_protected_process("explorer.exe"));
        assert!(is_protected_process("DWM.EXE"));
        assert!(is_protected_process("macdock.exe"));
        assert!(is_protected_process("csrss.exe"));
        assert!(!is_protected_process("notepad.exe"));
        assert!(!is_protected_process("chrome.exe"));

        // Non-blocking constructor never blocks and starts clean
        let fly = SysMonFlyout::new();
        assert!(!fly.needs_redraw_on_tick());
        assert_eq!(fly.period_ms(), 1500);

        // Synchronous snapshot reports valid total RAM
        let sync = SysMonFlyout::new_sync();
        assert!(sync.snap.ram_total_gb > 0.5);
    }
}
