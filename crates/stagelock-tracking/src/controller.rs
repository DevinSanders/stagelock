//! Unified per-camera closed-loop tracking + auto-framing + auto-focus controller.
//! Each PTZ camera runs its own independent `CameraTrackingController` instance so multiple
//! cameras track different subjects simultaneously without interference.

use stagelock_core::{
    DetectedSubject, FocusMonitorState, FramingConfig, NormalizedRect, PtzVelocity, TallyState,
    TrackingState,
};
use stagelock_ptz::FocusCommand;

use crate::autofocus::AutoFocusController;
use crate::framing::FramingSolver;
pub use crate::motion::CameraCalibration;
use crate::motion::SmoothMotionController;

#[derive(Debug, Clone)]
pub struct TrackingTickOutput {
    pub ptz_velocity: PtzVelocity,
    pub target_anchor: [f32; 2],
    pub deadzone: NormalizedRect,
    pub focus_state: FocusMonitorState,
    pub focus_command: Option<FocusCommand>,
    pub should_send_ptz: bool,
}

pub struct CameraTrackingController {
    framing: FramingSolver,
    motion: SmoothMotionController,
    autofocus: AutoFocusController,
    manual_override_hold_s: f32,
    was_moving: bool,
    last_locked_track_id: Option<u64>,
}

impl CameraTrackingController {
    pub fn new(calibration: CameraCalibration) -> Self {
        Self {
            framing: FramingSolver::new(),
            motion: SmoothMotionController::new(calibration),
            autofocus: AutoFocusController::new(),
            manual_override_hold_s: 0.0,
            was_moving: false,
            last_locked_track_id: None,
        }
    }

    pub fn set_calibration(&mut self, cal: CameraCalibration) {
        self.motion.set_calibration(cal);
    }

    pub fn calibration(&self) -> &CameraCalibration {
        self.motion.calibration()
    }

    /// Notify controller that the operator manually moved the joystick or recalled a preset,
    /// pausing automated commands briefly so manual control always takes priority.
    pub fn notify_manual_override(&mut self, hold_seconds: f32) {
        self.manual_override_hold_s = hold_seconds.max(0.5);
        self.motion.reset();
        self.was_moving = false;
        self.last_locked_track_id = None;
    }

    /// Execute one closed-loop control tick (`dt` typically ~0.033s at 30 Hz).
    pub fn tick(
        &mut self,
        config: &FramingConfig,
        tracking_state: TrackingState,
        locked_subject: Option<&DetectedSubject>,
        face_sharpness: f32,
        tally: TallyState,
        dt: f32,
    ) -> TrackingTickOutput {
        let dt = dt.clamp(0.005, 0.2);

        if self.manual_override_hold_s > 0.0 {
            self.manual_override_hold_s = (self.manual_override_hold_s - dt).max(0.0);
            let anchor = self.framing.current_anchor(config.preset);
            return TrackingTickOutput {
                ptz_velocity: PtzVelocity::default(),
                target_anchor: anchor,
                deadzone: make_deadzone(anchor, config),
                focus_state: FocusMonitorState::MotionGated,
                focus_command: None,
                should_send_ptz: false,
            };
        }

        if !config.auto_track_enabled {
            self.last_locked_track_id = None;
            let vel = if self.was_moving {
                self.motion.decelerate_to_stop(dt)
            } else {
                PtzVelocity::default()
            };
            let is_moving = is_nonzero(vel);
            let should_send = is_moving || self.was_moving;
            self.was_moving = is_moving;
            let anchor = self.framing.current_anchor(config.preset);
            return TrackingTickOutput {
                ptz_velocity: vel,
                target_anchor: anchor,
                deadzone: make_deadzone(anchor, config),
                focus_state: FocusMonitorState::Sharp,
                focus_command: None,
                should_send_ptz: should_send,
            };
        }

        let (vel, anchor, deadzone, subject_locked) = match (tracking_state, locked_subject) {
            (TrackingState::Locked, Some(subject)) => {
                // Switching targets (or acquiring a fresh lock) must clear stale One-Euro error
                // velocity and engage gentle transition damping to eliminate slew overshoot.
                if self.last_locked_track_id != Some(subject.track_id) {
                    self.motion.notify_target_switched();
                    self.framing.reset();
                    self.last_locked_track_id = Some(subject.track_id);
                }
                let svx = self.motion.subject_vx();
                let ferr = self.framing.compute(subject, config, svx, dt);
                let vel = self.motion.update_locked(&ferr, config, tally, dt);
                (vel, [ferr.target_x, ferr.target_y], ferr.deadzone, true)
            }
            // OccludedHold or Searching: smoothly feather to a stop without swinging wildly
            _ => {
                if tracking_state == TrackingState::Idle {
                    self.last_locked_track_id = None;
                }
                let vel = self.motion.decelerate_to_stop(dt);
                let anchor = self.framing.current_anchor(config.preset);
                (vel, anchor, make_deadzone(anchor, config), false)
            }
        };

        let is_moving = is_nonzero(vel);
        let should_send_ptz = is_moving || self.was_moving;
        self.was_moving = is_moving;

        let af = self.autofocus.update(
            config.auto_focus_enabled,
            config.focus_strategy,
            face_sharpness,
            subject_locked,
            vel,
            self.motion.subject_vx(),
            dt,
        );

        TrackingTickOutput {
            ptz_velocity: vel,
            target_anchor: anchor,
            deadzone,
            focus_state: af.state,
            focus_command: af.command,
            should_send_ptz,
        }
    }
}

