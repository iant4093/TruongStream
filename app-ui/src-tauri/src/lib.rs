use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, RunEvent, State};
use tauri_plugin_updater::UpdaterExt;
use tracing::{error, info, warn};
use truongstream_core::drivers::{
    discover_usb_cameras, open_usb_driver, CameraBrand, CameraCapabilities, CameraPropertyId,
    CameraSessionWorker, DiscoveredCamera, FramePixelFormat, LiveViewFrame,
};
use truongstream_core::lut::{
    BuiltinLutPreset, CubeLut, LutRenderSettings, LutSummary, VirtualCamStatus, PREVIEW_MAX_WIDTH,
};
use truongstream_core::ring_buffer::MailboxRingBuffer;

mod about;
mod auto_update;
mod custom_lut;
// Shared modules from the template: each app uses only some of their helpers.
#[allow(dead_code)]
pub mod data_home;
mod error_log;
mod mjpeg_output;
mod post_update;
#[allow(dead_code)]
mod quit;
mod settings_file;
mod tray;
mod tray_popover;
use mjpeg_output::{FullFrameEncoder, JpegOutput};

#[cfg(target_os = "windows")]
use truongstream_windows::{
    WindowsGpuPipeline as PlatformGpuPipeline, WindowsVirtualCamSink as PlatformVirtualCamSink,
};

