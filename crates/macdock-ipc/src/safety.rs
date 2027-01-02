//! Safe-Mode detection (`SM_CLEANBOOT`) and persistent crash-loop `BootGuard` (`boot_guard.json`).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CLEANBOOT};

const MAX_BOOT_GUARD_BYTES: usize = 16 * 1024;
const MAX_STORED_TIMESTAMPS: usize = 64;
const CLOCK_SKEW_TOLERANCE_SECS: u64 = 5;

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

/// Parse `unclean_starts` timestamps from raw `boot_guard.json` text (stripping UTF-8 BOM and
/// trailing NULs from abrupt power loss, and capping count against tampered files).
fn parse_timestamps_json(raw: &str) -> Vec<u64> {
    let trimmed = raw
        .trim_start_matches('\u{feff}')
        .trim_matches(|c: char| c == '\0' || c.is_whitespace());
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    val.get("unclean_starts")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_u64())
                .take(MAX_STORED_TIMESTAMPS)
                .collect()
        })
        .unwrap_or_default()
}

/// Pure crash-loop state transition with backward clock-jump resilience.
///
/// If the system clock jumped backward (`max_recorded > now_secs + 5`), recent unclean startups
/// within `window_secs` of `max_recorded` are rebased onto `now_secs` preserving their relative
/// spacing. This ensures a backward NTP/BIOS clock step cannot defeat crash-loop detection while
/// also preventing stale future timestamps from persisting forever.
fn update_unclean_timestamps(
    existing: Vec<u64>,
    now_secs: u64,
    window_secs: u64,
    max_failures: usize,
) -> (Vec<u64>, BootDecision) {
    let future_limit = now_secs.saturating_add(CLOCK_SKEW_TOLERANCE_SECS);
    let max_recorded = existing.iter().copied().max();
    let mut recent: Vec<u64> = if let Some(max_ts) = max_recorded.filter(|&m| m > future_limit) {
        let old_cutoff = max_ts.saturating_sub(window_secs);
        existing
            .into_iter()
            .filter(|&t| t >= old_cutoff && t <= max_ts)
            .map(|t| now_secs.saturating_sub(max_ts - t))
            .collect()
    } else {
        let cutoff = now_secs.saturating_sub(window_secs);
        existing
            .into_iter()
            .filter(|&t| t >= cutoff && t <= future_limit)
            .collect()
    };

    recent.push(now_secs);
    if recent.len() >= max_failures {
        let count = recent.len();
        return (Vec::new(), BootDecision::CrashLoopRollback { recent_failures: count });
    }
    if recent.len() > MAX_STORED_TIMESTAMPS {
        let keep_from = recent.len() - MAX_STORED_TIMESTAMPS;
        recent.drain(..keep_from);
    }
    (recent, BootDecision::Proceed)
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
        let Ok(raw) = crate::restore::read_file_no_reparse(&self.path, MAX_BOOT_GUARD_BYTES) else {
            return Vec::new();
        };
        parse_timestamps_json(&raw)
    }

    fn save_timestamps(&self, stamps: &[u64]) -> std::io::Result<()> {
        let body = serde_json::json!({
            "version": 1,
            "unclean_starts": stamps,
        });
        let text = serde_json::to_string_pretty(&body)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        crate::restore::write_file_atomic_no_reparse(&self.path, text.as_bytes())
    }

    /// Record a startup attempt. Returns `CrashLoopRollback` if `>= max_failures` unclean startups
    /// occurred within `window_secs`, and resets the counter so recovery does not stay permanently stuck.
    pub fn record_startup(&mut self) -> BootDecision {
        self.record_startup_at(Self::now_secs())
    }

    /// Like [`BootGuard::record_startup_at`], but propagates atomic persistence errors to the caller.
    pub fn try_record_startup_at(&mut self, now_secs: u64) -> std::io::Result<BootDecision> {
        let _lock = crate::restore::FileLock::acquire(&self.path);
        let existing = self.load_timestamps();
        let (next_stamps, decision) =
            update_unclean_timestamps(existing, now_secs, self.window_secs, self.max_failures);
        self.save_timestamps(&next_stamps)?;
        if matches!(decision, BootDecision::CrashLoopRollback { .. }) {
            self.marked_healthy = true;
        }
        Ok(decision)
    }

    pub fn record_startup_at(&mut self, now_secs: u64) -> BootDecision {
        let _lock = crate::restore::FileLock::acquire(&self.path);
        let existing = self.load_timestamps();
        let (next_stamps, decision) =
            update_unclean_timestamps(existing, now_secs, self.window_secs, self.max_failures);
        let saved = self.save_timestamps(&next_stamps).is_ok();
        if saved && matches!(decision, BootDecision::CrashLoopRollback { .. }) {
            self.marked_healthy = true;
        }
        decision
    }

    /// Clears the unclean-startup counter on disk and propagates any atomic-write I/O error.
    /// Does NOT latch `marked_healthy` on failure so a subsequent call (e.g. at clean shutdown)
    /// can retry cleanly.
    pub fn try_mark_healthy(&mut self) -> std::io::Result<()> {
        if !self.marked_healthy {
            let _lock = crate::restore::FileLock::acquire(&self.path);
            self.save_timestamps(&[])?;
            self.marked_healthy = true;
        }
        Ok(())
    }

    /// Call once the app has run stably for several seconds (or right before clean shutdown)
    /// to clear the unclean-startup counter.
    pub fn mark_healthy(&mut self) {
        let _ = self.try_mark_healthy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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

        // Truncated / malformed JSON recovers cleanly
        fs::write(&tmp, "{{{CORRUPT_BOOT_GUARD").unwrap();
        let mut g2 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(g2.record_startup_at(2000), BootDecision::Proceed);

        // Non-UTF-8 binary corruption recovers cleanly and self-heals on write
        fs::write(&tmp, [0xFF, 0xFE, 0x00, 0x80]).unwrap();
        let mut g3 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(g3.record_startup_at(2010), BootDecision::Proceed);
        assert_eq!(g3.load_timestamps(), vec![2010]);

        // Wrong JSON schema types recover cleanly
        fs::write(&tmp, r#"{"version":1,"unclean_starts":"not_an_array"}"#).unwrap();
        let mut g4 = BootGuard::with_limits(tmp.clone(), 60, 3);
        assert_eq!(g4.record_startup_at(2020), BootDecision::Proceed);
        assert_eq!(g4.load_timestamps(), vec![2020]);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn boot_guard_handles_backward_clock_jumps_without_defeating_watchdog_or_sticking() {
        // 2 crashes at t=1000, 1010, then system clock jumps backward by 1 hour to t=500 -> 3rd crash still triggers rollback
        let (stamps, dec) = update_unclean_timestamps(vec![1000, 1010], 500, 60, 3);
        assert_eq!(dec, BootDecision::CrashLoopRollback { recent_failures: 3 });
        assert!(stamps.is_empty());

        // Single stale future timestamp (e.g. year 2099) is rebased to now=1000 and expires normally after window_secs
        let (stamps1, dec1) = update_unclean_timestamps(vec![4_000_000_000], 1000, 60, 3);
        assert_eq!(dec1, BootDecision::Proceed);
        assert_eq!(stamps1, vec![1000, 1000]);

        // After 61 seconds, the rebased timestamps expire cleanly
        let (stamps2, dec2) = update_unclean_timestamps(stamps1, 1061, 60, 3);
        assert_eq!(dec2, BootDecision::Proceed);
        assert_eq!(stamps2, vec![1061]);

        // Small backward NTP step (10 seconds) during active crash loop preserves prior failures
        let (s1, d1) = update_unclean_timestamps(vec![1000], 990, 60, 3);
        assert_eq!(d1, BootDecision::Proceed);
        assert_eq!(s1, vec![990, 990]);
        let (s2, d2) = update_unclean_timestamps(s1, 995, 60, 3);
        assert_eq!(d2, BootDecision::CrashLoopRollback { recent_failures: 3 });
        assert!(s2.is_empty());
    }

    #[test]
    fn boot_guard_handles_concurrent_startup_races_safely() {
        let tmp = std::env::temp_dir().join(format!("macdock_boot_guard_race_{}.json", std::process::id()));
        let _ = fs::remove_file(&tmp);

        let handles: Vec<_> = (0..3)
            .map(|i| {
                let p = tmp.clone();
                std::thread::spawn(move || {
                    let mut g = BootGuard::with_limits(p, 60, 3);
                    g.record_startup_at(5000 + i)
                })
            })
            .collect();

        let decisions: Vec<BootDecision> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let rollbacks = decisions
            .iter()
            .filter(|d| matches!(d, BootDecision::CrashLoopRollback { recent_failures: 3 }))
            .count();
        assert_eq!(rollbacks, 1, "exactly one of 3 concurrent unclean starts must trigger rollback");

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn boot_guard_try_methods_propagate_errors_and_do_not_latch_marked_healthy_on_failure() {
        // Pointing boot_guard.json at a directory causes atomic rename to fail cleanly.
        let dir = std::env::temp_dir().join(format!(
            "macdock_boot_guard_err_dir_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut g = BootGuard::with_limits(dir.clone(), 60, 3);
        assert!(g.try_record_startup_at(1000).is_err());
        assert!(g.try_mark_healthy().is_err());
        assert!(
            !g.marked_healthy,
            "failed mark_healthy must not latch marked_healthy=true"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
