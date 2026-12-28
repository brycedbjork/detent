use crate::config::{MiddlePanConfig, PointerConfig, ThumbConfig, VerticalConfig, ZoomConfig};

/// Independent vertical smooth-scroll integrator with velocity-sensitive acceleration
/// and zero post-LPF lag. Stops cleanly to 0% idle CPU once remaining energy settles.
#[derive(Debug, Default)]
pub struct VerticalIntegrator {
    remaining: f64,
    last_impulse_ms: u64,
    smoothed_rate_hz: f64,
    last_cursor: (f64, f64),
    natural: bool,
}

impl VerticalIntegrator {
    pub fn push(
        &mut self,
        raw_delta: f64,
        hi_res: bool,
        shift_held: bool,
        cursor: (f64, f64),
        now_ms: u64,
        cfg: &VerticalConfig,
    ) {
        if raw_delta == 0.0 {
            return;
        }
        self.last_cursor = cursor;

        // Estimate roll cadence in ticks/sec for smooth acceleration scaling.
        let dt_ms = now_ms.saturating_sub(self.last_impulse_ms).clamp(4, 300) as f64;
        self.last_impulse_ms = now_ms;
        let inst_rate = 1000.0 / dt_ms;
        self.smoothed_rate_hz = self.smoothed_rate_hz * 0.65 + inst_rate * 0.35;

        // Direction flip reverses momentum immediately instead of fighting old glide.
        let sign = if cfg.invert { -1.0 } else { 1.0 };
        let directed = raw_delta * sign;
        if self.remaining != 0.0 && self.remaining.signum() != directed.signum() {
            self.remaining = 0.0;
        }

        // Normalize tick delta (in line-equivalent units: ~0.1 per 8x micro-tick, ~1.0 per standard click).
        let base_unit = if hi_res { 4.5 } else { 5.5 };
        // Smooth bounded acceleration curve: gentle slow precision, brisk flick speed without runaway spikes.
        let accel_norm = (self.smoothed_rate_hz / 45.0).clamp(0.0, 2.5);
        let accel_mult = (1.0 + (cfg.acceleration / 32.0) * accel_norm.powf(1.15)).clamp(1.0, 2.8);
        let shift_mult = if shift_held { cfg.shift_boost } else { 1.0 };

        let impulse = (directed * base_unit * cfg.base_speed * accel_mult * shift_mult)
            .clamp(-420.0 * shift_mult, 420.0 * shift_mult);
        self.remaining = (self.remaining + impulse).clamp(-1400.0, 1400.0);
        self.natural = cfg.invert;
    }

    /// Advance by `dt_ms` (from 120Hz `CVDisplayLink` or frame timer), returning the pixel delta to emit.
    pub fn step(&mut self, dt_ms: f64, cfg: &VerticalConfig) -> Option<(f64, (f64, f64), bool)> {
        if self.remaining.abs() < 0.05 {
            self.remaining = 0.0;
            return None;
        }
        if cfg.glide_ms == 0 {
            let out = self.remaining;
            self.remaining = 0.0;
            return Some((out, self.last_cursor, self.natural));
        }

        // Exponential decay tuned so ~95% of energy drains within `glide_ms / brake`.
        let tau = (cfg.glide_ms as f64 / (3.0 * cfg.brake.max(0.1))).max(8.0);
        let frac = (1.0 - (-dt_ms / tau).exp()).clamp(0.05, 1.0);
        let emit = self.remaining * frac;
        self.remaining -= emit;

        if self.remaining.abs() < 0.05 {
            self.remaining = 0.0;
        }

        Some((emit, self.last_cursor, self.natural))
    }

    pub fn is_active(&self) -> bool {
        self.remaining.abs() >= 0.05
    }

    pub fn reset(&mut self) {
        self.remaining = 0.0;
        self.smoothed_rate_hz = 0.0;
    }
}

/// Optical horizontal thumb wheel integrator for butter-smooth infinite canvas panning.
#[derive(Debug, Default)]
pub struct ThumbPanIntegrator {
    remaining: f64,
    last_impulse_ms: u64,
    last_cursor: (f64, f64),
    natural: bool,
}

