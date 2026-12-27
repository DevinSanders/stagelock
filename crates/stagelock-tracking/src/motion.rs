//! 5-Stage Broadcast Smooth PTZ Motion Controller:
//! 1. Adaptive One-Euro Filter on framing anchor & scale
//! 2. Per-axis Nested Dead-Zone with Hysteresis (engage outside outer box, settle inside inner box)
//! 3. Zoom-Compensated PD + Velocity Feed-Forward + optional vMix Tally-Aware Damping
//! 4. S-Curve Acceleration & Jerk Limiting (human fluid-head feathering)
//! 5. Decoupled Slow Zoom + Per-Camera Speed Calibration Mapping

use std::collections::VecDeque;

pub use stagelock_core::CameraCalibration;
use stagelock_core::{FramingConfig, FramingPreset, PtzVelocity, TallyState};

use crate::framing::FramingError;
use crate::one_euro::OneEuroFilter;

/// Conservative physical plant rates used by the rolling command-history Smith Predictor to
/// estimate unseen camera motion still in flight across video-capture + AI + PTZ delay.
const PLANT_PAN_RATE: f32 = 0.75; // frame-widths/sec at 1x wide zoom
const PLANT_TILT_RATE: f32 = 0.60; // frame-heights/sec at 1x wide zoom
const PLANT_ZOOM_RATE: f32 = 0.55; // log-scale/sec

#[derive(Debug, Clone, Copy)]
struct InFlightCmd {
    dt: f32,
    pan: f32,
    tilt: f32,
    zoom: f32,
    visual_mag: f32,
}

#[derive(Debug, Clone, Default)]
struct AxisState {
    engaged: bool,
    velocity: f32,
    accel: f32,
    last_dir: i8,
    reverse_hold_s: f32,
}

pub struct SmoothMotionController {
    filter_x: OneEuroFilter,
    filter_y: OneEuroFilter,
    filter_z: OneEuroFilter,
    pan: AxisState,
    tilt: AxisState,
    zoom: AxisState,
    /// Estimated normalized optical zoom level `[0.0 wide .. 1.0 full tele]`
    estimated_zoom_level: f32,
    /// Remaining duration for gentle post-switch transition damping (prevents slew overshoot)
    transition_damping_s: f32,
    /// Rolling buffer of recently issued PTZ commands still unseen in the delayed video stream
    in_flight: VecDeque<InFlightCmd>,
    in_flight_duration_s: f32,
    calibration: CameraCalibration,
}

impl SmoothMotionController {
    pub fn new(calibration: CameraCalibration) -> Self {
        Self {
            filter_x: OneEuroFilter::new(0.65, 1.6, 1.0),
            filter_y: OneEuroFilter::new(0.55, 1.3, 1.0),
            filter_z: OneEuroFilter::new(0.30, 0.6, 1.0),
            pan: AxisState::default(),
            tilt: AxisState::default(),
            zoom: AxisState::default(),
            estimated_zoom_level: 0.25,
            transition_damping_s: 0.0,
            in_flight: VecDeque::new(),
            in_flight_duration_s: 0.0,
            calibration,
        }
    }

    pub fn set_calibration(&mut self, cal: CameraCalibration) {
        self.calibration = cal;
    }

    pub fn calibration(&self) -> &CameraCalibration {
        &self.calibration
    }

    pub fn reset(&mut self) {
        self.filter_x.reset();
        self.filter_y.reset();
        self.filter_z.reset();
        self.pan = AxisState::default();
        self.tilt = AxisState::default();
        self.zoom = AxisState::default();
        self.transition_damping_s = 0.0;
        self.in_flight.clear();
        self.in_flight_duration_s = 0.0;
    }

