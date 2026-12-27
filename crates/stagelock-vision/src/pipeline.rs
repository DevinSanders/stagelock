//! Per-camera computer vision pipeline unifying:
//! `Detect (ONNX RTMDet or injected detections) -> Pose (RTMPose) -> Appearance Re-ID (OSNet / Spatial HSV)
//!  -> Face-ROI Tenengrad Sharpness -> CMC -> BoT-SORT Identity-Gated Tracking`

use std::path::Path;
use std::time::Instant;

use stagelock_core::{DetectedSubject, Keypoint2D, NormalizedRect, TrackingState};

/// Two-stage pose-verified human anatomy gate calibrated against empirical RTMPose-s SimCC scores.
/// Rejects inanimate objects (chairs, podiums, monitors, mic stands, benches, skis) that lack
/// coherent human keypoints inside the expanded bounding box, while boosting confidence for
/// real seated or gesturing people.
pub fn evaluate_human_pose(
    det_confidence: f32,
    bbox: &NormalizedRect,
    keypoints: &[Keypoint2D],
) -> (bool, f32) {
    if keypoints.is_empty() {
        return (true, det_confidence);
    }

    const KP_THRESH: f32 = 0.30;
    let pad_x = bbox.width * 0.15;
    let pad_y = bbox.height * 0.15;
    let min_x = bbox.x - pad_x;
    let max_x = bbox.x + bbox.width + pad_x;
    let min_y = bbox.y - pad_y;
    let max_y = bbox.y + bbox.height + pad_y;

    let mut total_kps = 0usize;
    let mut upper_kps = 0usize;
    let mut kx_min = f32::INFINITY;
    let mut kx_max = f32::NEG_INFINITY;
    let mut ky_min = f32::INFINITY;
    let mut ky_max = f32::NEG_INFINITY;

    for (idx, kp) in keypoints.iter().enumerate() {
        if kp.score < KP_THRESH {
            continue;
        }
        if kp.x < min_x || kp.x > max_x || kp.y < min_y || kp.y > max_y {
            continue;
        }
        total_kps += 1;
        if idx <= 6 {
            upper_kps += 1;
        }
        kx_min = kx_min.min(kp.x);
        kx_max = kx_max.max(kp.x);
        ky_min = ky_min.min(kp.y);
        ky_max = ky_max.max(kp.y);
    }

    // Bbox-relative spread rejects single-point hallucinations without deleting distant/back-row choir members
    let min_spread_x = (bbox.width * 0.14).clamp(0.004, 0.02);
    let min_spread_y = (bbox.height * 0.10).clamp(0.004, 0.02);
    let spread_ok = total_kps >= 2
        && ((kx_max - kx_min) >= min_spread_x || (ky_max - ky_min) >= min_spread_y);

    let is_human = if det_confidence < 0.55 {
        spread_ok && ((total_kps >= 4 && upper_kps >= 2) || (total_kps >= 3 && upper_kps >= 3))
    } else if det_confidence < 0.78 {
        total_kps >= 3 && (upper_kps >= 1 || total_kps >= 5) && spread_ok
    } else {
        (total_kps >= 1 && spread_ok) || det_confidence >= 0.85
    };

    let adjusted_conf = if is_human && total_kps >= 4 && upper_kps >= 2 {
        (det_confidence + 0.10).max(0.48).min(0.99)
    } else if is_human && total_kps >= 3 && upper_kps >= 3 {
        (det_confidence + 0.08).max(0.42).min(0.99)
    } else {
        det_confidence
    };

    (is_human, adjusted_conf)
}

use crate::cmc::CameraMotionCompensator;
use crate::fallback_detector::FallbackSubjectDetector;
use crate::onnx_engine::{default_models_dir, OnnxVisionEngine, VisionEngineStatus};
use crate::reid::extract_spatial_hsv_descriptor;
use crate::sharpness::compute_subject_face_sharpness;
use crate::tracker::{BotSortTracker, RawDetection};

pub struct VisionFrameOutput {
    pub subjects: Vec<DetectedSubject>,
    pub tracking_state: TrackingState,
    pub locked_track_id: Option<u64>,
    pub locked_face_sharpness: f32,
    pub inference_ms: f32,
}