fn is_nonzero(v: PtzVelocity) -> bool {
    v.pan.abs() > 1e-3 || v.tilt.abs() > 1e-3 || v.zoom.abs() > 1e-3
}

fn make_deadzone(anchor: [f32; 2], cfg: &FramingConfig) -> NormalizedRect {
    NormalizedRect {
        x: (anchor[0] - cfg.deadzone_x).clamp(0.0, 1.0),
        y: (anchor[1] - cfg.deadzone_y).clamp(0.0, 1.0),
        width: (cfg.deadzone_x * 2.0).min(1.0),
        height: (cfg.deadzone_y * 2.0).min(1.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use stagelock_core::{FramingPreset, Keypoint2D, RuleOfThirds};

    /// Closed-loop virtual PTZ camera simulator with 165ms pipeline latency (5 frames @ 30fps).
    struct SimCamera {
        cam_pan: f32,
        cam_tilt: f32,
        cam_zoom: f32, // optical scale multiplier (1.0 = wide, 2.5 = close-up)
        cmd_queue: VecDeque<PtzVelocity>,
    }

    impl SimCamera {
        fn new() -> Self {
            let mut q = VecDeque::new();
            for _ in 0..5 {
                q.push_back(PtzVelocity::default());
            }
            Self {
                cam_pan: 0.0,
                cam_tilt: 0.0,
                cam_zoom: 1.0,
                cmd_queue: q,
            }
        }

        fn step(&mut self, next_cmd: PtzVelocity, dt: f32) {
            self.cmd_queue.push_back(next_cmd);
            let active = self.cmd_queue.pop_front().unwrap_or_default();
            self.cam_pan += active.pan * 0.45 * dt;
            self.cam_tilt += active.tilt * 0.35 * dt;
            self.cam_zoom = (self.cam_zoom + active.zoom * 0.55 * dt).clamp(0.6, 3.0);
        }

        fn observe_speaker(&self, world_x: f32, world_y: f32, world_h: f32) -> DetectedSubject {
            let screen_x = 0.5 + (world_x - self.cam_pan) * self.cam_zoom;
            let screen_eye_y = 0.30 - (world_y - self.cam_tilt) * self.cam_zoom;
            let screen_h = world_h * self.cam_zoom;
            let screen_w = screen_h * 0.32;

            DetectedSubject {
                track_id: 1,
                bbox: NormalizedRect {
                    x: (screen_x - screen_w * 0.5).clamp(0.0, 1.0),
                    y: (screen_eye_y - screen_h * 0.15).clamp(0.0, 1.0),
                    width: screen_w.clamp(0.05, 0.9),
                    height: screen_h.clamp(0.08, 0.95),
                },
                confidence: 0.96,
                is_locked: true,
                identity_similarity: Some(0.95),
                keypoints: vec![
                    Keypoint2D { x: screen_x, y: screen_eye_y + 0.01, score: 0.96 },
                    Keypoint2D { x: screen_x - 0.01, y: screen_eye_y, score: 0.96 },
                    Keypoint2D { x: screen_x + 0.01, y: screen_eye_y, score: 0.96 },
                    Keypoint2D { x: screen_x - screen_w * 0.45, y: screen_eye_y + screen_h * 0.18, score: 0.95 },
                    Keypoint2D { x: screen_x + screen_w * 0.45, y: screen_eye_y + screen_h * 0.18, score: 0.95 },
                    Keypoint2D { x: screen_x - screen_w * 0.32, y: screen_eye_y + screen_h * 0.50, score: 0.93 },
                    Keypoint2D { x: screen_x + screen_w * 0.32, y: screen_eye_y + screen_h * 0.50, score: 0.93 },
                    Keypoint2D { x: screen_x - screen_w * 0.25, y: screen_eye_y + screen_h * 0.85, score: 0.90 },
                    Keypoint2D { x: screen_x + screen_w * 0.25, y: screen_eye_y + screen_h * 0.85, score: 0.90 },
                ],
                face_sharpness: Some(0.88),
            }
        }
    }

    #[test]
    fn closed_loop_step_response_converges_cleanly_without_overshoot_or_jitter() {
        let mut cam = SimCamera::new();
        let mut ctrl = CameraTrackingController::new(CameraCalibration::default());
        let mut cfg = FramingConfig::default();
        cfg.auto_track_enabled = true;
        cfg.preset = FramingPreset::WaistUp;
        cfg.rule_of_thirds = RuleOfThirds::LeftThird;

        let dt = 1.0 / 30.0;
        let speaker_world_x = 0.28; // stepped to the right of stage
        let mut max_overshoot_left = 0.0_f32;

        for frame in 0..360 {
            let subj = cam.observe_speaker(speaker_world_x, 0.0, 0.48);
            let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&subj), 0.88, TallyState::Off, dt);
            cam.step(out.ptz_velocity, dt);

            if frame > 40 {
                let err_x = subj.keypoints[0].x - out.target_anchor[0];
                if err_x < 0.0 {
                    max_overshoot_left = max_overshoot_left.max(-err_x);
                }
            }
        }

        let final_subj = cam.observe_speaker(speaker_world_x, 0.0, 0.48);
        let final_out = ctrl.tick(&cfg, TrackingState::Locked, Some(&final_subj), 0.88, TallyState::Off, dt);
        let final_err_x = (final_subj.keypoints[0].x - 0.333).abs();

        assert!(final_err_x < 0.06, "expected clean convergence to Left Third (~0.333), err={final_err_x:.3}");
        assert!(max_overshoot_left < 0.09, "must not wildly overshoot target (overshoot={max_overshoot_left:.3})");
        assert_eq!(final_out.ptz_velocity.pan, 0.0, "must settle cleanly to 0.0 pan with zero steady-state jitter");
    }

    #[test]
    fn three_independent_ptz_cameras_track_different_subjects_simultaneously() {
        let presets = [
            (FramingPreset::CloseUp, RuleOfThirds::LeftThird, 0.25_f32),
            (FramingPreset::WaistUp, RuleOfThirds::Center, -0.22_f32),
            (FramingPreset::FullHeight, RuleOfThirds::RightThird, 0.18_f32),
        ];

        let mut cams = [SimCamera::new(), SimCamera::new(), SimCamera::new()];
        let mut ctrls = [
            CameraTrackingController::new(CameraCalibration::default()),
            CameraTrackingController::new(CameraCalibration::default()),
            CameraTrackingController::new(CameraCalibration::default()),
        ];

        let dt = 1.0 / 30.0;
        for _ in 0..180 {
            for i in 0..3 {
                let mut cfg = FramingConfig::default();
                cfg.auto_track_enabled = true;
                cfg.preset = presets[i].0;
                cfg.rule_of_thirds = presets[i].1;
                let subj = cams[i].observe_speaker(presets[i].2, 0.0, 0.45);
                let out = ctrls[i].tick(&cfg, TrackingState::Locked, Some(&subj), 0.85, TallyState::Off, dt);
                cams[i].step(out.ptz_velocity, dt);
            }
        }

        // Camera 0 (Close-Up) should zoom in tighter than Camera 2 (Full Height)
        assert!(
            cams[0].cam_zoom > cams[2].cam_zoom,
            "Close-Up cam zoom ({:.2}) should exceed Full-Height cam zoom ({:.2})",
            cams[0].cam_zoom,
            cams[2].cam_zoom
        );
        // Camera 0 panned right (+), Camera 1 panned left (-)
        assert!(cams[0].cam_pan > 0.10);
        assert!(cams[1].cam_pan < -0.10);
    }

    #[test]
    fn manual_override_suppresses_tracking_ptz_for_full_hold_duration() {
        let cam = SimCamera::new();
        let mut ctrl = CameraTrackingController::new(CameraCalibration::default());
        let mut cfg = FramingConfig::default();
        cfg.auto_track_enabled = true;

        let subj = cam.observe_speaker(0.45, 0.0, 0.45);
        ctrl.notify_manual_override(1.0);

        for _ in 0..25 {
            let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&subj), 0.85, TallyState::Off, 0.033);
            assert!(!out.should_send_ptz, "manual override must not fight operator joystick");
            assert_eq!(out.ptz_velocity.pan, 0.0);
        }

        // Once 1.0s expires, tracking resumes driving toward speaker
        let mut resumed = false;
        for _ in 0..20 {
            let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&subj), 0.85, TallyState::Off, 0.05);
            if out.should_send_ptz && out.ptz_velocity.pan > 0.01 {
                resumed = true;
                break;
            }
        }
        assert!(resumed, "auto-tracking should resume after manual override expires");
    }

    #[test]
    fn disabling_auto_track_feathers_motion_to_zero_and_stops_sending() {
        let cam = SimCamera::new();
        let mut ctrl = CameraTrackingController::new(CameraCalibration::default());
        let mut cfg = FramingConfig::default();
        cfg.auto_track_enabled = true;
        let subj = cam.observe_speaker(0.40, 0.0, 0.45);

        // Ramp into active motion
        for _ in 0..15 {
            ctrl.tick(&cfg, TrackingState::Locked, Some(&subj), 0.85, TallyState::Off, 0.033);
        }

        // Disable auto-track: must decelerate cleanly to zero and stop sending commands
        cfg.auto_track_enabled = false;
        let mut last = ctrl.tick(&cfg, TrackingState::Idle, Some(&subj), 0.85, TallyState::Off, 0.033);
        for _ in 0..45 {
            last = ctrl.tick(&cfg, TrackingState::Idle, Some(&subj), 0.85, TallyState::Off, 0.033);
        }
        assert_eq!(last.ptz_velocity.pan, 0.0);
        assert_eq!(last.ptz_velocity.tilt, 0.0);
        assert!(!last.should_send_ptz, "idle controller must stop flooding PTZ bus");
    }

    #[test]
    fn closed_loop_preset_transitions_zoom_accurately_even_when_legs_and_hips_clip() {
        let mut cam = SimCamera::new();
        cam.cam_zoom = 1.0;
        let mut ctrl = CameraTrackingController::new(CameraCalibration::default());
        let mut cfg = FramingConfig::default();
        cfg.auto_track_enabled = true;
        cfg.rule_of_thirds = RuleOfThirds::Center;

        // Observe a standing speaker with physically accurate 16:9 proportions,
        // clipping the bbox at [0..1] and dropping off-screen keypoints (y > 0.98 or y < 0.02).
        let observe_realistic = |cam: &SimCamera| -> DetectedSubject {
            let world_h = 0.76_f32;
            let screen_x = 0.5 + (0.0 - cam.cam_pan) * cam.cam_zoom;
            let screen_h = world_h * cam.cam_zoom;
            let screen_eye_y = 0.25 - (0.0 - cam.cam_tilt) * cam.cam_zoom;
            let sh_w = screen_h * 0.145;
            let raw_top = screen_eye_y - screen_h * 0.12;
            let raw_bot = raw_top + screen_h;
            let raw_left = screen_x - sh_w * 0.65;
            let raw_right = screen_x + sh_w * 0.65;

            let y1 = raw_top.clamp(0.0, 1.0);
            let y2 = raw_bot.clamp(0.0, 1.0);
            let x1 = raw_left.clamp(0.0, 1.0);
            let x2 = raw_right.clamp(0.0, 1.0);

            let kp = |x: f32, y: f32| -> Keypoint2D {
                let visible = (0.02..=0.98).contains(&y) && (0.02..=0.98).contains(&x);
                Keypoint2D { x, y, score: if visible { 0.95 } else { 0.0 } }
            };

            let mut kps = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.0 }; 17];
            kps[0] = kp(screen_x, screen_eye_y + screen_h * 0.02);
            kps[1] = kp(screen_x - screen_h * 0.011, screen_eye_y);
            kps[2] = kp(screen_x + screen_h * 0.011, screen_eye_y);
            kps[5] = kp(screen_x - sh_w * 0.5, screen_eye_y + screen_h * 0.145);
            kps[6] = kp(screen_x + sh_w * 0.5, screen_eye_y + screen_h * 0.145);
            kps[11] = kp(screen_x - sh_w * 0.35, screen_eye_y + screen_h * 0.45);
            kps[12] = kp(screen_x + sh_w * 0.35, screen_eye_y + screen_h * 0.45);
            kps[15] = kp(screen_x - sh_w * 0.25, screen_eye_y + screen_h * 0.86);
            kps[16] = kp(screen_x + sh_w * 0.25, screen_eye_y + screen_h * 0.86);

            DetectedSubject {
                track_id: 1,
                bbox: NormalizedRect {
                    x: x1,
                    y: y1,
                    width: (x2 - x1).max(0.05),
                    height: (y2 - y1).max(0.05),
                },
                confidence: 0.96,
                is_locked: true,
                identity_similarity: Some(0.95),
                keypoints: kps,
                face_sharpness: Some(0.9),
            }
        };

        let run_preset = |cam: &mut SimCamera,
                          ctrl: &mut CameraTrackingController,
                          cfg: &mut FramingConfig,
                          preset: FramingPreset,
                          frames: usize| {
            cfg.preset = preset;
            for _ in 0..frames {
                let s = observe_realistic(cam);
                let out = ctrl.tick(cfg, TrackingState::Locked, Some(&s), 0.9, TallyState::Off, 1.0 / 30.0);
                // Allow wider simulated zoom range (0.6..4.0) to hit full Close-Up (3.2x)
                cam.cmd_queue.push_back(out.ptz_velocity);
                let active = cam.cmd_queue.pop_front().unwrap_or_default();
                cam.cam_pan += active.pan * 0.45 / 30.0;
                cam.cam_tilt += active.tilt * 0.35 / 30.0;
                cam.cam_zoom = (cam.cam_zoom + active.zoom * 1.6 / 30.0).clamp(0.6, 4.0);
            }
            let final_s = observe_realistic(cam);
            (cam.cam_zoom, final_s.keypoints[1].y)
        };

        let (z_full_1, _y_full_1) = run_preset(&mut cam, &mut ctrl, &mut cfg, FramingPreset::FullHeight, 150);
        let (z_waist_1, y_waist_1) = run_preset(&mut cam, &mut ctrl, &mut cfg, FramingPreset::WaistUp, 180);
        let (z_close, y_close) = run_preset(&mut cam, &mut ctrl, &mut cfg, FramingPreset::CloseUp, 220);
        // Now verify zooming BACK OUT when legs & hips are clipped off-screen!
        let (z_waist_2, _y_waist_2) = run_preset(&mut cam, &mut ctrl, &mut cfg, FramingPreset::WaistUp, 220);
        let (z_full_2, y_full_2) = run_preset(&mut cam, &mut ctrl, &mut cfg, FramingPreset::FullHeight, 260);

        assert!(
            z_close > z_waist_1 * 1.35 && z_waist_1 > z_full_1 * 1.50,
            "zoom-in sequence must scale monotonically: full={z_full_1:.2}, waist={z_waist_1:.2}, close={z_close:.2}"
        );
        assert!(
            z_waist_2 < z_close * 0.78 && z_full_2 < z_waist_2 * 0.68,
            "zoom-out sequence must recover from clipped legs/hips: close={z_close:.2}, waist={z_waist_2:.2}, full={z_full_2:.2}"
        );
        assert!((z_full_2 - 1.0).abs() < 0.22, "expected FullHeight return near 1.0x, got {z_full_2:.2}");
        assert!((y_close - 0.333).abs() < 0.08, "close-up eyes should sit near upper third, got {y_close:.3}");
        assert!((y_waist_1 - 0.26).abs() < 0.08, "waist-up eyes should sit near 0.26, got {y_waist_1:.3}");
        assert!((y_full_2 - 0.17).abs() < 0.08, "full-height eyes should sit near 0.17, got {y_full_2:.3}");
    }

    #[test]
    fn high_latency_close_up_and_waist_up_avoid_overcorrection_and_jitter() {
        // 1. Close-Up (3.2x zoom) with 233ms (7-frame @ 30fps) latency: smooth pan, minimal overshoot, zero reversals
        let mut q: VecDeque<PtzVelocity> = VecDeque::from(vec![PtzVelocity::default(); 7]);
        let mut cam_pan = 0.0_f32;
        let cam_zoom = 3.2_f32;
        let mut ctrl = CameraTrackingController::new(CameraCalibration {
            latency_ms: 233.0,
            ..CameraCalibration::default()
        });
        let mut cfg = FramingConfig::default();
        cfg.auto_track_enabled = true;
        cfg.preset = FramingPreset::CloseUp;
        cfg.rule_of_thirds = RuleOfThirds::Center;

        let world_x = 0.25 / cam_zoom; // 0.25 frame width to the right
        let dt = 1.0 / 30.0;
        let mut max_overshoot = 0.0_f32;
        let mut prev_sign = 0_i8;
        let mut reversals = 0_u32;

        let make_cu_subj = |pan: f32, eye_y: f32, sh_half: f32, hip_y: Option<f32>| {
            let sx = 0.5 + (world_x - pan) * cam_zoom;
            let mut kps = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.0 }; 17];
            kps[1] = Keypoint2D { x: sx - 0.027, y: eye_y, score: 0.96 };
            kps[2] = Keypoint2D { x: sx + 0.027, y: eye_y, score: 0.96 };
            kps[5] = Keypoint2D { x: sx - sh_half, y: eye_y + 0.355, score: 0.95 };
            kps[6] = Keypoint2D { x: sx + sh_half, y: eye_y + 0.355, score: 0.95 };
            if let Some(hy) = hip_y {
                kps[11] = Keypoint2D { x: sx - sh_half * 0.7, y: hy, score: 0.92 };
                kps[12] = Keypoint2D { x: sx + sh_half * 0.7, y: hy, score: 0.92 };
            }
            DetectedSubject {
                track_id: 1,
                bbox: NormalizedRect {
                    x: (sx - sh_half * 1.2).clamp(0.0, 1.0),
                    y: 0.05,
                    width: (sh_half * 2.4).clamp(0.08, 0.95),
                    height: 0.92,
                },
                confidence: 0.96,
                is_locked: true,
                identity_similarity: Some(0.95),
                keypoints: kps,
                face_sharpness: Some(0.9),
            }
        };

        let mut last_out = None;
        for _ in 0..260 {
            let s = make_cu_subj(cam_pan, 0.333, 0.178, None);
            let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&s), 0.9, TallyState::Off, dt);
            let p = out.ptz_velocity.pan;
            let sign = if p > 0.02 { 1 } else if p < -0.02 { -1 } else { 0 };
            if sign != 0 {
                if prev_sign != 0 && sign != prev_sign {
                    reversals += 1;
                }
                prev_sign = sign;
            }
            q.push_back(out.ptz_velocity);
            let active = q.pop_front().unwrap_or_default();
            cam_pan += active.pan * 0.45 * dt;
            let err_x = s.keypoints[1].x * 0.5 + s.keypoints[2].x * 0.5 - 0.5;
            if err_x < 0.0 {
                max_overshoot = max_overshoot.max(-err_x);
            }
            last_out = Some(out);
        }
        assert!(max_overshoot < 0.04, "Close-Up overshoot must stay < 0.04, got {max_overshoot:.4}");
        assert_eq!(reversals, 0, "Close-Up pan must not oscillate/reverse directions");
        assert_eq!(last_out.unwrap().ptz_velocity.pan, 0.0, "Close-Up must settle to exact 0.0 pan");

        // 2. Waist-Up with flickering hips across y=0.92..0.97 + nodding (±0.025) + turning shoulders (±25%)
        let mut wu_ctrl = CameraTrackingController::new(CameraCalibration::default());
        let mut wu_cfg = FramingConfig::default();
        wu_cfg.auto_track_enabled = true;
        wu_cfg.preset = FramingPreset::WaistUp;
        wu_cfg.rule_of_thirds = RuleOfThirds::Center;

        for i in 0..90 {
            let phase = i as f32 * 0.35;
            let nod_y = 0.26 + phase.sin() * 0.025;
            let hip_y = 0.945 + (phase * 0.7).cos() * 0.025;
            let sh_half = 0.107 * (1.0 - 0.25 * (phase * 0.4).sin().abs());
            let mut s = make_cu_subj(world_x, nod_y, sh_half, Some(hip_y));
            s.keypoints[5].y = nod_y + 0.215;
            s.keypoints[6].y = nod_y + 0.215;
            let out = wu_ctrl.tick(&wu_cfg, TrackingState::Locked, Some(&s), 0.9, TallyState::Off, dt);
            assert_eq!(out.ptz_velocity.zoom, 0.0, "Waist-Up hip flicker/rotation must emit 0.0 zoom");
            assert_eq!(out.ptz_velocity.tilt, 0.0, "Waist-Up nodding must emit 0.0 tilt");
        }
    }

    #[test]
    fn switching_subjects_across_frame_glides_cleanly_without_overshoot() {
        let dt = 1.0 / 30.0;
        let run_preset_switch = |preset: FramingPreset, cam_zoom: f32| {
            let mut q: VecDeque<PtzVelocity> = VecDeque::from(vec![PtzVelocity::default(); 7]);
            let mut cam_pan = 0.0_f32;
            let mut ctrl = CameraTrackingController::new(CameraCalibration {
                latency_ms: 233.0,
                ..CameraCalibration::default()
            });
            let mut cfg = FramingConfig::default();
            cfg.auto_track_enabled = true;
            cfg.preset = preset;
            cfg.rule_of_thirds = RuleOfThirds::Center;

            let make_subj = |track_id: u64, world_x: f32, pan: f32| {
                let sx = 0.5 + (world_x - pan) * cam_zoom;
                let eye_y = if preset == FramingPreset::CloseUp { 0.333 } else { 0.26 };
                let sh_dy = if preset == FramingPreset::CloseUp { 0.355 } else { 0.215 };
                let sh_half = if preset == FramingPreset::CloseUp { 0.178 } else { 0.107 };
                let mut kps = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.0 }; 17];
                kps[1] = Keypoint2D { x: sx - 0.02, y: eye_y, score: 0.96 };
                kps[2] = Keypoint2D { x: sx + 0.02, y: eye_y, score: 0.96 };
                kps[5] = Keypoint2D { x: sx - sh_half, y: eye_y + sh_dy, score: 0.95 };
                kps[6] = Keypoint2D { x: sx + sh_half, y: eye_y + sh_dy, score: 0.95 };
                DetectedSubject {
                    track_id,
                    bbox: NormalizedRect {
                        x: (sx - sh_half * 1.2).clamp(0.0, 1.0),
                        y: 0.05,
                        width: (sh_half * 2.4).clamp(0.08, 0.95),
                        height: 0.92,
                    },
                    confidence: 0.96,
                    is_locked: true,
                    identity_similarity: Some(0.95),
                    keypoints: kps,
                    face_sharpness: Some(0.9),
                }
            };

            // Lock on Subject #1 centered at x = 0.50 for 30 frames
            for _ in 0..30 {
                let s1 = make_subj(1, 0.0, cam_pan);
                let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&s1), 0.9, TallyState::Off, dt);
                q.push_back(out.ptz_velocity);
                let active = q.pop_front().unwrap_or_default();
                cam_pan += active.pan * 0.45 * dt;
            }

            // Switch to Subject #2 far right (+0.38 frame-widths), then Subject #3 far left (-0.36)
            for (tid, target_offset, dir_sign) in [(2_u64, 0.38_f32, 1.0_f32), (3_u64, -0.36_f32, -1.0_f32)] {
                let target_world_x = cam_pan + target_offset / cam_zoom;
                let mut max_overshoot = 0.0_f32;
                let mut prev_sign = 0_i8;
                let mut reversals = 0_u32;
                let mut last_pan = 0.0_f32;

                for f in 0..260 {
                    let s = make_subj(tid, target_world_x, cam_pan);
                    let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&s), 0.9, TallyState::Off, dt);
                    if f == 0 {
                        assert!(
                            out.ptz_velocity.pan.abs() < 0.20,
                            "{preset:?} switch to #{tid} had phantom spike: {:.3}",
                            out.ptz_velocity.pan
                        );
                    }
                    let p = out.ptz_velocity.pan;
                    let sign = if p > 0.02 { 1 } else if p < -0.02 { -1 } else { 0 };
                    if sign != 0 {
                        if prev_sign != 0 && sign != prev_sign {
                            reversals += 1;
                        }
                        prev_sign = sign;
                    }
                    q.push_back(out.ptz_velocity);
                    let active = q.pop_front().unwrap_or_default();
                    cam_pan += active.pan * 0.45 * dt;
                    let err_x = (s.keypoints[1].x + s.keypoints[2].x) * 0.5 - 0.5;
                    if err_x * dir_sign < 0.0 {
                        max_overshoot = max_overshoot.max((err_x * dir_sign).abs());
                    }
                    last_pan = p;
                }
                assert!(
                    max_overshoot < 0.035,
                    "{preset:?} switch to #{tid} overshot by {max_overshoot:.4}"
                );
                assert_eq!(reversals, 0, "{preset:?} switch to #{tid} reversed {reversals} times");
                assert_eq!(last_pan, 0.0, "{preset:?} switch to #{tid} did not settle to 0.0 pan");
            }
        };

        run_preset_switch(FramingPreset::WaistUp, 1.95);
        run_preset_switch(FramingPreset::CloseUp, 3.20);
    }

    #[test]
    fn fast_visca_camera_with_400ms_video_delay_never_overshoots() {
        // Real-world worst-case: fast VISCA PTZ head (1.20 frame-widths/sec at 1x -> 3.84/s at 3.2x!)
        // with 400ms (12-frame @ 30fps) delay before camera movement appears in the video stream.
        let dt = 1.0 / 30.0;
        let run_fast_visca = |preset: FramingPreset, cam_zoom: f32| {
            let mut q: VecDeque<PtzVelocity> = VecDeque::from(vec![PtzVelocity::default(); 12]);
            let mut cam_pan = 0.0_f32;
            let mut ctrl = CameraTrackingController::new(CameraCalibration {
                pan_scale: 0.85,
                tilt_scale: 0.80,
                zoom_scale: 0.85,
                latency_ms: 400.0,
                min_effective_speed: 0.04,
            });
            let mut cfg = FramingConfig::default();
            cfg.auto_track_enabled = true;
            cfg.preset = preset;
            cfg.rule_of_thirds = RuleOfThirds::Center;

            let make_subj = |track_id: u64, world_x: f32, pan: f32| {
                let sx = 0.5 + (world_x - pan) * cam_zoom;
                let (eye_y, sh_dy, sh_half) = match preset {
                    FramingPreset::FullHeight => (0.17, 0.11, 0.055),
                    FramingPreset::WaistUp => (0.26, 0.215, 0.107),
                    FramingPreset::CloseUp => (0.333, 0.355, 0.178),
                };
                let mut kps = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.0 }; 17];
                kps[1] = Keypoint2D { x: sx - 0.018, y: eye_y, score: 0.96 };
                kps[2] = Keypoint2D { x: sx + 0.018, y: eye_y, score: 0.96 };
                kps[5] = Keypoint2D { x: sx - sh_half, y: eye_y + sh_dy, score: 0.95 };
                kps[6] = Keypoint2D { x: sx + sh_half, y: eye_y + sh_dy, score: 0.95 };
                DetectedSubject {
                    track_id,
                    bbox: NormalizedRect {
                        x: (sx - sh_half * 1.2).clamp(0.0, 1.0),
                        y: 0.05,
                        width: (sh_half * 2.4).clamp(0.08, 0.95),
                        height: 0.90,
                    },
                    confidence: 0.96,
                    is_locked: true,
                    identity_similarity: Some(0.95),
                    keypoints: kps,
                    face_sharpness: Some(0.9),
                }
            };

            // Lock on Subject #1 centered for 30 frames
            for _ in 0..30 {
                let s1 = make_subj(1, 0.0, cam_pan);
                let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&s1), 0.9, TallyState::Off, dt);
                q.push_back(out.ptz_velocity);
                let active = q.pop_front().unwrap_or_default();
                cam_pan += active.pan * 1.20 * dt;
            }

            // Switch across +0.36 right, then -0.34 left
            for (tid, target_offset, dir_sign) in [(2_u64, 0.36_f32, 1.0_f32), (3_u64, -0.34_f32, -1.0_f32)] {
                let target_world_x = cam_pan + target_offset / cam_zoom;
                let mut max_overshoot = 0.0_f32;
                let mut prev_sign = 0_i8;
                let mut reversals = 0_u32;
                let mut last_pan = 0.0_f32;

                for _ in 0..220 {
                    let s = make_subj(tid, target_world_x, cam_pan);
                    let out = ctrl.tick(&cfg, TrackingState::Locked, Some(&s), 0.9, TallyState::Off, dt);
                    let p = out.ptz_velocity.pan;
                    let sign = if p > 0.02 { 1 } else if p < -0.02 { -1 } else { 0 };
                    if sign != 0 {
                        if prev_sign != 0 && sign != prev_sign {
                            reversals += 1;
                        }
                        prev_sign = sign;
                    }
                    q.push_back(out.ptz_velocity);
                    let active = q.pop_front().unwrap_or_default();
                    cam_pan += active.pan * 1.20 * dt;
                    let err_x = (s.keypoints[1].x + s.keypoints[2].x) * 0.5 - 0.5;
                    if err_x * dir_sign < 0.0 {
                        max_overshoot = max_overshoot.max((err_x * dir_sign).abs());
                    }
                    last_pan = p;
                }
                assert!(
                    max_overshoot < 0.04,
                    "400ms fast VISCA {preset:?} switch to #{tid} overshot by {max_overshoot:.4}"
                );
                assert_eq!(
                    reversals, 0,
                    "400ms fast VISCA {preset:?} switch to #{tid} reversed {reversals} times"
                );
                assert_eq!(
                    last_pan, 0.0,
                    "400ms fast VISCA {preset:?} switch to #{tid} did not settle to 0.0 pan"
                );
            }
        };

        run_fast_visca(FramingPreset::FullHeight, 1.00);
        run_fast_visca(FramingPreset::WaistUp, 1.95);
        run_fast_visca(FramingPreset::CloseUp, 3.20);
    }
}
