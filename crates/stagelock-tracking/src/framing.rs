//! Anatomical broadcast auto-framing engine.
//!
//! Uses COCO 17-keypoint landmarks (nose, eyes, shoulders, hips, ankles) with graceful bounding-box
//! fallback to compute eye-line anchor errors, joint-safe scale errors for Close-Up / Waist-Up /
//! Full-Height presets, and Rule-of-Thirds composition including hysteresis-stabilized Auto Lead-Room.

use stagelock_core::{DetectedSubject, FramingConfig, FramingPreset, Keypoint2D, NormalizedRect, RuleOfThirds};

#[derive(Debug, Clone, Copy)]
pub struct FramingError {
    /// Subject anchor position in normalized frame coords `[0..1]`
    pub subject_x: f32,
    pub subject_y: f32,
    /// Current anatomical scale metric (normalized)
    pub subject_scale: f32,
    /// Target framing anchor `[0..1]`
    pub target_x: f32,
    pub target_y: f32,
    /// Target anatomical scale for active preset
    pub target_scale: f32,
    /// Signed pan error (`+` means subject is right of target -> pan right)
    pub err_x: f32,
    /// Signed tilt error (`+` means subject is above target -> tilt up)
    pub err_y: f32,
    /// Signed zoom error (`+` means subject is too small -> zoom in / tele)
    pub err_zoom: f32,
    /// Target quiet/dead-zone rect for UI HUD visualization
    pub deadzone: NormalizedRect,
}

pub struct FramingSolver {
    /// Smoothly slewed horizontal target anchor (prevents sudden jumps in AutoLeadRoom)
    current_target_x: f32,
    /// Lead-room hysteresis timer (-1.0 facing left .. +1.0 facing right)
    facing_accumulator: f32,
    active_lead_side: f32,
}

