//! Per-camera computer vision pipeline unifying:
//! `Detect (ONNX RTMDet or injected detections) -> Pose (RTMPose) -> Appearance Re-ID (OSNet / Spatial HSV)
//!  -> Face-ROI Tenengrad Sharpness -> CMC -> BoT-SORT Identity-Gated Tracking`

use std::path::Path;
use std::time::Instant;

use stagelock_core::{DetectedSubject, TrackingState};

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
        let (cmc_dx, cmc_dy, mut dets, seeded_lock_box) = if self.engine.has_neural_detector() {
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
        // Under neural detection with crowded scenes (>4 people), run pose every frame on the
        // locked subject (nearest detection to last locked bbox) plus up to 4 largest/highest-conf
        // detections so live 30fps preview stays responsive.
        let pose_budget: Vec<bool> = if self.engine.has_neural_detector()
            && self.engine.has_pose_model()
            && dets.len() > 4
        {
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
            let mut remaining = 4usize;
            if let Some(idx) = locked_idx {
                flags[idx] = true;
                remaining = remaining.saturating_sub(1);
            }
            let mut order: Vec<usize> = (0..dets.len()).collect();
            order.sort_by(|&a, &b| {
                let sa = dets[a].bbox.width * dets[a].bbox.height * dets[a].confidence;
                let sb = dets[b].bbox.width * dets[b].bbox.height * dets[b].confidence;
                sb.total_cmp(&sa)
            });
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

        let mut sharpness_vals = Vec::with_capacity(dets.len());

        for (idx, det) in dets.iter_mut().enumerate() {
            if det.keypoints.is_empty() && pose_budget[idx] {
                det.keypoints = self.engine.estimate_pose(bgra, width, height, &det.bbox);
            }

            if det.embedding.is_none() {
                det.embedding = self
                    .engine
                    .extract_reid_embedding(bgra, width, height, &det.bbox)
                    .or_else(|| Some(extract_spatial_hsv_descriptor(bgra, width, height, &det.bbox)));
            }

            let sharp = compute_subject_face_sharpness(bgra, width, height, &det.bbox, &det.keypoints);
            sharpness_vals.push(Some(sharp));
        }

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
        let mut pipe = CameraVisionPipeline::new_default();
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
        let mut click_pipe = CameraVisionPipeline::new_default();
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
    }
}
