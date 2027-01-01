//! Low-overhead Windows 11 system telemetry & process/service/startup control engine.

pub mod control;
pub mod gpu;
pub mod network;
pub mod process;
pub mod rammap;
pub mod services;
pub mod startup;

/// Fixed-capacity ring buffer for 60-second real-time sparkline telemetry.
#[derive(Clone, Debug)]
pub struct HistoryRing {
    buf: Vec<f32>,
    cap: usize,
}

impl HistoryRing {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(2);
        Self {
            buf: vec![0.0; cap],
            cap,
        }
    }

    pub fn push(&mut self, value: f32) {
        if self.buf.len() >= self.cap {
            self.buf.remove(0);
        }
        self.buf.push(if value.is_finite() { value } else { 0.0 });
    }

    pub fn as_slice(&self) -> &[f32] {
        &self.buf
    }

    pub fn latest(&self) -> f32 {
        self.buf.last().copied().unwrap_or(0.0)
    }

    pub fn max_val(&self, floor: f32) -> f32 {
        self.buf.iter().copied().fold(floor, f32::max)
    }
}