impl FramingSolver {
    pub fn new() -> Self {
        Self {
            current_target_x: 0.50,
            facing_accumulator: 0.0,
            active_lead_side: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.facing_accumulator = 0.0;
        self.active_lead_side = 0.0;
    }

    pub fn compute(
        &mut self,
        subject: &DetectedSubject,
        config: &FramingConfig,
        subject_vx: f32,
        dt: f32,
    ) -> FramingError {
        let dt = dt.max(1e-3);
        let (subj_x, subj_y, scale, facing_hint) = extract_anatomical_metrics(subject, config.preset);

        // Determine desired horizontal rule-of-thirds target
        let desired_target_x = match config.rule_of_thirds {
            RuleOfThirds::Center => 0.50,
            RuleOfThirds::LeftThird => 0.333,
            RuleOfThirds::RightThird => 0.667,
            RuleOfThirds::AutoLeadRoom => {
                // Fuse gaze orientation hint with horizontal walking direction
                let combined_dir = facing_hint * 0.65 + (subject_vx * 4.0).clamp(-1.0, 1.0) * 0.35;
                if combined_dir > 0.22 {
                    self.facing_accumulator = (self.facing_accumulator + dt).min(1.5);
                } else if combined_dir < -0.22 {
                    self.facing_accumulator = (self.facing_accumulator - dt).max(-1.5);
                } else {
                    self.facing_accumulator *= (1.0 - dt * 0.6).max(0.0);
                }

                // Require ~0.75s sustained facing/walking before flipping lead-room side
                if self.facing_accumulator > 0.75 {
                    self.active_lead_side = 1.0; // looking/walking right -> place on left third
                } else if self.facing_accumulator < -0.75 {
                    self.active_lead_side = -1.0; // looking/walking left -> place on right third
                }

                if self.active_lead_side > 0.5 {
                    0.36
                } else if self.active_lead_side < -0.5 {
                    0.64
                } else {
                    0.50
                }
            }
        };

        // Smoothly slew target_x (max 0.16 frame-width/sec) so preset/lead transitions look cinematic
        let max_slew = 0.16 * dt;
        let diff_tx = (desired_target_x - self.current_target_x).clamp(-max_slew, max_slew);
        self.current_target_x += diff_tx;

        let (target_y, target_scale) = preset_targets(config.preset);

        // Positive err_x: subject is to the right of target -> pan right (+)
        let err_x = subj_x - self.current_target_x;
        // Image Y grows downward, whereas PTZ tilt + is UP:
        // If subject eye_y < target_y (higher in frame), camera must tilt UP (+)!
        let err_y = target_y - subj_y;
        // Symmetric logarithmic zoom error: + zooms in (tele), - zooms out (wide)
        let err_zoom = (target_scale / scale.max(0.05)).ln().clamp(-1.5, 1.5);

        let deadzone = NormalizedRect {
            x: (self.current_target_x - config.deadzone_x).clamp(0.0, 1.0),
            y: (target_y - config.deadzone_y).clamp(0.0, 1.0),
            width: (config.deadzone_x * 2.0).min(1.0),
            height: (config.deadzone_y * 2.0).min(1.0),
        };

        FramingError {
            subject_x: subj_x,
            subject_y: subj_y,
            subject_scale: scale,
            target_x: self.current_target_x,
            target_y,
            target_scale,
            err_x,
            err_y,
            err_zoom,
            deadzone,
        }
    }

    pub fn current_anchor(&self, preset: FramingPreset) -> [f32; 2] {
        let (ty, _) = preset_targets(preset);
        [self.current_target_x, ty]
    }
}

impl Default for FramingSolver {
    fn default() -> Self {
        Self::new()
    }
}

/// Target eye-line vertical coordinate and target virtual full-body height (`H_full`, in
/// normalized frame heights) per broadcast shot preset using 16:9 human proportions.
pub fn preset_targets(preset: FramingPreset) -> (f32, f32) {
    match preset {
        // Close-Up (Head & Shoulders): eyes on upper third (33.3%), ~3.2x zoom vs Full Height
        FramingPreset::CloseUp => (0.333, 2.45),
        // Waist-Up (Medium Broadcast): eyes around 26%, ~2.0x zoom vs Full Height (hips near bottom)
        FramingPreset::WaistUp => (0.26, 1.48),
        // Full Height: natural headroom (eyes ~17%), full head-to-feet body ~76% of frame height
        FramingPreset::FullHeight => (0.17, 0.76),
    }
}

/// Extract `(eye_anchor_x, eye_anchor_y, estimated_full_body_height, facing_direction)` using
/// unified anatomical landmark proportions so `FullHeight <-> WaistUp <-> CloseUp` transitions
/// remain physically consistent even when legs or hips are clipped off the bottom of the frame.
fn extract_anatomical_metrics(subject: &DetectedSubject, _preset: FramingPreset) -> (f32, f32, f32, f32) {
    let b = &subject.bbox;
    let kp = |idx: usize| -> Option<&Keypoint2D> {
        subject.keypoints.get(idx).filter(|k| k.score > 0.35)
    };

    // Standard COCO-17 indices (or our 9-keypoint demo subset):
    // 0: nose, 1: l_eye, 2: r_eye, 3/5: l_shoulder, 4/6: r_shoulder
    let nose = kp(0);
    let l_eye = kp(1);
    let r_eye = kp(2);

    // Support both full COCO-17 (shoulders at 5,6; hips at 11,12; ankles at 15,16)
    // and compact 9-keypoint layout (shoulders at 3,4; hips at 5,6; ankles at 7,8)
    let is_coco17 = subject.keypoints.len() >= 17;
    let (l_sh, r_sh, l_hip, r_hip, l_ank, r_ank) = if is_coco17 {
        (kp(5), kp(6), kp(11), kp(12), kp(15), kp(16))
    } else {
        (kp(3), kp(4), kp(5), kp(6), kp(7), kp(8))
    };

    // Preliminary eye/head anchor position (updated below for no-keypoint clipped close-ups)
    let has_head_kp = (l_eye.is_some() && r_eye.is_some()) || nose.is_some();
    let (anchor_x, raw_anchor_y) = match (l_eye, r_eye, nose) {
        (Some(le), Some(re), _) => ((le.x + re.x) * 0.5, (le.y + re.y) * 0.5),
        (_, _, Some(n)) => (n.x, n.y - b.height * 0.02),
        _ => (b.x + b.width * 0.5, b.y + b.height * 0.16),
    };

    // Facing direction hint (-1 left .. +1 right) from nose relative to shoulder center
    let facing_hint = match (nose, l_sh, r_sh) {
        (Some(n), Some(ls), Some(rs)) => {
            let sh_cx = (ls.x + rs.x) * 0.5;
            let sh_w = (ls.x - rs.x).abs().max(0.03);
            ((n.x - sh_cx) / (sh_w * 0.45)).clamp(-1.0, 1.0)
        }
        _ => 0.0,
    };

    let bottom_clipped = (b.y + b.height) >= 0.94;
    let raw_ank_y = match (l_ank, r_ank) {
        (Some(la), Some(ra)) => Some(la.y.max(ra.y)),
        (Some(la), None) => Some(la.y),
        (None, Some(ra)) => Some(ra.y),
        (None, None) => None,
    };
    let raw_hip_y = match (l_hip, r_hip) {
        (Some(lh), Some(rh)) => Some((lh.y + rh.y) * 0.5),
        (Some(lh), None) => Some(lh.y),
        (None, Some(rh)) => Some(rh.y),
        (None, None) => None,
    };
    let sh_metrics = match (l_sh, r_sh) {
        (Some(ls), Some(rs)) => Some(((ls.x - rs.x).abs(), (ls.y + rs.y) * 0.5)),
        _ => None,
    };

    // Rotation-invariant upper-body estimate: weights vertical eye-to-shoulder span higher than
    // shoulder width and clamps sideways profile foreshortening so turning torso doesn't pump zoom.
    let h_upper = sh_metrics.map(|(sh_w, sh_y)| {
        let h_sh_w = sh_w / 0.145;
        let h_eye_sh = (sh_y - raw_anchor_y).abs() / 0.145;
        let blended = 0.55 * h_eye_sh + 0.45 * h_sh_w;
        if h_eye_sh > 0.15 {
            blended.clamp(h_eye_sh * 0.90, h_eye_sh * 1.25)
        } else {
            blended
        }
    });

    // Smooth continuous hip blend across y = [0.88..0.96] (zero step cliff when hips clip)
    let h_mid = match (raw_hip_y.filter(|&y| y < 0.96), h_upper) {
        (Some(hip_y), Some(hu)) => {
            let h_hip = (hip_y - raw_anchor_y).abs() / 0.45;
            let hip_est = (0.70 * h_hip + 0.30 * hu).max(h_hip * 0.90);
            let w_hip = ((0.96 - hip_y) / 0.08).clamp(0.0, 1.0);
            Some(w_hip * hip_est + (1.0 - w_hip) * hu)
        }
        (Some(hip_y), None) => Some((hip_y - raw_anchor_y).abs() / 0.45),
        (None, Some(hu)) => Some(hu),
        (None, None) => None,
    };

    // Unified estimated full-body height `H_full` (normalized frame heights) with smooth ankle fade
    let est_full_h = if let Some(ank_y) = raw_ank_y.filter(|&y| !bottom_clipped && y < 0.96) {
        let h_ank = ((ank_y - raw_anchor_y).abs() / 0.86).max(b.height * 0.92);
        if let Some(hm) = h_mid {
            let w_ank = ((0.96 - ank_y) / 0.08).clamp(0.0, 1.0);
            w_ank * h_ank + (1.0 - w_ank) * hm
        } else {
            h_ank
        }
    } else if let Some(hm) = h_mid {
        hm
    } else if let (Some(le), Some(re)) = (l_eye, r_eye) {
        // Extreme close-up: only eyes visible (16:9 IPD ≈ 0.022 * H_full)
        let eye_w = (le.x - re.x).abs();
        (eye_w / 0.022).max(b.width * 4.4)
    } else if bottom_clipped {
        // No keypoints, bottom clipped: infer full-body height from 16:9 width
        (b.width * 4.4).max(b.height)
    } else {
        // No keypoints, unclipped body bbox
        b.height.max(b.width * 3.2)
    };

    let est_full_h = est_full_h.clamp(0.12, 4.5);

    // Keep vertical eye anchor inside the head even for bottom-clipped no-keypoint close-ups
    let anchor_y = if has_head_kp {
        raw_anchor_y
    } else {
        b.y + (0.12 * est_full_h).min(b.height * 0.35)
    };

    (anchor_x, anchor_y, est_full_h, facing_hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subject_at(cx: f32, eye_y: f32, height: f32) -> DetectedSubject {
        DetectedSubject {
            track_id: 1,
            bbox: NormalizedRect {
                x: cx - height * 0.15,
                y: eye_y - height * 0.15,
                width: height * 0.30,
                height,
            },
            confidence: 0.95,
            is_locked: true,
            identity_similarity: Some(0.95),
            keypoints: vec![
                Keypoint2D { x: cx, y: eye_y + 0.01, score: 0.95 },
                Keypoint2D { x: cx - 0.015, y: eye_y, score: 0.95 },
                Keypoint2D { x: cx + 0.015, y: eye_y, score: 0.95 },
                Keypoint2D { x: cx - 0.06, y: eye_y + height * 0.18, score: 0.95 },
                Keypoint2D { x: cx + 0.06, y: eye_y + height * 0.18, score: 0.95 },
                Keypoint2D { x: cx - 0.04, y: eye_y + height * 0.52, score: 0.92 },
                Keypoint2D { x: cx + 0.04, y: eye_y + height * 0.52, score: 0.92 },
                Keypoint2D { x: cx - 0.03, y: eye_y + height * 0.88, score: 0.90 },
                Keypoint2D { x: cx + 0.03, y: eye_y + height * 0.88, score: 0.90 },
            ],
            face_sharpness: Some(0.85),
        }
    }

    #[test]
    fn rule_of_thirds_presets_drive_correct_pan_tilt_signs() {
        let mut solver = FramingSolver::new();
        let mut cfg = FramingConfig::default();
        cfg.rule_of_thirds = RuleOfThirds::LeftThird;
        cfg.preset = FramingPreset::CloseUp;

        // Let target_x slew onto LeftThird (0.333)
        let s = subject_at(0.65, 0.20, 0.45);
        let mut err = solver.compute(&s, &cfg, 0.0, 0.033);
        for _ in 0..60 {
            err = solver.compute(&s, &cfg, 0.0, 0.033);
        }
        assert!((err.target_x - 0.333).abs() < 0.01);
        assert!(err.err_x > 0.25, "subject right of left-third must request positive pan right");
        assert!(err.err_y > 0.10, "subject higher than upper-third must request positive tilt up");
        assert!(err.err_zoom > 0.20, "small subject in close-up preset must request zoom in");
    }

    #[test]
    fn auto_lead_room_places_rightward_walker_on_left_third() {
        let mut solver = FramingSolver::new();
        let mut cfg = FramingConfig::default();
        cfg.rule_of_thirds = RuleOfThirds::AutoLeadRoom;

        let s = subject_at(0.50, 0.28, 0.55);
        let mut err = solver.compute(&s, &cfg, 0.18, 0.033);
        for _ in 0..90 {
            err = solver.compute(&s, &cfg, 0.18, 0.033);
        }
        assert!(
            err.target_x < 0.40,
            "walking right should shift framing target to left third (~0.36), got {:.3}",
            err.target_x
        );
    }

    #[test]
    fn covers_all_presets_third_modes_coco17_and_bbox_fallbacks() {
        let mut solver = FramingSolver::default();
        let mut cfg = FramingConfig::default();

        // Walk left in AutoLeadRoom -> places subject on right third (~0.64)
        cfg.rule_of_thirds = RuleOfThirds::AutoLeadRoom;
        let s = subject_at(0.50, 0.28, 0.55);
        let mut err = solver.compute(&s, &cfg, -0.25, 0.05);
        for _ in 0..80 {
            err = solver.compute(&s, &cfg, -0.25, 0.05);
        }
        assert!(err.target_x > 0.60);

        // Idle decay branch + reset + Center & RightThird
        let _ = solver.compute(&s, &cfg, 0.0, 0.05);
        solver.reset();
        cfg.rule_of_thirds = RuleOfThirds::Center;
        let _ = solver.compute(&s, &cfg, 0.0, 0.5);
        cfg.rule_of_thirds = RuleOfThirds::RightThird;
        let _ = solver.compute(&s, &cfg, 0.0, 0.5);
        let anchor = solver.current_anchor(FramingPreset::FullHeight);
        assert!((anchor[1] - 0.17).abs() < 1e-4);

        // FullHeight & WaistUp with 17-keypoint COCO layout
        let mut coco17 = s.clone();
        coco17.keypoints = vec![Keypoint2D { x: 0.5, y: 0.3, score: 0.9 }; 17];
        coco17.keypoints[5] = Keypoint2D { x: 0.44, y: 0.38, score: 0.9 };
        coco17.keypoints[6] = Keypoint2D { x: 0.56, y: 0.38, score: 0.9 };
        coco17.keypoints[11] = Keypoint2D { x: 0.46, y: 0.58, score: 0.9 };
        coco17.keypoints[12] = Keypoint2D { x: 0.54, y: 0.58, score: 0.9 };
        coco17.keypoints[15] = Keypoint2D { x: 0.47, y: 0.85, score: 0.9 };
        coco17.keypoints[16] = Keypoint2D { x: 0.53, y: 0.85, score: 0.9 };

        for preset in [FramingPreset::CloseUp, FramingPreset::WaistUp, FramingPreset::FullHeight] {
            cfg.preset = preset;
            let e = solver.compute(&coco17, &cfg, 0.0, 0.033);
            assert!(e.subject_scale > 0.05);
        }

        // Nose-only keypoint + CloseUp with shoulders only (no hips)
        let mut nose_only = s.clone();
        nose_only.keypoints = vec![
            Keypoint2D { x: 0.5, y: 0.25, score: 0.9 },
            Keypoint2D { x: 0.0, y: 0.0, score: 0.1 },
            Keypoint2D { x: 0.0, y: 0.0, score: 0.1 },
            Keypoint2D { x: 0.42, y: 0.35, score: 0.9 },
            Keypoint2D { x: 0.58, y: 0.35, score: 0.9 },
        ];
        cfg.preset = FramingPreset::CloseUp;
        let _ = solver.compute(&nose_only, &cfg, 0.0, 0.033);

        // No keypoints at all -> bbox fallback across all 3 presets
        let mut no_kps = s.clone();
        no_kps.keypoints.clear();
        for preset in [FramingPreset::CloseUp, FramingPreset::WaistUp, FramingPreset::FullHeight] {
            cfg.preset = preset;
            let e = solver.compute(&no_kps, &cfg, 0.0, 0.033);
            assert!(e.subject_scale > 0.05);
        }

        // Strict monotonic optical zoom ordering on a typical 0.22x0.72 no-keypoint subject bbox
        let standing = DetectedSubject {
            track_id: 2,
            bbox: NormalizedRect { x: 0.39, y: 0.14, width: 0.22, height: 0.72 },
            confidence: 0.9,
            is_locked: true,
            identity_similarity: Some(0.9),
            keypoints: Vec::new(),
            face_sharpness: None,
        };
        cfg.preset = FramingPreset::CloseUp;
        let z_close = solver.compute(&standing, &cfg, 0.0, 0.033).err_zoom;
        cfg.preset = FramingPreset::WaistUp;
        let z_waist = solver.compute(&standing, &cfg, 0.0, 0.033).err_zoom;
        cfg.preset = FramingPreset::FullHeight;
        let z_full = solver.compute(&standing, &cfg, 0.0, 0.033).err_zoom;
        assert!(
            z_close > z_waist && z_waist > z_full,
            "expected monotonic zoom error CloseUp ({z_close:.3}) > WaistUp ({z_waist:.3}) > FullHeight ({z_full:.3})"
        );
        assert!(z_close > 1.0);
        assert!(z_waist > 0.5);
        assert!(z_full.abs() < 0.10);

        // Bottom-clipped close-up WITHOUT keypoints must still zoom OUT for WaistUp & FullHeight
        let clipped_cu = DetectedSubject {
            track_id: 3,
            bbox: NormalizedRect { x: 0.22, y: 0.05, width: 0.56, height: 0.95 },
            confidence: 0.9,
            is_locked: true,
            identity_similarity: Some(0.9),
            keypoints: Vec::new(),
            face_sharpness: None,
        };
        cfg.preset = FramingPreset::CloseUp;
        let cu_err = solver.compute(&clipped_cu, &cfg, 0.0, 0.033);
        assert!(cu_err.err_zoom.abs() < 0.10, "already framed close-up should settle");
        assert!(cu_err.subject_y > 0.25, "clipped close-up eye anchor should keep head inside frame");
        cfg.preset = FramingPreset::WaistUp;
        assert!(solver.compute(&clipped_cu, &cfg, 0.0, 0.033).err_zoom < -0.40);
        cfg.preset = FramingPreset::FullHeight;
        assert!(solver.compute(&clipped_cu, &cfg, 0.0, 0.033).err_zoom < -1.00);

        // Extreme close-up with eyes only (16:9 IPD ≈ 0.022 * H_full)
        let mut eyes_only = clipped_cu.clone();
        eyes_only.keypoints = vec![
            Keypoint2D { x: 0.0, y: 0.0, score: 0.1 },
            Keypoint2D { x: 0.473, y: 0.33, score: 0.95 },
            Keypoint2D { x: 0.527, y: 0.33, score: 0.95 },
        ];
        cfg.preset = FramingPreset::CloseUp;
        let eo = solver.compute(&eyes_only, &cfg, 0.0, 0.033);
        assert!((eo.subject_scale - 2.45).abs() < 0.15, "got {}", eo.subject_scale);

        // Hip-only (waist-up with legs clipped & no shoulders) and single-sided ankle/hip fallbacks
        let mut hip_only = clipped_cu.clone();
        hip_only.keypoints = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.1 }; 17];
        hip_only.keypoints[0] = Keypoint2D { x: 0.50, y: 0.26, score: 0.95 };
        hip_only.keypoints[11] = Keypoint2D { x: 0.43, y: 0.90, score: 0.92 };
        let ho = solver.compute(&hip_only, &cfg, 0.0, 0.033);
        assert!(ho.subject_scale > 1.2 && ho.subject_scale < 1.8, "got {}", ho.subject_scale);

        let mut single_ank = standing.clone();
        single_ank.keypoints = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.1 }; 17];
        single_ank.keypoints[1] = Keypoint2D { x: 0.48, y: 0.17, score: 0.95 };
        single_ank.keypoints[2] = Keypoint2D { x: 0.52, y: 0.17, score: 0.95 };
        single_ank.keypoints[16] = Keypoint2D { x: 0.51, y: 0.79, score: 0.90 };
        cfg.preset = FramingPreset::FullHeight;
        let sa = solver.compute(&single_ank, &cfg, 0.0, 0.033);
        assert!((sa.subject_scale - 0.72).abs() < 0.10, "got {}", sa.subject_scale);
    }

    #[test]
    fn waist_up_hip_fade_is_continuous_and_shoulder_rotation_is_damped() {
        let mut solver = FramingSolver::new();
        let mut cfg = FramingConfig::default();
        cfg.preset = FramingPreset::WaistUp;

        // Sweep hip_y across the bottom edge [0.86..=0.98] in 0.01 steps: zero discontinuous jumps
        let mut prev_scale: Option<f32> = None;
        for step in 0..=12 {
            let hip_y = 0.86 + step as f32 * 0.01;
            let mut kps = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.0 }; 17];
            kps[1] = Keypoint2D { x: 0.484, y: 0.26, score: 0.95 };
            kps[2] = Keypoint2D { x: 0.516, y: 0.26, score: 0.95 };
            kps[5] = Keypoint2D { x: 0.392, y: 0.475, score: 0.95 };
            kps[6] = Keypoint2D { x: 0.608, y: 0.475, score: 0.95 };
            kps[11] = Keypoint2D { x: 0.425, y: hip_y, score: 0.92 };
            kps[12] = Keypoint2D { x: 0.575, y: hip_y, score: 0.92 };
            let subj = DetectedSubject {
                track_id: 1,
                bbox: NormalizedRect { x: 0.35, y: 0.08, width: 0.30, height: 0.90 },
                confidence: 0.95,
                is_locked: true,
                identity_similarity: Some(0.95),
                keypoints: kps,
                face_sharpness: None,
            };
            let s = solver.compute(&subj, &cfg, 0.0, 0.033).subject_scale;
            if let Some(ps) = prev_scale {
                let delta = (s - ps).abs();
                assert!(
                    delta < 0.08,
                    "hip_y={hip_y:.2} caused discontinuous scale jump {ps:.3} -> {s:.3} (delta={delta:.3})"
                );
            }
            prev_scale = Some(s);
        }

        // Turning shoulders 30% narrower in Close-Up should shift estimated scale by < 10%
        cfg.preset = FramingPreset::CloseUp;
        let make_cu = |half_sh_w: f32| {
            let mut kps = vec![Keypoint2D { x: 0.0, y: 0.0, score: 0.0 }; 17];
            kps[1] = Keypoint2D { x: 0.473, y: 0.333, score: 0.95 };
            kps[2] = Keypoint2D { x: 0.527, y: 0.333, score: 0.95 };
            kps[5] = Keypoint2D { x: 0.50 - half_sh_w, y: 0.688, score: 0.95 };
            kps[6] = Keypoint2D { x: 0.50 + half_sh_w, y: 0.688, score: 0.95 };
            DetectedSubject {
                track_id: 1,
                bbox: NormalizedRect { x: 0.25, y: 0.05, width: 0.50, height: 0.92 },
                confidence: 0.95,
                is_locked: true,
                identity_similarity: Some(0.95),
                keypoints: kps,
                face_sharpness: None,
            }
        };
        let front = solver.compute(&make_cu(0.178), &cfg, 0.0, 0.033).subject_scale;
        let turned = solver.compute(&make_cu(0.178 * 0.70), &cfg, 0.0, 0.033).subject_scale;
        let rel_shift = ((front - turned) / front).abs();
        assert!(
            rel_shift < 0.11,
            "30% shoulder foreshortening should shift scale <= ~10%, got {:.1}% ({front:.3} -> {turned:.3})",
            rel_shift * 100.0
        );
    }
}