impl ThumbPanIntegrator {
    pub fn push(&mut self, raw_delta: f64, cursor: (f64, f64), now_ms: u64, cfg: &ThumbConfig) {
        if raw_delta == 0.0 {
            return;
        }
        self.last_cursor = cursor;

        let dt_ms = now_ms.saturating_sub(self.last_impulse_ms).clamp(5, 250) as f64;
        self.last_impulse_ms = now_ms;

        let sign = if cfg.invert { -1.0 } else { 1.0 };
        let directed = raw_delta * sign * cfg.speed;
        if self.remaining != 0.0 && self.remaining.signum() != directed.signum() {
            self.remaining = 0.0;
        }

        let rate_factor = if (cfg.acceleration - 1.0).abs() < 1e-4 {
            1.0
        } else {
            (1000.0 / dt_ms / 25.0)
                .clamp(0.5, 4.0)
                .powf((cfg.acceleration - 1.0).max(0.0))
        };

        // Raw optical thumb counts are already fine-grained; scale directly around 3.2px/count at 1.0x.
        self.remaining += directed * 3.2 * rate_factor;
        self.natural = cfg.invert;
    }

    pub fn step(&mut self, dt_ms: f64) -> Option<(f64, (f64, f64), bool)> {
        if self.remaining.abs() < 0.05 {
            self.remaining = 0.0;
            return None;
        }
        // Short 48ms time constant keeps canvas panning silky without float/overshoot.
        let frac = (1.0 - (-dt_ms / 48.0).exp()).clamp(0.08, 1.0);
        let emit = self.remaining * frac;
        self.remaining -= emit;
        if self.remaining.abs() < 0.05 {
            self.remaining = 0.0;
        }
        Some((emit, self.last_cursor, self.natural))
    }

    pub fn is_active(&self) -> bool {
        self.remaining.abs() >= 0.05
    }

    pub fn reset(&mut self) {
        self.remaining = 0.0;
    }
}

/// Independent pinch-zoom impulse shaper — completely decoupled from `[vertical]`.
#[derive(Debug, Default)]
pub struct ZoomIntegrator {
    remaining: f64,
    last_impulse_ms: u64,
    smoothed_rate_hz: f64,
}

impl ZoomIntegrator {
    pub fn push(
        &mut self,
        raw_delta: f64,
        hi_res: bool,
        shift_held: bool,
        now_ms: u64,
        cfg: &ZoomConfig,
    ) {
        if raw_delta == 0.0 {
            return;
        }
        let dt_ms = now_ms.saturating_sub(self.last_impulse_ms).clamp(5, 300) as f64;
        self.last_impulse_ms = now_ms;
        let inst_rate = 1000.0 / dt_ms;
        self.smoothed_rate_hz = self.smoothed_rate_hz * 0.7 + inst_rate * 0.3;

        let sign = if cfg.invert { -1.0 } else { 1.0 };
        let directed = raw_delta * sign;
        if self.remaining != 0.0 && self.remaining.signum() != directed.signum() {
            self.remaining = 0.0;
        }

        let unit = if hi_res { 0.016 } else { 0.022 };
        let mag_in = directed.abs();
        let compressed = if mag_in <= 4.0 {
            mag_in
        } else {
            4.0 + (mag_in - 4.0).powf(0.65)
        } * directed.signum();
        let accel = (1.0
            + ((cfg.acceleration - 1.0).max(0.0) * (self.smoothed_rate_hz / 50.0).min(2.0)))
        .clamp(1.0, 2.2);
        let shift_mult = if shift_held { cfg.shift_boost } else { 1.0 };

        let impulse = (compressed * unit * cfg.gain * accel * shift_mult).clamp(-0.25, 0.25);
        self.remaining = (self.remaining + impulse).clamp(-0.9, 0.9);
    }

    pub fn step(&mut self, dt_ms: f64) -> Option<f64> {
        if self.remaining.abs() < 0.0004 {
            self.remaining = 0.0;
            return None;
        }
        let frac = (1.0 - (-dt_ms / 38.0).exp()).clamp(0.1, 1.0);
        let emit = self.remaining * frac;
        self.remaining -= emit;
        if self.remaining.abs() < 0.0004 {
            self.remaining = 0.0;
        }
        Some(emit)
    }

    pub fn is_active(&self) -> bool {
        self.remaining.abs() >= 0.0004
    }