    /// Clear stale One-Euro error velocity on target switches while preserving current motor
    /// velocity and in-flight command history so already-sent moves are still accounted for.
    pub fn notify_target_switched(&mut self) {
        self.filter_x.reset();
        self.filter_y.reset();
        self.filter_z.reset();
        self.pan.accel = 0.0;
        self.tilt.accel = 0.0;
        self.zoom.accel = 0.0;
        self.pan.reverse_hold_s = 0.0;
        self.tilt.reverse_hold_s = 0.0;
        self.zoom.reverse_hold_s = 0.0;
        self.transition_damping_s = 1.5;
    }

    fn effective_delay_s(&self) -> f32 {
        (self.calibration.latency_ms / 1000.0).max(0.28).clamp(0.28, 0.70)
    }

    fn prune_and_push_in_flight(&mut self, cmd: InFlightCmd) {
        let delay_s = self.effective_delay_s();
        self.in_flight.push_back(cmd);
        self.in_flight_duration_s += cmd.dt;
        while self.in_flight_duration_s > delay_s {
            if let Some(old) = self.in_flight.pop_front() {
                self.in_flight_duration_s = (self.in_flight_duration_s - old.dt).max(0.0);
            } else {
                self.in_flight_duration_s = 0.0;
                break;
            }
        }
    }

    fn in_flight_displacement(&mut self) -> (f32, f32, f32) {
        let delay_s = self.effective_delay_s();
        while self.in_flight_duration_s > delay_s {
            if let Some(old) = self.in_flight.pop_front() {
                self.in_flight_duration_s = (self.in_flight_duration_s - old.dt).max(0.0);
            } else {
                self.in_flight_duration_s = 0.0;
                break;
            }
        }
        let mut dx = 0.0_f32;
        let mut dy = 0.0_f32;
        let mut dz = 0.0_f32;
        for c in &self.in_flight {
            dx += c.pan * c.dt * PLANT_PAN_RATE * c.visual_mag;
            dy += c.tilt * c.dt * PLANT_TILT_RATE * c.visual_mag;
            dz += c.zoom * c.dt * PLANT_ZOOM_RATE;
        }
        (dx, dy, dz)
    }

    pub fn estimated_zoom_level(&self) -> f32 {
        self.estimated_zoom_level
    }

    pub fn set_estimated_zoom_level(&mut self, level: f32) {
        self.estimated_zoom_level = level.clamp(0.0, 1.0);
    }

    /// Subject horizontal velocity estimated from the One-Euro filter (frame-widths / sec).
    pub fn subject_vx(&self) -> f32 {
        self.filter_x.velocity()
    }

