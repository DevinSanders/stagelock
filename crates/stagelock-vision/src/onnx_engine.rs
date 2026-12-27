//! ONNX Runtime (`ort` v2) multi-Execution-Provider inference manager for permissive
//! Apache-2.0 / MIT vision models:
//! - `rtmdet-s.onnx` (Person Detection, Apache-2.0)
//! - `rtmpose-s.onnx` (17-Keypoint COCO Pose, Apache-2.0)
//! - `osnet_x0_25.onnx` (512-dim Body Appearance Re-ID, MIT)
//!
//! Degrades gracefully when ONNX weights have not yet been downloaded into `models/`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::info;
use stagelock_core::{Keypoint2D, NormalizedRect};

use crate::reid::AppearanceEmbedding;
use crate::tracker::RawDetection;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelFileStatus {
    pub role: String,
    pub filename: String,
    pub license: String,
    pub installed: bool,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisionEngineStatus {
    pub models_dir: String,
    pub onnx_feature_compiled: bool,
    pub active_execution_provider: String,
    pub detector_ready: bool,
    pub pose_ready: bool,
    pub reid_ready: bool,
    pub models: Vec<ModelFileStatus>,
}

const DETECTOR_MODEL_CANDIDATES: &[&str] = &[
    "rtmdet-m.onnx",
    "rtmdet_m.onnx",
    "rtmdet-s.onnx",
    "rtmdet_s.onnx",
];

fn dir_has_onnx_model(dir: &Path) -> bool {
    DETECTOR_MODEL_CANDIDATES
        .iter()
        .any(|name| dir.join(name).exists())
}

fn find_models_dir_from(starts: &[PathBuf]) -> PathBuf {
    let mut first_existing: Option<PathBuf> = None;
    for start in starts {
        let mut cursor = Some(start.as_path());
        for _ in 0..6 {
            let Some(dir) = cursor else { break };
            let candidate = dir.join("models");
            if candidate.is_dir() {
                if dir_has_onnx_model(&candidate) {
                    return candidate;
                }
                if first_existing.is_none() {
                    first_existing = Some(candidate);
                }
            }
            cursor = dir.parent();
        }
    }
    first_existing.unwrap_or_else(|| PathBuf::from("models"))
}

pub fn default_models_dir() -> PathBuf {
    if let Some(env_dir) = std::env::var("STAGELOCK_MODELS_DIR")
        .ok()
        .or_else(|| std::env::var("VC_MODELS_DIR").ok())
    {
        return PathBuf::from(env_dir);
    }
    let mut starts = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            starts.push(parent.to_path_buf());
        }
    }
    find_models_dir_from(&starts)
}

fn resolve_model_file(models_dir: &Path, candidates: &[&str]) -> Option<PathBuf> {
    for name in candidates {
        let p = models_dir.join(name);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub fn probe_vision_status(models_dir: &Path) -> VisionEngineStatus {
    let specs: [(&str, &[&str], &str); 3] = [
        ("detector", DETECTOR_MODEL_CANDIDATES, "Apache-2.0"),
        ("pose", &["rtmpose-s.onnx", "rtmpose_s.onnx"], "Apache-2.0"),
        ("reid", &["osnet_x0_25.onnx"], "MIT"),
    ];

    let mut models = Vec::new();
    for (role, filenames, license) in specs {
        let found = resolve_model_file(models_dir, filenames);
        let meta = found.as_ref().and_then(|p| std::fs::metadata(p).ok());
        let display_name = found
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| filenames[0].to_string());
        models.push(ModelFileStatus {
            role: role.to_string(),
            filename: display_name,
            license: license.to_string(),
            installed: meta.is_some(),
            size_bytes: meta.map(|m| m.len()),
        });
    }

    let detector_ready = models[0].installed && cfg!(feature = "onnx");
    let pose_ready = models[1].installed && cfg!(feature = "onnx");
    let reid_ready = models[2].installed && cfg!(feature = "onnx");

    let active_ep = if cfg!(feature = "onnx-cuda") {
        "CUDA / TensorRT (ONNX Runtime)".to_string()
    } else if cfg!(feature = "onnx-directml") {
        "DirectML GPU (ONNX Runtime)".to_string()
    } else if cfg!(feature = "onnx-coreml") {
        "CoreML ANE/Metal (ONNX Runtime)".to_string()
    } else if cfg!(feature = "onnx") {
        "CPU (ONNX Runtime)".to_string()
    } else {
        "Heuristic + Spatial HSV Fallback (build with --features onnx for neural models)".to_string()
    };

    VisionEngineStatus {
        models_dir: models_dir.to_string_lossy().to_string(),
        onnx_feature_compiled: cfg!(feature = "onnx"),
        active_execution_provider: active_ep,
        detector_ready,
        pose_ready,
        reid_ready,
        models,
    }
}

#[cfg(feature = "onnx")]
fn shared_ort_env() -> Option<&'static ort::environment::Environment> {
    static ENV: std::sync::OnceLock<Option<ort::environment::Environment>> =
        std::sync::OnceLock::new();
    ENV.get_or_init(|| {
        let mut eps: Vec<ort::ep::ExecutionProviderDispatch> = Vec::new();
        #[cfg(feature = "onnx-cuda")]
        eps.push(ort::ep::CUDA::default().build());
        #[cfg(feature = "onnx-directml")]
        eps.push(ort::ep::DirectML::default().build());
        #[cfg(feature = "onnx-coreml")]
        eps.push(ort::ep::CoreML::default().build());
        eps.push(ort::ep::CPU::default().build());

        match ort::init()
            .with_name("stagelock-vision")
            .with_execution_providers(eps)
            .build()
        {
            Ok(env) => Some(env),
            Err(err) => {
                tracing::warn!("Failed initializing ONNX Runtime environment: {err}");
                None
            }
        }
    })
    .as_ref()
}

/// Runtime ONNX inference engine with graceful fallback when models aren't installed.
pub struct OnnxVisionEngine {
    pub status: VisionEngineStatus,
    #[cfg(feature = "onnx")]
    detector: Option<ort::session::Session>,
    #[cfg(feature = "onnx")]
    pose: Option<ort::session::Session>,
    #[cfg(feature = "onnx")]
    reid: Option<ort::session::Session>,
}

