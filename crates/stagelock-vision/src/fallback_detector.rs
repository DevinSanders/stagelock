//! Pure-Rust zero-dependency fallback detector & click-to-track appearance localizer.
//!
//! Ensures live USB/NDI/RTSP cameras produce usable subject detections and interactive
//! click-to-track lock even when optional ONNX neural detector weights are not installed.

use std::collections::VecDeque;

use stagelock_core::NormalizedRect;

use crate::reid::{extract_spatial_hsv_descriptor, AppearanceEmbedding};
use crate::tracker::RawDetection;

const GRID_W: usize = 96;
const GRID_H: usize = 54;
const GRID_LEN: usize = GRID_W * GRID_H;
const MOTION_THRESHOLD: f32 = 22.0;
const GLOBAL_PAN_MEAN_DELTA: f32 = 16.0;
const MIN_BLOB_AREA_FRAC: f32 = 0.006;
const MAX_BLOB_AREA_FRAC: f32 = 0.75;
const MAX_DETECTIONS: usize = 4;

struct ClickTarget {
    bbox: NormalizedRect,
    template: AppearanceEmbedding,
}

/// Adaptive foreground motion detector + click-seeded Spatial HSV target localizer.
pub struct FallbackSubjectDetector {
    bg_luma: Vec<f32>,
    initialized: bool,
    cur_luma: Vec<f32>,
    fg_mask: Vec<bool>,
    visited: Vec<bool>,
    click_target: Option<ClickTarget>,
}

impl Default for FallbackSubjectDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl FallbackSubjectDetector {
    pub fn new() -> Self {
        Self {
            bg_luma: Vec::new(),
            initialized: false,
            cur_luma: vec![0.0; GRID_LEN],
            fg_mask: vec![false; GRID_LEN],
            visited: vec![false; GRID_LEN],
            click_target: None,
        }
    }

    pub fn clear_click_target(&mut self) {
        self.click_target = None;
    }

    pub fn has_click_target(&self) -> bool {
        self.click_target.is_some()
    }

    /// Seed a visual target box centered on `(norm_x, norm_y)` using Spatial HSV appearance.
    pub fn seed_click_target(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        norm_x: f32,
        norm_y: f32,
    ) -> Option<RawDetection> {
        if width == 0 || height == 0 || bgra.len() < (width as usize * height as usize * 4) {
            return None;
        }
        let bw = 0.20_f32;
        let bh = 0.38_f32;
        let bbox = NormalizedRect {
            x: (norm_x - bw * 0.5).clamp(0.0, 1.0 - bw),
            y: (norm_y - bh * 0.5).clamp(0.0, 1.0 - bh),
            width: bw,
            height: bh,
        };
        let template = extract_spatial_hsv_descriptor(bgra, width, height, &bbox);
        self.click_target = Some(ClickTarget {
            bbox,
            template: template.clone(),
        });
        Some(RawDetection {
            bbox,
            confidence: 0.90,
            keypoints: Vec::new(),
            embedding: Some(template),
        })
    }

    /// Detect moving foreground subjects and track any operator click-seeded target.
    pub fn detect(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        cmc_dx: f32,
        cmc_dy: f32,
    ) -> Vec<RawDetection> {
        let mut results = Vec::new();
        if width == 0 || height == 0 || bgra.len() < (width as usize * height as usize * 4) {
            return results;
        }

        if let Some(tracked) = self.track_click_target(bgra, width, height, cmc_dx, cmc_dy) {
            results.push(tracked);
        }

        let motion_dets = self.detect_motion_subjects(bgra, width, height);
        for det in motion_dets {
            // Skip duplicate motion boxes that heavily overlap the active click-tracked target
            let overlaps_click = results
                .first()
                .is_some_and(|c| rect_iou(&c.bbox, &det.bbox) > 0.40);
            if !overlaps_click && results.len() < MAX_DETECTIONS {
                results.push(det);
            }
        }
        results
    }

