//! Shared Direct3D 11 + DirectComposition infrastructure and GPU surface telemetry (`src/gpu_core/`).
//!
//! Unifies swap-chain / DirectComposition visual binding and telemetry tracking across
//! `gpu_ui`, `dock_gpu`, and `genie_gpu`.

pub mod dcomp;
pub mod telemetry;

pub use telemetry::{record_telemetry, reset_telemetry, snapshot_telemetry, SurfaceTelemetry};