impl OnnxVisionEngine {
    pub fn load_from_dir(models_dir: &Path) -> Self {
        let status = probe_vision_status(models_dir);

        #[cfg(feature = "onnx")]
        {
            let env = shared_ort_env();
            let load_session = |filenames: &[&str]| -> Option<ort::session::Session> {
                let env = env?;
                let path = resolve_model_file(models_dir, filenames)?;
                let mut builder = ort::session::Session::builder(env)
                    .ok()?
                    .with_intra_threads(4)
                    .ok()?;
                match builder.commit_from_file(&path) {
                    Ok(s) => {
                        let inputs_desc: Vec<String> = s
                            .inputs()
                            .iter()
                            .map(|o| format!("{}: {:?}", o.name(), o.dtype()))
                            .collect();
                        let outputs_desc: Vec<String> = s
                            .outputs()
                            .iter()
                            .map(|o| format!("{}: {:?}", o.name(), o.dtype()))
                            .collect();
                        info!(
                            model = %path.display(),
                            inputs = ?inputs_desc,
                            outputs = ?outputs_desc,
                            "Loaded ONNX model session"
                        );
                        Some(s)
                    }
                    Err(err) => {
                        tracing::warn!(model = %path.display(), "Failed loading ONNX model: {err}");
                        None
                    }
                }
            };

            let detector = load_session(DETECTOR_MODEL_CANDIDATES);
            let pose = load_session(&["rtmpose-s.onnx", "rtmpose_s.onnx"]);
            let reid = load_session(&["osnet_x0_25.onnx"]);
            if detector.is_none() {
                tracing::warn!(
                    models_dir = %status.models_dir,
                    "ONNX Runtime compiled in, but no RTMDet detector model loaded — falling back to heuristic detector"
                );
            }
            return Self {
                status,
                detector,
                pose,
                reid,
            };
        }

        #[cfg(not(feature = "onnx"))]
        {
            info!(
                models_dir = %status.models_dir,
                "Initialized VisionEngine (tracking + spatial Re-ID + ROI sharpness active)"
            );
            Self { status }
        }
    }

    pub fn has_neural_detector(&self) -> bool {
        #[cfg(feature = "onnx")]
        {
            self.detector.is_some()
        }
        #[cfg(not(feature = "onnx"))]
        {
            false
        }
    }

    pub fn has_pose_model(&self) -> bool {
        #[cfg(feature = "onnx")]
        {
            self.pose.is_some()
        }
        #[cfg(not(feature = "onnx"))]
        {
            false
        }
    }

    /// Run person detection via RTMDet ONNX (`[1, 3, 640, 640]`) with adaptive crowd-tile
    /// re-detection, group-wrapper suppression, and head-aware crowd NMS so closely grouped
    /// people (e.g., choirs) stay separated into individual targets.
    pub fn detect_persons(&mut self, bgra: &[u8], width: u32, height: u32) -> Vec<RawDetection> {
        #[cfg(feature = "onnx")]
        {
            if self.detector.is_none() {
                return Vec::new();
            }
            let full_roi = NormalizedRect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            };
            let mut all_candidates = self.run_detector_on_roi(bgra, width, height, &full_roi, 0.32);

            // Adaptive SAHI-style high-res re-detection on wide/clustered group boxes only
            // (zero overhead on solo or well-separated shots).
            let tile_rois = build_crowd_tile_rois(&all_candidates, width, height);
            for roi in &tile_rois {
                let extra = self.run_detector_on_roi(bgra, width, height, roi, 0.30);
                all_candidates.extend(extra);
            }

            let unwrapped = suppress_group_wrapper_boxes(all_candidates);
            nms_crowd_person_detections(unwrapped, 32)
        }