pub struct CameraVisionPipeline {
    engine: OnnxVisionEngine,
    cmc: CameraMotionCompensator,
    tracker: BotSortTracker,
    fallback_detector: FallbackSubjectDetector,
    pending_click_seed: Option<(f32, f32)>,
    pending_sync_track_id: Option<u64>,
}

impl CameraVisionPipeline {
    pub fn new_default() -> Self {
        let dir = default_models_dir();
        Self::new_with_models_dir(&dir)
    }

    pub fn new_with_models_dir(models_dir: &Path) -> Self {
        Self {
            engine: OnnxVisionEngine::load_from_dir(models_dir),
            cmc: CameraMotionCompensator::new(),
            tracker: BotSortTracker::new(),
            fallback_detector: FallbackSubjectDetector::new(),
            pending_click_seed: None,
            pending_sync_track_id: None,
        }
    }

    pub fn status(&self) -> VisionEngineStatus {
        self.engine.status.clone()
    }

    pub fn lock_track(&mut self, track_id: u64) -> Option<u64> {
        let locked = self.tracker.lock_track(track_id);
        if let Some(id) = locked {
            self.pending_sync_track_id = Some(id);
            self.pending_click_seed = None;
        }
        locked
    }

    pub fn lock_at_point(&mut self, norm_x: f32, norm_y: f32) -> Option<u64> {
        if let Some(tid) = self.tracker.lock_at_point(norm_x, norm_y) {
            self.pending_sync_track_id = Some(tid);
            self.pending_click_seed = None;
            return Some(tid);
        }
        self.fallback_detector.clear_click_target();
        self.pending_sync_track_id = None;
        self.pending_click_seed = Some((norm_x.clamp(0.0, 1.0), norm_y.clamp(0.0, 1.0)));
        None
    }

    pub fn clear_lock(&mut self) {
        self.pending_sync_track_id = None;
        self.pending_click_seed = None;
        self.fallback_detector.clear_click_target();
        self.tracker.clear_lock();
    }

