//! Hardware-accelerated GStreamer live video ingest and capture device enumeration.
//!
//! Supports both:
//! - In-process `gstreamer-rs` (`--features gst-native`) for zero-IPC AppSink frame pulls.
//! - Subprocess `gst-launch-1.0` / `gst-device-monitor-1.0` bridge when built without dev headers,
//!   still leveraging full GPU decode (NVDEC, D3D11, QuickSync, VideoToolbox, VAAPI).

#[cfg(not(feature = "gst-native"))]
use std::io::Read;
use std::path::PathBuf;
#[cfg(not(feature = "gst-native"))]
use std::process::Child;
use std::process::{Command, Stdio};
#[cfg(not(feature = "gst-native"))]
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tracing::info;
#[cfg(not(feature = "gst-native"))]
use tracing::warn;
use stagelock_core::{HardwareAccelBackend, VideoSourceConfig};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub api: String,
    pub max_width: u32,
    pub max_height: u32,
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Locate a GStreamer CLI executable (`gst-launch-1.0`, `gst-device-monitor-1.0`, etc.).
pub fn find_gst_binary(base_name: &str) -> Option<String> {
    #[cfg(target_os = "windows")]
    let exe_name = format!("{base_name}.exe");
    #[cfg(not(target_os = "windows"))]
    let exe_name = base_name.to_string();

    let mut candidates = vec![base_name.to_string()];
    if let Ok(root) = std::env::var("GSTREAMER_1_0_ROOT_MSVC_X86_64") {
        candidates.push(PathBuf::from(root).join("bin").join(&exe_name).to_string_lossy().to_string());
    }
    #[cfg(target_os = "windows")]
    {
        candidates.push(format!(r"C:\Program Files\gstreamer\1.0\msvc_x86_64\bin\{exe_name}"));
        candidates.push(format!(r"C:\gstreamer\1.0\msvc_x86_64\bin\{exe_name}"));
    }

    for bin in candidates {
        if Command::new(&bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return Some(bin);
        }
    }
    None
}

/// Discover local USB (UVC) webcams, virtual capture devices (e.g. vMix Video), and HDMI/SDI dongles.
pub fn discover_capture_devices() -> Vec<CaptureDeviceInfo> {
    let Some(bin) = find_gst_binary("gst-device-monitor-1.0") else {
        return Vec::new();
    };
    let Ok(output) = Command::new(bin).arg("Video/Source").output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_device_monitor_output(&String::from_utf8_lossy(&output.stdout))
}

