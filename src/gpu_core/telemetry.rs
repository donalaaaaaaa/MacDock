//! Global GPU surface telemetry for `--verify-surfaces` and `--bench`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceTelemetry {
    pub name: String,
    pub backend: &'static str,
    pub frames_presented: u64,
    pub last_cpu_us: u64,
    pub size_px: (u32, u32),
    pub cached_textures: usize,
}

static TELEMETRY: LazyLock<Mutex<HashMap<String, SurfaceTelemetry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn record_telemetry(name: &str, cpu_us: u64, size_px: (u32, u32), cached_textures: usize) {
    let mut map = TELEMETRY.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(name.to_string()).or_insert_with(|| SurfaceTelemetry {
        name: name.to_string(),
        backend: "d3d11_dcomp",
        frames_presented: 0,
        last_cpu_us: 0,
        size_px,
        cached_textures,
    });
    entry.backend = "d3d11_dcomp";
    entry.frames_presented = entry.frames_presented.saturating_add(1);
    entry.last_cpu_us = cpu_us;
    entry.size_px = size_px;
    entry.cached_textures = cached_textures;
}

pub fn snapshot_telemetry() -> Vec<SurfaceTelemetry> {
    let map = TELEMETRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<_> = map.values().cloned().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn reset_telemetry() {
    let mut map = TELEMETRY.lock().unwrap_or_else(|e| e.into_inner());
    map.clear();
}
