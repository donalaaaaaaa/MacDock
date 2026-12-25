//! Unified analytical spring & motion physics engine.
//!
//! All transitions use exact closed-form solutions to the damped harmonic oscillator
//! `x'' + 2*zeta*omega*x' + omega^2*(x - goal) = 0`.
//!
//! Properties:
//! - 100% refresh-rate independent (identical trajectory at 60 / 120 / 144 / 240 / 360 Hz).
//! - Unconditionally stable at any frame step `dt` (no Euler explosion, no sub-stepping needed).
//! - Velocity-preserving interruption when goals change mid-flight.
//! - Precomputable per-frame coefficients (`SpringCoeff`) so 20+ dock icons share one `exp`/`sin`/`cos`.

/// Maximum spring integration step (50 ms) so window activation stalls never cause sudden jumps,
/// while 30–360 Hz frame intervals pass through unclamped for exact rate invariance.
pub const MAX_DT: f64 = 0.05;

/// Clamp a frame delta `dt` in seconds for smooth, stall-resistant animation on 60–360 Hz displays.
#[inline]
pub fn clamp_dt(dt: f64) -> f64 {
    if !dt.is_finite() || dt <= 0.0 {
        0.0
    } else {
        dt.min(MAX_DT)
    }
}

/// Damped harmonic oscillator parameters.
#[derive(Clone, Copy, Debug)]
pub struct SpringSpec {
    /// Natural angular frequency `omega` (rad/s). Higher = snappier.
    pub omega: f64,
    /// Damping ratio `zeta`: `< 1.0` underdamped (bounce), `1.0` critical (fastest no-overshoot), `> 1.0` overdamped.
    pub zeta: f64,
    /// Position settle tolerance.
    pub eps_x: f64,
    /// Velocity settle tolerance.
    pub eps_v: f64,
}

impl SpringSpec {
    pub const fn new(omega: f64, zeta: f64, eps_x: f64, eps_v: f64) -> Self {
        Self { omega, zeta, eps_x, eps_v }
    }

    pub const fn scaled(self, speed: f64) -> Self {
        Self { omega: self.omega * speed, ..self }
    }

    /// Precompute exact transition matrix coefficients for frame delta `dt`.
    #[inline]
    pub fn coeff(self, dt: f64, instant: bool) -> SpringCoeff {
        let dt = clamp_dt(dt);
        if instant || dt <= 0.0 || self.omega <= 0.0 {
            return SpringCoeff {
                px: if instant { 0.0 } else { 1.0 },
                pv: 0.0,
                vx: 0.0,
                vv: if instant { 0.0 } else { 1.0 },
                eps_x: self.eps_x,
                eps_v: self.eps_v,
                instant,
            };
        }
        let w = self.omega;
        let z = self.zeta;
        let (px, pv, vx, vv) = if (z - 1.0).abs() < 1e-4 {
            // Critically damped: x(t) = e^(-wt) * (x0*(1 + wt) + v0*t)
            let e = (-w * dt).exp();
            let wt = w * dt;
            (e * (1.0 + wt), e * dt, -e * w * wt, e * (1.0 - wt))
        } else if z < 1.0 {
            // Underdamped: damped frequency wd = w * sqrt(1 - z^2)
            let wd = w * (1.0 - z * z).sqrt();
            let e = (-z * w * dt).exp();
            let (s, c) = (wd * dt).sin_cos();
            let z_over = (z * w) / wd;
            (
                e * (c + z_over * s),
                e * (s / wd),
                -e * ((w * w) / wd) * s,
                e * (c - z_over * s),
            )
        } else {
            // Overdamped: two real roots r1, r2
            let d = w * (z * z - 1.0).sqrt();
            let r1 = -z * w + d;
            let r2 = -z * w - d;
            let e1 = (r1 * dt).exp();
            let e2 = (r2 * dt).exp();
            let inv = 1.0 / (2.0 * d);
            (
                (r1 * e2 - r2 * e1) * inv,
                (e1 - e2) * inv,
                r1 * r2 * (e2 - e1) * inv,
                (r1 * e1 - r2 * e2) * inv,
            )
        };
        SpringCoeff { px, pv, vx, vv, eps_x: self.eps_x, eps_v: self.eps_v, instant: false }
    }
}