#[cfg(not(target_os = "windows"))]
use truongstream_macos::{
    MacOsGpuPipeline as PlatformGpuPipeline, MacOsVirtualCamSink as PlatformVirtualCamSink,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemConfig {
    pub resolution: String,
    pub fps_cap: u32,
    pub auto_sleep_sensor: bool,
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            resolution: String::from("1080p"),
            fps_cap: 60,
            auto_sleep_sensor: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameMeta {
    pub graded_len: usize,
    pub ungraded_len: Option<usize>,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub sequence: u64,
    pub latency_ms: f32,
    pub fps: f32,
    /// Only sent when the camera's settings changed since the last frame, so the UI
    /// doesn't re-render every control on every frame.
    pub capabilities: Option<CameraCapabilities>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineTelemetry {
    pub connected: bool,
    pub streaming: bool,
    pub camera_id: Option<String>,
    pub hdmi_input_id: Option<String>,
    pub source_format: String,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub fps: f32,
    pub latency_ms: f32,
    pub usb_ms: f32,
    pub gpu_ms: f32,
    pub ring_pushed: u64,
    pub ring_popped: u64,
    pub ring_dropped: u64,
    pub shared_surface_id: u32,
    pub stream_url: String,
    pub virtual_cam: VirtualCamStatus,
    pub system_config: SystemConfig,
    pub active_lut: LutSummary,
    /// True while Auto-Sleep has paused the camera's live view to save its battery.
    pub sensor_sleeping: bool,
    /// Why live view stopped on its own (for example the camera was unplugged).
    pub stream_error: Option<String>,
}

struct FpsMeter {
    last_frame_at: Option<Instant>,
    ema_fps: f32,
}

impl FpsMeter {
    fn new() -> Self {
        Self {
            last_frame_at: None,
            ema_fps: 0.0,
        }
    }

    fn tick(&mut self) -> f32 {
        let now = Instant::now();
        if let Some(prev) = self.last_frame_at {
            let dt = now.duration_since(prev).as_secs_f32().max(0.001);
            let inst = (1.0 / dt).clamp(1.0, 120.0);
            self.ema_fps = if self.ema_fps == 0.0 {
                inst
            } else {
                self.ema_fps * 0.85 + inst * 0.15
            };
        }
        self.last_frame_at = Some(now);
        self.ema_fps
    }

    fn reset(&mut self) {
        self.last_frame_at = None;
        self.ema_fps = 0.0;
    }
}

const MJPEG_STREAM_URL: &str = "http://127.0.0.1:49210/stream.mjpeg";
/// How long the window must be hidden with nobody watching before Auto-Sleep pauses live view.
const AUTO_SLEEP_AFTER: Duration = Duration::from_secs(30);

/// The newest processed frame, kept for the UI to pick up whenever it next asks.
struct PreviewFrame {
    sequence: u64,
    graded_jpeg: Arc<Vec<u8>>,
    ungraded_jpeg: Option<Vec<u8>>,
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    latency_ms: f32,
    fps: f32,
}

pub struct AppState {
    session: Mutex<Option<CameraSessionWorker>>,
    ring_buffer: Mutex<Option<Arc<MailboxRingBuffer<LiveViewFrame>>>>,
    camera_id: Mutex<Option<String>>,
    hdmi_input_id: RwLock<Option<String>>,
    last_source_format: Mutex<String>,
    gpu_pipeline: PlatformGpuPipeline,
    virtual_cam: PlatformVirtualCamSink,
    system_config: RwLock<SystemConfig>,
    active_lut_summary: RwLock<LutSummary>,
    split_preview: AtomicBool,
    fps_meter: Mutex<FpsMeter>,
    last_dims: Mutex<(u32, u32)>,
    last_source_dims: Mutex<(u32, u32)>,
    last_usb_ms_bits: AtomicU32,
    last_gpu_ms_bits: AtomicU32,
    last_total_ms_bits: AtomicU32,
    last_seq: AtomicU64,
    mjpeg_out: Arc<JpegOutput>,
    full_frame_encoder: FullFrameEncoder,
    mjpeg_clients: Arc<AtomicU32>,
    latest_preview: Mutex<Option<Arc<PreviewFrame>>>,
    ui_sequence: AtomicU64,
    last_caps_sent: Mutex<Option<CameraCapabilities>>,
    sensor_sleeping: AtomicBool,
}

fn resolution_dimensions(res: &str) -> (u32, u32) {
    match res {
        "native" => (0, 0),
        "4k" => (3840, 2160),
        _ => (1920, 1080),
    }
}

impl Default for AppState {
    fn default() -> Self {
        let default_lut = BuiltinLutPreset::Neutral.build_lut();
        let summary = default_lut.summary();
        let cfg = SystemConfig::default();
        let (target_w, target_h) = resolution_dimensions(&cfg.resolution);
        let gpu_pipeline = PlatformGpuPipeline::new();
        gpu_pipeline.set_settings(LutRenderSettings {
            output_width: target_w,
            output_height: target_h,
            ..Default::default()
        });
        let mjpeg_out = Arc::new(JpegOutput::default());
        Self {
            session: Mutex::new(None),
            ring_buffer: Mutex::new(None),
            camera_id: Mutex::new(None),
            hdmi_input_id: RwLock::new(None),
            last_source_format: Mutex::new(String::from("USB PTP MJPEG")),
            gpu_pipeline,
            virtual_cam: PlatformVirtualCamSink::new(),
            system_config: RwLock::new(cfg),
            active_lut_summary: RwLock::new(summary),
            split_preview: AtomicBool::new(false),
            fps_meter: Mutex::new(FpsMeter::new()),
            last_dims: Mutex::new((1920, 1080)),
            last_source_dims: Mutex::new((960, 640)),
            last_usb_ms_bits: AtomicU32::new(0),
            last_gpu_ms_bits: AtomicU32::new(0),
            last_total_ms_bits: AtomicU32::new(0),
            last_seq: AtomicU64::new(0),
            full_frame_encoder: FullFrameEncoder::new(Arc::clone(&mjpeg_out)),
            mjpeg_out,
            mjpeg_clients: Arc::new(AtomicU32::new(0)),
            latest_preview: Mutex::new(None),
            ui_sequence: AtomicU64::new(u64::MAX),
            last_caps_sent: Mutex::new(None),
            sensor_sleeping: AtomicBool::new(false),
        }
    }
}

impl AppState {
    pub fn shutdown_camera(&self) {
        self.virtual_cam.stop();
        if let Some(mut worker) = self.session.lock().take() {
            worker.shutdown();
        }
        *self.ring_buffer.lock() = None;
        *self.camera_id.lock() = None;
        *self.hdmi_input_id.write() = None;
        *self.last_source_format.lock() = String::from("USB PTP MJPEG");
        self.mjpeg_out.clear();
        self.fps_meter.lock().reset();
        self.clear_frame_state();
    }

    fn clear_frame_state(&self) {
        *self.latest_preview.lock() = None;
        self.ui_sequence.store(u64::MAX, Ordering::Relaxed);
        *self.last_caps_sent.lock() = None;
        self.sensor_sleeping.store(false, Ordering::Relaxed);
    }

    /// Pulls the newest camera frame, grades it and hands it to every output (virtual
    /// camera, MJPEG feed, UI preview). Runs on its own thread so OBS and Zoom keep
    /// getting frames while the window is minimized or hidden.
    fn process_next_frame(&self) -> anyhow::Result<bool> {
        let Some(ring) = self.ring_buffer.lock().clone() else {
            return Ok(false);
        };
        let Some(frame) = ring.pop_latest() else {
            return Ok(false);
        };

        // A full-size JPEG only helps the MJPEG feed when the source really is bigger
        // than the 1080p preview (HDMI at 4K); USB live view never is.
        let want_full_jpeg =
            self.mjpeg_clients.load(Ordering::Relaxed) > 0 && frame.width > PREVIEW_MAX_WIDTH;
        let mut settings = self.gpu_pipeline.settings();
        if settings.full_res_jpeg != want_full_jpeg {
            settings.full_res_jpeg = want_full_jpeg;
            self.gpu_pipeline.set_settings(settings);
        }

        // Windows hands the virtual camera NV12 bytes, read back only while an app is
        // watching it (30 a second at most). macOS shares the GPU surface instead.
        #[cfg(target_os = "windows")]
        let want_nv12 = self.virtual_cam.wants_frame();
        #[cfg(not(target_os = "windows"))]
        let want_nv12 = false;
        let processed = self.gpu_pipeline.process_live_frame(&frame, want_nv12)?;

        // The camera may have been disconnected or swapped while this frame was being
        // graded; don't let a stale frame land on the outputs after that.
        let still_current = self
            .ring_buffer
            .lock()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &ring));
        if !still_current {
            return Ok(false);
        }

        *self.last_source_format.lock() =
            String::from(if frame.pixel_format == FramePixelFormat::Jpeg {
                "USB PTP MJPEG"
            } else {
                "Uncompressed HDMI"
            });

        #[cfg(target_os = "windows")]
        if want_nv12 {
            self.virtual_cam.push_nv12(
                &processed.y_plane,
                &processed.uv_plane,
                processed.width,
                processed.height,
            );
        }
        self.virtual_cam.publish_surface(
            processed.iosurface_id,
            processed.width,
            processed.height,
            frame.sequence,
        );

        let fps = self.fps_meter.lock().tick();
        let total_latency = frame.usb_transfer_ms + processed.pipeline_ms;

        *self.last_dims.lock() = (processed.width, processed.height);
        let (source_width, source_height) = if frame.width > 0 && frame.height > 0 {
            *self.last_source_dims.lock() = (frame.width, frame.height);
            (frame.width, frame.height)
        } else {
            *self.last_source_dims.lock()
        };
        self.last_usb_ms_bits
            .store(frame.usb_transfer_ms.to_bits(), Ordering::Relaxed);
        self.last_gpu_ms_bits
            .store(processed.pipeline_ms.to_bits(), Ordering::Relaxed);
        self.last_total_ms_bits
            .store(total_latency.to_bits(), Ordering::Relaxed);
        self.last_seq.store(frame.sequence, Ordering::Relaxed);

        let graded_jpeg = Arc::new(if processed.preview_jpeg.is_empty() {
            frame.jpeg_bytes.clone()
        } else {
            processed.preview_jpeg
        });
        let gen = self.mjpeg_out.next_gen();
        if !processed.full_rgb.is_empty() {
            // 4K for the MJPEG feed on Windows: encoded on spare cores, skipped if all are busy.
            self.full_frame_encoder.submit(
                gen,
                processed.full_rgb,
                processed.width,
                processed.height,
            );
        } else if !processed.full_jpeg.is_empty() {
            self.mjpeg_out.publish(gen, Arc::new(processed.full_jpeg));
        } else {
            self.mjpeg_out.publish(gen, Arc::clone(&graded_jpeg));
        }

        let ungraded_jpeg = if self.split_preview.load(Ordering::Relaxed) {
            Some(
                self.gpu_pipeline
                    .process_ungraded_live_preview(&frame)
                    .unwrap_or_else(|_| graded_jpeg.as_ref().clone()),
            )
        } else {
            None
        };

        *self.latest_preview.lock() = Some(Arc::new(PreviewFrame {
            sequence: frame.sequence,
            graded_jpeg,
            ungraded_jpeg,
            width: processed.width,
            height: processed.height,
            source_width,
            source_height,
            latency_ms: total_latency,
            fps,
        }));
        Ok(true)
    }

    fn worker_streaming(&self) -> bool {
        self.session
            .lock()
            .as_ref()
            .is_some_and(|w| w.is_streaming())
    }

    /// What the tray menu shows: the camera and how many apps are using its picture.
    fn tray_status_lines(&self) -> (String, String) {
        let camera = match self.session.lock().as_ref() {
            None => String::from("No camera"),
            Some(worker) => {
                let caps = worker.capabilities();
                let name = if caps.camera_model.trim().is_empty() {
                    String::from("Camera")
                } else {
                    caps.camera_model.trim().to_string()
                };
                if self.sensor_sleeping.load(Ordering::Relaxed) {
                    format!("{name}: sleeping")
                } else if worker.is_streaming() {
                    format!("{name}: live")
                } else {
                    format!("{name}: connected")
                }
            }
        };
        let viewers = match self.consumer_count() {
            0 => String::from("Nothing is using the camera"),
            1 => String::from("In use by 1 app"),
            n => format!("In use by {n} apps"),
        };
        (camera, viewers)
    }

    fn consumer_count(&self) -> u32 {
        self.virtual_cam
            .consumer_count()
            .max(self.mjpeg_clients.load(Ordering::Relaxed))
    }

    /// Auto-Sleep: pause the camera's live view when the window is hidden and nothing
    /// (virtual camera or MJPEG feed) is watching, and resume as soon as either changes.
    fn update_auto_sleep(&self, window_hidden: bool, idle_since: &mut Option<Instant>) {
        let enabled = self.system_config.read().auto_sleep_sensor;
        self.virtual_cam.poll_consumers();
        let watched = self.consumer_count() > 0;

        if self.sensor_sleeping.load(Ordering::Relaxed) {
            *idle_since = None;
            if !enabled || !window_hidden || watched {
                self.wake_sensor();
            }
            return;
        }

        if !enabled || !window_hidden || watched || !self.worker_streaming() {
            *idle_since = None;
            return;
        }
        let since = idle_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= AUTO_SLEEP_AFTER {
            *idle_since = None;
            let guard = self.session.lock();
            if let Some(worker) = guard.as_ref() {
                if worker.stop_live_view().is_ok() {
                    self.sensor_sleeping.store(true, Ordering::Relaxed);
                    self.fps_meter.lock().reset();
                    info!("auto-sleep paused live view (window hidden, no viewers)");
                }
            }
        }
    }

    fn wake_sensor(&self) {
        self.sensor_sleeping.store(false, Ordering::Relaxed);
        let started = {
            let guard = self.session.lock();
            match guard.as_ref() {
                Some(worker) => match worker.start_live_view() {
                    Ok(()) => true,
                    Err(err) => {
                        warn!(error = %err, "auto-sleep could not resume live view");
                        false
                    }
                },
                None => false,
            }
        };
        if started {
            let cfg = self.system_config.read().clone();
            self.apply_resolution_to_sink(&cfg);
            info!("auto-sleep resumed live view");
        }
    }

    fn apply_resolution_to_sink(&self, cfg: &SystemConfig) {
        let (target_w, target_h) = resolution_dimensions(&cfg.resolution);
        let mut settings = self.gpu_pipeline.settings();
        settings.output_width = target_w;
        settings.output_height = target_h;
        self.gpu_pipeline.set_settings(settings);

        let (sink_w, sink_h) = if target_w > 0 && target_h > 0 {
            (target_w, target_h)
        } else {
            (960, 640)
        };
        *self.last_dims.lock() = (sink_w, sink_h);
        if let Some(worker) = self.session.lock().as_ref() {
            worker.set_fps_cap(cfg.fps_cap);
            let hdmi_id = self.hdmi_input_id.read().clone();
            if hdmi_id.is_some() || worker.capabilities().brand == CameraBrand::Hdmi {
                let cap_w = if target_w > 0 { target_w } else { 3840 };
                let cap_h = if target_h > 0 { target_h } else { 2160 };
                let _ = worker.set_hdmi_override(hdmi_id, cap_w, cap_h, cfg.fps_cap);
            }
            self.virtual_cam.start(sink_w, sink_h, cfg.fps_cap);
        }
    }
}

#[tauri::command]
async fn list_cameras() -> Result<Vec<DiscoveredCamera>, String> {
    tokio::task::spawn_blocking(discover_usb_cameras)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn connect_camera(
    camera_id: String,
    state: State<'_, Arc<AppState>>,
) -> Result<CameraCapabilities, String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        app.shutdown_camera();

        let cameras = discover_usb_cameras().map_err(|e| e.to_string())?;
        let target = cameras
            .into_iter()
            .find(|c| c.id == camera_id)
            .ok_or_else(|| format!("Camera '{camera_id}' is no longer connected"))?;

        let driver = open_usb_driver(&target).map_err(|e| e.to_string())?;
        let ring = Arc::new(MailboxRingBuffer::new(2));
        let worker =
            CameraSessionWorker::start(driver, Arc::clone(&ring)).map_err(|e| e.to_string())?;
        let caps = worker.capabilities();

        *app.session.lock() = Some(worker);
        *app.ring_buffer.lock() = Some(ring);
        *app.camera_id.lock() = Some(camera_id.clone());
        if caps.brand == CameraBrand::Hdmi {
            *app.hdmi_input_id.write() = Some(camera_id);
            *app.last_source_format.lock() = String::from("Uncompressed HDMI");
        } else {
            *app.hdmi_input_id.write() = None;
            *app.last_source_format.lock() = String::from("USB PTP MJPEG");
        }

        let cfg = app.system_config.read().clone();
        app.apply_resolution_to_sink(&cfg);

        info!(model = %caps.camera_model, "connected camera via Tauri command");
        Ok(caps)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn disconnect_camera(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        app.shutdown_camera();
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn start_stream(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        {
            let guard = app.session.lock();
            let worker = guard
                .as_ref()
                .ok_or_else(|| "No camera connected".to_string())?;
            worker.start_live_view().map_err(|e| e.to_string())?;
        }
        app.sensor_sleeping.store(false, Ordering::Relaxed);
        let cfg = app.system_config.read().clone();
        app.apply_resolution_to_sink(&cfg);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn stop_stream(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let guard = app.session.lock();
        if let Some(worker) = guard.as_ref() {
            worker.stop_live_view().map_err(|e| e.to_string())?;
        }
        drop(guard);
        app.sensor_sleeping.store(false, Ordering::Relaxed);
        app.virtual_cam.stop();
        app.fps_meter.lock().reset();
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Packs a preview frame for the window as raw bytes: a little-endian `u32` length, the
/// JSON [`FrameMeta`], then the graded JPEG and the optional ungraded JPEG. Raw bytes skip
/// the base64 data URLs (a third bigger, and decoded twice) that every frame used to cost.
fn pack_frame(preview: &PreviewFrame, capabilities: Option<CameraCapabilities>) -> Vec<u8> {
    let meta = FrameMeta {
        graded_len: preview.graded_jpeg.len(),
        ungraded_len: preview.ungraded_jpeg.as_ref().map(Vec::len),
        width: preview.width,
        height: preview.height,
        source_width: preview.source_width,
        source_height: preview.source_height,
        sequence: preview.sequence,
        latency_ms: preview.latency_ms,
        fps: preview.fps,
        capabilities,
    };
    let meta = serde_json::to_vec(&meta).unwrap_or_default();
    let ungraded = preview.ungraded_jpeg.as_deref().unwrap_or_default();
    let mut out = Vec::with_capacity(4 + meta.len() + preview.graded_jpeg.len() + ungraded.len());
    out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    out.extend_from_slice(&meta);
    out.extend_from_slice(&preview.graded_jpeg);
    out.extend_from_slice(ungraded);
    out
}

/// Returns the newest preview frame packed by [`pack_frame`], or no bytes when the window
/// already has it.
#[tauri::command]
async fn get_latest_frame(state: State<'_, Arc<AppState>>) -> Result<tauri::ipc::Response, String> {
    let app = Arc::clone(&state);
    let bytes = tokio::task::spawn_blocking(move || {
        let Some(preview) = app.latest_preview.lock().clone() else {
            return Vec::new();
        };
        if app.ui_sequence.swap(preview.sequence, Ordering::Relaxed) == preview.sequence {
            return Vec::new();
        }

        let capabilities = {
            let guard = app.session.lock();
            let Some(worker) = guard.as_ref() else {
                return Vec::new();
            };
            let caps = worker.capabilities();
            let mut last = app.last_caps_sent.lock();
            if last.as_ref() == Some(&caps) {
                None
            } else {
                *last = Some(caps.clone());
                Some(caps)
            }
        };

        pack_frame(&preview, capabilities)
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(tauri::ipc::Response::new(bytes))
}

#[tauri::command]
async fn set_camera_property(
    property: CameraPropertyId,
    raw_value: u32,
    state: State<'_, Arc<AppState>>,
) -> Result<CameraCapabilities, String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let guard = app.session.lock();
        let worker = guard
            .as_ref()
            .ok_or_else(|| "No camera connected".to_string())?;
        worker
            .set_property(property, raw_value)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn trigger_autofocus(
    x: Option<f32>,
    y: Option<f32>,
    state: State<'_, Arc<AppState>>,
) -> Result<CameraCapabilities, String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let guard = app.session.lock();
        let worker = guard
            .as_ref()
            .ok_or_else(|| "No camera connected".to_string())?;
        worker.trigger_autofocus(x, y).map_err(|e| e.to_string())?;
        Ok(worker.capabilities())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn drive_focus(step: i32, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let guard = app.session.lock();
        let worker = guard
            .as_ref()
            .ok_or_else(|| "No camera connected".to_string())?;
        worker.drive_manual_focus(step).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn set_lut_config(
    preset_or_cube: String,
    is_custom_cube: bool,
    intensity: f32,
    mirror: bool,
    flip: bool,
    crop: f32,
    state: State<'_, Arc<AppState>>,
) -> Result<LutSummary, String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let lut = if is_custom_cube {
            CubeLut::parse(&preset_or_cube).map_err(|e| e.to_string())?
        } else {
            BuiltinLutPreset::from_id(&preset_or_cube)
                .unwrap_or(BuiltinLutPreset::Neutral)
                .build_lut()
        };

        let summary = lut.summary();
        let (output_width, output_height) =
            resolution_dimensions(&app.system_config.read().resolution);
        app.gpu_pipeline.set_lut(lut);
        app.gpu_pipeline.set_settings(LutRenderSettings {
            intensity: intensity.clamp(0.0, 1.0),
            mirror_horizontal: mirror,
            flip_vertical: flip,
            crop_zoom: crop.clamp(1.0, 2.0),
            output_width,
            output_height,
            ..app.gpu_pipeline.settings()
        });
        *app.active_lut_summary.write() = summary.clone();
        Ok(summary)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Applies slider and toggle changes without re-sending or re-parsing the LUT itself.
// Async so a slider change never blocks the window while a frame holds the pipeline.
#[tauri::command(async)]
fn set_lut_settings(
    intensity: f32,
    mirror: bool,
    flip: bool,
    crop: f32,
    state: State<'_, Arc<AppState>>,
) {
    let mut settings = state.gpu_pipeline.settings();
    settings.intensity = intensity.clamp(0.0, 1.0);
    settings.mirror_horizontal = mirror;
    settings.flip_vertical = flip;
    settings.crop_zoom = crop.clamp(1.0, 2.0);
    state.gpu_pipeline.set_settings(settings);
}

#[tauri::command]
fn set_split_preview(enabled: bool, state: State<'_, Arc<AppState>>) {
    state.split_preview.store(enabled, Ordering::Relaxed);
}

// Runs off the UI thread: it waits on the camera session lock, which a slow
// camera command can hold for a moment, and that must not freeze the window.
#[tauri::command(async)]
fn set_system_config(
    resolution: String,
    fps_cap: u32,
    auto_sleep_sensor: bool,
    state: State<'_, Arc<AppState>>,
) -> SystemConfig {
    let next = SystemConfig {
        resolution,
        fps_cap: fps_cap.clamp(15, 60),
        auto_sleep_sensor,
    };
    let fps_changed = state.system_config.read().fps_cap != next.fps_cap;
    *state.system_config.write() = next.clone();
    if fps_changed {
        state.fps_meter.lock().reset();
    }
    state.apply_resolution_to_sink(&next);
    next
}

// Runs off the UI thread: it waits on the camera session lock, which a slow
// camera command can hold for a moment, and that must not freeze the window.
#[tauri::command(async)]
fn get_telemetry(state: State<'_, Arc<AppState>>) -> PipelineTelemetry {
    let session_guard = state.session.lock();
    let connected = session_guard.is_some();
    let sensor_sleeping = state.sensor_sleeping.load(Ordering::Relaxed);
    let streaming = sensor_sleeping || session_guard.as_ref().is_some_and(|w| w.is_streaming());
    let stream_error = session_guard.as_ref().and_then(|w| w.stream_error());
    drop(session_guard);

    let ring_stats = state
        .ring_buffer
        .lock()
        .as_ref()
        .map(|r| r.stats())
        .unwrap_or_default();

    let (width, height) = *state.last_dims.lock();
    let (source_width, source_height) = *state.last_source_dims.lock();
    PipelineTelemetry {
        connected,
        streaming,
        camera_id: state.camera_id.lock().clone(),
        hdmi_input_id: state.hdmi_input_id.read().clone(),
        source_format: state.last_source_format.lock().clone(),
        width,
        height,
        source_width,
        source_height,
        fps: state.fps_meter.lock().ema_fps,
        latency_ms: f32::from_bits(state.last_total_ms_bits.load(Ordering::Relaxed)),
        usb_ms: f32::from_bits(state.last_usb_ms_bits.load(Ordering::Relaxed)),
        gpu_ms: f32::from_bits(state.last_gpu_ms_bits.load(Ordering::Relaxed)),
        ring_pushed: ring_stats.pushed,
        ring_popped: ring_stats.popped,
        ring_dropped: ring_stats.dropped,
        shared_surface_id: state.virtual_cam.last_iosurface_id(),
        stream_url: String::from(MJPEG_STREAM_URL),
        virtual_cam: state.virtual_cam.status(),
        system_config: state.system_config.read().clone(),
        active_lut: state.active_lut_summary.read().clone(),
        sensor_sleeping,
        stream_error,
    }
}

/// What the menu bar / tray mini view shows.
#[derive(Serialize)]
struct TrayStatusInfo {
    camera: String,
    viewers: String,
    connected: bool,
    streaming: bool,
    sleeping: bool,
    fps: f32,
    lut: String,
    stream_url: String,
    stream_error: Option<String>,
}

#[tauri::command(async)]
fn get_tray_status(state: State<'_, Arc<AppState>>) -> TrayStatusInfo {
    let (camera, viewers) = state.tray_status_lines();
    let session_guard = state.session.lock();
    let connected = session_guard.is_some();
    let streaming = session_guard.as_ref().is_some_and(|w| w.is_streaming());
    let stream_error = session_guard.as_ref().and_then(|w| w.stream_error());
    drop(session_guard);
    TrayStatusInfo {
        camera,
        viewers,
        connected,
        streaming,
        sleeping: state.sensor_sleeping.load(Ordering::Relaxed),
        fps: state.fps_meter.lock().ema_fps,
        lut: state.active_lut_summary.read().title.clone(),
        stream_url: String::from(MJPEG_STREAM_URL),
        stream_error,
    }
}

#[tauri::command]
fn show_main_window_cmd(app: tauri::AppHandle) {
    tray::show_main_window(&app);
}

#[tauri::command]
fn quit_app_cmd(app: tauri::AppHandle) {
    quit::ask_to_quit(&app);
}

#[tauri::command]
async fn set_hdmi_input(
    device_id: Option<String>,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let app = Arc::clone(&state);
    tokio::task::spawn_blocking(move || {
        let clean_id = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let cfg = app.system_config.read().clone();
        let (target_w, target_h) = resolution_dimensions(&cfg.resolution);
        let req_w = if target_w > 0 { target_w } else { 3840 };
        let req_h = if target_h > 0 { target_h } else { 2160 };

        let guard = app.session.lock();
        let worker = guard
            .as_ref()
            .ok_or_else(|| "No camera connected".to_string())?;
        worker
            .set_hdmi_override(clean_id.clone(), req_w, req_h, cfg.fps_cap)
            .map_err(|e| e.to_string())?;
        let is_hdmi = clean_id.is_some() || worker.capabilities().brand == CameraBrand::Hdmi;
        *app.hdmi_input_id.write() = clean_id;
        *app.last_source_format.lock() = String::from(if is_hdmi {
            "Uncompressed HDMI"
        } else {
            "USB PTP MJPEG"
        });
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The virtual camera button. On Windows the first use waits on the admin prompt, so it
/// runs off the UI thread.
#[tauri::command]
async fn activate_camera_extension(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let app = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || app.virtual_cam.activate_camera_extension())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn update_feed_status(app: tauri::AppHandle) -> String {
    let url = app
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("endpoints"))
        .and_then(|e| e.get(0))
        .and_then(|e| e.as_str())
        .unwrap_or_default()
        .to_owned();
    if url.is_empty() {
        return "no update feed is configured".into();
    }
    let client = match reqwest::Client::builder()
        .user_agent("tauri-updater")
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => return e.to_string(),
    };
    match client.get(&url).send().await {
        Ok(res) if res.status().is_success() => "ok".into(),
        Ok(res) if res.status() == reqwest::StatusCode::NOT_FOUND => "feed_not_found".into(),
        Ok(res) => format!("GitHub answered HTTP {}", res.status()),
        Err(e) if e.is_timeout() => "GitHub didn’t answer within 15 seconds".into(),
        Err(e) if e.is_connect() => "couldn’t connect to GitHub (offline, VPN or firewall?)".into(),
        Err(e) => e.to_string(),
    }
}

const UPDATE_FEED_TIMEOUT: Duration = Duration::from_secs(20);
static UPDATE_INSTALLING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedUpdate {
    version: String,
    current_version: String,
    date: Option<String>,
    notes: Option<String>,
}

/// Reads `latest.json` and returns the newer release it offers, if any. The window holds no
/// `updater` or `process` plugin permission: these commands are its only way to update.
#[tauri::command]
async fn check_update_feed(app: tauri::AppHandle) -> Result<Option<FeedUpdate>, String> {
    let updater = app
        .updater_builder()
        .timeout(UPDATE_FEED_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let update = updater.check().await.map_err(|e| e.to_string())?;
    Ok(update.map(|u| FeedUpdate {
        date: u
            .raw_json
            .get("pub_date")
            .and_then(|d| d.as_str())
            .map(str::to_owned),
        version: u.version,
        current_version: u.current_version,
        notes: u.body,
    }))
}

/// Downloads and verifies the update, then closes the camera session, installs and restarts.
/// Progress goes out as `desktop-update-progress` events, at most every 256 KiB.
#[tauri::command]
async fn install_native_update(app: tauri::AppHandle) -> Result<(), String> {
    install_update(app, false).await
}

/// The install behind the Settings button (`auto` false) and automatic updates (`auto` true).
/// An automatic update checks that it can finish on its own before downloading, checks again
/// that nothing started using the camera meanwhile, and reopens the app as it was.
async fn install_update(app: tauri::AppHandle, auto: bool) -> Result<(), String> {
    if UPDATE_INSTALLING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("An update is already being installed.".into());
    }
    struct Unlock;
    impl Drop for Unlock {
        fn drop(&mut self) {
            UPDATE_INSTALLING.store(false, Ordering::SeqCst);
        }
    }
    let _unlock = Unlock;
    if auto {
        auto_update::can_install_unattended(&app)?;
    }

    let exit_app = app.clone();
    let updater = app
        .updater_builder()
        .timeout(UPDATE_FEED_TIMEOUT)
        .on_before_exit(move || {
            // Windows: the installer is about to replace TruongStream.exe.
            exit_app.state::<Arc<AppState>>().shutdown_camera();
            exit_app.cleanup_before_exit();
        })
        .build()
        .map_err(|e| e.to_string())?;
    let update = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "No update is available.".to_string())?;

    // Download (and verify) first, so a failed download leaves the camera running.
    let sent = Arc::new(AtomicU64::new(0));
    let downloaded = Arc::new(AtomicU64::new(0));
    let progress_app = app.clone();
    let (dl, last) = (Arc::clone(&downloaded), Arc::clone(&sent));
    let bytes = update
        .download(
            move |chunk, total| {
                let now = dl.fetch_add(chunk as u64, Ordering::Relaxed) + chunk as u64;
                if now.saturating_sub(last.load(Ordering::Relaxed)) >= 256 * 1024
                    || total.is_some_and(|t| now >= t)
                {
                    last.store(now, Ordering::Relaxed);
                    let _ = progress_app.emit(
                        "desktop-update-progress",
                        serde_json::json!({ "downloaded": now, "total": total }),
                    );
                }
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;

    let hidden = if auto {
        // Another app may have started using the camera during the download.
        let blocker = match app.try_state::<Arc<auto_update::AutoUpdater>>() {
            Some(au) => au.blocker(&app).await,
            None => None,
        };
        if let Some(reason) = blocker {
            return Err(format!("{}{reason}", auto_update::BUSY_ERROR_PREFIX));
        }
        Some(auto_update::AutoUpdater::relaunch_hidden(&app))
    } else {
        None
    };

    // Stop live view and close the PTP USB session before the app binary is replaced.
    let camera = Arc::clone(app.state::<Arc<AppState>>().inner());
    tokio::task::spawn_blocking(move || camera.shutdown_camera())
        .await
        .map_err(|e| e.to_string())?;
    // The copy that starts after the install comes to the front, or opens as it was after an
    // automatic update.
    post_update::mark(&app, hidden);
    if let Err(e) = update.install(bytes) {
        post_update::clear(&app);
        return Err(e.to_string());
    }
    relaunch_after_update(&app, hidden.is_some());
}

/// What an automatic update must not cut short: another app using the virtual camera or the
/// feed (a video call or a recording), or the camera's live view open in the window.
async fn stream_busy_reason(app: tauri::AppHandle) -> Option<String> {
    let state = Arc::clone(app.try_state::<Arc<AppState>>()?.inner());
    if state.consumer_count() > 0 {
        return Some("Another app is using the camera".into());
    }
    let live = !window_hidden(&app)
        && !state.sensor_sleeping.load(Ordering::Relaxed)
        && state.worker_streaming();
    live.then(|| "The camera's live view is open".into())
}

/// What quitting would stop, for the "Quit anyway?" question: an app using the virtual camera
/// or the OBS feed, or an update being installed. An open live view on its own doesn't count.
fn quit_busy_reason(app: &tauri::AppHandle) -> Option<String> {
    if UPDATE_INSTALLING.load(Ordering::SeqCst) {
        return Some("An update is being installed".into());
    }
    let state = app.try_state::<Arc<AppState>>()?;
    state.virtual_cam.poll_consumers();
    match state.consumer_count() {
        0 => None,
        1 => Some("An app is using the camera".into()),
        n => Some(format!("{n} apps are using the camera")),
    }
}

fn window_hidden(handle: &tauri::AppHandle) -> bool {
    handle
        .get_webview_window("main")
        .is_some_and(|w| !w.is_visible().unwrap_or(true) || w.is_minimized().unwrap_or(false))
}

fn spawn_frame_pipeline(state: Arc<AppState>, handle: tauri::AppHandle) {
    let spawned = std::thread::Builder::new()
        .name("truongstream-frames".into())
        .spawn(move || {
            let mut last_warn: Option<Instant> = None;
            let mut last_sleep_check = Instant::now();
            let mut idle_since: Option<Instant> = None;
            loop {
                match state.process_next_frame() {
                    Ok(true) => {}
                    Ok(false) => {
                        // Check often while frames flow, rarely while the camera sleeps.
                        let idle = if state.ring_buffer.lock().is_some()
                            && !state.sensor_sleeping.load(Ordering::Relaxed)
                        {
                            Duration::from_millis(4)
                        } else {
                            Duration::from_millis(100)
                        };
                        std::thread::sleep(idle);
                    }
                    Err(err) => {
                        if last_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                            warn!(error = %err, "failed to process camera frame");
                            last_warn = Some(Instant::now());
                        }
                        std::thread::sleep(Duration::from_millis(4));
                    }
                }
                if last_sleep_check.elapsed() >= Duration::from_secs(1) {
                    last_sleep_check = Instant::now();
                    if state.session.lock().is_some() {
                        state.update_auto_sleep(window_hidden(&handle), &mut idle_since);
                    } else {
                        state.virtual_cam.poll_consumers();
                        idle_since = None;
                    }
                    if let Some(tray) = handle.try_state::<Arc<tray::TrayStatus>>() {
                        tray.refresh(&state);
                    }
                }
            }
        });
    if let Err(err) = spawned {
        warn!(error = %err, "could not start the frame processing thread");
    }
}

fn spawn_mjpeg_server(state: Arc<AppState>) {
    tauri::async_runtime::spawn(async move {
        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:49210").await else {
            return;
        };
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                continue;
            };
            let app = Arc::clone(&state);
            tauri::async_runtime::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut req_buf = [0u8; 4096];
                let mut n = 0;
                let read_headers = async {
                    while n < req_buf.len() {
                        match socket.read(&mut req_buf[n..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => n += read,
                        }
                        if req_buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                };
                if tokio::time::timeout(Duration::from_secs(5), read_headers)
                    .await
                    .is_err()
                {
                    return;
                }
                let req = std::str::from_utf8(&req_buf[..n]).unwrap_or("");
                // Only answer requests addressed to this machine by name, so a web page
                // can't reach the camera feed through a domain that resolves to 127.0.0.1.
                if !is_local_host_header(req) {
                    let _ = socket
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                if req.starts_with("GET /frame.jpg") {
                    let jpg = app.mjpeg_out.latest();
                    if jpg.is_empty() {
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\r\n",
                        jpg.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&jpg).await;
                    return;
                }

                struct ConsumerGuard {
                    count: Arc<AtomicU32>,
                    sink: PlatformVirtualCamSink,
                }
                impl Drop for ConsumerGuard {
                    fn drop(&mut self) {
                        let prev = self.count.fetch_sub(1, Ordering::Relaxed);
                        self.sink.set_consumer_count(prev.saturating_sub(1));
                    }
                }
                let prev = app.mjpeg_clients.fetch_add(1, Ordering::Relaxed);
                app.virtual_cam.set_consumer_count(prev + 1);
                let _guard = ConsumerGuard {
                    count: Arc::clone(&app.mjpeg_clients),
                    sink: app.virtual_cam.clone(),
                };

                let hdr = b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\nCache-Control: no-store\r\n\r\n";
                if socket.write_all(hdr).await.is_err() {
                    return;
                }

                let mut rx = app.mjpeg_out.subscribe();
                loop {
                    let jpg = app.mjpeg_out.latest();
                    if !jpg.is_empty() {
                        let part = format!(
                            "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                            jpg.len()
                        );
                        if socket.write_all(part.as_bytes()).await.is_err()
                            || socket.write_all(&jpg).await.is_err()
                            || socket.write_all(b"\r\n").await.is_err()
                        {
                            break;
                        }
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

/// True when the request's Host header names this machine (127.0.0.1 or localhost).
fn is_local_host_header(req: &str) -> bool {
    req.lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("host")
                .then(|| value.trim())
        })
        .is_some_and(|host| {
            let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
            name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
        })
}

/// Restarts TruongStream after installing an update without spawning a duplicate macOS Dock icon.
/// `background` (an automatic update) starts the new copy without bringing it to the front.
fn relaunch_after_update(app: &tauri::AppHandle, background: bool) -> ! {
    #[cfg(not(target_os = "macos"))]
    let _ = background;
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = tauri::process::current_binary(&app.env()) {
            if let Some(bundle_root) = macos_app_bundle_root(&exe) {
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                let pid = std::process::id().to_string();
                let script = "pid=\"$1\"; app=\"$2\"; i=0; \
                              while [ \"$i\" -lt 200 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                sleep 0.05; i=$((i + 1)); \
                              done; \
                              /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f \"$app\" >/dev/null 2>&1 || true; \
                              if [ \"$3\" = 1 ]; then /usr/bin/open -g \"$app\"; else /usr/bin/open \"$app\"; fi";
                let spawned = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("--")
                    .arg(&pid)
                    .arg(&bundle_root)
                    .arg(if background { "1" } else { "0" })
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn();
                if spawned.is_ok() {
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
            }
        }
    }

    app.restart();
}

#[cfg(target_os = "macos")]
fn macos_app_bundle_root(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::ffi::OsStr;
    use std::path::Component;

    let macos_dir = exe.parent()?;
    if macos_dir.components().next_back() != Some(Component::Normal(OsStr::new("MacOS"))) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.components().next_back() != Some(Component::Normal(OsStr::new("Contents"))) {
        return None;
    }
    let bundle_root = contents_dir.parent()?;
    if bundle_root.extension() != Some(OsStr::new("app")) {
        return None;
    }
    Some(bundle_root.to_path_buf())
}

/// What the main window keeps between launches: size, position, maximized and full screen.
pub(crate) const WINDOW_STATE: tauri_plugin_window_state::StateFlags =
    tauri_plugin_window_state::StateFlags::SIZE
        .union(tauri_plugin_window_state::StateFlags::POSITION)
        .union(tauri_plugin_window_state::StateFlags::MAXIMIZED)
        .union(tauri_plugin_window_state::StateFlags::FULLSCREEN);

/// Where TruongLauncher and the updater look for the automatic-update choice.
const AUTO_UPDATE_FILE: &str = "auto_update.json";

/// 1.0.121 moved the automatic-update choice to `data/auto_update.json`; the shared layout
/// keeps it in the folder root, where TruongLauncher reads it. Moves it there once.
fn move_auto_update_to_root(root: &Path) {
    let misplaced = root.join("data").join(AUTO_UPDATE_FILE);
    let target = root.join(AUTO_UPDATE_FILE);
    if misplaced.is_file() && !target.exists() {
        if let Err(err) = std::fs::rename(&misplaced, &target) {
            warn!(error = %err, "could not move the automatic-update choice");
        }
    } else if misplaced.is_file() {
        let _ = std::fs::remove_file(&misplaced);
    }
}

pub fn run() {
    // TruongStream's own folder: settings.json, data/, cache/ and logs/errors.log (errors only).
    let home = data_home::Home::for_app("TruongStream");
    let error_log = error_log::ErrorLog::open(home.logs());
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        use tracing_subscriber::Layer;
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer().with_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                ),
            )
            .with(error_log::layer(Arc::clone(&error_log)))
            .init();
    }
    error_log::install_panic_hook(Arc::clone(&error_log));

    let app = tauri::Builder::default()
        // Must be the first plugin: a second launch focuses the open window and exits before it
        // touches the camera, the feed server port or the virtual camera.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(WINDOW_STATE)
                .with_filter(|label| label == "main")
                .build(),
        )
        .setup(move |app| {
            // The one-time move to the TruongStream folder, before anything reads its files.
            // Earlier versions kept the automatic-update choice in Tauri's local identifier
            // folder; the theme and last version are read from their old files by
            // settings_file.rs and about.rs, and the look and output choices come over from the
            // web view's storage in the window (main.tsx).
            let old_local = app.path().app_local_data_dir().ok();
            let mut items = Vec::new();
            if let Some(old) = &old_local {
                items.push(data_home::Item::copy(
                    "auto_update",
                    old.join("auto_update.json"),
                    AUTO_UPDATE_FILE,
                ));
            }
            let outcome = data_home::migrate(&home, &items);
            if outcome.current {
                move_auto_update_to_root(&home.root);
            }
            if let Err(err) = home.ensure_dirs() {
                error!(error = %err, "could not create the TruongStream folder");
            }
            data_home::prune_backups(&home);
            if let Some(err) = &outcome.error {
                error_log.write("data_home", err);
            }
            let settings = settings_file::Settings::load(home.settings_file());
            settings_file::import_theme_txt(&settings, app.handle());
            app.manage(settings);
            app.manage(Arc::clone(&error_log));
            app.manage(data_home::DataFolder(home.root.clone()));
            app.manage(Arc::new(
                quit::QuitGuard::new(tray::quit)
                    .busy_when(|app| async move { quit_busy_reason(&app) }),
            ));
            #[cfg(target_os = "macos")]
            if let Err(err) = quit::install_mac_menu(app.handle()) {
                warn!(error = %err, "could not add the Quit menu item");
            }
            // TruongLauncher reads the automatic-update choice from the folder root.
            let auto_update_dir = if old_local.is_some() {
                outcome.path("auto_update").parent().map(Path::to_path_buf)
            } else {
                None
            };

            // The window starts hidden (tauri.conf.json) and is shown below, so an automatic
            // update that ran while TruongStream sat in the tray can leave it there.
            let relaunch = post_update::take(app.handle());
            // Built here, after the single-instance check, so a second launch never opens the
            // GPU pipeline or the virtual camera sink.
            // USB cameras open through Windows' own driver when WinUSB isn't installed.
            #[cfg(target_os = "windows")]
            truongstream_windows::ensure_wpd_transport_registered();
            app.manage(Arc::new(AppState::default()));
            let has_tray = match tray::setup_system_tray(app.handle()) {
                Ok(()) => true,
                Err(err) => {
                    warn!(error = %err, "could not add the tray icon");
                    false
                }
            };
            if let Some(window) = app.get_webview_window("main") {
                match relaunch {
                    // Stay in the tray, as before the automatic update.
                    Some(post_update::Relaunch::Hidden) if has_tray => {}
                    // After an automatic update, show the window without taking focus.
                    Some(post_update::Relaunch::Background) => {
                        let _ = window.show();
                    }
                    // After an update the user started, bring the window to the front: macOS
                    // may start the new copy behind other apps.
                    Some(_) => {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                    None => {
                        let _ = window.show();
                    }
                }
            }
            let auto_updater = auto_update::AutoUpdater::load(
                &auto_update_dir.unwrap_or_else(|| home.root.clone()),
            );
            app.manage(Arc::clone(&auto_updater));
            auto_update::start(
                app.handle(),
                auto_updater,
                auto_update::busy_check(stream_busy_reason),
                auto_update::installer(|app| install_update(app, true)),
            );
            // Closing the window hides it; the camera, the feed and the virtual camera keep
            // running until Quit in the tray (Windows) or menu bar (macOS). Without a tray icon
            // there'd be no way back, so closing quits as before.
            if let Some(window) = app.get_webview_window("main").filter(|_| has_tray) {
                let main_win = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        if !main_win.is_fullscreen().unwrap_or(false) {
                            let _ = tauri_plugin_window_state::AppHandleExt::save_window_state(
                                main_win.app_handle(),
                                WINDOW_STATE,
                            );
                        }
                        #[cfg(target_os = "macos")]
                        if main_win.is_fullscreen().unwrap_or(false) {
                            let _ = main_win.set_fullscreen(false);
                            // Leave the full-screen Space before hiding, or macOS shows an empty one.
                            let win_later = main_win.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_millis(650));
                                let _ = win_later.hide();
                            });
                            return;
                        }
                        let _ = main_win.hide();
                    }
                });
            }
            let st = app.state::<Arc<AppState>>();
            // Once set up, the Windows virtual camera is there for Zoom or Teams whenever
            // TruongStream runs, with or without a camera connected.
            #[cfg(target_os = "windows")]
            {
                let state = Arc::clone(&st);
                std::thread::spawn(move || {
                    if let Err(reason) = state.virtual_cam.ensure_started() {
                        tracing::debug!(%reason, "Windows virtual camera not started at launch");
                    }
                });
            }
            spawn_mjpeg_server(Arc::clone(&st));
            spawn_frame_pipeline(Arc::clone(&st), app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            settings_file::get_theme,
            settings_file::set_theme,
            settings_file::settings_all,
            settings_file::settings_set,
            error_log::log_error,
            error_log::recent_errors,
            quit::request_quit,
            custom_lut::load_custom_lut,
            custom_lut::save_custom_lut,
            about::about_info,
            about::open_data_folder,
            about::open_release_notes,
            about::take_version_change,
            list_cameras,
            connect_camera,
            disconnect_camera,
            start_stream,
            stop_stream,
            get_latest_frame,
            set_camera_property,
            trigger_autofocus,
            drive_focus,
            set_lut_config,
            set_lut_settings,
            set_split_preview,
            set_system_config,
            get_telemetry,
            get_tray_status,
            show_main_window_cmd,
            quit_app_cmd,
            set_hdmi_input,
            activate_camera_extension,
            update_feed_status,
            check_update_feed,
            install_native_update,
            auto_update::get_auto_update,
            auto_update::set_auto_update,
            auto_update::set_auto_update_busy,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build TruongStream Tauri app");

    app.run(|app_handle, event| match event {
        RunEvent::Exit | RunEvent::ExitRequested { .. } => {
            if let Some(state) = app_handle.try_state::<Arc<AppState>>() {
                state.shutdown_camera();
                #[cfg(target_os = "windows")]
                state.virtual_cam.shutdown();
            }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } => tray::show_main_window(app_handle),
        _ => {}
    });
}

#[cfg(test)]
mod auto_update_location_tests {
    use super::*;

    #[test]
    fn moves_the_misplaced_choice_to_the_folder_root_once() {
        let root = std::env::temp_dir().join(format!("ts-au-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(
            root.join("data").join(AUTO_UPDATE_FILE),
            b"{\"enabled\":false}",
        )
        .unwrap();
        move_auto_update_to_root(&root);
        assert_eq!(
            std::fs::read(root.join(AUTO_UPDATE_FILE)).unwrap(),
            b"{\"enabled\":false}"
        );
        assert!(!root.join("data").join(AUTO_UPDATE_FILE).exists());
        move_auto_update_to_root(&root);
        assert!(root.join(AUTO_UPDATE_FILE).is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_server_only_answers_local_host_names() {
        let req = |host: &str| format!("GET /stream.mjpeg HTTP/1.1\r\nHost: {host}\r\n\r\n");
        assert!(is_local_host_header(&req("127.0.0.1:49210")));
        assert!(is_local_host_header(&req("localhost:49210")));
        assert!(is_local_host_header(&req("LOCALHOST")));
        assert!(!is_local_host_header(&req("evil.example:49210")));
        assert!(!is_local_host_header(&req("127.0.0.1.evil.example:49210")));
        assert!(!is_local_host_header("GET /stream.mjpeg HTTP/1.0\r\n\r\n"));
    }

    #[test]
    fn default_app_state_exposes_neutral_lut_and_1080p_config() {
        let state = AppState::default();
        assert_eq!(state.active_lut_summary.read().title, "Neutral (Bypass)");
        assert_eq!(state.system_config.read().resolution, "1080p");
        assert_eq!(state.system_config.read().fps_cap, 60);
    }

    #[test]
    fn packed_frames_carry_meta_and_both_jpegs() {
        let preview = PreviewFrame {
            sequence: 3,
            graded_jpeg: Arc::new(vec![0xFF, 0xD8, 1]),
            ungraded_jpeg: Some(vec![0xFF, 0xD8, 2, 2]),
            width: 1920,
            height: 1080,
            source_width: 3840,
            source_height: 2160,
            latency_ms: 20.0,
            fps: 30.0,
        };
        let bytes = pack_frame(&preview, None);
        let meta_len = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        let meta: serde_json::Value = serde_json::from_slice(&bytes[4..4 + meta_len]).unwrap();
        assert_eq!(meta["gradedLen"], 3);
        assert_eq!(meta["ungradedLen"], 4);
        assert_eq!(meta["sequence"], 3);
        assert!(meta["capabilities"].is_null());
        assert_eq!(&bytes[4 + meta_len..], &[0xFF, 0xD8, 1, 0xFF, 0xD8, 2, 2]);
    }

    #[test]
    fn frames_are_processed_without_the_ui_asking() {
        let state = AppState::default();
        let ring = Arc::new(MailboxRingBuffer::new(2));
        *state.ring_buffer.lock() = Some(Arc::clone(&ring));

        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
            .encode(&[90u8; 64 * 48 * 3], 64, 48, image::ExtendedColorType::Rgb8)
            .unwrap();
        ring.push(LiveViewFrame {
            jpeg_bytes: jpeg,
            raw_pixels: Vec::new(),
            pixel_format: FramePixelFormat::Jpeg,
            sequence: 7,
            timestamp_us: 1,
            width: 64,
            height: 48,
            usb_transfer_ms: 1.0,
        });

        assert!(state.process_next_frame().unwrap());
        assert!(!state.process_next_frame().unwrap());
        let preview = state.latest_preview.lock().clone().expect("preview stored");
        assert_eq!(preview.sequence, 7);
        assert!(preview.graded_jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(state.mjpeg_out.latest().starts_with(&[0xFF, 0xD8]));

        state.shutdown_camera();
        assert!(state.latest_preview.lock().is_none());
        assert!(state.mjpeg_out.latest().is_empty());
        assert_eq!(state.ui_sequence.load(Ordering::Relaxed), u64::MAX);
    }
}
