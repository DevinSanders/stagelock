//! Pure-Rust zero-dependency fallback detector & click-to-track appearance localizer.
//!
//! Ensures live USB/NDI/RTSP cameras produce usable subject detections, multi-target separation,
//! overlap-frozen identity lock, and multi-scale zoom tracking even when optional ONNX neural
//! detector weights are not installed.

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
    /// Immutable appearance anchor captured when the operator locked this target.
    anchor_template: AppearanceEmbedding,
    /// Slowly adapted live appearance updated ONLY while cleanly isolated (no overlapping bystanders).
    live_template: AppearanceEmbedding,
}

impl ClickTarget {
    fn similarity(&self, emb: &AppearanceEmbedding) -> f32 {
        0.60 * self.anchor_template.cosine_similarity(emb)
            + 0.40 * self.live_template.cosine_similarity(emb)
    }
}

/// Adaptive foreground motion detector + click-seeded Spatial HSV multi-scale target localizer.
pub struct FallbackSubjectDetector {
    bg_luma: Vec<f32>,
    initialized: bool,
    cur_luma: Vec<f32>,
    fg_mask: Vec<bool>,
    visited: Vec<bool>,
    last_motion_boxes: Vec<NormalizedRect>,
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
            last_motion_boxes: Vec::new(),
            click_target: None,
        }
    }

    pub fn clear_click_target(&mut self) {
        self.click_target = None;
    }

    pub fn has_click_target(&self) -> bool {
        self.click_target.is_some()
    }

    pub fn click_target_bbox(&self) -> Option<NormalizedRect> {
        self.click_target.as_ref().map(|t| t.bbox)
    }

    /// Seed or transfer visual click-tracking directly from a known track bounding box.
    pub fn seed_from_bbox(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        bbox: NormalizedRect,
    ) -> Option<RawDetection> {
        if width == 0 || height == 0 || bgra.len() < (width as usize * height as usize * 4) {
            return None;
        }
        let clamped = clamp_box(bbox, 0.08, 0.85, 0.16, 0.96);
        let template = extract_spatial_hsv_descriptor(bgra, width, height, &clamped);
        self.click_target = Some(ClickTarget {
            bbox: clamped,
            anchor_template: template.clone(),
            live_template: template.clone(),
        });
        Some(RawDetection {
            bbox: clamped,
            confidence: 0.90,
            keypoints: Vec::new(),
            embedding: Some(template),
        })
    }

    /// Seed a visual target box around `(norm_x, norm_y)`:
    /// prefers an active motion box containing the click point, otherwise runs a fast
    /// local color-similarity region probe (falling back to `0.20 × 0.38`).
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

        let chosen = self
            .last_motion_boxes
            .iter()
            .filter(|b| {
                norm_x >= b.x
                    && norm_x <= b.x + b.width
                    && norm_y >= b.y
                    && norm_y <= b.y + b.height
            })
            .min_by(|a, b| {
                let da = (a.x + a.width * 0.5 - norm_x).hypot(a.y + a.height * 0.5 - norm_y);
                let db = (b.x + b.width * 0.5 - norm_x).hypot(b.y + b.height * 0.5 - norm_y);
                da.total_cmp(&db)
            })
            .copied()
            .map(|b| clamp_box(b, 0.12, 0.55, 0.22, 0.85))
            .unwrap_or_else(|| estimate_subject_box_by_color(bgra, width, height, norm_x, norm_y));

        self.seed_from_bbox(bgra, width, height, chosen)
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

        // Detect motion blobs FIRST so the click-tracker can detect overlaps & freeze EMA updates
        let motion_dets = self.detect_motion_subjects(bgra, width, height);
        self.last_motion_boxes = motion_dets.iter().map(|d| d.bbox).collect();

        if let Some(tracked) =
            self.track_click_target(bgra, width, height, cmc_dx, cmc_dy, &motion_dets)
        {
            results.push(tracked);
        }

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
        motion_dets: &[RawDetection],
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

        // Coarse-to-fine 5x5 local translation search using anchor + live Spatial HSV similarity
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
                    let sim = target.similarity(&emb);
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
        let mut next_box = clamp_box(
            NormalizedRect {
                x: smoothed_x,
                y: smoothed_y,
                width: bw,
                height: bh,
            },
            0.08,
            0.85,
            0.16,
            0.96,
        );

        // Inspect motion blobs overlapping the tracked target to detect crowding/bystanders
        let mut overlapping_motion = Vec::new();
        for det in motion_dets {
            if rect_iou(&next_box, &det.bbox) > 0.15 {
                let d_emb = extract_spatial_hsv_descriptor(bgra, width, height, &det.bbox);
                let d_sim = target.similarity(&d_emb);
                overlapping_motion.push((rect_iou(&next_box, &det.bbox), d_sim, det.bbox));
            }
        }

        let overlaps_other = overlapping_motion.len() >= 2
            || overlapping_motion.iter().any(|(_, sim, _)| *sim < 0.72);

        // Multi-scale adaptation (0.93x / 1.00x / 1.07x) + motion-box blend ONLY while isolated
        let mut final_emb = best_emb?;
        if !overlaps_other {
            let cx = next_box.x + next_box.width * 0.5;
            let cy = next_box.y + next_box.height * 0.5;
            let mut best_scale_sim = best_sim;
            let mut best_scaled = next_box;
            let mut best_scaled_emb = final_emb.clone();

            for s in [0.93_f32, 1.07_f32] {
                let sw = (next_box.width * s).clamp(0.08, 0.85);
                let sh = (next_box.height * s).clamp(0.16, 0.96);
                let cand = clamp_box(
                    NormalizedRect {
                        x: cx - sw * 0.5,
                        y: cy - sh * 0.5,
                        width: sw,
                        height: sh,
                    },
                    0.08,
                    0.85,
                    0.16,
                    0.96,
                );
                let emb = extract_spatial_hsv_descriptor(bgra, width, height, &cand);
                let sim = target.similarity(&emb);
                // Require slight margin before changing scale to prevent jitter/breathing
                if sim > best_scale_sim + 0.008 {
                    best_scale_sim = sim;
                    best_scaled = cand;
                    best_scaled_emb = emb;
                }
            }
            next_box = best_scaled;
            final_emb = best_scaled_emb;
            best_sim = best_scale_sim;

            // If a single matching motion blob overlaps strongly, softly adapt box size toward it
            if let Some(&(iou, sim, mb)) = overlapping_motion.first() {
                if overlapping_motion.len() == 1 && iou > 0.30 && sim >= 0.65 {
                    let ncx = next_box.x + next_box.width * 0.5;
                    let ncy = next_box.y + next_box.height * 0.5;
                    let nw = (next_box.width * 0.80 + mb.width * 0.20).clamp(0.08, 0.85);
                    let nh = (next_box.height * 0.80 + mb.height * 0.20).clamp(0.16, 0.96);
                    next_box = clamp_box(
                        NormalizedRect {
                            x: ncx - nw * 0.5,
                            y: ncy - nh * 0.5,
                            width: nw,
                            height: nh,
                        },
                        0.08,
                        0.85,
                        0.16,
                        0.96,
                    );
                }
            }

            if best_sim >= 0.78 {
                target.live_template.blend_ema(&final_emb, 0.05);
            }
        }

        target.bbox = next_box;

        Some(RawDetection {
            bbox: next_box,
            confidence: 0.90,
            keypoints: Vec::new(),
            embedding: Some(final_emb),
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

        // Merge ONLY overlapping or vertically stacked fragments (never horizontally adjacent people!)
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

fn clamp_box(
    b: NormalizedRect,
    min_w: f32,
    max_w: f32,
    min_h: f32,
    max_h: f32,
) -> NormalizedRect {
    let width = b.width.clamp(min_w, max_w);
    let height = b.height.clamp(min_h, max_h);
    NormalizedRect {
        x: b.x.clamp(0.0, 1.0 - width),
        y: b.y.clamp(0.0, 1.0 - height),
        width,
        height,
    }
}

/// Fast local color-similarity probe around `(norm_x, norm_y)` to size an initial click box.
/// Falls back cleanly to `(0.20, 0.38)` on uniform low-contrast scenes.
fn estimate_subject_box_by_color(
    bgra: &[u8],
    width: u32,
    height: u32,
    norm_x: f32,
    norm_y: f32,
) -> NormalizedRect {
    let fallback = clamp_box(
        NormalizedRect {
            x: norm_x - 0.10,
            y: norm_y - 0.19,
            width: 0.20,
            height: 0.38,
        },
        0.12,
        0.55,
        0.22,
        0.85,
    );

    let w = width as usize;
    let h = height as usize;
    let cx = ((norm_x * w as f32) as usize).min(w - 1);
    let cy = ((norm_y * h as f32) as usize).min(h - 1);
    let ci = (cy * w + cx) * 4;
    let seed = [bgra[ci] as i32, bgra[ci + 1] as i32, bgra[ci + 2] as i32];

    let max_half_w = (w as f32 * 0.22) as usize;
    let max_half_h = (h as f32 * 0.32) as usize;
    let dist_ok = |x: usize, y: usize| -> bool {
        let i = (y * w + x) * 4;
        let db = (bgra[i] as i32 - seed[0]).abs();
        let dg = (bgra[i + 1] as i32 - seed[1]).abs();
        let dr = (bgra[i + 2] as i32 - seed[2]).abs();
        db + dg + dr <= 95
    };

    let mut left = cx;
    let mut right = cx;
    let mut up = cy;
    let mut down = cy;
    let step_x = (w / 64).max(1);
    let step_y = (h / 48).max(1);

    while left > cx.saturating_sub(max_half_w) && left >= step_x && dist_ok(left - step_x, cy) {
        left -= step_x;
    }
    while right + step_x < (cx + max_half_w).min(w) && dist_ok(right + step_x, cy) {
        right += step_x;
    }
    while up > cy.saturating_sub(max_half_h) && up >= step_y && dist_ok(cx, up - step_y) {
        up -= step_y;
    }
    while down + step_y < (cy + max_half_h).min(h) && dist_ok(cx, down + step_y) {
        down += step_y;
    }

    let rw = (right - left) as f32 / w as f32;
    let rh = (down - up) as f32 / h as f32;
    // Uniform scene (probed full max region) or tiny speck -> use balanced default box
    if rw < 0.08 || rh < 0.12 || (rw > 0.40 && rh > 0.58) {
        return fallback;
    }
    clamp_box(
        NormalizedRect {
            x: (left as f32 / w as f32) - 0.02,
            y: (up as f32 / h as f32) - 0.03,
            width: rw + 0.04,
            height: rh + 0.06,
        },
        0.12,
        0.55,
        0.22,
        0.85,
    )
}

fn boxes_should_merge(a: &NormalizedRect, b: &NormalizedRect) -> bool {
    if rect_iou(a, b) > 0.05 {
        return true;
    }
    // Only merge non-overlapping fragments if they are vertically stacked parts of the same person
    let ax2 = a.x + a.width;
    let bx2 = b.x + b.width;
    let h_overlap = (ax2.min(bx2) - a.x.max(b.x)).max(0.0);
    let min_w = a.width.min(b.width).max(1e-4);
    let ay2 = a.y + a.height;
    let by2 = b.y + b.height;
    let v_gap = if ay2 < b.y {
        b.y - ay2
    } else if by2 < a.y {
        a.y - by2
    } else {
        0.0
    };
    (h_overlap / min_w) >= 0.30 && v_gap <= 0.055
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
        assert!(det.seed_from_bbox(&[], 0, 0, NormalizedRect { x: 0.1, y: 0.1, width: 0.2, height: 0.3 }).is_none());
    }

    #[test]
    fn side_by_side_moving_subjects_stay_separate_while_vertical_fragments_merge() {
        let mut det = FallbackSubjectDetector::new();
        let (w, h) = (192_u32, 108_u32);
        let bg = vec![24_u8; (w * h * 4) as usize];
        det.detect(&bg, w, h, 0.0, 0.0);

        // Two side-by-side speakers separated by a narrow gap (horizontal)
        let mut two = bg.clone();
        paint_rect(&mut two, w, h, 0.34, 0.50, 0.14, 0.48, [40, 60, 220]);
        paint_rect(&mut two, w, h, 0.60, 0.50, 0.14, 0.48, [220, 140, 40]);
        let found = det.detect(&two, w, h, 0.0, 0.0);
        assert_eq!(found.len(), 2, "side-by-side people must stay as 2 separate boxes");

        // Vertically stacked fragments of the same person SHOULD merge
        let upper = NormalizedRect { x: 0.40, y: 0.20, width: 0.14, height: 0.20 };
        let lower = NormalizedRect { x: 0.41, y: 0.43, width: 0.14, height: 0.22 };
        assert!(boxes_should_merge(&upper, &lower));
        // Horizontally adjacent boxes with small gap must NOT merge
        let left = NormalizedRect { x: 0.20, y: 0.20, width: 0.14, height: 0.50 };
        let right = NormalizedRect { x: 0.37, y: 0.20, width: 0.14, height: 0.50 };
        assert!(!boxes_should_merge(&left, &right));
    }

    #[test]
    fn click_seeded_target_tracks_colored_subject_scales_on_zoom_and_freezes_on_overlap() {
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

        // Simulate zoom-in: colored target grows larger -> box should expand smoothly
        let initial_area = det.click_target_bbox().unwrap().width * det.click_target_bbox().unwrap().height;
        let mut zoomed = vec![25_u8; (w * h * 4) as usize];
        paint_rect(&mut zoomed, w, h, 0.45, 0.50, 0.32, 0.62, [40, 60, 220]);
        for _ in 0..5 {
            det.detect(&zoomed, w, h, 0.0, 0.0);
        }
        let after_area = det.click_target_bbox().unwrap().width * det.click_target_bbox().unwrap().height;
        assert!(after_area >= initial_area, "tracked box should not shrink on zoom-in ({after_area} vs {initial_area})");

        // Switch target via seed_from_bbox & test overlap freeze (bystander crosses over locked subject)
        let target_b_box = NormalizedRect { x: 0.65, y: 0.25, width: 0.18, height: 0.42 };
        let mut f_overlap = vec![25_u8; (w * h * 4) as usize];
        paint_rect(&mut f_overlap, w, h, 0.74, 0.46, 0.18, 0.42, [200, 180, 40]);
        det.seed_from_bbox(&f_overlap, w, h, target_b_box).unwrap();
        let live_before = det.click_target.as_ref().unwrap().live_template.values.clone();
        // Paint overlapping distinct bystander right across Target B
        paint_rect(&mut f_overlap, w, h, 0.74, 0.46, 0.20, 0.44, [20, 230, 60]);
        let _ = det.detect(&f_overlap, w, h, 0.0, 0.0);
        let live_after = det.click_target.as_ref().unwrap().live_template.values.clone();
        assert_eq!(live_before, live_after, "live template must freeze when distinct bystander overlaps");

        det.clear_click_target();
        assert!(!det.has_click_target());
    }
}