/// Precomputed 2x2 closed-form state-transition matrix for a given `(SpringSpec, dt)`.
#[derive(Clone, Copy, Debug)]
pub struct SpringCoeff {
    px: f64,
    pv: f64,
    vx: f64,
    vv: f64,
    eps_x: f64,
    eps_v: f64,
    instant: bool,
}

impl SpringCoeff {
    /// Advance `(value, velocity)` toward `goal`. Returns `true` if still in motion.
    #[inline]
    pub fn step_raw(self, value: &mut f64, velocity: &mut f64, goal: f64) -> bool {
        if self.instant {
            *value = goal;
            *velocity = 0.0;
            return false;
        }
        let x0 = *value - goal;
        let v0 = *velocity;
        if x0.abs() <= self.eps_x && v0.abs() <= self.eps_v {
            *value = goal;
            *velocity = 0.0;
            return false;
        }
        let x1 = self.px * x0 + self.pv * v0;
        let v1 = self.vx * x0 + self.vv * v0;
        if x1.abs() <= self.eps_x && v1.abs() <= self.eps_v {
            *value = goal;
            *velocity = 0.0;
            false
        } else {
            *value = goal + x1;
            *velocity = v1;
            true
        }
    }
}

/// Stateful 1D analytical spring.
#[derive(Clone, Copy, Debug, Default)]
pub struct Spring {
    pub value: f64,
    pub velocity: f64,
}

impl Spring {
    pub const fn new(value: f64) -> Self {
        Self { value, velocity: 0.0 }
    }

    #[inline]
    pub fn snap(&mut self, value: f64) {
        self.value = value;
        self.velocity = 0.0;
    }

    /// Step with precomputed coefficients. Returns `true` while still moving.
    #[inline]
    pub fn step(&mut self, goal: f64, coeff: SpringCoeff) -> bool {
        coeff.step_raw(&mut self.value, &mut self.velocity, goal)
    }

    /// Step directly from a spec and frame delta `dt`. Returns `true` while still moving.
    #[inline]
    pub fn advance(&mut self, goal: f64, spec: SpringSpec, dt: f64, instant: bool) -> bool {
        self.step(goal, spec.coeff(dt, instant))
    }
}

// ------------------------------------------------------------------ macOS-tuned motion presets

/// Icon magnification rise under cursor (fast, fluid, tiny liveliness).
pub const MAGNIFY_IN: SpringSpec = SpringSpec::new(56.0, 0.96, 0.0008, 0.04);
/// Icon magnification return to rest (graceful critically-damped settle).
pub const MAGNIFY_OUT: SpringSpec = SpringSpec::new(36.0, 1.0, 0.0008, 0.04);
/// Tactile press squash & elastic rebound on click.
pub const PRESS: SpringSpec = SpringSpec::new(66.0, 0.78, 0.001, 0.05);
/// Drag-to-reorder slot displacement (~1.8% lively overshoot).
pub const SLOT_REORDER: SpringSpec = SpringSpec::new(40.0, 0.79, 0.02, 0.8);
/// Auto-hide / fullscreen peek slide.
pub const AUTO_HIDE: SpringSpec = SpringSpec::new(22.0, 0.98, 0.0006, 0.02);
/// Hover tooltip pill glide (X / Y / Width morphing).
pub const LABEL_GLIDE: SpringSpec = SpringSpec::new(44.0, 0.94, 0.05, 1.0);
/// Tooltip & indicator opacity.
pub const FADE: SpringSpec = SpringSpec::new(30.0, 1.0, 0.002, 0.05);
/// Icon enter / leave presence.
pub const PRESENCE: SpringSpec = SpringSpec::new(32.0, 0.92, 0.001, 0.05);
/// Running window dot spawn / merge / split.
pub const DOT: SpringSpec = SpringSpec::new(28.0, 1.0, 0.002, 0.05);
/// Liquid lens focus tracking under cursor.
pub const LENS_TRACK: SpringSpec = SpringSpec::new(62.0, 0.95, 0.08, 1.5);
/// Drag pendulum tilt (radians) responding to horizontal drag velocity.
pub const DRAG_TILT: SpringSpec = SpringSpec::new(30.0, 0.72, 0.0005, 0.02);
/// Critically damped smooth scroll spring for Launchpad / Control Center / Notifications / Picker.
#[allow(dead_code)]
pub const SCROLL: SpringSpec = SpringSpec::new(42.0, 1.0, 0.15, 1.5);
/// Menu bar hover capsule glide (`glass_light` pill).
#[allow(dead_code)]
pub const PILL_GLIDE: SpringSpec = SpringSpec::new(48.0, 0.94, 0.05, 1.0);
/// Menu bar solid-fill / OSD opacity crossfade.
#[allow(dead_code)]
pub const CROSSFADE: SpringSpec = SpringSpec::new(26.0, 1.0, 0.002, 0.02);