        #[cfg(not(feature = "onnx"))]
        {
            let _ = (bgra, width, height);
            Vec::new()
        }
    }

    #[cfg(feature = "onnx")]
    fn run_detector_on_roi(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        roi: &NormalizedRect,
        min_score: f32,
    ) -> Vec<RawDetection> {
        let Some(ref mut sess) = self.detector else {
            return Vec::new();
        };
        let (input_vec, scale, pad_x, pad_y, roi_x0, roi_y0, roi_w, roi_h) =
            preprocess_roi_letterbox_640(bgra, width, height, roi);
        let Ok(tensor) = ort::value::Tensor::from_array(([1usize, 3, 640, 640], input_vec)) else {
            return Vec::new();
        };
        let Ok(outputs) = sess.run(ort::inputs![tensor]) else {
            return Vec::new();
        };
        let inv_w = 1.0 / width.max(1) as f32;
        let inv_h = 1.0 / height.max(1) as f32;
        // RTMDet ONNX standard outputs: dets [1, N, 5] (x1, y1, x2, y2, score) + labels [1, N]
        if outputs.len() >= 2 {
            if let Ok((dets_shape, dets_data)) = outputs[0].try_extract_tensor::<f32>() {
                let labels_i64 = outputs[1].try_extract_tensor::<i64>().ok();
                let labels_i32 = if labels_i64.is_none() {
                    outputs[1].try_extract_tensor::<i32>().ok()
                } else {
                    None
                };
                let n = if dets_shape.len() == 3 {
                    dets_shape[1].max(0) as usize
                } else {
                    0
                };
                let mut candidates = Vec::new();
                for i in 0..n {
                    let label = if let Some((_, ref l64)) = labels_i64 {
                        l64.get(i).copied().unwrap_or(-1)
                    } else if let Some((_, ref l32)) = labels_i32 {
                        l32.get(i).copied().unwrap_or(-1) as i64
                    } else {
                        -1
                    };
                    if label != 0 {
                        continue; // COCO class 0 = person
                    }
                    let base = i * 5;
                    if base + 4 >= dets_data.len() {
                        break;
                    }
                    let score = dets_data[base + 4];
                    if score < min_score {
                        continue;
                    }
                    let local_x1 = ((dets_data[base] - pad_x) / scale).clamp(0.0, roi_w);
                    let local_y1 = ((dets_data[base + 1] - pad_y) / scale).clamp(0.0, roi_h);
                    let local_x2 = ((dets_data[base + 2] - pad_x) / scale).clamp(0.0, roi_w);
                    let local_y2 = ((dets_data[base + 3] - pad_y) / scale).clamp(0.0, roi_h);

                    let x1 = ((roi_x0 + local_x1) * inv_w).clamp(0.0, 1.0);
                    let y1 = ((roi_y0 + local_y1) * inv_h).clamp(0.0, 1.0);
                    let x2 = ((roi_x0 + local_x2) * inv_w).clamp(0.0, 1.0);
                    let y2 = ((roi_y0 + local_y2) * inv_h).clamp(0.0, 1.0);
                    if x2 > x1 + 0.015 && y2 > y1 + 0.030 {
                        let bbox = NormalizedRect {
                            x: x1,
                            y: y1,
                            width: x2 - x1,
                            height: y2 - y1,
                        };
                        if (roi.width < 0.99 || roi.height < 0.99)
                            && is_clipped_by_interior_tile_edge(&bbox, roi)
                        {
                            continue;
                        }
                        candidates.push(RawDetection {
                            bbox,
                            confidence: score,
                            keypoints: Vec::new(),
                            embedding: None,
                        });
                    }
                }
                return candidates;
            }
        }
        Vec::new()
    }

    /// Run 17-keypoint COCO pose estimation via RTMPose SimCC (`[1, 3, 256, 192]`) on a person crop.
    pub fn estimate_pose(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        bbox: &NormalizedRect,
    ) -> Vec<Keypoint2D> {
        self.estimate_pose_with_pad(bgra, width, height, bbox, false)
    }

    /// Run 17-keypoint COCO pose estimation with tighter crop padding (`1.08x`) when `crowded`
    /// is true so neighboring people don't leak into the pose crop.
    pub fn estimate_pose_with_pad(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        bbox: &NormalizedRect,
        crowded: bool,
    ) -> Vec<Keypoint2D> {
        #[cfg(feature = "onnx")]
        {
            let Some(ref mut sess) = self.pose else {
                return Vec::new();
            };
            let pad = if crowded { 1.08 } else { 1.25 };
            let (input, crop_x0, crop_y0, crop_w, crop_h) =
                crop_affine_padded_chw(bgra, width, height, bbox, 192, 256, pad);
            let Ok(tensor) = ort::value::Tensor::from_array(([1usize, 3, 256, 192], input)) else {
                return Vec::new();
            };
            let Ok(outputs) = sess.run(ort::inputs![tensor]) else {
                return Vec::new();
            };
            if outputs.len() >= 2 {
                if let (Ok((sx, dx)), Ok((sy, dy))) = (
                    outputs[0].try_extract_tensor::<f32>(),
                    outputs[1].try_extract_tensor::<f32>(),
                ) {
                    if sx.len() == 3 && sy.len() == 3 {
                        let num_kps = sx[1].max(0) as usize;
                        let bins_x = sx[2].max(0) as usize;
                        let bins_y = sy[2].max(0) as usize;
                        let inv_w = 1.0 / width.max(1) as f32;
                        let inv_h = 1.0 / height.max(1) as f32;
                        let mut kps = Vec::with_capacity(num_kps);
                        for k in 0..num_kps {
                            let x_slice = &dx[k * bins_x..(k + 1) * bins_x];
                            let y_slice = &dy[k * bins_y..(k + 1) * bins_y];
                            let (bx, mx) = argmax_f32(x_slice);
                            let (by, my) = argmax_f32(y_slice);
                            let rx = bx as f32 / bins_x.max(1) as f32;
                            let ry = by as f32 / bins_y.max(1) as f32;
                            // Standard MMPose SimCC confidence: min(max_x, max_y)
                            let score = mx.min(my).clamp(0.0, 1.0);
                            kps.push(Keypoint2D {
                                x: ((crop_x0 + rx * crop_w) * inv_w).clamp(0.0, 1.0),
                                y: ((crop_y0 + ry * crop_h) * inv_h).clamp(0.0, 1.0),
                                score,
                            });
                        }
                        return kps;
                    }
                }
            }
            Vec::new()
        }

        #[cfg(not(feature = "onnx"))]
        {
            let _ = (bgra, width, height, bbox, crowded);
            Vec::new()
        }
    }

    /// Extract 512-dim body appearance Re-ID embedding via OSNet (`[1, 3, 256, 128]`).
    pub fn extract_reid_embedding(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        bbox: &NormalizedRect,
    ) -> Option<AppearanceEmbedding> {
        #[cfg(feature = "onnx")]
        {
            let sess = self.reid.as_mut()?;
            let input = crop_resize_normalize_chw(bgra, width, height, bbox, 128, 256);
            let tensor = ort::value::Tensor::from_array(([1usize, 3, 256, 128], input)).ok()?;
            let outputs = sess.run(ort::inputs![tensor]).ok()?;
            let (_, data) = outputs[0].try_extract_tensor::<f32>().ok()?;
            Some(AppearanceEmbedding::from_raw(data.to_vec()))
        }

        #[cfg(not(feature = "onnx"))]
        {
            let _ = (bgra, width, height, bbox);
            None
        }
    }
}

#[cfg(feature = "onnx")]
fn argmax_f32(slice: &[f32]) -> (usize, f32) {
    let mut best_i = 0;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in slice.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    (best_i, best_v)
}

#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
pub(crate) fn head_region(b: &NormalizedRect) -> NormalizedRect {
    NormalizedRect {
        x: (b.x + b.width * 0.10).clamp(0.0, 1.0),
        y: b.y.clamp(0.0, 1.0),
        width: (b.width * 0.80).clamp(0.005, 1.0),
        height: (b.height * 0.35).clamp(0.01, 1.0),
    }
}

#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
pub(crate) fn box_containment(inner: &NormalizedRect, outer: &NormalizedRect) -> f32 {
    let x1 = inner.x.max(outer.x);
    let y1 = inner.y.max(outer.y);
    let x2 = (inner.x + inner.width).min(outer.x + outer.width);
    let y2 = (inner.y + inner.height).min(outer.y + outer.height);
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let inner_area = (inner.width * inner.height).max(1e-6);
    inter / inner_area
}

#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
fn rect_union(a: &NormalizedRect, b: &NormalizedRect) -> NormalizedRect {
    let x1 = a.x.min(b.x).clamp(0.0, 1.0);
    let y1 = a.y.min(b.y).clamp(0.0, 1.0);
    let x2 = (a.x + a.width).max(b.x + b.width).clamp(0.0, 1.0);
    let y2 = (a.y + a.height).max(b.y + b.height).clamp(0.0, 1.0);
    NormalizedRect {
        x: x1,
        y: y1,
        width: (x2 - x1).max(0.01),
        height: (y2 - y1).max(0.01),
    }
}

#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
fn pad_roi(b: &NormalizedRect, pad_frac: f32) -> NormalizedRect {
    let px = b.width * pad_frac;
    let py = b.height * pad_frac;
    let x1 = (b.x - px).clamp(0.0, 1.0);
    let y1 = (b.y - py).clamp(0.0, 1.0);
    let x2 = (b.x + b.width + px).clamp(0.0, 1.0);
    let y2 = (b.y + b.height + py).clamp(0.0, 1.0);
    NormalizedRect {
        x: x1,
        y: y1,
        width: (x2 - x1).max(0.01),
        height: (y2 - y1).max(0.01),
    }
}

/// Returns `true` when a sub-tile detection is clipped against an interior tile seam (not the
/// outer frame border), so half-sliced people on seams are dropped while the overlapping tile
/// retains the full person.
#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
pub(crate) fn is_clipped_by_interior_tile_edge(
    det: &NormalizedRect,
    roi: &NormalizedRect,
) -> bool {
    if roi.width >= 0.99 && roi.height >= 0.99 {
        return false;
    }
    const EPS: f32 = 0.008;
    let left_cut = roi.x > 0.01 && det.x <= roi.x + EPS;
    let right_cut = (roi.x + roi.width) < 0.99 && (det.x + det.width) >= (roi.x + roi.width) - EPS;
    let top_cut = roi.y > 0.01 && det.y <= roi.y + EPS;
    let bottom_cut =
        (roi.y + roi.height) < 0.99 && (det.y + det.height) >= (roi.y + roi.height) - EPS;
    left_cut || right_cut || top_cut || bottom_cut
}

