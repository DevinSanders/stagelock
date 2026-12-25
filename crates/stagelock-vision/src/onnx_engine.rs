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

    /// Run person detection via RTMDet ONNX (`[1, 3, 640, 640]`), returning normalized person detections.
    pub fn detect_persons(&mut self, bgra: &[u8], width: u32, height: u32) -> Vec<RawDetection> {
        #[cfg(feature = "onnx")]
        {
            let Some(ref mut sess) = self.detector else {
                return Vec::new();
            };
            let (input_vec, scale, pad_x, pad_y) = preprocess_letterbox_640(bgra, width, height);
            let Ok(tensor) = ort::value::Tensor::from_array(([1usize, 3, 640, 640], input_vec)) else {
                return Vec::new();
            };
            let Ok(outputs) = sess.run(ort::inputs![tensor]) else {
                return Vec::new();
            };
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
                        if score < 0.38 {
                            continue;
                        }
                        let x1 = ((dets_data[base] - pad_x) / scale / width.max(1) as f32).clamp(0.0, 1.0);
                        let y1 = ((dets_data[base + 1] - pad_y) / scale / height.max(1) as f32).clamp(0.0, 1.0);
                        let x2 = ((dets_data[base + 2] - pad_x) / scale / width.max(1) as f32).clamp(0.0, 1.0);
                        let y2 = ((dets_data[base + 3] - pad_y) / scale / height.max(1) as f32).clamp(0.0, 1.0);
                        if x2 > x1 + 0.018 && y2 > y1 + 0.035 {
                            candidates.push(RawDetection {
                                bbox: NormalizedRect {
                                    x: x1,
                                    y: y1,
                                    width: x2 - x1,
                                    height: y2 - y1,
                                },
                                confidence: score,
                                keypoints: Vec::new(),
                                embedding: None,
                            });
                        }
                    }
                    return nms_person_detections(candidates, 0.55, 16);
                }
            }
            Vec::new()
        }

        #[cfg(not(feature = "onnx"))]
        {
            let _ = (bgra, width, height);
            Vec::new()
        }
    }

    /// Run 17-keypoint COCO pose estimation via RTMPose SimCC (`[1, 3, 256, 192]`) on a person crop.
    pub fn estimate_pose(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        bbox: &NormalizedRect,
    ) -> Vec<Keypoint2D> {
        #[cfg(feature = "onnx")]
        {
            let Some(ref mut sess) = self.pose else {
                return Vec::new();
            };
            let (input, crop_x0, crop_y0, crop_w, crop_h) =
                crop_affine_padded_chw(bgra, width, height, bbox, 192, 256, 1.25);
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
            let _ = (bgra, width, height, bbox);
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

#[cfg(feature = "onnx")]
fn nms_person_detections(
    mut dets: Vec<RawDetection>,
    iou_thresh: f32,
    max_keep: usize,
) -> Vec<RawDetection> {
    dets.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut kept: Vec<RawDetection> = Vec::with_capacity(dets.len().min(max_keep));
    for cand in dets {
        if kept.len() >= max_keep {
            break;
        }
        let suppressed = kept
            .iter()
            .any(|k| crate::tracker::rect_iou(&k.bbox, &cand.bbox) > iou_thresh);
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
fn preprocess_letterbox_640(bgra: &[u8], width: u32, height: u32) -> (Vec<f32>, f32, f32, f32) {
    let dst = 640usize;
    let scale = (dst as f32 / width.max(1) as f32).min(dst as f32 / height.max(1) as f32);
    let new_w = (width as f32 * scale).round() as usize;
    let new_h = (height as f32 * scale).round() as usize;
    let pad_x = (dst - new_w) / 2;
    let pad_y = (dst - new_h) / 2;

    // Empirically verified: MMDeploy RTMDet-s expects BGR centered with pad_val = 114.0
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
        return (out, scale, pad_x as f32, pad_y as f32);
    }
    let inv_scale = 1.0 / scale.max(1e-6);

    for dy in 0..new_h {
        let sy = (dy as f32 + 0.5) * inv_scale - 0.5;
        for dx in 0..new_w {
            let sx = (dx as f32 + 0.5) * inv_scale - 0.5;
            let (b, g, r) = sample_bilinear_bgra(bgra, w, h, sx, sy);
            let di = (dy + pad_y) * dst + (dx + pad_x);
            out[di] = (b - mean[0]) / std[0]; // B
            out[plane + di] = (g - mean[1]) / std[1]; // G
            out[2 * plane + di] = (r - mean[2]) / std[2]; // R
        }
    }
    (out, scale, pad_x as f32, pad_y as f32)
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

    #[cfg(feature = "onnx")]
    #[test]
    fn inspect_and_run_downloaded_onnx_models() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../models");
        if !dir.join("rtmdet-s.onnx").exists() {
            println!("Skipping ONNX inspection test: models/rtmdet-s.onnx not present");
            return;
        }
        let mut engine = OnnxVisionEngine::load_from_dir(&dir);
        assert!(engine.has_neural_detector(), "rtmdet-s.onnx must load");
        assert!(engine.has_pose_model(), "rtmpose-s.onnx must load");

        if let Some(ref det) = engine.detector {
            println!("=== RTMDet-s ===");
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

        // Optional end-to-end check on real decoded COCO photo if present in $TEMP
        let temp_dir = std::env::temp_dir();
        let bgra_path = temp_dir.join("stagelock_demo.bgra");
        let meta_path = temp_dir.join("stagelock_demo.txt");
        if bgra_path.exists() && meta_path.exists() {
            let meta = std::fs::read_to_string(&meta_path).unwrap();
            let mut it = meta.split_whitespace();
            let dw: u32 = it.next().unwrap().parse().unwrap();
            let dh: u32 = it.next().unwrap().parse().unwrap();
            let img = std::fs::read(&bgra_path).unwrap();
            let real_dets = engine.detect_persons(&img, dw, dh);
            assert!(
                !real_dets.is_empty(),
                "expected RTMDet to detect real people in stagelock_demo.bgra"
            );
            let mut verified = 0usize;
            for d in &real_dets {
                let kp = engine.estimate_pose(&img, dw, dh, &d.bbox);
                let (ok, adj) = crate::pipeline::evaluate_human_pose(d.confidence, &d.bbox, &kp);
                println!(
                    "  real det conf={:.3} -> ok={ok} adj={adj:.3} bbox=({:.2},{:.2},{:.2}x{:.2})",
                    d.confidence, d.bbox.x, d.bbox.y, d.bbox.width, d.bbox.height
                );
                if ok {
                    verified += 1;
                }
            }
            assert!(
                verified >= 3,
                "expected pose-verified human detections >= 3, got {verified} of {}",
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
