//! Offscreen GPU sample orchestrator for `--verify-surfaces` (`src/samples.rs`).
//!
//! Lives outside `flyout.rs` so the generic Flyout framework never has cyclic dependencies on
//! concrete panel modules (`fly_cc`, `apps`, `spotlight`, `badges`, `clipboard`, `fly_sysmon`,
//! `fly_tray`, `fly_settings`).

use std::path::Path;

use crate::flyout::{render_content_sample, Content};
use crate::gpu_ui::SurfaceTelemetry;

/// Render representative offscreen GPU frames for all Flyout surfaces and write PNGs to `out_dir`.
pub fn render_flyout_samples(out_dir: &Path) -> Result<Vec<(String, SurfaceTelemetry)>, String> {
    let _ = std::fs::create_dir_all(out_dir);
    let motion = false;
    let mut out = Vec::new();

    let mut cc = crate::fly_cc::ControlCenter::new();
    out.push(render_content_sample("ControlCenter", &mut cc, true, out_dir)?);
    cc.seed_wifi_preview();
    out.push(render_content_sample("ControlCenterWifi", &mut cc, true, out_dir)?);

    let mut apps = crate::apps::Apps::new(motion);
    out.push(render_content_sample("Launchpad", &mut apps, false, out_dir)?);

    let mut spot = crate::spotlight::Spotlight::new(motion);
    spot.char('2');
    spot.char('+');
    spot.char('3');
    out.push(render_content_sample("Spotlight", &mut spot, false, out_dir)?);

    let mut notices = crate::badges::Center::new();
    out.push(render_content_sample("Notifications", &mut notices, true, out_dir)?);

    let mut clip = crate::clipboard::ClipboardFlyout::new();
    out.push(render_content_sample("Clipboard", &mut clip, false, out_dir)?);

    let mut sysmon = crate::fly_sysmon::SysMonFlyout::new_sync();
    out.push(render_content_sample("SysMon", &mut sysmon, false, out_dir)?);

    let mut tray = crate::fly_tray::TrayFly::new();
    out.push(render_content_sample("Tray", &mut tray, true, out_dir)?);

    let mut settings = crate::fly_settings::Settings::new(crate::config::Config::load(), [true, true]);
    out.push(render_content_sample("Settings", &mut settings, false, out_dir)?);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flyout_offscreen_samples_render_all_surfaces_on_gpu() {
        let dir = std::env::temp_dir().join(format!("macdock_flyout_samples_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let results = render_flyout_samples(&dir).expect("render_flyout_samples");
        let expected = [
            "ControlCenter",
            "ControlCenterWifi",
            "Launchpad",
            "Spotlight",
            "Notifications",
            "Clipboard",
            "SysMon",
            "Tray",
            "Settings",
        ];
        for name in expected {
            let found = results
                .iter()
                .find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(found.1.backend, "d3d11_dcomp");
            assert!(found.1.frames_presented >= 1);
            assert!(dir.join(format!("{name}.png")).is_file(), "missing PNG for {name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