    fn track_click_target(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        cmc_dx: f32,
        cmc_dy: f32,
    ) -> Option<RawDetection> {
        let target = self.click_target.as_mut()?;
        let bw = target.bbox.width;
        let bh = target.bbox.height;

        let mut best_x = (target.bbox.x + cmc_dx).clamp(0.0, 1.0 - bw);
        let mut best_y = (target.bbox.y + cmc_dy).clamp(0.0, 1.0 - bh);
        let mut best_score = f32::NEG_INFINITY;
        let mut best_sim = 0.0_f32;
        let mut best_emb: Option<AppearanceEmbedding> = None;

        let origin_x = best_x;
        let origin_y = best_y;

        // Coarse-to-fine 5x5 local search using 96-dim Spatial HSV cosine similarity
        for (radius, step_count) in [(0.06_f32, 2_i32), (0.02_f32, 2_i32)] {
            let cx0 = best_x;
            let cy0 = best_y;
            let step = radius / step_count as f32;
            for iy in -step_count..=step_count {
                for ix in -step_count..=step_count {
                    let cand_x = (cx0 + ix as f32 * step).clamp(0.0, 1.0 - bw);
                    let cand_y = (cy0 + iy as f32 * step).clamp(0.0, 1.0 - bh);
                    let cand_box = NormalizedRect {
                        x: cand_x,
                        y: cand_y,
                        width: bw,
                        height: bh,
                    };
                    let emb = extract_spatial_hsv_descriptor(bgra, width, height, &cand_box);
                    let sim = emb.cosine_similarity(&target.template);
                    let dist = ((cand_x - origin_x).powi(2) + (cand_y - origin_y).powi(2)).sqrt();
                    let score = sim - 0.18 * dist;
                    if score > best_score {
                        best_score = score;
                        best_sim = sim;
                        best_x = cand_x;
                        best_y = cand_y;
                        best_emb = Some(emb);
                    }
                }
            }
        }

        if best_sim < 0.55 {
            return None;
        }

        let smoothed_x = target.bbox.x * 0.35 + best_x * 0.65;
        let smoothed_y = target.bbox.y * 0.35 + best_y * 0.65;
        let bbox = NormalizedRect {
            x: smoothed_x.clamp(0.0, 1.0 - bw),
            y: smoothed_y.clamp(0.0, 1.0 - bh),
            width: bw,
            height: bh,
        };
        target.bbox = bbox;

        let emb = best_emb?;
        if best_sim >= 0.78 {
            target.template.blend_ema(&emb, 0.05);
        }

        Some(RawDetection {
            bbox,
            confidence: 0.90,
            keypoints: Vec::new(),
            embedding: Some(emb),
        })
    }