    pub fn reset(&mut self) {
        self.remaining = 0.0;
        self.smoothed_rate_hz = 0.0;
    }
}

/// Middle-button drag-to-pan integrator with optional coasting inertia on release.
#[derive(Debug, Default)]
pub struct MiddlePanIntegrator {
    dragging: bool,
    vel_x: f64,
    vel_y: f64,
    last_move_ms: u64,
    last_cursor: (f64, f64),
}

impl MiddlePanIntegrator {
    pub fn set_pressed(
        &mut self,
        pressed: bool,
        cursor: (f64, f64),
        now_ms: u64,
        cfg: &MiddlePanConfig,
    ) {
        self.last_cursor = cursor;
        if pressed {
            self.dragging = true;
            self.vel_x = 0.0;
            self.vel_y = 0.0;
            self.last_move_ms = now_ms;
        } else {
            self.dragging = false;
            if !cfg.inertia || now_ms.saturating_sub(self.last_move_ms) > 80 {
                self.vel_x = 0.0;
                self.vel_y = 0.0;
            }
        }
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn on_drag_move(
        &mut self,
        dx: f64,
        dy: f64,
        cursor: (f64, f64),
        now_ms: u64,
        cfg: &MiddlePanConfig,
    ) -> (f64, f64) {
        let dt = now_ms.saturating_sub(self.last_move_ms).clamp(2, 100) as f64;
        self.last_move_ms = now_ms;
        self.last_cursor = cursor;

        let sign = if cfg.invert { -1.0 } else { 1.0 };
        let sx = dx * cfg.gain * sign;
        let sy = dy * cfg.gain * sign;

        // Track velocity in px/ms for inertial release coast.
        self.vel_x = self.vel_x * 0.55 + (sx / dt) * 0.45;
        self.vel_y = self.vel_y * 0.55 + (sy / dt) * 0.45;

        (sx, sy)
    }

    pub fn step_inertia(
        &mut self,
        dt_ms: f64,
        cfg: &MiddlePanConfig,
    ) -> Option<(f64, f64, (f64, f64))> {
        if self.dragging || !cfg.inertia {
            return None;
        }
        let speed = (self.vel_x * self.vel_x + self.vel_y * self.vel_y).sqrt();
        if speed < 0.015 {
            self.vel_x = 0.0;
            self.vel_y = 0.0;
            return None;
        }

        let dx = self.vel_x * dt_ms;
        let dy = self.vel_y * dt_ms;
        let tau = (cfg.decay_ms as f64 / 3.0).max(16.0);
        let decay = (-dt_ms / tau).exp();
        self.vel_x *= decay;
        self.vel_y *= decay;

        Some((dx, dy, self.last_cursor))
    }

    pub fn is_coasting(&self) -> bool {
        !self.dragging && (self.vel_x.abs() >= 0.015 || self.vel_y.abs() >= 0.015)
    }

    pub fn reset(&mut self) {
        self.dragging = false;
        self.vel_x = 0.0;
        self.vel_y = 0.0;
    }
}

/// Optional cross-OS pointer acceleration curve shaper.
pub fn shape_pointer_delta(dx: f64, dy: f64, cfg: &PointerConfig) -> (f64, f64) {
    if !cfg.enabled {
        return (dx, dy);
    }
    let mag = (dx * dx + dy * dy).sqrt();
    if mag < 1e-6 {
        return (0.0, 0.0);
    }
    // Smooth power-law curve: flat at acceleration = 0.0, progressive boost at higher speeds.
    let accel_gain = 1.0 + cfg.acceleration * (mag / 10.0).min(8.0).powf(0.85);
    let scale = cfg.speed * accel_gain;
    (dx * scale, dy * scale)
}

/// Turns fractional scroll steps into the whole pixels an OS scroll event carries,
/// keeping what rounding leaves over for the next step so gentle rolls and the tail
/// of a glide still move the page.
#[derive(Debug, Default)]
pub struct PixelCarry {
    x: f64,
    y: f64,
}

impl PixelCarry {
    pub const fn new() -> Self {
        Self { x: 0.0, y: 0.0 }
    }

    /// Whole pixels to emit now for a step of (`dx`, `dy`).
    pub fn take(&mut self, dx: f64, dy: f64) -> (f64, f64) {
        (Self::axis(&mut self.x, dx), Self::axis(&mut self.y, dy))
    }