    /// Compute smooth, jerk-limited PTZ velocity commands when subject is actively locked.
    pub fn update_locked(
        &mut self,
        framing: &FramingError,
        config: &FramingConfig,
        tally: TallyState,
        dt: f32,
    ) -> PtzVelocity {
        let dt = dt.clamp(0.005, 0.2);

        // Stage 1: One-Euro adaptive smoothing on framing errors
        let ex = self.filter_x.filter(framing.err_x, dt);
        let ey = self.filter_y.filter(framing.err_y, dt);
        let ez = self.filter_z.filter(framing.err_zoom, dt);

        // Closed-loop visual magnification scaling derived directly from live anatomical scale
        // and shot preset (immune to drifted open-loop zoom integration).
        let scale_mag = (framing.subject_scale / 0.76).clamp(0.85, 4.0);
        let preset_floor = match config.preset {
            FramingPreset::FullHeight => 1.0,
            FramingPreset::WaistUp => 1.65,
            FramingPreset::CloseUp => 2.50,
        };
        let visual_mag = scale_mag.max(preset_floor);
        let zoom_comp = (1.0 / visual_mag).clamp(0.22, 1.0);
        let vel_scale = (1.0 / visual_mag.powf(0.85)).clamp(0.28, 1.0);
        let accel_scale = vel_scale.max(0.45);

        // Tally-aware broadcast damping: gentler on-air movements while Live on Program
        let tally_scale = if tally == TallyState::Program && config.tally_damping_enabled {
            0.62
        } else {
            1.0
        };
        let speed_cap = config.max_speed.clamp(0.1, 1.0) * tally_scale;

        // Tight-shot dead-zone scaling eliminates micro-hunting in Waist-Up / Close-Up
        let dz_mult = match config.preset {
            FramingPreset::FullHeight => 1.0,
            FramingPreset::WaistUp => 1.15,
            FramingPreset::CloseUp => 1.35,
        };
        let eff_dz_x = (config.deadzone_x * dz_mult).clamp(0.02, 0.35);
        let eff_dz_y = (config.deadzone_y * dz_mult).clamp(0.02, 0.35);
        let eff_dz_z = match config.preset {
            FramingPreset::FullHeight => config.deadzone_zoom,
            FramingPreset::WaistUp | FramingPreset::CloseUp => config.deadzone_zoom.max(0.15),
        }
        .clamp(0.05, 0.45);

        self.transition_damping_s = (self.transition_damping_s - dt).max(0.0);
        let in_transition = self.transition_damping_s > 0.0;
        let transition_scale = if in_transition { 0.72 } else { 1.0 };

        // True Command-History Smith Predictor: subtract unseen motion from PTZ commands already
        // in flight during the video-capture + AI + VISCA pipeline delay. Clamped at 0 so we
        // feather/stop early without prematurely commanding a reverse kick before video confirms.
        let delay_s = self.effective_delay_s();
        let (inflight_dx, inflight_dy, inflight_dz) = self.in_flight_displacement();
        let smith_err = |err: f32, inflight: f32| -> f32 {
            let pred = err - inflight;
            if pred * err <= 0.0 {
                0.0
            } else {
                pred
            }
        };
        let sx = smith_err(ex, inflight_dx);
        let sy = smith_err(ey, inflight_dy);
        let sz = smith_err(ez, inflight_dz);

        let lead_s = (delay_s * 0.40).clamp(0.08, 0.18);
        let reverse_hold_window = (delay_s * 0.85).clamp(0.22, 0.45);
        let vx = self.filter_x.velocity();
        let vy = self.filter_y.velocity();
        let vz = self.filter_z.velocity();

        // Gentle walking feed-forward only when NOT switching targets and motion is sustained
        let ff_pan = if !in_transition && vx.abs() > 0.12 && vx * sx > 0.0 {
            vx * 0.08 * zoom_comp
        } else {
            0.0
        };
        let ff_tilt = if !in_transition && vy.abs() > 0.12 && vy * sy > 0.0 {
            vy * 0.06 * zoom_comp
        } else {
            0.0
        };

        let pan_cmd = step_axis(
            &mut self.pan,
            sx,
            vx,
            ff_pan,
            eff_dz_x,
            0.85 * zoom_comp * self.calibration.pan_scale,
            speed_cap * 0.52 * vel_scale * transition_scale,
            1.1 * tally_scale * accel_scale,
            5.0 * tally_scale * accel_scale,
            lead_s,
            reverse_hold_window,
            self.calibration.min_effective_speed,
            dt,
        );

        let tilt_cmd = step_axis(
            &mut self.tilt,
            sy,
            vy,
            ff_tilt,
            eff_dz_y,
            0.70 * zoom_comp * self.calibration.tilt_scale,
            speed_cap * 0.42 * vel_scale * transition_scale,
            0.9 * tally_scale * accel_scale,
            4.2 * tally_scale * accel_scale,
            lead_s,
            reverse_hold_window,
            self.calibration.min_effective_speed,
            dt,
        );

        // Decoupled slow optical zoom with wider tight-shot dead-zone; damp while pan/tilt slews
        // so zoom doesn't fight horizontal/vertical centering.
        let zoom_slew_damp = if pan_cmd.abs() > 0.08 || tilt_cmd.abs() > 0.08 {
            0.55
        } else {
            1.0
        };
        let zoom_cmd = step_axis(
            &mut self.zoom,
            sz,
            vz,
            0.0,
            eff_dz_z,
            0.48 * self.calibration.zoom_scale,
            (speed_cap * 0.40).min(0.28) * zoom_slew_damp,
            0.60 * tally_scale,
            2.5 * tally_scale,
            lead_s,
            reverse_hold_window,
            0.04,
            dt,
        );

        self.prune_and_push_in_flight(InFlightCmd {
            dt,
            pan: pan_cmd,
            tilt: tilt_cmd,
            zoom: zoom_cmd,
            visual_mag,
        });

        // Keep estimated zoom level aligned with measured magnification for UI/diagnostics
        self.estimated_zoom_level = ((visual_mag - 1.0) / 3.0).clamp(0.0, 1.0);

        PtzVelocity {
            pan: pan_cmd,
            tilt: tilt_cmd,
            zoom: zoom_cmd,
        }
    }