    fn detect_motion_subjects(&mut self, bgra: &[u8], width: u32, height: u32) -> Vec<RawDetection> {
        let w = width as usize;
        let h = height as usize;

        for gy in 0..GRID_H {
            let sy = (gy * h) / GRID_H;
            for gx in 0..GRID_W {
                let sx = (gx * w) / GRID_W;
                let idx = (sy * w + sx) * 4;
                let b = bgra[idx] as f32;
                let g = bgra[idx + 1] as f32;
                let r = bgra[idx + 2] as f32;
                self.cur_luma[gy * GRID_W + gx] = 0.114 * b + 0.587 * g + 0.299 * r;
            }
        }

        if !self.initialized {
            self.bg_luma = self.cur_luma.clone();
            self.initialized = true;
            return Vec::new();
        }

        let mut total_delta = 0.0_f32;
        for i in 0..GRID_LEN {
            total_delta += (self.cur_luma[i] - self.bg_luma[i]).abs();
        }
        let mean_delta = total_delta / GRID_LEN as f32;

        // During fast camera pan/tilt, adapt background rapidly and suppress spurious full-frame blobs
        if mean_delta > GLOBAL_PAN_MEAN_DELTA {
            for i in 0..GRID_LEN {
                self.bg_luma[i] = self.bg_luma[i] * 0.65 + self.cur_luma[i] * 0.35;
            }
            return Vec::new();
        }

        for i in 0..GRID_LEN {
            let diff = (self.cur_luma[i] - self.bg_luma[i]).abs();
            let is_fg = diff >= MOTION_THRESHOLD;
            self.fg_mask[i] = is_fg;
            let alpha = if is_fg { 0.005 } else { 0.04 };
            self.bg_luma[i] = self.bg_luma[i] * (1.0 - alpha) + self.cur_luma[i] * alpha;
        }

        self.visited.fill(false);
        let mut raw_boxes: Vec<NormalizedRect> = Vec::new();
        let mut queue = VecDeque::new();

        for start in 0..GRID_LEN {
            if !self.fg_mask[start] || self.visited[start] {
                continue;
            }
            self.visited[start] = true;
            queue.clear();
            queue.push_back(start);

            let mut min_x = start % GRID_W;
            let mut max_x = min_x;
            let mut min_y = start / GRID_W;
            let mut max_y = min_y;
            let mut count = 0_usize;

            while let Some(idx) = queue.pop_front() {
                count += 1;
                let x = idx % GRID_W;
                let y = idx / GRID_W;
                if x < min_x { min_x = x; }
                if x > max_x { max_x = x; }
                if y < min_y { min_y = y; }
                if y > max_y { max_y = y; }

                let neighbors = [
                    (x > 0).then(|| idx - 1),
                    (x + 1 < GRID_W).then(|| idx + 1),
                    (y > 0).then(|| idx - GRID_W),
                    (y + 1 < GRID_H).then(|| idx + GRID_W),
                ];
                for nb in neighbors.into_iter().flatten() {
                    if self.fg_mask[nb] && !self.visited[nb] {
                        self.visited[nb] = true;
                        queue.push_back(nb);
                    }
                }
            }

            let cell_frac = count as f32 / GRID_LEN as f32;
            if cell_frac < MIN_BLOB_AREA_FRAC * 0.5 {
                continue;
            }

            let x0 = min_x as f32 / GRID_W as f32;
            let y0 = min_y as f32 / GRID_H as f32;
            let bw = (max_x - min_x + 1) as f32 / GRID_W as f32;
            let bh = (max_y - min_y + 1) as f32 / GRID_H as f32;
            raw_boxes.push(NormalizedRect { x: x0, y: y0, width: bw, height: bh });
        }

        // Merge nearby/overlapping motion components into unified subject boxes
        let mut merged = true;
        while merged {
            merged = false;
            let mut i = 0;
            while i < raw_boxes.len() {
                let mut j = i + 1;
                while j < raw_boxes.len() {
                    if boxes_should_merge(&raw_boxes[i], &raw_boxes[j]) {
                        raw_boxes[i] = union_box(&raw_boxes[i], &raw_boxes[j]);
                        raw_boxes.remove(j);
                        merged = true;
                    } else {
                        j += 1;
                    }
                }
                i += 1;
            }
        }

        // Pad & filter valid subject boxes, sorted largest-first
        let mut dets: Vec<(f32, RawDetection)> = Vec::new();
        for b in raw_boxes {
            let pad_x = b.width * 0.12;
            let pad_y = b.height * 0.10;
            let x = (b.x - pad_x).clamp(0.0, 1.0);
            let y = (b.y - pad_y).clamp(0.0, 1.0);
            let x2 = (b.x + b.width + pad_x).clamp(0.0, 1.0);
            let y2 = (b.y + b.height + pad_y).clamp(0.0, 1.0);
            let padded = NormalizedRect {
                x,
                y,
                width: (x2 - x).max(0.02),
                height: (y2 - y).max(0.02),
            };
            let area = padded.width * padded.height;
            if (MIN_BLOB_AREA_FRAC..=MAX_BLOB_AREA_FRAC).contains(&area) {
                let conf = (0.55 + area.min(0.30)).clamp(0.55, 0.85);
                dets.push((
                    area,
                    RawDetection {
                        bbox: padded,
                        confidence: conf,
                        keypoints: Vec::new(),
                        embedding: None,
                    },
                ));
            }
        }

        dets.sort_by(|a, b| b.0.total_cmp(&a.0));
        dets.into_iter().take(MAX_DETECTIONS).map(|(_, d)| d).collect()
    }
}

fn boxes_should_merge(a: &NormalizedRect, b: &NormalizedRect) -> bool {
    let margin = 0.04;
    let ax1 = a.x - margin;
    let ay1 = a.y - margin;
    let ax2 = a.x + a.width + margin;
    let ay2 = a.y + a.height + margin;
    let bx2 = b.x + b.width;
    let by2 = b.y + b.height;
    ax1 <= bx2 && ax2 >= b.x && ay1 <= by2 && ay2 >= b.y
}