    /// Process a BGRA video frame. If `seeded_detections` is provided (e.g., synthetic demo stage),
    /// those boxes are fed through Re-ID, sharpness, CMC, and BoT-SORT. Otherwise, when no ONNX
    /// detector is loaded, the built-in fallback motion & click-to-track detector runs automatically.
    pub fn process_frame(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        auto_track_enabled: bool,
        seeded_detections: Option<Vec<RawDetection>>,
    ) -> VisionFrameOutput {
        let t0 = Instant::now();

        // Camera Motion Compensation estimated early so fallback click-tracker can compensate camera pan/tilt
        let pending_seed = self.pending_click_seed.take();
        let pending_sync = self.pending_sync_track_id.take();
        let (cmc_dx, cmc_dy, dets, seeded_lock_box) = if self.engine.has_neural_detector() {
            let d = self.engine.detect_persons(bgra, width, height);
            let fg: Vec<_> = d.iter().map(|x| x.bbox).collect();
            let (dx, dy) = self.cmc.estimate_shift(bgra, width, height, &fg);
            (dx, dy, d, None)
        } else if let Some(s) = seeded_detections {
            let fg: Vec<_> = s.iter().map(|x| x.bbox).collect();
            let (dx, dy) = self.cmc.estimate_shift(bgra, width, height, &fg);
            (dx, dy, s, None)
        } else {
            let (dx, dy) = self.cmc.estimate_shift(bgra, width, height, &[]);
            if let Some(tid) = pending_sync {
                if let Some(bbox) = self.tracker.track_bbox(tid) {
                    let _ = self.fallback_detector.seed_from_bbox(bgra, width, height, bbox);
                }
            }
            if let Some((sx, sy)) = pending_seed {
                let mut combined = Vec::new();
                if let Some(seed_det) = self
                    .fallback_detector
                    .seed_click_target(bgra, width, height, sx, sy)
                {
                    let seed_box = seed_det.bbox;
                    combined.push(seed_det);
                    // Preserve other non-overlapping moving targets on screen
                    for extra in self.fallback_detector.detect(bgra, width, height, dx, dy) {
                        let ex_cx = extra.bbox.x + extra.bbox.width * 0.5;
                        let ex_cy = extra.bbox.y + extra.bbox.height * 0.5;
                        let s_cx = seed_box.x + seed_box.width * 0.5;
                        let s_cy = seed_box.y + seed_box.height * 0.5;
                        if (ex_cx - s_cx).hypot(ex_cy - s_cy) > 0.12 && combined.len() < 4 {
                            combined.push(extra);
                        }
                    }
                }
                (dx, dy, combined, Some((sx, sy)))
            } else {
                let d = self.fallback_detector.detect(bgra, width, height, dx, dy);
                (dx, dy, d, None)
            }
        };

        // Enrich each detection with Pose (if neural model loaded), Re-ID embedding (OSNet or Spatial HSV),
        // and Face-ROI Tenengrad focus sharpness!
        // Under neural detection with crowded scenes (>16 people), run pose every frame on the
        // locked subject (nearest detection to last locked bbox) plus up to 16 highest-confidence
        // detections (not area-weighted, so giant group boxes never crowd out individual singers).
        let neural_pose_gate = self.engine.has_neural_detector() && self.engine.has_pose_model();
        let det_crowded: Vec<bool> = dets
            .iter()
            .enumerate()
            .map(|(i, a)| {
                dets.iter().enumerate().any(|(j, b)| {
                    if i == j {
                        return false;
                    }
                    if crate::tracker::rect_iou(&a.bbox, &b.bbox) > 0.08 {
                        return true;
                    }
                    let y_overlap = (a.bbox.y + a.bbox.height).min(b.bbox.y + b.bbox.height)
                        - a.bbox.y.max(b.bbox.y);
                    let min_h = a.bbox.height.min(b.bbox.height).max(0.01);
                    if y_overlap / min_h < 0.35 {
                        return false;
                    }
                    let gap_x = a
                        .bbox
                        .x
                        .max(b.bbox.x)
                        - (a.bbox.x + a.bbox.width).min(b.bbox.x + b.bbox.width);
                    gap_x < 0.025
                })
            })
            .collect();
        let pose_budget: Vec<bool> = if neural_pose_gate && dets.len() > 16 {
            let mut flags = vec![false; dets.len()];
            let mut locked_idx: Option<usize> = None;
            if let Some(lb) = self.tracker.locked_track_bbox() {
                let lcx = lb.x + lb.width * 0.5;
                let lcy = lb.y + lb.height * 0.5;
                locked_idx = dets
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        let da = (a.bbox.x + a.bbox.width * 0.5 - lcx)
                            .hypot(a.bbox.y + a.bbox.height * 0.5 - lcy);
                        let db = (b.bbox.x + b.bbox.width * 0.5 - lcx)
                            .hypot(b.bbox.y + b.bbox.height * 0.5 - lcy);
                        da.total_cmp(&db)
                    })
                    .map(|(i, _)| i);
            }
            let mut remaining = 16usize;
            if let Some(idx) = locked_idx {
                flags[idx] = true;
                remaining = remaining.saturating_sub(1);
            }
            let mut order: Vec<usize> = (0..dets.len()).collect();
            order.sort_by(|&a, &b| dets[b].confidence.total_cmp(&dets[a].confidence));
            for idx in order {
                if remaining == 0 {
                    break;
                }
                if !flags[idx] {
                    flags[idx] = true;
                    remaining -= 1;
                }
            }
            flags
        } else {
            vec![true; dets.len()]
        };

        let mut verified_dets = Vec::with_capacity(dets.len());
        let mut sharpness_vals = Vec::with_capacity(dets.len());

        for (idx, mut det) in dets.into_iter().enumerate() {
            if det.keypoints.is_empty() && pose_budget[idx] {
                det.keypoints = self.engine.estimate_pose_with_pad(
                    bgra,
                    width,
                    height,
                    &det.bbox,
                    det_crowded[idx],
                );
            }

            if neural_pose_gate {
                if det.keypoints.is_empty() {
                    if !pose_budget[idx] && det.confidence < 0.48 {
                        continue;
                    }
                } else {
                    let (is_human, adj_conf) =
                        evaluate_human_pose(det.confidence, &det.bbox, &det.keypoints);
                    if !is_human {
                        continue;
                    }
                    det.confidence = adj_conf;
                }
            }

            if det.embedding.is_none() {
                det.embedding = self
                    .engine
                    .extract_reid_embedding(bgra, width, height, &det.bbox)
                    .or_else(|| Some(extract_spatial_hsv_descriptor(bgra, width, height, &det.bbox)));
            }

            let sharp = compute_subject_face_sharpness(bgra, width, height, &det.bbox, &det.keypoints);
            verified_dets.push(det);
            sharpness_vals.push(Some(sharp));
        }
        let dets = verified_dets;

        // BoT-SORT association + overlap-frozen operator identity gate
        let mut snap = self
            .tracker
            .step(dets, &sharpness_vals, cmc_dx, cmc_dy, auto_track_enabled);

        // If user clicked empty background to seed a visual target, immediately lock that new track
        if let Some((sx, sy)) = seeded_lock_box {
            if let Some(tid) = self.tracker.lock_at_point(sx, sy) {
                snap.locked_track_id = Some(tid);
                if auto_track_enabled {
                    snap.tracking_state = TrackingState::Locked;
                }
                for subj in &mut snap.subjects {
                    subj.is_locked = subj.track_id == tid;
                }
            }
        }

        let locked_face_sharpness = snap
            .subjects
            .iter()
            .find(|s| s.is_locked)
            .and_then(|s| s.face_sharpness)
            .or_else(|| snap.subjects.first().and_then(|s| s.face_sharpness))
            .unwrap_or(0.0);

        VisionFrameOutput {
            subjects: snap.subjects,
            tracking_state: snap.tracking_state,
            locked_track_id: snap.locked_track_id,
            locked_face_sharpness,
            inference_ms: t0.elapsed().as_secs_f32() * 1000.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stagelock_core::NormalizedRect;

    #[test]
    fn vision_pipeline_end_to_end_lock_point_and_clear() {
        let empty_dir = std::env::temp_dir().join(format!(
            "stagelock_pipeline_fallback_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&empty_dir);
        std::fs::create_dir_all(&empty_dir).unwrap();
        let mut pipe = CameraVisionPipeline::new_with_models_dir(&empty_dir);
        assert_eq!(pipe.status().models.len(), 3);

        let w = 128_u32;
        let h = 96_u32;
        let mut frame = vec![40_u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                frame[i] = ((x * 2) % 255) as u8;
                frame[i + 1] = ((y * 3) % 255) as u8;
                frame[i + 2] = 180;
                frame[i + 3] = 255;
            }
        }

        let det = RawDetection {
            bbox: NormalizedRect { x: 0.25, y: 0.15, width: 0.30, height: 0.70 },
            confidence: 0.94,
            keypoints: Vec::new(),
            embedding: None,
        };

        let out1 = pipe.process_frame(&frame, w, h, true, Some(vec![det.clone()]));
        assert_eq!(out1.subjects.len(), 1);
        assert_eq!(out1.tracking_state, TrackingState::Searching);

        // Lock at point inside subject
        let tid = pipe.lock_at_point(0.40, 0.45).expect("should lock subject at click");
        assert_eq!(pipe.lock_track(tid), Some(tid));

        let out2 = pipe.process_frame(&frame, w, h, true, Some(vec![det]));
        assert_eq!(out2.tracking_state, TrackingState::Locked);
        assert_eq!(out2.locked_track_id, Some(tid));
        assert!(out2.locked_face_sharpness >= 0.0);

        // Clear lock & empty frame -> Idle when tracking disabled
        pipe.clear_lock();
        let out3 = pipe.process_frame(&frame, w, h, false, None);
        assert_eq!(out3.tracking_state, TrackingState::Idle);

        // Click-to-track seeding on empty track list works seamlessly on real-camera frames without ONNX
        let mut click_pipe = CameraVisionPipeline::new_with_models_dir(&empty_dir);
        assert!(click_pipe.lock_at_point(0.25, 0.45).is_none());
        let seeded = click_pipe.process_frame(&frame, w, h, true, None);
        assert_eq!(seeded.tracking_state, TrackingState::Locked);
        let id_a = seeded.locked_track_id.expect("target A should lock");
        let box_a = click_pipe.fallback_detector.click_target_bbox().unwrap();

        // Switching lock to Target B transfers fallback visual lock to Target B
        assert!(click_pipe.lock_at_point(0.75, 0.50).is_none());
        let switched = click_pipe.process_frame(&frame, w, h, true, None);
        assert_eq!(switched.tracking_state, TrackingState::Locked);
        let id_b = switched.locked_track_id.expect("target B should lock");
        assert_ne!(id_a, id_b);
        let box_b = click_pipe.fallback_detector.click_target_bbox().unwrap();
        assert!(box_b.x > box_a.x, "fallback tracker must transfer to target B's region");
        click_pipe.clear_lock();
        let _ = std::fs::remove_dir_all(&empty_dir);
    }

    #[test]
    fn evaluate_human_pose_rejects_objects_and_boosts_verified_people() {
        let bbox = NormalizedRect {
            x: 0.30,
            y: 0.20,
            width: 0.20,
            height: 0.55,
        };
        let kp = |x: f32, y: f32, score: f32| Keypoint2D { x, y, score };

        // Empty keypoints pass through unchanged
        assert_eq!(evaluate_human_pose(0.42, &bbox, &[]), (true, 0.42));

        // Borderline object (conf 0.42, weak keypoints) -> rejected
        let weak_kps = vec![
            kp(0.40, 0.28, 0.22),
            kp(0.39, 0.26, 0.18),
            kp(0.41, 0.26, 0.15),
        ];
        assert!(!evaluate_human_pose(0.42, &bbox, &weak_kps).0);

        // Mid-confidence human-shaped object (conf 0.65, only 2 valid keypoints) -> rejected
        let two_kps = vec![
            kp(0.40, 0.28, 0.60),
            kp(0.42, 0.35, 0.55),
            kp(0.0, 0.0, 0.10), // outside bbox / low score
        ];
        assert!(!evaluate_human_pose(0.65, &bbox, &two_kps).0);

        // Real seated/partially occluded person (conf 0.46, 5 confident head/shoulder/torso kps) -> accepted & boosted
        let seated_person = vec![
            kp(0.40, 0.28, 0.80), // nose
            kp(0.39, 0.26, 0.78), // l_eye
            kp(0.41, 0.26, 0.78), // r_eye
            kp(0.37, 0.27, 0.55), // l_ear
            kp(0.43, 0.27, 0.55), // r_ear
            kp(0.34, 0.38, 0.82), // l_shoulder
            kp(0.46, 0.38, 0.82), // r_shoulder
        ];
        let (ok, boosted) = evaluate_human_pose(0.46, &bbox, &seated_person);
        assert!(ok);
        assert!((boosted - 0.56).abs() < 1e-4);

        // Small distant back-row choir member (0.045 x 0.12, 3 head/shoulder kps spanning 0.012)
        let small_bbox = NormalizedRect {
            x: 0.40,
            y: 0.20,
            width: 0.045,
            height: 0.12,
        };
        let back_row_kps = vec![
            kp(0.422, 0.220, 0.42),
            kp(0.416, 0.214, 0.34),
            kp(0.428, 0.214, 0.34),
        ];
        let (ok_br, boosted_br) = evaluate_human_pose(0.34, &small_bbox, &back_row_kps);
        assert!(ok_br, "small back-row choir member with 3 upper kps must pass");
        assert!(boosted_br >= 0.42, "verified back-row member must boost to spawn track ({boosted_br:.3})");

        // High-confidence silhouette back-view (conf 0.88, 0 confident keypoints) -> accepted
        assert!(evaluate_human_pose(0.88, &bbox, &weak_kps).0);
        // High-confidence (0.80) with 0 confident keypoints -> rejected (likely large bench/object)
        assert!(!evaluate_human_pose(0.80, &bbox, &weak_kps).0);

        // Collapsed degenerate keypoints all stacked at one pixel -> rejected
        let collapsed = vec![kp(0.40, 0.40, 0.90); 7];
        assert!(!evaluate_human_pose(0.46, &bbox, &collapsed).0);

        // Keypoints belonging to an adjacent person far outside the candidate bbox -> rejected (e.g., skis box)
        let outside = vec![kp(0.40, 0.01, 0.95), kp(0.41, 0.02, 0.95), kp(0.39, 0.03, 0.95), kp(0.42, 0.04, 0.95)];
        assert!(!evaluate_human_pose(0.51, &bbox, &outside).0);
    }
}