/// Refresh-rate-independent frame delta clock clamped for 60–360 Hz displays.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct FrameClock {
    last: Option<std::time::Instant>,
}

#[allow(dead_code)]
impl FrameClock {
    pub const fn new() -> Self {
        Self { last: None }
    }

    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Measure elapsed seconds since previous tick (clamped to `[1/1000, MAX_DT]`, defaulting to `1/120` on first tick).
    pub fn tick(&mut self) -> f64 {
        let now = std::time::Instant::now();
        let dt = match self.last {
            Some(prev) => now.saturating_duration_since(prev).as_secs_f64().clamp(0.001, MAX_DT),
            None => 1.0 / 120.0,
        };
        self.last = Some(now);
        dt
    }
}

/// Refresh-rate-independent exponential smoothing (`1 - e^(-rate * dt)`).
#[inline]
pub fn exp_smooth(current: f64, target: f64, rate: f64, dt: f64) -> f64 {
    let dt = clamp_dt(dt);
    if dt <= 0.0 || rate <= 0.0 {
        return current;
    }
    target + (current - target) * (-rate * dt).exp()
}

/// `f32` convenience wrapper for [`exp_smooth`].
#[allow(dead_code)]
#[inline]
pub fn exp_smooth_f32(current: f32, target: f32, rate: f32, dt: f32) -> f32 {
    exp_smooth(current as f64, target as f64, rate as f64, dt as f64) as f32
}

/// Ballistic launch bounce physics: returns `(height_ratio, squash_x, squash_y)`.
/// Simulates parabolic gravity with a brief elastic squash on touchdown and smooth amplitude decay.
#[inline]
pub fn launch_bounce(t: f64, period: f64) -> (f64, f64, f64) {
    if t <= 0.0 || period <= 0.0 {
        return (0.0, 1.0, 1.0);
    }
    let hop = (t / period).floor() as i32;
    let u = (t % period) / period;
    let amp = 0.30 + 0.28 * 0.54_f64.powi(hop.min(12));
    // 0.00..0.86 = airborne parabolic arc, 0.86..1.00 = soft elastic contact squash
    if u < 0.86 {
        let s = u / 0.86;
        // Asymmetric gravity feel: slightly quicker launch push, buoyant apex, crisp landing
        let phase = s + 0.22 * s * (1.0 - s);
        let h = amp * (4.0 * phase * (1.0 - phase)).max(0.0).powf(1.18);
        // Subtle vertical stretch during fast takeoff/landing
        let stretch = (1.0 - (2.0 * s - 1.0).powi(2)).max(0.0);
        let sy = 1.0 + 0.045 * amp * (1.0 - stretch);
        let sx = 1.0 / sy.sqrt();
        (h, sx, sy)
    } else {
        let c = (u - 0.86) / 0.14;
        let squash = (std::f64::consts::PI * c).sin() * 0.10 * amp;
        (0.0, 1.0 + squash, 1.0 - squash * 0.9)
    }
}

/// Raised-cosine magnification wave with exact partition-of-unity sum (`sum = 2.25` for `span = 3 * pitch`).
#[inline]
pub fn wave(distance: f64, span: f64) -> f64 {
    let u = (distance.abs() / span.max(1.0)).min(1.0);
    let c = (std::f64::consts::PI * u).cos();
    let v = 0.5 + 0.5 * c;
    v * v
}

/// Shared finite-duration reveal curve (zero velocity at both endpoints).
#[inline]
pub fn reveal(t: f32) -> f32 {
    let p = t.clamp(0.0, 1.0);
    1.0 - (1.0 - p).powi(3) * (1.0 + 6.0 * p) * (-3.0 * p).exp()
}