    /// Smoothly feather PTZ motion to 0.0 during OccludedHold, Searching, or Tracking Pause.
    pub fn decelerate_to_stop(&mut self, dt: f32) -> PtzVelocity {
        let dt = dt.clamp(0.005, 0.2);
        self.pan.engaged = false;
        self.tilt.engaged = false;
        self.zoom.engaged = false;

        let p = s_curve_ramp(&mut self.pan, 0.0, 2.0, 10.0, dt);
        let t = s_curve_ramp(&mut self.tilt, 0.0, 1.8, 8.5, dt);
        let z = s_curve_ramp(&mut self.zoom, 0.0, 1.0, 5.0, dt);

        let vel = PtzVelocity {
            pan: if p.abs() < 0.015 { 0.0 } else { p },
            tilt: if t.abs() < 0.015 { 0.0 } else { t },
            zoom: if z.abs() < 0.015 { 0.0 } else { z },
        };
        let visual_mag = (1.0 + self.estimated_zoom_level * 3.0).clamp(1.0, 4.0);
        self.prune_and_push_in_flight(InFlightCmd {
            dt,
            pan: vel.pan,
            tilt: vel.tilt,
            zoom: vel.zoom,
            visual_mag,
        });
        vel
    }
}

#[allow(clippy::too_many_arguments)]
fn step_axis(
    axis: &mut AxisState,
    err: f32,
    smooth_derr: f32,
    feed_forward: f32,
    outer_dz: f32,
    kp: f32,
    max_vel: f32,
    max_accel: f32,
    max_jerk: f32,
    lead_s: f32,
    reverse_hold_window: f32,
    min_effective_speed: f32,
    dt: f32,
) -> f32 {
    axis.reverse_hold_s = (axis.reverse_hold_s - dt).max(0.0);

    // Stage 2: Nested Dead-Zone Hysteresis + kinematic Smith-predictor lead-braking
    let inner_settle = outer_dz * 0.45;
    let closing = err * smooth_derr < 0.0;
    let brake_time = axis.velocity.abs() / (max_accel * 2.2).max(0.5) * 0.5;
    let eff_lead_s = lead_s + brake_time;
    let predicted_err = if closing {
        err + smooth_derr * eff_lead_s
    } else {
        err
    };

    if axis.engaged {
        if err.abs() <= inner_settle
            || (closing && (predicted_err * err <= 0.0 || predicted_err.abs() <= inner_settle))
        {
            axis.engaged = false;
            if axis.last_dir != 0 {
                axis.reverse_hold_s = reverse_hold_window;
            }
        }
    } else if err.abs() > outer_dz {
        let req_dir: i8 = if err > 0.0 { 1 } else { -1 };
        let opposite_blocked = axis.reverse_hold_s > 0.0 && req_dir == -axis.last_dir;
        if !opposite_blocked {
            axis.engaged = true;
            axis.last_dir = req_dir;
        }
    }

    let desired_vel = if !axis.engaged {
        0.0
    } else {
        // Continuous approach tapering: drive with latency-predicted error while closing so
        // velocity feathers smoothly down to 0 before reaching target instead of overshooting.
        let eff_err = if closing {
            if predicted_err * err <= 0.0 {
                0.0
            } else {
                predicted_err
            }
        } else {
            err
        };
        let shaped = (eff_err.abs() * 0.60 + (eff_err.abs() - inner_settle).max(0.0) * 0.40)
            * eff_err.signum();
        let raw = shaped * kp + feed_forward;
        raw.clamp(-max_vel, max_vel)
    };

    // Stage 4: S-Curve Acceleration & Jerk Limiting (stronger zero-overshoot braking to stop)
    let v = s_curve_ramp(axis, desired_vel, max_accel, max_jerk, dt);

    // Motor deadband guard: cleanly zero out tiny residual commands when settling
    if !axis.engaged && v.abs() < min_effective_speed {
        axis.velocity = 0.0;
        axis.accel = 0.0;
        return 0.0;
    }

    v.clamp(-1.0, 1.0)
}

