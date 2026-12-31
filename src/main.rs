#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod core;
mod display;
mod draw;
mod glass_pass;
mod hotkeys;
mod ime;
mod notify_cal;
mod shell;
mod sysctl;
mod taskbar;
mod tray;
mod ui;
mod wallpaper;

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{App, Application};
use gpui_platform_windows::WindowsPlatform;
use windows::core::w;
use windows::Win32::Foundation::{LPARAM, SYSTEMTIME, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsWindow, PostMessageW, WM_CLOSE};

fn run_smoke_test() -> i32 {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    let result = (|| -> Result<(), String> {
        let st = core::CoreState::new(true);
        let mon = st.display.rect;
        let dpi = st.display.scale;
        let exp_right = mon.right - (core::RIGHT_GAP_DIP * dpi).round() as i32;
        let exp_bottom = mon.bottom - (core::BOTTOM_GAP_DIP * dpi).round() as i32;
        if st.geom.tray_rect.right != exp_right || st.geom.tray_rect.bottom != exp_bottom {
            return Err("Right-corner capsule anchor mismatch".into());
        }
        // Verify Pass-0 GlassPassHandle builds cleanly with Variant-A PlateParams
        let pad = (core::SHADOW_PAD_DIP * dpi).round();
        let plate = glass_pass::PlateParams::styled(
            [pad, pad],
            [
                (st.geom.dock_rect.right - st.geom.dock_rect.left) as f32,
                (st.geom.dock_rect.bottom - st.geom.dock_rect.top) as f32,
            ],
            st.geom.plate_radius_px,
            dpi,
            st.is_dark_glass(),
            false,
            st.cfg.glass,
            [0.0, 0.0],
            0.0,
        );
        let pass = glass_pass::GlassPassHandle::new(glass_pass::GlassFrameSpec {
            win_origin: (st.geom.dock_rect.left, st.geom.dock_rect.top),
            plates: vec![plate],
            backdrop: st.backdrop.clone(),
        });
        let _hook = pass.make_hook();

        // Verify GPUI Windows headless platform initializes cleanly
        let _platform = WindowsPlatform::new(true).map_err(|e| format!("WindowsPlatform::new(true) failed: {e}"))?;

        let notices = notify_cal::load_notifications();
        let st_now: SYSTEMTIME = unsafe { GetLocalTime() };
        let lunar_now = notify_cal::lunar_label(st_now.wYear as i32, st_now.wMonth as u32, st_now.wDay as u32);
        let live_bright = sysctl::read_brightness();
        let wifi_nets = sysctl::scan_wifi_networks(false);
        let bt_devs = sysctl::list_bluetooth_devices();
        let names: Vec<String> = st
            .items
            .iter()
            .map(|i| format!("{}({}{})", i.name, if i.pinned { "P" } else { "R" }, i.windows.len()))
            .collect();
        println!(
            "SMOKE_OK engine=gpui-0.3+glass-pass0 dpi={:.2} mon={}x{} dock_items={} icon_dip={:.1} items=[{}] tray_rect=({},{},{},{}) ime={} vol={:.0}% bright={:?} wifi_nets={} bt_devs={} notices={} lunar={}",
            dpi,
            st.display.width_px(),
            st.display.height_px(),
            st.items.len(),
            st.geom.icon_dip,
            names.join(", "),
            st.geom.tray_rect.left,
            st.geom.tray_rect.top,
            st.geom.tray_rect.right,
            st.geom.tray_rect.bottom,
            st.ime_state.label(),
            st.sys_state.volume * 100.0,
            live_bright,
            wifi_nets.len(),
            bt_devs.len(),
            notices.len(),
            lunar_now,
        );
        Ok(())
    })();
    if com_ok {
        unsafe {
            CoUninitialize();
        }
    }
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("SMOKE_FAIL: {e}");
            1
        }
    }
}

fn quit_running_instance() -> bool {
    unsafe {
        let Ok(hwnd) = FindWindowW(w!("WinBarACtrl"), None) else {
            return false;
        };
        if hwnd.0.is_null() {
            return false;
        }
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline {
            if !IsWindow(Some(hwnd)).as_bool() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        !IsWindow(Some(hwnd)).as_bool()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--portable") {
        config::enable_portable_mode();
    }
    if args.iter().any(|a| a == "--quit") {
        let stopped = quit_running_instance();
        println!("WinBarA: quit signal sent (stopped={stopped}).");
        return;
    }
    if args.iter().any(|a| a == "--autostart-on") {
        let ok = config::set_autostart_enabled(true);
        println!("WinBarA: autostart enabled={ok}.");
        return;
    }
    if args.iter().any(|a| a == "--autostart-off") {
        let ok = config::set_autostart_enabled(false);
        println!("WinBarA: autostart disabled={ok}.");
        return;
    }
    if args.iter().any(|a| a == "--restore") {
        let _ = quit_running_instance();
        notify_cal::restore_focus_dnd_on_exit();
        tray::restore_on_panic();
        taskbar::restore(true);
        tray::notify_taskbar_restored();
        println!("WinBarA: native Windows taskbar restored.");
        return;
    }
    if args.iter().any(|a| a == "--smoke-test") {
        std::process::exit(run_smoke_test());
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        notify_cal::restore_focus_dnd_on_exit();
        tray::restore_on_panic();
        taskbar::restore(false);
        prev_hook(info);
    }));

    let _mutex = unsafe { CreateMutexW(None, false, w!("Local\\WinBarA_BalancedLiquidGlass_Mutex")) };
    if unsafe { windows::Win32::Foundation::GetLastError() }
        == windows::Win32::Foundation::ERROR_ALREADY_EXISTS
    {
        return;
    }

    let platform = match WindowsPlatform::new(false) {
        Ok(p) => Rc::new(p),
        Err(e) => {
            eprintln!("MacDock GPUI WindowsPlatform init error: {e}");
            notify_cal::restore_focus_dnd_on_exit();
            taskbar::restore(false);
            return;
        }
    };

    Application::with_platform(platform).run(|cx: &mut App| {
        ui::WorkspaceState::bootstrap(cx);
    });

    notify_cal::restore_focus_dnd_on_exit();
    tray::stop();
    taskbar::restore(false);
}