    fn axis(carry: &mut f64, delta: f64) -> f64 {
        if delta == 0.0 {
            return 0.0;
        }
        // A reversal starts clean instead of first paying back the old direction.
        if *carry * delta < 0.0 {
            *carry = 0.0;
        }
        let total = *carry + delta;
        // Truncate, so the remainder always points the way the wheel is going.
        let whole = total.trunc();
        *carry = total - whole;
        whole
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gentle_roll_keeps_every_pixel_after_rounding() {
        let cfg = VerticalConfig {
            base_speed: 0.35,
            acceleration: 2.0,
            glide_ms: 140,
            ..Default::default()
        };
        let mut wheel = VerticalIntegrator::default();
        let mut carry = PixelCarry::new();
        let (mut physics, mut emitted, mut rounded_alone) = (0.0, 0.0, 0.0);
        for frame in 0..240u64 {
            if frame < 120 {
                wheel.push(0.1, true, false, (0.0, 0.0), 1000 + frame * 8, &cfg);
            }
            if let Some((dy, _, _)) = wheel.step(8.33, &cfg) {
                physics += dy;
                emitted += carry.take(0.0, dy).1;
                rounded_alone += dy.round();
            }
        }
        assert!(physics > 10.0);
        assert!((0.0..1.0).contains(&(physics - emitted)));
        // Rounding each step by itself used to swallow this whole roll.
        assert_eq!(rounded_alone, 0.0);
    }

    #[test]
    fn pixel_carry_drops_the_remainder_on_reversal() {
        let mut carry = PixelCarry::new();
        assert_eq!(carry.take(0.4, 0.4), (0.0, 0.0));
        assert_eq!(carry.take(0.0, -0.75), (0.0, 0.0));
        assert_eq!(carry.take(0.75, -0.5), (1.0, -1.0));
    }

    #[test]
    fn vertical_integrator_settles_and_respects_shift_boost() {
        let cfg = VerticalConfig::default();
        let mut normal = VerticalIntegrator::default();
        let mut boosted = VerticalIntegrator::default();

        normal.push(2.0, true, false, (100.0, 100.0), 1000, &cfg);
        boosted.push(2.0, true, true, (100.0, 100.0), 1000, &cfg);

        let mut sum_normal = 0.0;
        let mut sum_boosted = 0.0;
        for _ in 0..80 {
            if let Some((d, _, _)) = normal.step(8.33, &cfg) {
                sum_normal += d;
            }
            if let Some((d, _, _)) = boosted.step(8.33, &cfg) {
                sum_boosted += d;
            }
        }
        assert!(!normal.is_active());
        assert!((sum_boosted / sum_normal - cfg.shift_boost).abs() < 0.05);
    }

    #[test]
    fn zoom_is_strictly_decoupled_from_vertical() {
        let z1 = ZoomConfig {
            gain: 1.0,
            ..Default::default()
        };
        let z2 = ZoomConfig {
            gain: 2.0,
            ..Default::default()
        };
        let mut i1 = ZoomIntegrator::default();
        let mut i2 = ZoomIntegrator::default();
        i1.push(3.0, true, false, 100, &z1);
        i2.push(3.0, true, false, 100, &z2);

        let d1 = i1.step(8.33).unwrap();
        let d2 = i2.step(8.33).unwrap();
        assert!((d2 / d1 - 2.0).abs() < 1e-6);
    }

    #[test]
    fn middle_pan_coasts_with_inertia_then_stops() {
        let cfg = MiddlePanConfig::default();
        let mut pan = MiddlePanIntegrator::default();
        pan.set_pressed(true, (500.0, 500.0), 100, &cfg);
        let (sx, sy) = pan.on_drag_move(24.0, -12.0, (524.0, 488.0), 116, &cfg);
        assert_eq!((sx, sy), (24.0, -12.0));
        pan.set_pressed(false, (524.0, 488.0), 120, &cfg);
        assert!(pan.is_coasting());

        let mut frames = 0;
        while pan.step_inertia(8.33, &cfg).is_some() {
            frames += 1;
            assert!(frames < 200);
        }
        assert!(frames > 5);
        assert!(!pan.is_coasting());
    }
}