fn s_curve_ramp(axis: &mut AxisState, target_vel: f32, max_accel: f32, max_jerk: f32, dt: f32) -> f32 {
    let braking_to_zero = target_vel.abs() < 1e-4;
    let eff_accel = if braking_to_zero {
        max_accel * 2.2
    } else {
        max_accel
    };
    let eff_jerk = if braking_to_zero {
        max_jerk * 2.5
    } else {
        max_jerk
    };

    let prev_v = axis.velocity;
    let desired_accel = ((target_vel - prev_v) / dt).clamp(-eff_accel, eff_accel);
    let da = (desired_accel - axis.accel).clamp(-eff_jerk * dt, eff_jerk * dt);
    axis.accel += da;
    let next_v = prev_v + axis.accel * dt;

    // Never overshoot target velocity (eliminates reverse-kick pulses when stopping)
    if (prev_v - target_vel) * (next_v - target_vel) <= 0.0 {
        axis.velocity = target_vel;
        axis.accel = 0.0;
    } else {
        axis.velocity = next_v;
    }

    if braking_to_zero && axis.velocity.abs() < 0.01 {
        axis.velocity = 0.0;
        axis.accel = 0.0;
    }
    axis.velocity
}

#[cfg(test)]
mod tests {
    use super::*;
    use stagelock_core::NormalizedRect;

    fn err(ex: f32, ey: f32, ez: f32) -> FramingError {
        FramingError {
            subject_x: 0.5 + ex,
            subject_y: 0.3 - ey,
            subject_scale: 0.5,
            target_x: 0.5,
            target_y: 0.3,
            target_scale: 0.5,
            err_x: ex,
            err_y: ey,
            err_zoom: ez,
            deadzone: NormalizedRect { x: 0.42, y: 0.24, width: 0.16, height: 0.12 },
        }
    }

    #[test]
    fn nested_deadzone_stays_strictly_zero_on_micro_movements() {
        let mut ctrl = SmoothMotionController::new(CameraCalibration::default());
        let cfg = FramingConfig::default(); // deadzone_x = 0.08

        for i in 0..45 {
            let sway = if i % 2 == 0 { 0.05 } else { -0.05 }; // inside ±0.08 quiet zone
            let cmd = ctrl.update_locked(&err(sway, 0.03, 0.06), &cfg, TallyState::Off, 0.033);
            assert_eq!(cmd.pan, 0.0, "micro sway inside deadzone must emit 0.0 pan");
            assert_eq!(cmd.tilt, 0.0, "micro sway inside deadzone must emit 0.0 tilt");
            assert_eq!(cmd.zoom, 0.0, "small scale variance must not breathe zoom");
        }
    }

    #[test]
    fn tally_program_dampens_maximum_velocity() {
        let mut off_air = SmoothMotionController::new(CameraCalibration::default());
        let mut on_air = SmoothMotionController::new(CameraCalibration::default());
        let cfg = FramingConfig::default();

        let mut v_off = 0.0_f32;
        let mut v_on = 0.0_f32;
        for _ in 0..40 {
            v_off = v_off.max(off_air.update_locked(&err(0.45, 0.0, 0.0), &cfg, TallyState::Off, 0.033).pan);
            v_on = v_on.max(on_air.update_locked(&err(0.45, 0.0, 0.0), &cfg, TallyState::Program, 0.033).pan);
        }
        assert!(v_off > v_on * 1.25, "Program tally should dampen peak pan speed ({v_on:.3} vs {v_off:.3})");
    }