/// Identify up to 2 high-res tile ROIs for wide/fused group boxes or tight multi-person clusters
/// (e.g., full-stage choir risers). Wide group ROIs (`width > 0.52`) are automatically split
/// horizontally into 2 overlapping tiles. Returns empty on solo/duo shots for zero overhead.
#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
pub(crate) fn build_crowd_tile_rois(
    dets: &[RawDetection],
    frame_w: u32,
    frame_h: u32,
) -> Vec<NormalizedRect> {
    if dets.is_empty() {
        return Vec::new();
    }
    let wf = frame_w.max(1) as f32;
    let hf = frame_h.max(1) as f32;
    let mut seeds: Vec<NormalizedRect> = Vec::new();

    // 1. Suspiciously wide boxes likely enclosing 2+ side-by-side people
    for d in dets {
        let b = &d.bbox;
        let aspect = (b.width * wf) / (b.height * hf).max(1.0);
        if aspect >= 0.78 && b.height <= 0.78 {
            seeds.push(pad_roi(b, 0.15));
        }
    }

    // 2. Tight clusters of >= 2 people in crowded scenes (>= 3 detections), ANY horizontal width
    if dets.len() >= 3 {
        let mut visited = vec![false; dets.len()];
        for i in 0..dets.len() {
            if visited[i] {
                continue;
            }
            let mut stack = vec![i];
            visited[i] = true;
            let mut members = Vec::new();
            while let Some(cur) = stack.pop() {
                members.push(cur);
                let a = &dets[cur].bbox;
                for j in 0..dets.len() {
                    if visited[j] {
                        continue;
                    }
                    let b = &dets[j].bbox;
                    let y_overlap = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
                    let min_h = a.height.min(b.height).max(0.01);
                    let gap_x = a.x.max(b.x) - (a.x + a.width).min(b.x + b.width);
                    if y_overlap / min_h >= 0.30 && gap_x <= 0.04 {
                        visited[j] = true;
                        stack.push(j);
                    }
                }
            }
            if members.len() >= 2 {
                let mut u = dets[members[0]].bbox;
                for &m in &members[1..] {
                    u = rect_union(&u, &dets[m].bbox);
                }
                if u.height <= 0.75 {
                    seeds.push(pad_roi(&u, 0.15));
                }
            }
        }
    }

    // 3. Dense crowd band fallback: when >= 4 small/medium people are on screen and no cluster
    //    seed captured them, zoom into their padded bounding band.
    if dets.len() >= 4 && seeds.is_empty() {
        let mut heights: Vec<f32> = dets.iter().map(|d| d.bbox.height).collect();
        heights.sort_by(|a, b| a.total_cmp(b));
        let median_h = heights[heights.len() / 2];
        if median_h <= 0.65 {
            let mut u = dets[0].bbox;
            for d in &dets[1..] {
                u = rect_union(&u, &d.bbox);
            }
            seeds.push(pad_roi(&u, 0.12));
        }
    }

    // Merge overlapping or nearby tile ROIs
    let mut merged: Vec<NormalizedRect> = Vec::new();
    for s in seeds {
        let mut cur = s;
        let mut changed = true;
        while changed {
            changed = false;
            let mut next = Vec::with_capacity(merged.len());
            for m in merged.drain(..) {
                let gap_x = cur.x.max(m.x) - (cur.x + cur.width).min(m.x + m.width);
                let gap_y = cur.y.max(m.y) - (cur.y + cur.height).min(m.y + m.height);
                if crate::tracker::rect_iou(&cur, &m) > 0.25 || (gap_x < 0.03 && gap_y < 0.03) {
                    cur = rect_union(&cur, &m);
                    changed = true;
                } else {
                    next.push(m);
                }
            }
            merged = next;
        }
        merged.push(cur);
    }

    // Split wide group/choir ROIs (> 52% frame width) horizontally into 2 overlapping tiles
    let mut tiles: Vec<NormalizedRect> = Vec::new();
    merged.sort_by(|a, b| (b.width * b.height).total_cmp(&(a.width * a.height)));
    for r in merged {
        if r.width > 0.52 {
            let mid = r.x + r.width * 0.5;
            let overlap = (r.width * 0.08).max(0.06);
            let right_end = (r.x + r.width).min(1.0);
            let left_end = (mid + overlap).min(right_end);
            let right_start = (mid - overlap).max(r.x);
            tiles.push(NormalizedRect {
                x: r.x,
                y: r.y,
                width: (left_end - r.x).max(0.01),
                height: r.height,
            });
            tiles.push(NormalizedRect {
                x: right_start,
                y: r.y,
                width: (right_end - right_start).max(0.01),
                height: r.height,
            });
        } else {
            tiles.push(r);
        }
    }

    // Drop any single tile that still spans nearly the whole frame (no resolution gain)
    tiles.retain(|r| !(r.width >= 0.82 && r.height >= 0.82));
    tiles.sort_by(|a, b| (b.width * b.height).total_cmp(&(a.width * a.height)));
    tiles.truncate(2);
    tiles
}

/// Remove fused group wrapper boxes that enclose >= 2 mutually distinct smaller person detections.
#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
pub(crate) fn suppress_group_wrapper_boxes(mut dets: Vec<RawDetection>) -> Vec<RawDetection> {
    if dets.len() < 3 {
        return dets;
    }

    // Deduplicate near-identical boxes across full-frame & tile passes first
    dets.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut deduped: Vec<RawDetection> = Vec::with_capacity(dets.len());
    for d in dets {
        if !deduped
            .iter()
            .any(|k| crate::tracker::rect_iou(&k.bbox, &d.bbox) > 0.78)
        {
            deduped.push(d);
        }
    }

    let n = deduped.len();
    let mut drop_mask = vec![false; n];
    for p_idx in 0..n {
        let pb = &deduped[p_idx].bbox;
        let p_area = (pb.width * pb.height).max(1e-6);

        let mut children: Vec<usize> = (0..n)
            .filter(|&c_idx| {
                if c_idx == p_idx {
                    return false;
                }
                let cb = &deduped[c_idx].bbox;
                let c_area = cb.width * cb.height;
                c_area < 0.72 * p_area && box_containment(cb, pb) >= 0.58
            })
            .collect();

        if children.len() < 2 {
            continue;
        }
        // Greedily count mutually distinct enclosed people (distinct body & head)
        children.sort_by(|&a, &b| deduped[b].confidence.total_cmp(&deduped[a].confidence));
        let mut distinct: Vec<usize> = Vec::new();
        for c_idx in children {
            let cb = &deduped[c_idx].bbox;
            let ch = head_region(cb);
            let overlaps_counted = distinct.iter().any(|&k_idx| {
                let kb = &deduped[k_idx].bbox;
                let kh = head_region(kb);
                crate::tracker::rect_iou(cb, kb) > 0.48
                    || crate::tracker::rect_iou(&ch, &kh) > 0.40
            });
            if !overlaps_counted {
                distinct.push(c_idx);
            }
        }
        if distinct.len() >= 2 {
            drop_mask[p_idx] = true;
        }
    }

    deduped
        .into_iter()
        .enumerate()
        .filter_map(|(i, d)| if drop_mask[i] { None } else { Some(d) })
        .collect()
}