fn union_box(a: &NormalizedRect, b: &NormalizedRect) -> NormalizedRect {
    let x1 = a.x.min(b.x);
    let y1 = a.y.min(b.y);
    let x2 = (a.x + a.width).max(b.x + b.width);
    let y2 = (a.y + a.height).max(b.y + b.height);
    NormalizedRect {
        x: x1,
        y: y1,
        width: x2 - x1,
        height: y2 - y1,
    }
}

fn rect_iou(a: &NormalizedRect, b: &NormalizedRect) -> f32 {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.width).min(b.x + b.width);
    let y2 = (a.y + a.height).min(b.y + b.height);
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let union = (a.width * a.height + b.width * b.height - inter).max(1e-6);
    inter / union
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paint_rect(
        bgra: &mut [u8],
        w: u32,
        h: u32,
        cx: f32,
        cy: f32,
        rw: f32,
        rh: f32,
        color: [u8; 3],
    ) {
        let x0 = ((cx - rw * 0.5) * w as f32).clamp(0.0, w as f32) as u32;
        let x1 = ((cx + rw * 0.5) * w as f32).clamp(0.0, w as f32) as u32;
        let y0 = ((cy - rh * 0.5) * h as f32).clamp(0.0, h as f32) as u32;
        let y1 = ((cy + rh * 0.5) * h as f32).clamp(0.0, h as f32) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y * w + x) * 4) as usize;
                bgra[i] = color[0];
                bgra[i + 1] = color[1];
                bgra[i + 2] = color[2];
                bgra[i + 3] = 255;
            }
        }
    }

    #[test]
    fn detects_moving_subject_and_suppresses_fast_camera_pan() {
        let mut det = FallbackSubjectDetector::new();
        let (w, h) = (192_u32, 108_u32);
        let bg = vec![32_u8; (w * h * 4) as usize];

        // Frame 1 seeds background model
        assert!(det.detect(&bg, w, h, 0.0, 0.0).is_empty());

        // Frame 2 introduces a bright moving subject
        let mut with_person = bg.clone();
        paint_rect(&mut with_person, w, h, 0.5, 0.5, 0.16, 0.40, [60, 180, 230]);
        let found = det.detect(&with_person, w, h, 0.0, 0.0);
        assert!(!found.is_empty(), "moving subject must be detected");
        assert!(found[0].bbox.width > 0.10 && found[0].bbox.height > 0.25);

        // Full-frame brightness jump (simulated fast pan) suppresses spurious blob
        let pan_frame = vec![200_u8; (w * h * 4) as usize];
        assert!(det.detect(&pan_frame, w, h, 0.0, 0.0).is_empty());

        // Empty/mismatched buffers return empty safely
        assert!(det.detect(&[], 0, 0, 0.0, 0.0).is_empty());
        assert!(det.seed_click_target(&[], 0, 0, 0.5, 0.5).is_none());
    }

    #[test]
    fn click_seeded_target_tracks_colored_subject_across_frames_and_clears() {
        let mut det = FallbackSubjectDetector::new();
        let (w, h) = (192_u32, 108_u32);

        let mut f1 = vec![25_u8; (w * h * 4) as usize];
        paint_rect(&mut f1, w, h, 0.40, 0.50, 0.18, 0.36, [40, 60, 220]);
        let seed = det.seed_click_target(&f1, w, h, 0.40, 0.50).unwrap();
        assert!(det.has_click_target());
        assert!(seed.embedding.is_some());

        // Move subject slightly right; click tracker should follow it
        let mut f2 = vec![25_u8; (w * h * 4) as usize];
        paint_rect(&mut f2, w, h, 0.45, 0.50, 0.18, 0.36, [40, 60, 220]);
        let out = det.detect(&f2, w, h, 0.0, 0.0);
        assert!(!out.is_empty());
        let cx = out[0].bbox.x + out[0].bbox.width * 0.5;
        assert!((cx - 0.45).abs() < 0.06, "expected tracked center near 0.45, got {cx}");

        det.clear_click_target();
        assert!(!det.has_click_target());
    }
}