    #[test]
    fn braking_to_zero_never_reverses_and_close_up_scales_speed_down() {
        // Verify zero reverse-kick when ramping from +0.35 straight to 0.0
        let mut axis = AxisState {
            engaged: false,
            velocity: 0.35,
            accel: 0.2,
            last_dir: 1,
            reverse_hold_s: 0.0,
        };
        for _ in 0..30 {
            let v = s_curve_ramp(&mut axis, 0.0, 2.0, 9.0, 0.033);
            assert!(v >= 0.0, "braking from positive velocity must never kick negative, got {v:.4}");
        }
        assert_eq!(axis.velocity, 0.0);

        // Verify Close-Up emits significantly gentler pan speed than Full-Height for same error
        let mut full = SmoothMotionController::new(CameraCalibration::default());
        let mut close = SmoothMotionController::new(CameraCalibration::default());
        let mut cfg_full = FramingConfig::default();
        cfg_full.preset = FramingPreset::FullHeight;
        let mut cfg_close = FramingConfig::default();
        cfg_close.preset = FramingPreset::CloseUp;

        let mut e_full = err(0.30, 0.0, 0.0);
        e_full.subject_scale = 0.76;
        let mut e_close = err(0.30, 0.0, 0.0);
        e_close.subject_scale = 2.45;

        let mut peak_full = 0.0_f32;
        let mut peak_close = 0.0_f32;
        for _ in 0..35 {
            peak_full = peak_full.max(full.update_locked(&e_full, &cfg_full, TallyState::Off, 0.033).pan);
            peak_close = peak_close.max(close.update_locked(&e_close, &cfg_close, TallyState::Off, 0.033).pan);
        }
        assert!(
            peak_close < peak_full * 0.55,
            "Close-Up peak pan ({peak_close:.3}) should be <55% of Full-Height ({peak_full:.3})"
        );
    }

    #[test]
    fn notify_target_switched_clears_stale_velocity_spike() {
        let mut ctrl = SmoothMotionController::new(CameraCalibration::default());
        let cfg = FramingConfig::default();

        // Settle on Subject A at center
        for _ in 0..10 {
            ctrl.update_locked(&err(0.0, 0.0, 0.0), &cfg, TallyState::Off, 0.033);
        }
        // Switch instantaneously to Subject B (+0.40 right)
        ctrl.notify_target_switched();
        assert_eq!(ctrl.subject_vx(), 0.0);
        let cmd = ctrl.update_locked(&err(0.40, 0.0, 0.0), &cfg, TallyState::Off, 0.033);
        assert_eq!(ctrl.subject_vx(), 0.0, "first frame after target switch must have zero phantom velocity");
        assert!(cmd.pan.abs() < 0.15, "first frame after target switch must feather smoothly, got {:.3}", cmd.pan);
    }

    #[test]
    fn smith_predictor_tapers_command_during_dead_time_before_video_moves() {
        let mut ctrl = SmoothMotionController::new(CameraCalibration {
            latency_ms: 400.0,
            ..CameraCalibration::default()
        });
        let mut cfg = FramingConfig::default();
        cfg.preset = FramingPreset::CloseUp;
        let mut e = err(0.30, 0.0, 0.0);
        e.subject_scale = 2.45; // Close-Up visual magnification ~3.2x

        // Hold constant err = +0.30 (simulating frozen delayed video stream)
        let mut peak = 0.0_f32;
        let mut last = 0.0_f32;
        for _ in 0..25 {
            last = ctrl.update_locked(&e, &cfg, TallyState::Off, 0.033).pan;
            peak = peak.max(last);
        }
        assert!(
            last < peak * 0.90,
            "Smith predictor must taper pan command while commands are in flight (peak={peak:.3}, last={last:.3})"
        );
    }
}