/// Head-aware crowd NMS: keeps closely-standing or staggered choir members whose heads are
/// separate, while suppressing duplicate detections on the same person.
#[cfg_attr(not(any(feature = "onnx", test)), allow(dead_code))]
pub(crate) fn nms_crowd_person_detections(
    mut dets: Vec<RawDetection>,
    max_keep: usize,
) -> Vec<RawDetection> {
    dets.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut kept: Vec<RawDetection> = Vec::with_capacity(dets.len().min(max_keep));
    for cand in dets {
        if kept.len() >= max_keep {
            break;
        }
        let cand_head = head_region(&cand.bbox);
        let cand_area = (cand.bbox.width * cand.bbox.height).max(1e-6);
        let suppressed = kept.iter().any(|k| {
            let overall_iou = crate::tracker::rect_iou(&k.bbox, &cand.bbox);
            if overall_iou > 0.72 {
                return true;
            }
            let k_head = head_region(&k.bbox);
            let h_iou = crate::tracker::rect_iou(&k_head, &cand_head);
            if overall_iou > 0.48 && h_iou > 0.42 {
                return true;
            }
            let k_area = (k.bbox.width * k.bbox.height).max(1e-6);
            let ix1 = k.bbox.x.max(cand.bbox.x);
            let iy1 = k.bbox.y.max(cand.bbox.y);
            let ix2 = (k.bbox.x + k.bbox.width).min(cand.bbox.x + cand.bbox.width);
            let iy2 = (k.bbox.y + k.bbox.height).min(cand.bbox.y + cand.bbox.height);
            let inter = (ix2 - ix1).max(0.0) * (iy2 - iy1).max(0.0);
            let iomin = inter / k_area.min(cand_area);
            let hx1 = k_head.x.max(cand_head.x);
            let hy1 = k_head.y.max(cand_head.y);
            let hx2 = (k_head.x + k_head.width).min(cand_head.x + cand_head.width);
            let hy2 = (k_head.y + k_head.height).min(cand_head.y + cand_head.height);
            let h_inter = (hx2 - hx1).max(0.0) * (hy2 - hy1).max(0.0);
            let h_iomin = h_inter
                / (k_head.width * k_head.height)
                    .min(cand_head.width * cand_head.height)
                    .max(1e-6);
            iomin > 0.85 && (h_iou > 0.55 || h_iomin > 0.85)
        });
        if !suppressed {
            kept.push(cand);
        }
    }
    kept
}

#[cfg(feature = "onnx")]
#[inline]
fn sample_bilinear_bgra(bgra: &[u8], w: usize, h: usize, sx: f32, sy: f32) -> (f32, f32, f32) {
    let sx = sx.clamp(0.0, (w.saturating_sub(1)) as f32);
    let sy = sy.clamp(0.0, (h.saturating_sub(1)) as f32);
    let x0 = sx.floor() as usize;
    let y0 = sy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = sx - x0 as f32;
    let fy = sy - y0 as f32;
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    let i00 = (y0 * w + x0) * 4;
    let i10 = (y0 * w + x1) * 4;
    let i01 = (y1 * w + x0) * 4;
    let i11 = (y1 * w + x1) * 4;
    let b = bgra[i00] as f32 * w00
        + bgra[i10] as f32 * w10
        + bgra[i01] as f32 * w01
        + bgra[i11] as f32 * w11;
    let g = bgra[i00 + 1] as f32 * w00
        + bgra[i10 + 1] as f32 * w10
        + bgra[i01 + 1] as f32 * w01
        + bgra[i11 + 1] as f32 * w11;
    let r = bgra[i00 + 2] as f32 * w00
        + bgra[i10 + 2] as f32 * w10
        + bgra[i01 + 2] as f32 * w01
        + bgra[i11 + 2] as f32 * w11;
    (b, g, r)
}

#[cfg(feature = "onnx")]
fn preprocess_roi_letterbox_640(
    bgra: &[u8],
    width: u32,
    height: u32,
    roi: &NormalizedRect,
) -> (Vec<f32>, f32, f32, f32, f32, f32, f32, f32) {
    let dst = 640usize;
    let wf = width.max(1) as f32;
    let hf = height.max(1) as f32;
    let roi_x0 = (roi.x * wf).clamp(0.0, (wf - 1.0).max(0.0));
    let roi_y0 = (roi.y * hf).clamp(0.0, (hf - 1.0).max(0.0));
    let roi_w = (roi.width * wf).clamp(1.0, (wf - roi_x0).max(1.0));
    let roi_h = (roi.height * hf).clamp(1.0, (hf - roi_y0).max(1.0));

    let scale = (dst as f32 / roi_w).min(dst as f32 / roi_h);
    let new_w = ((roi_w * scale).round() as usize).clamp(1, dst);
    let new_h = ((roi_h * scale).round() as usize).clamp(1, dst);
    let pad_x = (dst - new_w) / 2;
    let pad_y = (dst - new_h) / 2;

    // Empirically verified: MMDeploy RTMDet-s/m expects BGR centered with pad_val = 114.0
    let mean = [103.53_f32, 116.28, 123.675];
    let std = [57.375_f32, 57.12, 58.395];
    let pad_b = (114.0 - mean[0]) / std[0];
    let pad_g = (114.0 - mean[1]) / std[1];
    let pad_r = (114.0 - mean[2]) / std[2];

    let plane = dst * dst;
    let mut out = vec![0.0_f32; 3 * plane];
    out[..plane].fill(pad_b);
    out[plane..2 * plane].fill(pad_g);
    out[2 * plane..].fill(pad_r);

    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    if bgra.len() < w * h * 4 {
        return (out, scale, pad_x as f32, pad_y as f32, roi_x0, roi_y0, roi_w, roi_h);
    }
    let inv_scale = 1.0 / scale.max(1e-6);
    let max_x = (w - 1) as f32;
    let max_y = (h - 1) as f32;

    // Precompute X bilinear indices & weights once per ROI for fast dev-mode throughput
    let x_lut: Vec<(usize, usize, f32)> = (0..new_w)
        .map(|dx| {
            let sx = (roi_x0 + (dx as f32 + 0.5) * inv_scale - 0.5).clamp(0.0, max_x);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(w - 1);
            (x0 * 4, x1 * 4, sx - x0 as f32)
        })
        .collect();

    let inv_s0 = 1.0 / std[0];
    let inv_s1 = 1.0 / std[1];
    let inv_s2 = 1.0 / std[2];

    for dy in 0..new_h {
        let sy = (roi_y0 + (dy as f32 + 0.5) * inv_scale - 0.5).clamp(0.0, max_y);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(h - 1);
        let fy = sy - y0 as f32;
        let ify = 1.0 - fy;
        let row0 = y0 * w * 4;
        let row1 = y1 * w * 4;
        let dst_row = (dy + pad_y) * dst + pad_x;

        for (dx, &(ox0, ox1, fx)) in x_lut.iter().enumerate() {
            let ifx = 1.0 - fx;
            let w00 = ifx * ify;
            let w10 = fx * ify;
            let w01 = ifx * fy;
            let w11 = fx * fy;
            let i00 = row0 + ox0;
            let i10 = row0 + ox1;
            let i01 = row1 + ox0;
            let i11 = row1 + ox1;
            let b = bgra[i00] as f32 * w00
                + bgra[i10] as f32 * w10
                + bgra[i01] as f32 * w01
                + bgra[i11] as f32 * w11;
            let g = bgra[i00 + 1] as f32 * w00
                + bgra[i10 + 1] as f32 * w10
                + bgra[i01 + 1] as f32 * w01
                + bgra[i11 + 1] as f32 * w11;
            let r = bgra[i00 + 2] as f32 * w00
                + bgra[i10 + 2] as f32 * w10
                + bgra[i01 + 2] as f32 * w01
                + bgra[i11 + 2] as f32 * w11;
            let di = dst_row + dx;
            out[di] = (b - mean[0]) * inv_s0; // B
            out[plane + di] = (g - mean[1]) * inv_s1; // G
            out[2 * plane + di] = (r - mean[2]) * inv_s2; // R
        }
    }
    (out, scale, pad_x as f32, pad_y as f32, roi_x0, roi_y0, roi_w, roi_h)
}

