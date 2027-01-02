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
        let v = if value.is_finite() { value } else { 0.0 };
        if self.buf.len() >= self.cap {
            self.buf.copy_within(1.., 0);
            if let Some(last) = self.buf.last_mut() {
                *last = v;
            }
        } else {
            self.buf.push(v);
        }
    }

    pub fn as_slice(&self) -> &[f32] {
        &self.buf
    }

    pub fn max_val(&self, floor: f32) -> f32 {
        let init = if floor.is_finite() { floor } else { 0.0 };
        self.buf
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .fold(init, f32::max)
    }

    /// Fill the entire ring buffer with a sanitized value (non-finite inputs become `0.0`).
    pub fn fill(&mut self, value: f32) {
        let v = if value.is_finite() { value } else { 0.0 };
        self.buf.fill(v);
    }

    /// Reset all samples to `0.0` (e.g. when entering standby so wake shows no stale spikes).
    pub fn reset(&mut self) {
        self.buf.fill(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_ring_sanitizes_non_finite_and_resets_cleanly() {
        let mut ring = HistoryRing::new(4);
        assert_eq!(ring.as_slice(), &[0.0, 0.0, 0.0, 0.0]);
        ring.push(25.0);
        ring.push(f32::NAN);
        ring.push(f32::INFINITY);
        ring.push(75.0);
        assert_eq!(ring.as_slice(), &[25.0, 0.0, 0.0, 75.0]);
        assert_eq!(ring.max_val(10.0), 75.0);

        ring.reset();
        assert_eq!(ring.as_slice(), &[0.0, 0.0, 0.0, 0.0]);
        assert_eq!(ring.max_val(10.0), 10.0);

        ring.fill(42.5);
        assert_eq!(ring.as_slice(), &[42.5, 42.5, 42.5, 42.5]);
        ring.fill(f32::NEG_INFINITY);
        assert_eq!(ring.as_slice(), &[0.0, 0.0, 0.0, 0.0]);
        assert_eq!(ring.max_val(f32::NAN), 0.0);
        assert_eq!(ring.max_val(f32::INFINITY), 0.0);
        assert_eq!(ring.max_val(f32::NEG_INFINITY), 0.0);
    }
}