pub fn parse_device_monitor_output(raw: &str) -> Vec<CaptureDeviceInfo> {
    let mut devices: Vec<CaptureDeviceInfo> = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_path: Option<String> = None;
    let mut cur_api: Option<String> = None;
    let mut cur_is_network = false;
    let mut cur_is_deprecated_ks = false;
    let mut max_w: u32 = 1280;
    let mut max_h: u32 = 720;

    let flush = |devices: &mut Vec<CaptureDeviceInfo>,
                 name: &mut Option<String>,
                 path: &mut Option<String>,
                 api: &mut Option<String>,
                 is_network: &mut bool,
                 is_deprecated_ks: &mut bool,
                 mw: &mut u32,
                 mh: &mut u32| {
        let skip_network = *is_network;
        let is_ks = *is_deprecated_ks;
        *is_network = false;
        *is_deprecated_ks = false;

        if let Some(n) = name.take() {
            let extracted_path = path.take();
            let api_str = api.take().unwrap_or_else(|| {
                if is_ks {
                    "ksvideosrc".to_string()
                } else {
                    "system".to_string()
                }
            });

            if !skip_network {
                let id = extracted_path.unwrap_or_else(|| n.clone());
                let candidate = CaptureDeviceInfo {
                    device_id: id,
                    name: n,
                    api: api_str,
                    max_width: *mw,
                    max_height: *mh,
                };

                // Deduplicate deprecated ksvideosrc vs preferred mediafoundation entries by name
                if let Some(existing) = devices.iter_mut().find(|d| d.name == candidate.name) {
                    if candidate.api == "mediafoundation" && existing.api != "mediafoundation" {
                        *existing = candidate;
                    }
                } else {
                    devices.push(candidate);
                }
            }
        } else {
            let _ = path.take();
            let _ = api.take();
        }
        *mw = 1280;
        *mh = 720;
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "Device found:" {
            flush(
                &mut devices,
                &mut cur_name,
                &mut cur_path,
                &mut cur_api,
                &mut cur_is_network,
                &mut cur_is_deprecated_ks,
                &mut max_w,
                &mut max_h,
            );
        } else if let Some(rest) = trimmed.strip_prefix("name  :") {
            cur_name = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("class :") {
            if rest.contains("Network") {
                cur_is_network = true;
            }
        } else if trimmed.contains("application/x-ndi") || trimmed.contains("ndisrc ") {
            cur_is_network = true;
        } else if trimmed.contains("ksvideosrc ") {
            cur_is_deprecated_ks = true;
        } else if let Some(rest) = trimmed.strip_prefix("device.path =") {
            cur_path = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("device.api =") {
            cur_api = Some(rest.trim().to_string());
        } else if trimmed.contains("width=") && trimmed.contains("height=") {
            if let (Some(w), Some(h)) = (extract_u32_prop(trimmed, "width="), extract_u32_prop(trimmed, "height=")) {
                if w >= max_w {
                    max_w = w;
                    max_h = h;
                }
            }
        }
    }
    flush(
        &mut devices,
        &mut cur_name,
        &mut cur_path,
        &mut cur_api,
        &mut cur_is_network,
        &mut cur_is_deprecated_ks,
        &mut max_w,
        &mut max_h,
    );

    // If MediaFoundation devices were detected on Windows, drop stray deprecated ksvideosrc-only entries
    // whose device_id is just a duplicate/unusable KS name when MF is available.
    if devices.iter().any(|d| d.api == "mediafoundation") {
        devices.retain(|d| d.api != "ksvideosrc");
    }

    devices
}

/// Convert raw GStreamer / Windows MediaFoundation error logs into concise, actionable UI hints.
pub fn format_gst_error_hint(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("0xc00d3704")
        || lower.contains("already in use")
        || lower.contains("lack of hardware resources")
    {
        return "USB camera is busy or already in use by another application (close it in vMix/OBS/Zoom or choose another source)."
            .to_string();
    }
    if lower.contains("failed to start") || lower.contains("no such device") || lower.contains("not found") {
        return "Unable to open capture device — verify the camera is connected and re-select it in Edit Camera."
            .to_string();
    }
    if lower.contains("not-negotiated") || lower.contains("caps") {
        return "Camera video format could not be negotiated — try lowering resolution/FPS or re-selecting the device."
            .to_string();
    }
    let first_err = raw
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("ERROR:") || l.contains("ERROR") || !l.is_empty())
        .unwrap_or("Stream ended or timed out");
    first_err.chars().take(180).collect()
}

fn extract_u32_prop(line: &str, key: &str) -> Option<u32> {
    let idx = line.find(key)?;
    let rest = &line[idx + key.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Build the hardware-accelerated GStreamer BGRA capture pipeline description for any supported source.
pub fn build_bgra_capture_pipeline(
    source: &VideoSourceConfig,
    decode_backend: &HardwareAccelBackend,
    out_width: u32,
    out_height: u32,
    out_fps: u32,
) -> Result<(String, String, bool)> {
    let (decoder, hw_accel) = match decode_backend {
        HardwareAccelBackend::NvidiaNvcodec => ("nvh264dec", true),
        HardwareAccelBackend::IntelQuickSync => ("qsvh264dec", true),
        HardwareAccelBackend::WindowsD3d11 => ("d3d11h264dec", true),
        HardwareAccelBackend::AppleVideoToolbox => ("vtdec_hw", true),
        HardwareAccelBackend::LinuxVaapi => ("vah264dec", true),
        HardwareAccelBackend::AmdAmf | HardwareAccelBackend::SoftwareCpu => ("avdec_h264", false),
    };

    let (src_spec, label, is_hw) = match source {
        VideoSourceConfig::Rtsp {
            url,
            latency_ms,
            prefer_tcp,
        } => {
            let proto = if *prefer_tcp { "protocols=tcp" } else { "protocols=udp" };
            (
                format!(
                    "rtspsrc location=\"{url}\" latency={latency_ms} {proto} buffer-mode=none drop-on-latency=true ! rtph264depay ! h264parse ! {decoder}"
                ),
                format!("GStreamer RTSP ({decoder})"),
                hw_accel,
            )
        }
        VideoSourceConfig::Rtp {
            address,
            port,
            codec,
        } => (
            format!(
                "udpsrc address={address} port={port} caps=\"application/x-rtp,media=video,encoding-name={codec}\" ! rtph264depay ! h264parse ! {decoder}"
            ),
            format!("GStreamer RTP ({decoder})"),
            hw_accel,
        ),
        VideoSourceConfig::Onvif {
            resolved_rtsp_url,
            host,
            port,
            ..
        } => {
            let url = resolved_rtsp_url
                .clone()
                .unwrap_or_else(|| format!("rtsp://{host}:{port}/stream1"));
            (
                format!(
                    "rtspsrc location=\"{url}\" latency=25 protocols=tcp buffer-mode=none drop-on-latency=true ! rtph264depay ! h264parse ! {decoder}"
                ),
                format!("GStreamer ONVIF ({decoder})"),
                hw_accel,
            )
        }
        VideoSourceConfig::WebRtc { whep_url, .. } => (
            format!("whepsrc whep-endpoint=\"{whep_url}\" ! decodebin"),
            "GStreamer WebRTC (WHEP)".to_string(),
            hw_accel,
        ),
        VideoSourceConfig::Usb { device_id, .. } => {
            #[cfg(target_os = "windows")]
            let elem = {
                let trimmed = device_id.trim();
                if trimmed.is_empty() || trimmed == "0" {
                    "mfvideosrc ! queue leaky=downstream max-size-buffers=2 ! decodebin".to_string()
                } else if trimmed.starts_with(r"\\") || trimmed.starts_with("@device:") {
                    let escaped = trimmed.replace('\\', "\\\\");
                    format!("mfvideosrc device-path=\"{escaped}\" ! queue leaky=downstream max-size-buffers=2 ! decodebin")
                } else {
                    let escaped = trimmed.replace('"', "\\\"");
                    format!("mfvideosrc device-name=\"{escaped}\" ! queue leaky=downstream max-size-buffers=2 ! decodebin")
                }
            };
            #[cfg(target_os = "macos")]
            let elem = format!("avfvideosrc device-index={device_id} ! queue leaky=downstream max-size-buffers=2 ! decodebin");
            #[cfg(target_os = "linux")]
            let elem = format!("v4l2src device=\"{device_id}\" ! queue leaky=downstream max-size-buffers=2 ! decodebin");

            (elem, "GStreamer USB / MediaFoundation".to_string(), true)
        }
        VideoSourceConfig::DeckLink {
            device_index,
            connection,
            mode,
        } => (
            format!(
                "decklinkvideosrc device-number={device_index} connection={connection} mode={mode}"
            ),
            "Blackmagic DeckLink SDI/HDMI".to_string(),
            true,
        ),
        _ => return Err(anyhow!("source kind does not require GStreamer runner")),
    };

    let full_spec = format!(
        "{src_spec} ! videorate ! videoconvert n-threads=0 ! videoscale ! video/x-raw,format=BGRA,width={out_width},height={out_height},framerate={out_fps}/1"
    );
    Ok((full_spec, label, is_hw))
}

/// Live GStreamer video frame source (uses in-process `gstreamer-rs` when compiled with `gst-native`,
/// or `gst-launch-1.0` raw stdout pipe otherwise).
pub struct GstFrameSource {
    pub width: u32,
    pub height: u32,
    pub decoder_label: String,
    pub hw_accelerated: bool,
    #[cfg(feature = "gst-native")]
    pipeline: gstreamer::Pipeline,
    #[cfg(feature = "gst-native")]
    appsink: gstreamer_app::AppSink,
    #[cfg(not(feature = "gst-native"))]
    child: Child,
    #[cfg(not(feature = "gst-native"))]
    stderr_buf: Arc<Mutex<String>>,
    received_first_frame: bool,
    last_error: Option<String>,
}

#[cfg(all(feature = "gst-native", target_os = "windows"))]
fn launch_usb_native_windows(
    prop_name: Option<&str>,
    prop_val: Option<&str>,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(gstreamer::Pipeline, gstreamer_app::AppSink)> {
    use gstreamer::prelude::*;
    let spec = format!(
        "mfvideosrc name=sl_usb_src ! queue leaky=downstream max-size-buffers=2 ! decodebin ! videorate ! videoconvert n-threads=0 ! videoscale ! video/x-raw,format=BGRA,width={width},height={height},framerate={fps}/1 ! appsink name=sl_sink drop=true max-buffers=1 sync=false"
    );
    info!(pipeline = %spec, prop = ?prop_name, "Starting native Windows USB mfvideosrc pipeline");
    let element = gstreamer::parse::launch(&spec)
        .with_context(|| format!("failed parsing GStreamer USB pipeline: {spec}"))?;
    let pipeline = element
        .downcast::<gstreamer::Pipeline>()
        .map_err(|_| anyhow!("parsed GStreamer element is not a Pipeline"))?;
    if let (Some(k), Some(v)) = (prop_name, prop_val) {
        let src = pipeline
            .by_name("sl_usb_src")
            .ok_or_else(|| anyhow!("missing sl_usb_src element"))?;
        // Set property directly via GObject API to avoid backslash escaping bugs in parse::launch
        src.set_property(k, v);
    }
    let appsink = pipeline
        .by_name("sl_sink")
        .ok_or_else(|| anyhow!("missing sl_sink appsink"))?
        .downcast::<gstreamer_app::AppSink>()
        .map_err(|_| anyhow!("sl_sink is not an AppSink"))?;

    if let Err(err) = pipeline.set_state(gstreamer::State::Playing) {
        let bus_err = drain_bus_error(&pipeline);
        let _ = pipeline.set_state(gstreamer::State::Null);
        let msg = bus_err
            .map(|raw| format_gst_error_hint(&raw))
            .unwrap_or_else(|| format_gst_error_hint(&err.to_string()));
        return Err(anyhow!(msg));
    }

    Ok((pipeline, appsink))
}

impl GstFrameSource {
    pub fn start(
        source: &VideoSourceConfig,
        decode_backend: &HardwareAccelBackend,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let (base_pipeline, decoder_label, hw_accelerated) =
            build_bgra_capture_pipeline(source, decode_backend, width, height, fps)?;

        #[cfg(feature = "gst-native")]
        {
            use gstreamer::prelude::*;
            gstreamer::init().context("failed initializing GStreamer")?;

            #[cfg(target_os = "windows")]
            if let VideoSourceConfig::Usb { device_id, device_name, .. } = source {
                let trimmed_id = device_id.trim();
                let trimmed_name = device_name.trim();
                let (primary_prop, primary_val) = if trimmed_id.is_empty() || trimmed_id == "0" {
                    (None, None)
                } else if trimmed_id.starts_with(r"\\") || trimmed_id.starts_with("@device:") {
                    (Some("device-path"), Some(trimmed_id))
                } else {
                    (Some("device-name"), Some(trimmed_id))
                };

                let launched = match launch_usb_native_windows(primary_prop, primary_val, width, height, fps) {
                    Ok(ok) => Ok(ok),
                    Err(first_err) => {
                        if primary_prop == Some("device-path")
                            && !trimmed_name.is_empty()
                            && trimmed_name != trimmed_id
                        {
                            info!(
                                device_name = %trimmed_name,
                                error = %first_err,
                                "mfvideosrc device-path failed; retrying with device-name"
                            );
                            launch_usb_native_windows(Some("device-name"), Some(trimmed_name), width, height, fps)
                        } else {
                            Err(first_err)
                        }
                    }
                };
                let (pipeline, appsink) = launched?;
                return Ok(Self {
                    width,
                    height,
                    decoder_label,
                    hw_accelerated,
                    pipeline,
                    appsink,
                    received_first_frame: false,
                    last_error: None,
                });
            }

            let spec = format!(
                "{base_pipeline} ! appsink name=sl_sink drop=true max-buffers=1 sync=false"
            );
            info!(pipeline = %spec, "Starting native gstreamer-rs pipeline");
            let element = gstreamer::parse::launch(&spec)
                .with_context(|| format!("failed parsing GStreamer pipeline: {spec}"))?;
            let pipeline = element
                .downcast::<gstreamer::Pipeline>()
                .map_err(|_| anyhow!("parsed GStreamer element is not a Pipeline"))?;
            let appsink = pipeline
                .by_name("sl_sink")
                .ok_or_else(|| anyhow!("missing sl_sink appsink"))?
                .downcast::<gstreamer_app::AppSink>()
                .map_err(|_| anyhow!("sl_sink is not an AppSink"))?;

            if let Err(err) = pipeline.set_state(gstreamer::State::Playing) {
                let bus_err = drain_bus_error(&pipeline);
                let _ = pipeline.set_state(gstreamer::State::Null);
                let msg = bus_err
                    .map(|raw| format_gst_error_hint(&raw))
                    .unwrap_or_else(|| format_gst_error_hint(&err.to_string()));
                return Err(anyhow!(msg));
            }

            Ok(Self {
                width,
                height,
                decoder_label,
                hw_accelerated,
                pipeline,
                appsink,
                received_first_frame: false,
                last_error: None,
            })
        }

        #[cfg(not(feature = "gst-native"))]
        {
            let gst_launch = find_gst_binary("gst-launch-1.0")
                .ok_or_else(|| anyhow!("gst-launch-1.0 not found on system"))?;
            let full_spec = format!("{base_pipeline} ! fdsink fd=1");
            info!(pipeline = %full_spec, "Starting GStreamer bridge pipeline");

            let args = split_pipeline_args(&full_spec);
            let mut child = Command::new(gst_launch)
                .arg("-q")
                .args(&args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("failed spawning gst-launch-1.0")?;

            let stderr_buf = Arc::new(Mutex::new(String::new()));
            if let Some(mut stderr) = child.stderr.take() {
                let buf_clone = stderr_buf.clone();
                std::thread::spawn(move || {
                    let mut text = String::new();
                    let _ = stderr.read_to_string(&mut text);
                    if let Ok(mut guard) = buf_clone.lock() {
                        *guard = text;
                    }
                });
            }

            Ok(Self {
                width,
                height,
                decoder_label,
                hw_accelerated,
                child,
                stderr_buf,
                received_first_frame: false,
                last_error: None,
            })
        }
    }

    pub fn take_last_error(&mut self) -> Option<String> {
        #[cfg(feature = "gst-native")]
        {
            if self.last_error.is_none() {
                if let Some(raw) = drain_bus_error(&self.pipeline) {
                    self.last_error = Some(format_gst_error_hint(&raw));
                }
            }
        }
        #[cfg(not(feature = "gst-native"))]
        {
            if self.last_error.is_none() {
                if let Ok(guard) = self.stderr_buf.lock() {
                    if !guard.trim().is_empty() {
                        self.last_error = Some(format_gst_error_hint(&guard));
                    }
                }
            }
        }
        self.last_error.take()
    }

    pub fn next_frame(&mut self, stop_rx: &watch::Receiver<bool>) -> Option<CapturedFrame> {
        #[cfg(feature = "gst-native")]
        {
            // Allow up to 5.0s for cold USB/RTSP startup frame, then 2.5s steady-state,
            // polling stop_rx & bus every 100ms so shutdown and hardware errors are immediate.
            let max_iters = if self.received_first_frame { 25 } else { 50 };
            for _ in 0..max_iters {
                if *stop_rx.borrow() {
                    return None;
                }
                if let Some(raw) = drain_bus_error(&self.pipeline) {
                    self.last_error = Some(format_gst_error_hint(&raw));
                    return None;
                }
                if let Some(sample) = self
                    .appsink
                    .try_pull_sample(gstreamer::ClockTime::from_mseconds(100))
                {
                    let buffer = sample.buffer()?;
                    let map = buffer.map_readable().ok()?;
                    let expected = (self.width * self.height * 4) as usize;
                    if map.len() < expected {
                        return None;
                    }
                    self.received_first_frame = true;
                    return Some(CapturedFrame {
                        width: self.width,
                        height: self.height,
                        bgra: map.as_slice()[..expected].to_vec(),
                    });
                }
                if self.appsink.is_eos() {
                    return None;
                }
            }
            None
        }

        #[cfg(not(feature = "gst-native"))]
        {
            if *stop_rx.borrow() {
                return None;
            }
            let frame_bytes = (self.width * self.height * 4) as usize;
            let mut buf = vec![0u8; frame_bytes];
            let stdout = self.child.stdout.as_mut()?;
            match stdout.read_exact(&mut buf) {
                Ok(()) => {
                    self.received_first_frame = true;
                    Some(CapturedFrame {
                        width: self.width,
                        height: self.height,
                        bgra: buf,
                    })
                }
                Err(err) => {
                    let stderr_hint = self
                        .stderr_buf
                        .lock()
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| format_gst_error_hint(&s));
                    self.last_error = stderr_hint;
                    warn!("GStreamer bridge stream ended: {err}");
                    None
                }
            }
        }
    }
}

#[cfg(feature = "gst-native")]
fn drain_bus_error(pipeline: &gstreamer::Pipeline) -> Option<String> {
    use gstreamer::prelude::*;
    let bus = pipeline.bus()?;
    while let Some(msg) = bus.pop() {
        if let gstreamer::MessageView::Error(err) = msg.view() {
            let debug = err.debug().unwrap_or_default();
            return Some(format!("{} {}", err.error(), debug));
        }
    }
    None
}

impl Drop for GstFrameSource {
    fn drop(&mut self) {
        #[cfg(feature = "gst-native")]
        {
            use gstreamer::prelude::*;
            let _ = self.pipeline.set_state(gstreamer::State::Null);
        }
        #[cfg(not(feature = "gst-native"))]
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(not(feature = "gst-native"))]
fn split_pipeline_args(spec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in spec.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gst_device_monitor_mediafoundation_output() {
        let sample = r#"
Probing devices...

Device found:

	name  : vMix Video
	class : Source/Video
	caps  : video/x-raw, format=UYVY, width=3840, height=2160, framerate=60000/1001
	properties:
		device.api = mediafoundation
		device.path = @device:sw:{860BB310}\{8E14549A}
		device.name = vMix Video

Device found:

	name  : USB HDMI Capture
	class : Source/Video
	caps  : video/x-raw, format=YUY2, width=1920, height=1080, framerate=60/1
	properties:
		device.api = mediafoundation
		device.path = \\?\usb#vid_534d
"#;
        let parsed = parse_device_monitor_output(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "vMix Video");
        assert_eq!(parsed[0].max_width, 3840);
        assert_eq!(parsed[0].max_height, 2160);
        assert_eq!(parsed[1].device_id, r"\\?\usb#vid_534d");
        assert_eq!(parsed[1].max_width, 1920);
    }

    #[test]
    fn malformed_or_empty_device_monitor_output_returns_empty() {
        assert!(parse_device_monitor_output("").is_empty());
        assert!(parse_device_monitor_output("ERROR: failed probing\nDevice found:\n").is_empty());
        // Device with non-numeric caps falls back safely to default 1280x720
        let partial = "Device found:\n\tname  : WeirdCam\n\tcaps : width=abc, height=xyz\n";
        let devs = parse_device_monitor_output(partial);
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].device_id, "WeirdCam");
        assert_eq!(devs[0].max_width, 1280);
        assert_eq!(devs[0].max_height, 720);
    }

    #[test]
    fn build_bgra_capture_pipeline_rejects_non_gstreamer_sources() {
        let test_src = VideoSourceConfig::TestPattern {
            pattern: "smpte".into(),
            width: 640,
            height: 360,
            fps: 30,
        };
        assert!(
            build_bgra_capture_pipeline(&test_src, &HardwareAccelBackend::SoftwareCpu, 640, 360, 30)
                .is_err()
        );

        let ndi_src = VideoSourceConfig::Ndi {
            source_name: "STUDIO (CAM 1)".into(),
            low_bandwidth: false,
        };
        assert!(
            build_bgra_capture_pipeline(&ndi_src, &HardwareAccelBackend::NvidiaNvcodec, 1280, 720, 30)
                .is_err()
        );
    }

    #[test]
    fn builds_bgra_capture_pipelines_for_all_supported_sources_and_backends() {
        let backends = [
            HardwareAccelBackend::NvidiaNvcodec,
            HardwareAccelBackend::IntelQuickSync,
            HardwareAccelBackend::WindowsD3d11,
            HardwareAccelBackend::AppleVideoToolbox,
            HardwareAccelBackend::LinuxVaapi,
            HardwareAccelBackend::AmdAmf,
            HardwareAccelBackend::SoftwareCpu,
        ];
        let sources = vec![
            VideoSourceConfig::Rtsp { url: "rtsp://10.0.0.1/live".into(), latency_ms: 25, prefer_tcp: true },
            VideoSourceConfig::Rtsp { url: "rtsp://10.0.0.1/live".into(), latency_ms: 25, prefer_tcp: false },
            VideoSourceConfig::Rtp { address: "239.0.0.1".into(), port: 5004, codec: "H264".into() },
            VideoSourceConfig::Onvif {
                host: "10.0.0.5".into(),
                port: 80,
                username: String::new(),
                password: String::new(),
                resolved_rtsp_url: None,
            },
            VideoSourceConfig::Onvif {
                host: "10.0.0.5".into(),
                port: 80,
                username: String::new(),
                password: String::new(),
                resolved_rtsp_url: Some("rtsp://10.0.0.5/custom".into()),
            },
            VideoSourceConfig::WebRtc { whep_url: "https://example.local/whep".into(), bearer_token: None },
            VideoSourceConfig::Usb { device_id: "0".into(), device_name: "Default".into(), width: 1280, height: 720, fps: 30 },
            VideoSourceConfig::Usb { device_id: r"\\?\usb#vid_1234".into(), device_name: "Cam".into(), width: 1280, height: 720, fps: 30 },
            VideoSourceConfig::DeckLink { device_index: 1, connection: "hdmi".into(), mode: "1080p60".into() },
        ];
        for (idx, src) in sources.iter().enumerate() {
            let backend = &backends[idx % backends.len()];
            let (spec, label, _hw) = build_bgra_capture_pipeline(src, backend, 640, 360, 30).unwrap();
            assert!(spec.contains("format=BGRA,width=640,height=360,framerate=30/1"));
            assert!(!label.is_empty());
        }

        // Failure path: missing binary returns None; GstFrameSource::start rejects TestPattern
        assert!(find_gst_binary("definitely-nonexistent-gst-binary-xyz").is_none());
        let invalid = VideoSourceConfig::TestPattern {
            pattern: "smpte".into(),
            width: 320,
            height: 180,
            fps: 15,
        };
        assert!(GstFrameSource::start(&invalid, &HardwareAccelBackend::SoftwareCpu, 320, 180, 15).is_err());

        // Exercise device discovery helper (works with or without GStreamer installed)
        let _ = discover_capture_devices();

        #[cfg(not(feature = "gst-native"))]
        {
            let args = split_pipeline_args(r#"rtspsrc location="rtsp://a b/1" ! fdsink fd=1"#);
            assert_eq!(args, vec!["rtspsrc", "location=rtsp://a b/1", "!", "fdsink", "fd=1"]);
        }

        // Plain USB camera name uses device-name on Windows
        let named_usb = VideoSourceConfig::Usb {
            device_id: "Cyt-FX4".into(),
            device_name: "Cyt-FX4".into(),
            width: 1280,
            height: 720,
            fps: 30,
        };
        let (usb_spec, _, _) =
            build_bgra_capture_pipeline(&named_usb, &HardwareAccelBackend::SoftwareCpu, 1280, 720, 30)
                .unwrap();
        assert!(usb_spec.contains("decodebin"));
        #[cfg(target_os = "windows")]
        assert!(usb_spec.contains("device-name=\"Cyt-FX4\""));
    }

    #[test]
    fn filters_ndi_network_and_prefers_mediafoundation_over_deprecated_ksvideosrc() {
        let sample = r#"
Device found:

	name  : Cyt-FX4
	class : Video/Source
	caps  : video/x-raw, format=YUY2, width=1920, height=1080, framerate=60/1
	gst-launch-1.0 ksvideosrc device-path='\\?\usb#ks' ! ...

Device found:

	name  : STUDIO (vMix - Output 1)
	class : Source/Audio/Video/Network
	caps  : application/x-ndi
	gst-launch-1.0 ndisrc ndi-name='STUDIO (vMix - Output 1)' ! ...

Device found:

	name  : Cyt-FX4
	class : Source/Video
	caps  : video/x-raw, format=YUY2, width=1920, height=1080, framerate=60/1
	properties:
		device.api = mediafoundation
		device.path = \\?\usb#vid_04b4&pid_00f9#{e5323777}\global
		device.name = Cyt-FX4
"#;
        let devs = parse_device_monitor_output(sample);
        assert_eq!(devs.len(), 1, "must drop NDI network stream and ksvideosrc duplicate");
        assert_eq!(devs[0].name, "Cyt-FX4");
        assert_eq!(devs[0].api, "mediafoundation");
        assert_eq!(devs[0].device_id, r"\\?\usb#vid_04b4&pid_00f9#{e5323777}\global");
    }

    #[test]
    fn formats_actionable_gst_error_hints_for_busy_missing_and_caps_failures() {
        assert!(format_gst_error_hint("MediaFoundation call failed: 0xc00d3704, Lack of hardware resources")
            .contains("already in use"));
        assert!(format_gst_error_hint("Failed to start capture").contains("Unable to open capture device"));
        assert!(format_gst_error_hint("reason not-negotiated (-4)").contains("format could not be negotiated"));
        assert!(format_gst_error_hint("ERROR: custom pipeline fault\ndetails").contains("custom pipeline fault"));
    }
}