/// Aspect-ratio-preserving top-down affine crop (matching MMPose `TopdownAffine` with `1.25x`
/// padding around the bbox center) so wide close-ups never distort shoulder/head geometry.
#[cfg(feature = "onnx")]
fn crop_affine_padded_chw(
    bgra: &[u8],
    width: u32,
    height: u32,
    bbox: &NormalizedRect,
    dst_w: usize,
    dst_h: usize,
    pad_scale: f32,
) -> (Vec<f32>, f32, f32, f32, f32) {
    // Empirically verified: MMPose RTMPose-s expects RGB ImageNet normalization
    let mean = [123.675_f32, 116.28, 103.53];
    let std = [58.395_f32, 57.12, 57.375];
    let plane = dst_w * dst_h;
    let mut out = vec![0.0_f32; 3 * plane];
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let wf = w as f32;
    let hf = h as f32;

    let aspect = dst_w as f32 / dst_h.max(1) as f32;
    let cx = (bbox.x + bbox.width * 0.5) * wf;
    let cy = (bbox.y + bbox.height * 0.5) * hf;
    let bw = (bbox.width * wf).max(1.0);
    let bh = (bbox.height * hf).max(1.0);
    let crop_w = bw.max(bh * aspect) * pad_scale;
    let crop_h = crop_w / aspect;
    let x0 = cx - crop_w * 0.5;
    let y0 = cy - crop_h * 0.5;

    if bgra.len() < w * h * 4 {
        return (out, x0, y0, crop_w, crop_h);
    }

    for dy in 0..dst_h {
        let sy = y0 + ((dy as f32 + 0.5) / dst_h as f32) * crop_h - 0.5;
        if sy < -0.5 || sy >= hf {
            continue; // out-of-bounds stays normalized gray (0.0)
        }
        for dx in 0..dst_w {
            let sx = x0 + ((dx as f32 + 0.5) / dst_w as f32) * crop_w - 0.5;
            if sx < -0.5 || sx >= wf {
                continue;
            }
            let (b, g, r) = sample_bilinear_bgra(bgra, w, h, sx, sy);
            let di = dy * dst_w + dx;
            out[di] = (r - mean[0]) / std[0]; // R
            out[plane + di] = (g - mean[1]) / std[1]; // G
            out[2 * plane + di] = (b - mean[2]) / std[2]; // B
        }
    }
    (out, x0, y0, crop_w, crop_h)
}

