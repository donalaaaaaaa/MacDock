//! Safe-Mode detection (`SM_CLEANBOOT`) and persistent crash-loop `BootGuard` (`boot_guard.json`).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CLEANBOOT};

/// Returns `true` when Windows booted in Safe Mode (`SM_CLEANBOOT != 0`).
/// Shell utilities MUST skip hooking / taskbar hiding and restore native shell in Safe Mode.
pub fn is_safe_mode() -> bool {
    unsafe { GetSystemMetrics(SM_CLEANBOOT) != 0 }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootDecision {
    Proceed,
    /// `recent_failures` consecutive unclean startups occurred within `window_secs` — trigger automatic rollback.
    CrashLoopRollback { recent_failures: usize },
}

pub struct BootGuard {
    path: PathBuf,
    window_secs: u64,
    max_failures: usize,
    marked_healthy: bool,
}

impl BootGuard {
    pub fn new(data_dir: &Path) -> Self {
        Self::with_limits(data_dir.join("boot_guard.json"), 60, 3)
    }

    pub fn with_limits(path: PathBuf, window_secs: u64, max_failures: usize) -> Self {
        Self {
            path,
            window_secs: window_secs.max(5),
            max_failures: max_failures.max(2),
            marked_healthy: false,
        }
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn load_timestamps(&self) -> Vec<u64> {
        if crate::restore::has_reparse_point_in_chain(&self.path) {
            return Vec::new();
        }
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let raw = raw
            .trim_start_matches('\u{feff}')
            .trim_matches(|c: char| c == '\0' || c.is_whitespace());
        let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
            return Vec::new();
        };
        val.get("unclean_starts")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_u64()).collect())
            .unwrap_or_default()
    }

    fn save_timestamps(&self, stamps: &[u64]) {
        let body = serde_json::json!({
            "version": 1,
            "unclean_starts": stamps,
        });
        if let Ok(text) = serde_json::to_string_pretty(&body) {
            let _ = crate::restore::write_file_atomic_no_reparse(&self.path, text.as_bytes());
        }
    }

    /// Record a startup attempt. Returns `CrashLoopRollback` if `>= max_failures` unclean startups
    /// occurred within `window_secs`, and resets the counter so recovery does not stay permanently stuck.
    pub fn record_startup(&mut self) -> BootDecision {
        self.record_startup_at(Self::now_secs())
    }

    pub fn record_startup_at(&mut self, now_secs: u64) -> BootDecision {
        let _lock = crate::restore::FileLock::acquire(&self.path);
        let cutoff = now_secs.saturating_sub(self.window_secs);
        let mut recent: Vec<u64> = self
            .load_timestamps()
            .into_iter()
            .filter(|&t| t >= cutoff && t <= now_secs.saturating_add(5))
            .collect();
        recent.push(now_secs);
        if recent.len() >= self.max_failures {
            let count = recent.len();
            self.save_timestamps(&[]);
            self.marked_healthy = true;
            return BootDecision::CrashLoopRollback { recent_failures: count };
        }
        self.save_timestamps(&recent);
        BootDecision::Proceed
    }

    /// Call once the app has run stably for several seconds (or right before clean shutdown)
    /// to clear the unclean-startup counter.
    pub fn mark_healthy(&mut self) {
        if !self.marked_healthy {
            let _lock = crate::restore::FileLock::acquire(&self.path);
            self.marked_healthy = true;
            self.save_timestamps(&[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_guard_detects_three_crashes_in_window_and_resets_when_healthy() {
        let tmp = std::env::temp_dir().join(format!("macdock_boot_guard_{}.json", std::process::id()));
        let _ = fs::remove_file(&tmp);

        let mut g1 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(g1.record_startup_at(1000), BootDecision::Proceed);

        let mut g2 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(g2.record_startup_at(1015), BootDecision::Proceed);

        let mut g3 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(
            g3.record_startup_at(1030),
            BootDecision::CrashLoopRollback { recent_failures: 3 }
        );

        // Counter cleared after rollback trigger so next manual start proceeds cleanly
        let mut g4 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(g4.record_startup_at(1040), BootDecision::Proceed);
        g4.mark_healthy();
        assert!(g4.load_timestamps().is_empty());

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn boot_guard_recovers_from_bom_trailing_nuls_and_corrupt_json() {
        let tmp = std::env::temp_dir().join(format!("macdock_boot_guard_corrupt_{}.json", std::process::id()));
        let _ = fs::remove_file(&tmp);

        fs::write(&tmp, "\u{feff}{\"version\":1,\"unclean_starts\":[1000,1010]}\0\0").unwrap();
        let mut g = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(
            g.record_startup_at(1020),
            BootDecision::CrashLoopRollback { recent_failures: 3 }
        );

        fs::write(&tmp, "{{{CORRUPT_BOOT_GUARD").unwrap();
        let mut g2 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(g2.record_startup_at(2000), BootDecision::Proceed);

        let _ = fs::remove_file(&tmp);
    }
}