/// Smooth S-curve easing for Genie funnel progression.
#[inline]
pub fn smooth_scurve(t: f64) -> f64 {
    let p = t.clamp(0.0, 1.0);
    p * p * p * (p * (p * 6.0 - 15.0) + 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_is_refresh_rate_invariant() {
        for spec in [MAGNIFY_IN, MAGNIFY_OUT, SLOT_REORDER, AUTO_HIDE, PRESS] {
            let mut results = Vec::new();
            for hz in [60, 120, 144, 240, 360] {
                let dt = 1.0 / hz as f64;
                let coeff = spec.coeff(dt, false);
                let mut s = Spring::new(0.0);
                // Advance exactly 0.25 seconds (exact integer frames at 60/120/144/240/360 Hz)
                let steps = (hz / 4) as usize;
                for _ in 0..steps {
                    s.step(1.0, coeff);
                }
                results.push(s.value);
            }
            for w in results.windows(2) {
                assert!((w[0] - w[1]).abs() < 1e-12, "rate drift: {results:?}");
            }
        }
    }

    #[test]
    fn spring_settles_cleanly_at_all_rates() {
        for spec in [MAGNIFY_IN, MAGNIFY_OUT, SLOT_REORDER, AUTO_HIDE, PRESENCE, PRESS] {
            for hz in [30, 60, 120, 240] {
                let coeff = spec.coeff(1.0 / hz as f64, false);
                let mut s = Spring::new(0.0);
                for _ in 0..(hz * 2) {
                    s.step(1.0, coeff);
                }
                assert_eq!(s.value, 1.0, "did not settle for {spec:?} @ {hz}Hz");
                assert_eq!(s.velocity, 0.0);
            }
        }
    }

    #[test]
    fn spring_retarget_preserves_velocity_continuity() {
        let coeff = MAGNIFY_IN.coeff(1.0 / 120.0, false);
        let mut s = Spring::new(1.0);
        for _ in 0..10 {
            s.step(1.6, coeff);
        }
        assert!(s.velocity > 0.0);
        let v_before = s.velocity;
        // Reversing mid-flight starts from existing positive velocity (smooth turnaround, no snap)
        let prev = s.value;
        s.step(1.0, MAGNIFY_OUT.coeff(1.0 / 120.0, false));
        assert!(s.value > prev - 0.05 && s.velocity < v_before);
    }

    #[test]
    fn launch_bounce_decays_and_squashes_on_contact() {
        let (h0, _, _) = launch_bounce(0.0, 0.62);
        let (h_apex1, _, _) = launch_bounce(0.62 * 0.35, 0.62);
        let (h_apex2, _, _) = launch_bounce(0.62 * 1.35, 0.62);
        let (h_land, sx, sy) = launch_bounce(0.62 * 0.93, 0.62);
        assert_eq!(h0, 0.0);
        assert!(h_apex1 > h_apex2 && h_apex2 > 0.1);
        assert_eq!(h_land, 0.0);
        assert!(sx > 1.0 && sy < 1.0);
    }

    #[test]
    fn exp_smooth_and_scroll_are_refresh_rate_invariant() {
        let mut exp_vals = Vec::new();
        let mut scroll_vals = Vec::new();
        for hz in [60, 120, 144, 240] {
            let dt = 1.0 / hz as f64;
            let mut v = 0.0;
            let mut s = Spring::new(0.0);
            let coeff = SCROLL.coeff(dt, false);
            for _ in 0..(hz / 4) {
                v = exp_smooth(v, 100.0, 14.0, dt);
                s.step(100.0, coeff);
            }
            exp_vals.push(v);
            scroll_vals.push(s.value);
        }
        for w in exp_vals.windows(2) {
            assert!((w[0] - w[1]).abs() < 1e-11, "exp_smooth drift: {exp_vals:?}");
        }
        for w in scroll_vals.windows(2) {
            assert!((w[0] - w[1]).abs() < 1e-11, "scroll drift: {scroll_vals:?}");
        }
        // Stall clamping keeps huge dt bounded
        assert_eq!(clamp_dt(1.5), MAX_DT);
        assert_eq!(clamp_dt(-0.1), 0.0);
    }
}