#[cfg(feature = "onnx")]
fn crop_resize_normalize_chw(
    bgra: &[u8],
    width: u32,
    height: u32,
    bbox: &NormalizedRect,
    dst_w: usize,
    dst_h: usize,
) -> Vec<f32> {
    let mean = [123.675_f32, 116.28, 103.53];
    let std = [58.395_f32, 57.12, 57.375];
    let plane = dst_w * dst_h;
    let mut out = vec![0.0_f32; 3 * plane];
    let w = width as usize;
    let h = height as usize;

    let x0 = (bbox.x * width as f32).clamp(0.0, (w.saturating_sub(1)) as f32);
    let y0 = (bbox.y * height as f32).clamp(0.0, (h.saturating_sub(1)) as f32);
    let bw = (bbox.width * width as f32).max(1.0);
    let bh = (bbox.height * height as f32).max(1.0);

    for dy in 0..dst_h {
        let sy = (y0 + (dy as f32 / dst_h as f32) * bh).clamp(0.0, (h - 1) as f32) as usize;
        for dx in 0..dst_w {
            let sx = (x0 + (dx as f32 / dst_w as f32) * bw).clamp(0.0, (w - 1) as f32) as usize;
            let si = (sy * w + sx) * 4;
            let di = dy * dst_w + dx;
            out[di] = (bgra[si + 2] as f32 - mean[0]) / std[0];
            out[plane + di] = (bgra[si + 1] as f32 - mean[1]) / std[1];
            out[2 * plane + di] = (bgra[si] as f32 - mean[2]) / std[2];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_and_load_handle_missing_and_present_models_dir() {
        let dir = std::env::temp_dir().join(format!(
            "stagelock_vision_onnx_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Missing models => not ready
        let status = probe_vision_status(&dir);
        assert_eq!(status.models.len(), 3);
        assert!(!status.detector_ready);
        assert!(!status.pose_ready);
        assert!(!status.reid_ready);
        assert!(!status.default_models_dir_is_empty_check_helper(&status));

        // Load from empty directory succeeds gracefully (fallback mode)
        let mut engine = OnnxVisionEngine::load_from_dir(&dir);
        assert!(!engine.has_neural_detector());
        let frame = vec![128u8; 64 * 64 * 4];
        let dets = engine.detect_persons(&frame, 64, 64);
        assert!(dets.is_empty());
        let bbox = NormalizedRect {
            x: 0.2,
            y: 0.2,
            width: 0.4,
            height: 0.5,
        };
        assert!(engine.estimate_pose(&frame, 64, 64, &bbox).is_empty());
        assert!(engine.extract_reid_embedding(&frame, 64, 64, &bbox).is_none());

        // Create dummy non-empty files for all 3 models (tests file detection & invalid ONNX error path)
        for model in &status.models {
            std::fs::write(dir.join(&model.filename), b"not-a-valid-onnx-model").unwrap();
        }
        let status_present = probe_vision_status(&dir);
        assert!(status_present
            .models
            .iter()
            .all(|m| m.installed && m.size_bytes.unwrap_or(0) > 0));
        let engine_invalid = OnnxVisionEngine::load_from_dir(&dir);
        assert!(!engine_invalid.has_neural_detector());

        let def_dir = default_models_dir();
        assert!(!def_dir.as_os_str().is_empty());

        // Verify ancestor-walking prefers a models/ dir that actually holds an .onnx file
        let nested_root = dir.join("nested_test");
        let empty_sub = nested_root.join("apps").join("desktop");
        let empty_models = empty_sub.join("models");
        let real_models = nested_root.join("models");
        std::fs::create_dir_all(&empty_models).unwrap();
        std::fs::create_dir_all(&real_models).unwrap();
        std::fs::write(real_models.join("rtmdet-s.onnx"), b"stub").unwrap();
        let found = find_models_dir_from(&[empty_sub.clone()]);
        assert_eq!(found, real_models);
        // Without any .onnx file, falls back to the first existing models/ directory
        std::fs::remove_file(real_models.join("rtmdet-s.onnx")).unwrap();
        let found_empty = find_models_dir_from(&[empty_sub]);
        assert_eq!(found_empty, empty_models);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crowd_tiling_group_wrapper_suppression_and_head_aware_nms() {
        let det = |x: f32, y: f32, w: f32, h: f32, conf: f32| RawDetection {
            bbox: NormalizedRect {
                x,
                y,
                width: w,
                height: h,
            },
            confidence: conf,
            keypoints: Vec::new(),
            embedding: None,
        };

        // 1. Solo tall standing person -> zero crowd tiles (zero overhead)
        let solo = vec![det(0.42, 0.12, 0.16, 0.72, 0.90)];
        assert!(build_crowd_tile_rois(&solo, 1920, 1080).is_empty());

        // 2. Wide fused choir box (padded width 0.546 > 0.52) -> auto-splits into 2 overlapping tiles
        let fused = vec![det(0.20, 0.25, 0.42, 0.40, 0.78)];
        let rois = build_crowd_tile_rois(&fused, 1920, 1080);
        assert_eq!(rois.len(), 2);
        assert!(rois[0].x < 0.20 && rois[1].x + rois[1].width > 0.62);

        // 2b. Dense crowd band fallback: 4 small separated people trigger padded band ROI
        let small_group = vec![
            det(0.10, 0.30, 0.08, 0.32, 0.75),
            det(0.28, 0.30, 0.08, 0.32, 0.74),
            det(0.46, 0.30, 0.08, 0.32, 0.73),
            det(0.64, 0.30, 0.08, 0.32, 0.72),
        ];
        assert!(!build_crowd_tile_rois(&small_group, 1920, 1080).is_empty());

        // 3. Tight 4-person choir cluster -> generates 1 merged cluster ROI
        let cluster = vec![
            det(0.20, 0.30, 0.10, 0.38, 0.80),
            det(0.29, 0.31, 0.10, 0.38, 0.77),
            det(0.38, 0.30, 0.10, 0.38, 0.74),
            det(0.47, 0.32, 0.10, 0.38, 0.70),
        ];
        let croi = build_crowd_tile_rois(&cluster, 1920, 1080);
        assert_eq!(croi.len(), 1);
        assert!(croi[0].width > 0.37 && croi[0].width < 0.82);

        // 3b. Full-stage wide choir spanning x=0.06..0.94 splits into 2 overlapping horizontal tiles
        let wide_choir = vec![
            det(0.06, 0.30, 0.11, 0.36, 0.78),
            det(0.16, 0.30, 0.11, 0.36, 0.75),
            det(0.26, 0.30, 0.11, 0.36, 0.73),
            det(0.36, 0.30, 0.11, 0.36, 0.71),
            det(0.46, 0.30, 0.11, 0.36, 0.69),
            det(0.56, 0.30, 0.11, 0.36, 0.67),
            det(0.66, 0.30, 0.11, 0.36, 0.65),
            det(0.76, 0.30, 0.11, 0.36, 0.63),
            det(0.83, 0.30, 0.11, 0.36, 0.61),
        ];
        let split_rois = build_crowd_tile_rois(&wide_choir, 1920, 1080);
        assert_eq!(split_rois.len(), 2, "wide choir should split into 2 overlapping tiles");
        assert!(split_rois[0].x < 0.10 && split_rois[1].x + split_rois[1].width > 0.90);
        assert!(
            split_rois[0].x + split_rois[0].width > split_rois[1].x + 0.08,
            "left and right choir tiles must overlap across midpoint"
        );

        // 3c. Interior tile-seam sliver filter drops half-sliced seam boxes but keeps outer-edge & centered boxes
        let left_tile = NormalizedRect { x: 0.0, y: 0.2, width: 0.56, height: 0.5 };
        assert!(is_clipped_by_interior_tile_edge(&NormalizedRect { x: 0.51, y: 0.25, width: 0.05, height: 0.35 }, &left_tile));
        assert!(!is_clipped_by_interior_tile_edge(&NormalizedRect { x: 0.0, y: 0.25, width: 0.08, height: 0.35 }, &left_tile));
        assert!(!is_clipped_by_interior_tile_edge(&NormalizedRect { x: 0.20, y: 0.25, width: 0.10, height: 0.35 }, &left_tile));
        assert!(!is_clipped_by_interior_tile_edge(
            &NormalizedRect { x: 0.0, y: 0.25, width: 0.10, height: 0.35 },
            &NormalizedRect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 }
        ));

        // 4. Group wrapper box (0.78) enclosing 3 individual singers (0.65, 0.62, 0.58) is dropped
        let with_wrapper = vec![
            det(0.18, 0.24, 0.46, 0.46, 0.78), // fused choir wrapper
            det(0.20, 0.26, 0.13, 0.42, 0.65), // singer 1
            det(0.34, 0.26, 0.13, 0.42, 0.62), // singer 2
            det(0.48, 0.26, 0.13, 0.42, 0.58), // singer 3
            det(0.202, 0.262, 0.128, 0.418, 0.50), // near-identical tile duplicate of singer 1
        ];
        let unwrapped = suppress_group_wrapper_boxes(with_wrapper);
        assert_eq!(unwrapped.len(), 3, "wrapper & near-duplicate should be dropped, keeping 3 singers");
        assert!(unwrapped.iter().all(|d| d.bbox.width < 0.20));

        // 5. Single person with one smaller inner torso box is NOT falsely dropped
        let single_with_inner = vec![
            det(0.30, 0.15, 0.20, 0.65, 0.88),
            det(0.32, 0.28, 0.15, 0.30, 0.45),
            det(0.75, 0.20, 0.15, 0.60, 0.82),
        ];
        let kept_single = suppress_group_wrapper_boxes(single_with_inner);
        assert_eq!(kept_single.len(), 3);

        // 6. Head-aware crowd NMS keeps staggered overlapping singers with separate heads,
        //    while collapsing duplicate detections sharing the same head
        let crowd_nms_in = vec![
            det(0.30, 0.20, 0.18, 0.50, 0.86), // front singer
            det(0.37, 0.14, 0.18, 0.50, 0.79), // staggered singer behind (high overlap, separate head)
            det(0.31, 0.21, 0.17, 0.49, 0.62), // duplicate of front singer (high body + head IoU)
            det(0.32, 0.205, 0.12, 0.22, 0.41), // head/torso sub-box inside front singer
        ];
        let nms_out = nms_crowd_person_detections(crowd_nms_in, 32);
        assert_eq!(nms_out.len(), 2, "both staggered singers must survive while duplicates collapse");

        // Tiny slice passes through unchanged
        assert_eq!(suppress_group_wrapper_boxes(vec![det(0.1, 0.1, 0.2, 0.4, 0.8)]).len(), 1);
        assert!(build_crowd_tile_rois(&[], 1920, 1080).is_empty());
    }

    #[cfg(feature = "onnx")]
    #[test]
    fn inspect_and_run_downloaded_onnx_models() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../models");
        if !dir.join("rtmdet-m.onnx").exists() && !dir.join("rtmdet-s.onnx").exists() {
            println!("Skipping ONNX inspection test: no RTMDet model present in models/");
            return;
        }
        let mut engine = OnnxVisionEngine::load_from_dir(&dir);
        assert!(engine.has_neural_detector(), "RTMDet model must load");
        assert!(engine.has_pose_model(), "rtmpose-s.onnx must load");

        if let Some(ref det) = engine.detector {
            println!("=== Detector ({}) ===", engine.status.models[0].filename);
            for i in det.inputs() {
                println!("  IN : {} -> {:?}", i.name(), i.dtype());
            }
            for o in det.outputs() {
                println!("  OUT: {} -> {:?}", o.name(), o.dtype());
            }
        }
        if let Some(ref pose) = engine.pose {
            println!("=== RTMPose-s ===");
            for i in pose.inputs() {
                println!("  IN : {} -> {:?}", i.name(), i.dtype());
            }
            for o in pose.outputs() {
                println!("  OUT: {} -> {:?}", o.name(), o.dtype());
            }
        }

        // Run raw inference to inspect actual output tensor types, shapes, and value ranges
        let w = 640_u32;
        let h = 360_u32;
        let mut frame = vec![60_u8; (w * h * 4) as usize];
        for y in 40..320 {
            for x in 260..380 {
                let i = ((y * w + x) * 4) as usize;
                frame[i] = 180;
                frame[i + 1] = 120;
                frame[i + 2] = 90;
                frame[i + 3] = 255;
            }
        }
        // Verify high-level detect_persons + estimate_pose + steady-state DirectML latency
        let _ = engine.detect_persons(&frame, w, h); // warmup
        let t_det = std::time::Instant::now();
        let dets = engine.detect_persons(&frame, w, h);
        let det_ms = t_det.elapsed().as_secs_f32() * 1000.0;

        let bbox = NormalizedRect {
            x: 0.35,
            y: 0.1,
            width: 0.3,
            height: 0.8,
        };
        let _ = engine.estimate_pose(&frame, w, h, &bbox); // warmup
        let t_pose = std::time::Instant::now();
        let kps = engine.estimate_pose(&frame, w, h, &bbox);
        let pose_ms = t_pose.elapsed().as_secs_f32() * 1000.0;
        println!(
            "Steady-state DirectML: detect_persons={} dets in {:.1}ms, estimate_pose={} kps in {:.1}ms",
            dets.len(),
            det_ms,
            kps.len(),
            pose_ms
        );
        assert_eq!(kps.len(), 17, "RTMPose-s must emit 17 COCO keypoints");
        assert!(kps.iter().all(|k| (0.0..=1.0).contains(&k.x) && (0.0..=1.0).contains(&k.y) && (0.0..=1.0).contains(&k.score)));

        // Optional end-to-end crowd check on real multi-person photo if present in $TEMP
        let temp_dir = std::env::temp_dir();
        let bgra_path = temp_dir.join("stagelock_crowd.bgra");
        let meta_path = temp_dir.join("stagelock_crowd.txt");
        if bgra_path.exists() && meta_path.exists() {
            let meta = std::fs::read_to_string(&meta_path).unwrap();
            let mut it = meta.split_whitespace();
            let dw: u32 = it.next().unwrap().parse().unwrap();
            let dh: u32 = it.next().unwrap().parse().unwrap();
            let img = std::fs::read(&bgra_path).unwrap();
            let _ = engine.detect_persons(&img, dw, dh); // warmup
            let t_crowd = std::time::Instant::now();
            let real_dets = engine.detect_persons(&img, dw, dh);
            let crowd_ms = t_crowd.elapsed().as_secs_f32() * 1000.0;
            println!(
                "Crowd photo ({dw}x{dh}): {} separated detections in {:.1}ms",
                real_dets.len(),
                crowd_ms
            );
            let mut verified = 0usize;
            for (idx, d) in real_dets.iter().enumerate() {
                let kp = engine.estimate_pose_with_pad(&img, dw, dh, &d.bbox, true);
                let (ok, adj) = crate::pipeline::evaluate_human_pose(d.confidence, &d.bbox, &kp);
                println!(
                    "  crowd[{idx}] conf={:.3} -> ok={ok} adj={adj:.3} bbox=({:.2},{:.2},{:.2}x{:.2})",
                    d.confidence, d.bbox.x, d.bbox.y, d.bbox.width, d.bbox.height
                );
                if ok {
                    verified += 1;
                }
            }
            assert!(
                verified >= 4,
                "expected >= 4 separated pose-verified people in crowd photo, got {verified} of {}",
                real_dets.len()
            );
        }
    }

    trait VisionStatusExt {
        fn default_models_dir_is_empty_check_helper(&self, s: &VisionEngineStatus) -> bool {
            s.models_dir.is_empty()
        }
    }
    impl VisionStatusExt for VisionEngineStatus {}
}
