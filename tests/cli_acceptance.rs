use std::process::Command;

#[test]
fn cli_verify_surfaces_and_bench_report_all_gpu_surfaces() {
    let exe = env!("CARGO_BIN_EXE_macdock");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("macdock_cli_accept_{pid}_{nanos}"));
    let appdata = base.join("appdata");
    let out_dir = base.join("surfaces");
    std::fs::create_dir_all(&appdata).unwrap();

    // 1. Verify all 17 surfaces render cleanly via d3d11_dcomp with non-zero frames and PNG outputs.
    let verify = Command::new(exe)
        .arg("--verify-surfaces")
        .arg(&out_dir)
        .env("APPDATA", &appdata)
        .output()
        .expect("run macdock --verify-surfaces");
    assert!(
        verify.status.success(),
        "--verify-surfaces failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verify_json: serde_json::Value =
        serde_json::from_slice(&verify.stdout).expect("parse --verify-surfaces JSON");
    let items = verify_json.as_array().expect("JSON array");
    for required in [
        "Dock",
        "Genie",
        "MenuBar",
        "Menu",
        "ControlCenter",
        "Launchpad",
        "Spotlight",
        "Notifications",
        "Clipboard",
        "SysMon",
        "Tray",
        "Settings",
        "Osd",
        "Alert",
        "Snip",
        "Picker",
        "Switcher",
    ] {
        let entry = items
            .iter()
            .find(|v| v.get("name").and_then(|n| n.as_str()) == Some(required))
            .unwrap_or_else(|| panic!("missing telemetry for {required}"));
        assert_eq!(entry.get("backend").and_then(|b| b.as_str()), Some("d3d11_dcomp"));
        assert!(
            entry.get("frames_presented").and_then(|f| f.as_u64()).unwrap_or(0) > 0,
            "expected frames_presented > 0 for {required}"
        );
    }
    for png in [
        "Dock.png",
        "Genie.png",
        "MenuBar.png",
        "Menu.png",
        "ControlCenter.png",
        "ControlCenterWifi.png",
        "Launchpad.png",
        "Spotlight.png",
        "Notifications.png",
        "Clipboard.png",
        "SysMon.png",
        "Tray.png",
        "Settings.png",
        "Osd.png",
        "Alert.png",
        "Snip.png",
        "Picker.png",
        "Switcher.png",
    ] {
        let p = out_dir.join(png);
        assert!(p.is_file(), "missing rendered PNG: {}", p.display());
        assert!(std::fs::metadata(&p).unwrap().len() > 256, "empty PNG: {}", p.display());
    }

    // 2. Verify `--bench` runs headless GPU frame timings for all benchmarked surfaces.
    let bench = Command::new(exe)
        .arg("--bench")
        .env("APPDATA", &appdata)
        .output()
        .expect("run macdock --bench");
    assert!(
        bench.status.success(),
        "--bench failed: {}",
        String::from_utf8_lossy(&bench.stderr)
    );
    let bench_json: serde_json::Value =
        serde_json::from_slice(&bench.stdout).expect("parse --bench JSON");
    let bench_items = bench_json.as_array().expect("--bench JSON array");
    for surface in ["Dock", "Genie", "MenuBar", "ControlCenter", "Launchpad", "Osd", "Alert", "Snip"] {
        let entry = bench_items
            .iter()
            .find(|v| v.get("surface").and_then(|s| s.as_str()) == Some(surface))
            .unwrap_or_else(|| panic!("missing bench entry for {surface}"));
        assert_eq!(entry.get("backend").and_then(|b| b.as_str()), Some("d3d11_dcomp"));
        assert_eq!(entry.get("frames").and_then(|f| f.as_u64()), Some(120));
        assert!(entry.get("p95_ms").and_then(|v| v.as_f64()).unwrap_or(0.0) > 0.0);
    }

    let _ = std::fs::remove_dir_all(&base);
}
