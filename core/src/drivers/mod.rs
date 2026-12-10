pub mod canon;
pub mod fujifilm;
pub mod hdmi;
pub mod nikon;
#[cfg(test)]
pub mod simulator;
pub mod sony;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use rusb::{GlobalContext, UsbContext};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::ptp::USB_CLASS_PTP;
use crate::ring_buffer::MailboxRingBuffer;

/// Supported camera manufacturers and capture inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CameraBrand {
    Canon,
    Sony,
    Nikon,
    Fujifilm,
    Hdmi,
}

impl CameraBrand {
    pub fn from_vendor_id(vendor_id: u16) -> Option<Self> {
        match vendor_id {
            0x04A9 => Some(Self::Canon),
            0x054C => Some(Self::Sony),
            0x04B0 => Some(Self::Nikon),
            0x04CB => Some(Self::Fujifilm),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Canon => "Canon",
            Self::Sony => "Sony",
            Self::Nikon => "Nikon",
            Self::Fujifilm => "Fujifilm",
            Self::Hdmi => "HDMI Capture",
        }
    }
}

/// Camera enumerated over USB prior to opening an exclusive PTP session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredCamera {
    pub id: String,
    pub brand: CameraBrand,
    pub vendor_id: u16,
    pub product_id: u16,
    pub model_name: String,
    pub serial_number: String,
    pub usb_speed_mbps: u32,
}

/// Standardized camera properties exposed to the UI and IPC layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraPropertyId {
    ShutterSpeed,
    Aperture,
    Iso,
    ExposureCompensation,
    WhiteBalanceMode,
    ColorTemperatureKelvin,
    FocusMode,
    FocusArea,
    FilmSimulation,
}

/// A single raw vendor property value paired with its human-readable label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyValue {
    pub raw: u32,
    pub label: String,
}

/// Dynamic property descriptor populated from the connected body & lens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyDescriptor {
    pub id: CameraPropertyId,
    pub raw_code: u32,
    pub current: PropertyValue,
    pub writable: bool,
    pub allowed_values: Vec<PropertyValue>,
}

/// Runtime capabilities discovered from the connected camera after `connect()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraCapabilities {
    pub brand: CameraBrand,
    pub camera_model: String,
    pub lens_model: String,
    pub firmware_version: String,
    pub serial_number: String,
    pub battery_percent: Option<u8>,
    pub exposure_mode: String,
    pub manual_mode_active: bool,
    pub properties: HashMap<CameraPropertyId, PropertyDescriptor>,
    pub supports_autofocus: bool,
    pub supports_touch_autofocus: bool,
    pub supports_manual_focus_drive: bool,
}

/// Pixel layout of an incoming camera or HDMI capture frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FramePixelFormat {
    #[default]
    Jpeg,
    Bgra8,
    Nv12,
    Yuy2,
}

/// Live View frame captured from either USB PTP (MJPEG) or uncompressed HDMI (`BGRA8`/`NV12`/`YUY2`).
#[derive(Debug, Clone)]
pub struct LiveViewFrame {
    pub jpeg_bytes: Vec<u8>,
    pub raw_pixels: Vec<u8>,
    pub pixel_format: FramePixelFormat,
    pub sequence: u64,
    pub timestamp_us: u64,
    pub width: u32,
    pub height: u32,
    pub usb_transfer_ms: f32,
}

/// Unified asynchronous/worker-friendly camera driver trait implemented by every vendor adapter.
pub trait CameraDriver: Send {
    fn brand(&self) -> CameraBrand;
    fn connect(&mut self) -> anyhow::Result<CameraCapabilities>;
    fn start_live_view(&mut self) -> anyhow::Result<()>;
    fn stop_live_view(&mut self) -> anyhow::Result<()>;
    fn next_frame(&mut self) -> anyhow::Result<LiveViewFrame>;
    fn set_property(&mut self, prop: CameraPropertyId, raw_value: u32) -> anyhow::Result<()>;
    fn poll_events(&mut self) -> anyhow::Result<Vec<(CameraPropertyId, PropertyDescriptor)>>;
    fn trigger_autofocus(&mut self, norm_x: Option<f32>, norm_y: Option<f32>)
        -> anyhow::Result<()>;
    fn drive_manual_focus(&mut self, step: i32) -> anyhow::Result<()>;
    fn set_capture_format(&mut self, _width: u32, _height: u32, _fps: u32) -> anyhow::Result<()> {
        Ok(())
    }
    fn capabilities(&self) -> &CameraCapabilities;
    fn disconnect(&mut self) -> anyhow::Result<()>;
}

/// Enumerates connected USB cameras from Canon, Sony, Nikon, and Fujifilm that expose a PTP interface.
pub fn discover_usb_cameras() -> anyhow::Result<Vec<DiscoveredCamera>> {
    let devices = GlobalContext::default().devices()?;
    let mut cameras = Vec::new();

    for device in devices.iter() {
        let Ok(desc) = device.device_descriptor() else {
            continue;
        };
        let Some(brand) = CameraBrand::from_vendor_id(desc.vendor_id()) else {
            continue;
        };

        let has_ptp = device
            .active_config_descriptor()
            .or_else(|_| device.config_descriptor(0))
            .map(|cfg| {
                cfg.interfaces()
                    .any(|iface| iface.descriptors().any(|d| d.class_code() == USB_CLASS_PTP))
            })
            .unwrap_or(false);
        if !has_ptp {
            continue;
        }

        let known = known_model_name(desc.vendor_id(), desc.product_id());
        let mut model_name = known
            .map(str::to_string)
            .unwrap_or_else(|| format!("{} Camera", brand.display_name()));
        let mut serial_number = format!(
            "usb-{:04x}-{:04x}-b{}a{}",
            desc.vendor_id(),
            desc.product_id(),
            device.bus_number(),
            device.address()
        );

        if known.is_none() {
            if let Ok(handle) = device.open() {
                if let Ok(product) = handle.read_product_string_ascii(&desc) {
                    let trimmed = product.trim();
                    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("Canon Digital Camera")
                    {
                        model_name = trimmed.to_string();
                    }
                }
                if let Ok(serial) = handle.read_serial_number_string_ascii(&desc) {
                    let trimmed = serial.trim();
                    if !trimmed.is_empty() {
                        serial_number = trimmed.to_string();
                    }
                }
            }
        } else if let Ok(handle) = device.open() {
            if let Ok(serial) = handle.read_serial_number_string_ascii(&desc) {
                let trimmed = serial.trim();
                if !trimmed.is_empty() {
                    serial_number = trimmed.to_string();
                }
            }
        }

        let usb_speed_mbps = match device.speed() {
            rusb::Speed::SuperPlus => 10_000,
            rusb::Speed::Super => 5_000,
            rusb::Speed::High => 480,
            rusb::Speed::Full => 12,
            rusb::Speed::Low => 1,
            _ => 480,
        };

        cameras.push(DiscoveredCamera {
            id: format!(
                "{}:{:04x}:{:04x}:{}",
                brand.display_name().to_lowercase(),
                desc.vendor_id(),
                desc.product_id(),
                serial_number
            ),
            brand,
            vendor_id: desc.vendor_id(),
            product_id: desc.product_id(),
            model_name,
            serial_number,
            usb_speed_mbps,
        });
    }

    cameras.extend(hdmi::discover_hdmi_cameras());
    Ok(cameras)
}

/// Instantiates the appropriate live USB or HDMI [`CameraDriver`] for a [`DiscoveredCamera`].
pub fn open_usb_driver(camera: &DiscoveredCamera) -> anyhow::Result<Box<dyn CameraDriver>> {
    let opened = open_usb_driver_inner(camera);
    if cfg!(windows) && camera.brand != CameraBrand::Hdmi {
        return opened.map_err(windows_usb_driver_hint);
    }
    opened
}

/// Shown on Windows when libusb cannot open a camera that is still on Windows' own driver.
pub const WINDOWS_USB_DRIVER_HINT: &str = "Windows is still using its built-in camera driver, so TruongStream can't open this camera over USB yet. Install the WinUSB driver for the camera with Zadig (see the README), then reconnect. HDMI capture cards are not affected.";

fn windows_usb_driver_hint(err: anyhow::Error) -> anyhow::Error {
    let usb_open_failed = err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<crate::ptp::PtpError>(),
            Some(crate::ptp::PtpError::Usb(_))
        ) || cause.downcast_ref::<rusb::Error>().is_some()
    });
    if usb_open_failed {
        err.context(WINDOWS_USB_DRIVER_HINT)
    } else {
        err
    }
}

fn open_usb_driver_inner(camera: &DiscoveredCamera) -> anyhow::Result<Box<dyn CameraDriver>> {
    let serial = Some(camera.serial_number.as_str());
    match camera.brand {
        CameraBrand::Canon => Ok(Box::new(canon::CanonDriver::open_usb(
            Some(camera.product_id),
            serial,
        )?)),
        CameraBrand::Sony => Ok(Box::new(sony::SonyDriver::open_usb(
            Some(camera.product_id),
            serial,
        )?)),
        CameraBrand::Nikon => Ok(Box::new(nikon::NikonDriver::open_usb(
            Some(camera.product_id),
            serial,
        )?)),
        CameraBrand::Fujifilm => Ok(Box::new(fujifilm::FujifilmDriver::open_usb(
            Some(camera.product_id),
            serial,
        )?)),
        CameraBrand::Hdmi => Ok(Box::new(hdmi::HdmiDriver::open(camera)?)),
    }
}

fn known_model_name(vendor_id: u16, product_id: u16) -> Option<&'static str> {
    match (vendor_id, product_id) {
        (0x04A9, 0x32F7) => Some("Canon EOS R7"),
        (0x04A9, 0x32DA) => Some("Canon EOS R5"),
        (0x04A9, 0x32EC) => Some("Canon EOS R6 Mark II"),
        (0x04A9, 0x32F8) => Some("Canon EOS R10"),
        (0x04A9, 0x3304) => Some("Canon EOS R8"),
        (0x054C, 0x0DC9) => Some("Sony Alpha 7 IV"),
        (0x054C, 0x0D6E) => Some("Sony Alpha 7S III"),
        (0x04B0, 0x0450) => Some("Nikon Z8"),
        (0x04B0, 0x044C) => Some("Nikon Z9"),
        (0x04CB, 0x02F3) => Some("Fujifilm X-T5"),
        (0x04CB, 0x02EF) => Some("Fujifilm X-H2S"),
        _ => None,
    }
}

/// Locates the first embedded JPEG image (`FF D8 ... FF D9`) inside a vendor Live View payload.
pub fn extract_jpeg_slice(payload: &[u8]) -> Option<&[u8]> {
    let start = payload.windows(2).position(|w| w == [0xFF, 0xD8])?;
    let tail = &payload[start..];
    let end_rel = tail.windows(2).rposition(|w| w == [0xFF, 0xD9])?;
    if end_rel + 2 <= tail.len() && end_rel >= 2 {
        Some(&tail[..end_rel + 2])
    } else {
        None
    }
}

/// Extracts `(width, height)` directly from JPEG SOF0/SOF2 markers without decoding pixels.
pub fn parse_jpeg_dimensions(jpeg: &[u8]) -> (u32, u32) {
    let mut i = 0usize;
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return (0, 0);
    }
    i += 2;
    while i + 3 < jpeg.len() {
        if jpeg[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < jpeg.len() && jpeg[i] == 0xFF {
            i += 1;
        }
        if i >= jpeg.len() {
            break;
        }
        let marker = jpeg[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA || marker == 0x00 {
            break;
        }
        if i + 1 >= jpeg.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([jpeg[i], jpeg[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > jpeg.len() {
            break;
        }
        // SOF0 (0xC0), SOF1 (0xC1), SOF2 (0xC2)
        if matches!(marker, 0xC0..=0xC2) && seg_len >= 7 {
            let height = u16::from_be_bytes([jpeg[i + 3], jpeg[i + 4]]) as u32;
            let width = u16::from_be_bytes([jpeg[i + 5], jpeg[i + 6]]) as u32;
            return (width, height);
        }
        i += seg_len;
    }
    (0, 0)
}

pub(crate) fn unix_timestamp_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

type HdmiTarget = Option<(String, u32, u32, u32)>;

enum WorkerCommand {
    SetLiveView(bool, mpsc::Sender<anyhow::Result<()>>),
    SetProperty(
        CameraPropertyId,
        u32,
        mpsc::Sender<anyhow::Result<CameraCapabilities>>,
    ),
    TriggerAutofocus(Option<f32>, Option<f32>, mpsc::Sender<anyhow::Result<()>>),
    DriveManualFocus(i32, mpsc::Sender<anyhow::Result<()>>),
    SetHdmiOverride(
        Option<String>,
        u32,
        u32,
        u32,
        mpsc::Sender<anyhow::Result<()>>,
    ),
    Shutdown(mpsc::Sender<()>),
}

/// Dedicated single-threaded half-duplex USB session worker for one connected camera.
///
/// Enforces PTP half-duplex serialization by executing `next_frame()`, `poll_events()`,
/// and UI-originated `set_property()` commands on the same thread, forwarding captured
/// frames into a lock-free [`MailboxRingBuffer`] and closing the session cleanly on drop.
pub struct CameraSessionWorker {
    tx: mpsc::Sender<WorkerCommand>,
    capabilities: Arc<RwLock<CameraCapabilities>>,
    ring_buffer: Arc<MailboxRingBuffer<LiveViewFrame>>,
    streaming: Arc<AtomicBool>,
    fps_cap: Arc<AtomicU32>,
    stream_error: Arc<RwLock<Option<String>>>,
    join_handle: Option<JoinHandle<()>>,
}

/// How long Live View may fail without a single good frame before the worker gives up,
/// so an unplugged or powered-off camera shows an error instead of a frozen picture.
const LIVE_VIEW_FAILURE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(5)
};

/// Shown when Live View stops because the camera stopped answering.
pub const CAMERA_STOPPED_MESSAGE: &str = "The camera stopped sending video. Check that it is still plugged in, switched on and charged, then reconnect it.";

impl CameraSessionWorker {
    /// Connects to `driver`, launches the dedicated USB worker thread, and returns its handle.
    pub fn start(
        mut driver: Box<dyn CameraDriver>,
        ring_buffer: Arc<MailboxRingBuffer<LiveViewFrame>>,
    ) -> anyhow::Result<Self> {
        let initial_caps = driver.connect()?;
        let capabilities = Arc::new(RwLock::new(initial_caps));
        let caps_clone = Arc::clone(&capabilities);
        let ring_clone = Arc::clone(&ring_buffer);
        let streaming = Arc::new(AtomicBool::new(false));
        let streaming_clone = Arc::clone(&streaming);
        let fps_cap = Arc::new(AtomicU32::new(60));
        let fps_cap_clone = Arc::clone(&fps_cap);
        let stream_error = Arc::new(RwLock::new(None));
        let stream_error_clone = Arc::clone(&stream_error);
        let (tx, rx) = mpsc::channel::<WorkerCommand>();

        let join_handle = thread::Builder::new()
            .name(format!(
                "truongstream-usb-{}",
                driver.brand().display_name().to_lowercase()
            ))
            .spawn(move || {
                Self::run_loop(
                    driver,
                    rx,
                    caps_clone,
                    ring_clone,
                    streaming_clone,
                    fps_cap_clone,
                    stream_error_clone,
                );
            })?;

        Ok(Self {
            tx,
            capabilities,
            ring_buffer,
            streaming,
            fps_cap,
            stream_error,
            join_handle: Some(join_handle),
        })
    }

    fn run_loop(
        mut driver: Box<dyn CameraDriver>,
        rx: mpsc::Receiver<WorkerCommand>,
        capabilities: Arc<RwLock<CameraCapabilities>>,
        ring_buffer: Arc<MailboxRingBuffer<LiveViewFrame>>,
        streaming: Arc<AtomicBool>,
        fps_cap: Arc<AtomicU32>,
        stream_error: Arc<RwLock<Option<String>>>,
    ) {
        let mut live_view_active = false;
        let mut was_live_view_active = false;
        let mut failing_since: Option<Instant> = None;
        let mut last_event_poll = Instant::now();
        let mut hdmi_target: HdmiTarget = None;
        let mut hdmi_stream: Option<Box<dyn hdmi::HdmiCaptureStream>> = None;

        loop {
            if live_view_active && !was_live_view_active {
                *stream_error.write() = None;
            }
            if !live_view_active {
                failing_since = None;
            }
            was_live_view_active = live_view_active;

            // Drain all pending control commands before polling the next Live View frame.
            while let Ok(cmd) = rx.try_recv() {
                if Self::handle_command(
                    cmd,
                    &mut *driver,
                    &mut live_view_active,
                    &mut hdmi_target,
                    &mut hdmi_stream,
                    &capabilities,
                    &streaming,
                ) {
                    return;
                }
            }

            if live_view_active {
                let frame_start = Instant::now();
                let frame_result = if let Some(ref mut stream) = hdmi_stream {
                    stream.next_uncompressed_frame()
                } else {
                    driver.next_frame()
                };
                match frame_result {
                    Ok(frame) => {
                        failing_since = None;
                        ring_buffer.push(frame);
                    }
                    Err(err) => {
                        debug!(?err, "live view frame poll transient error");
                        let since = *failing_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= LIVE_VIEW_FAILURE_TIMEOUT {
                            warn!(?err, "live view failed for too long; stopping stream");
                            if let Some(mut stream) = hdmi_stream.take() {
                                stream.stop();
                            }
                            let _ = driver.stop_live_view();
                            live_view_active = false;
                            streaming.store(false, Ordering::Relaxed);
                            *stream_error.write() = Some(CAMERA_STOPPED_MESSAGE.to_string());
                            continue;
                        }
                        thread::sleep(Duration::from_millis(8));
                    }
                }

                if last_event_poll.elapsed() >= Duration::from_millis(250) {
                    if let Ok(updates) = driver.poll_events() {
                        if !updates.is_empty() {
                            *capabilities.write() = driver.capabilities().clone();
                        }
                    }
                    last_event_poll = Instant::now();
                }

                let cap = fps_cap.load(Ordering::Relaxed).clamp(15, 60);
                let min_interval = Duration::from_secs_f32(1.0 / cap as f32);
                while let Some(rem) = min_interval.checked_sub(frame_start.elapsed()) {
                    if rem.is_zero() {
                        break;
                    }
                    match rx.recv_timeout(rem) {
                        Ok(cmd) => {
                            if Self::handle_command(
                                cmd,
                                &mut *driver,
                                &mut live_view_active,
                                &mut hdmi_target,
                                &mut hdmi_stream,
                                &capabilities,
                                &streaming,
                            ) {
                                return;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            if let Some(mut stream) = hdmi_stream.take() {
                                stream.stop();
                            }
                            let _ = driver.disconnect();
                            return;
                        }
                    }
                }
            } else {
                // Idle standby: block briefly for commands while polling physical dial events at 4 Hz.
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(cmd) => {
                        if Self::handle_command(
                            cmd,
                            &mut *driver,
                            &mut live_view_active,
                            &mut hdmi_target,
                            &mut hdmi_stream,
                            &capabilities,
                            &streaming,
                        ) {
                            return;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Ok(updates) = driver.poll_events() {
                            if !updates.is_empty() {
                                *capabilities.write() = driver.capabilities().clone();
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if let Some(mut stream) = hdmi_stream.take() {
                            stream.stop();
                        }
                        let _ = driver.disconnect();
                        return;
                    }
                }
            }
        }
    }

    fn handle_command(
        cmd: WorkerCommand,
        driver: &mut dyn CameraDriver,
        live_view_active: &mut bool,
        hdmi_target: &mut HdmiTarget,
        hdmi_stream: &mut Option<Box<dyn hdmi::HdmiCaptureStream>>,
        capabilities: &RwLock<CameraCapabilities>,
        streaming: &AtomicBool,
    ) -> bool {
        match cmd {
            WorkerCommand::SetLiveView(enable, reply) => {
                let res = if enable && !*live_view_active {
                    let driver_res = driver.start_live_view();
                    match driver_res {
                        Ok(()) => {
                            let hdmi_res = if let Some((ref dev_id, w, h, f)) = *hdmi_target {
                                if hdmi_stream.is_none() {
                                    hdmi::open_hdmi_stream(dev_id, w, h, f).map(|s| {
                                        *hdmi_stream = Some(s);
                                    })
                                } else {
                                    Ok(())
                                }
                            } else {
                                Ok(())
                            };
                            if hdmi_res.is_ok() {
                                *live_view_active = true;
                                streaming.store(true, Ordering::Relaxed);
                            }
                            hdmi_res
                        }
                        Err(err) => Err(err),
                    }
                } else if !enable && *live_view_active {
                    if let Some(mut stream) = hdmi_stream.take() {
                        stream.stop();
                    }
                    driver.stop_live_view().inspect(|()| {
                        *live_view_active = false;
                        streaming.store(false, Ordering::Relaxed);
                    })
                } else {
                    Ok(())
                };
                let _ = reply.send(res);
                false
            }
            WorkerCommand::SetProperty(prop, raw_val, reply) => {
                let res = driver.set_property(prop, raw_val).map(|()| {
                    let _ = driver.poll_events();
                    driver.capabilities().clone()
                });
                if let Ok(ref updated) = res {
                    *capabilities.write() = updated.clone();
                }
                let _ = reply.send(res);
                false
            }
            WorkerCommand::TriggerAutofocus(x, y, reply) => {
                let res = driver.trigger_autofocus(x, y);
                if res.is_ok() {
                    *capabilities.write() = driver.capabilities().clone();
                }
                let _ = reply.send(res);
                false
            }
            WorkerCommand::DriveManualFocus(step, reply) => {
                let _ = reply.send(driver.drive_manual_focus(step));
                false
            }
            WorkerCommand::SetHdmiOverride(opt_id, width, height, fps, reply) => {
                let res = if driver.brand() == CameraBrand::Hdmi {
                    *hdmi_target = None;
                    if let Some(mut stream) = hdmi_stream.take() {
                        stream.stop();
                    }
                    let r = driver.set_capture_format(width, height, fps);
                    if r.is_ok() {
                        *capabilities.write() = driver.capabilities().clone();
                    }
                    r
                } else if let Some(dev_id) = opt_id {
                    if let Some(mut stream) = hdmi_stream.take() {
                        stream.stop();
                    }
                    *hdmi_target = Some((dev_id.clone(), width, height, fps));
                    if *live_view_active {
                        hdmi::open_hdmi_stream(&dev_id, width, height, fps).map(|s| {
                            *hdmi_stream = Some(s);
                        })
                    } else {
                        Ok(())
                    }
                } else {
                    *hdmi_target = None;
                    if let Some(mut stream) = hdmi_stream.take() {
                        stream.stop();
                    }
                    Ok(())
                };
                let _ = reply.send(res);
                false
            }
            WorkerCommand::Shutdown(reply) => {
                if let Some(mut stream) = hdmi_stream.take() {
                    stream.stop();
                }
                if *live_view_active {
                    if let Err(err) = driver.stop_live_view() {
                        warn!(?err, "failed to stop live view during shutdown");
                    }
                    streaming.store(false, Ordering::Relaxed);
                }
                if let Err(err) = driver.disconnect() {
                    warn!(?err, "failed to close camera session cleanly");
                }
                let _ = reply.send(());
                true
            }
        }
    }

    pub fn capabilities(&self) -> CameraCapabilities {
        self.capabilities.read().clone()
    }

    pub fn ring_buffer(&self) -> &Arc<MailboxRingBuffer<LiveViewFrame>> {
        &self.ring_buffer
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    /// Why Live View stopped by itself, if it did. Cleared when Live View starts again.
    pub fn stream_error(&self) -> Option<String> {
        self.stream_error.read().clone()
    }

    pub fn set_fps_cap(&self, fps_cap: u32) {
        self.fps_cap.store(fps_cap.clamp(15, 60), Ordering::Relaxed);
    }

    pub fn set_hdmi_override(
        &self,
        device_id: Option<String>,
        width: u32,
        height: u32,
        fps: u32,
    ) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx.send(WorkerCommand::SetHdmiOverride(
            device_id, width, height, fps, reply_tx,
        ))?;
        reply_rx.recv()?
    }

    pub fn start_live_view(&self) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx.send(WorkerCommand::SetLiveView(true, reply_tx))?;
        reply_rx.recv()?
    }

    pub fn stop_live_view(&self) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx.send(WorkerCommand::SetLiveView(false, reply_tx))?;
        reply_rx.recv()?
    }

    pub fn set_property(
        &self,
        prop: CameraPropertyId,
        raw_value: u32,
    ) -> anyhow::Result<CameraCapabilities> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCommand::SetProperty(prop, raw_value, reply_tx))?;
        reply_rx.recv()?
    }

    pub fn trigger_autofocus(
        &self,
        norm_x: Option<f32>,
        norm_y: Option<f32>,
    ) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCommand::TriggerAutofocus(norm_x, norm_y, reply_tx))?;
        reply_rx.recv()?
    }

    pub fn drive_manual_focus(&self, step: i32) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCommand::DriveManualFocus(step, reply_tx))?;
        reply_rx.recv()?
    }

    pub fn shutdown(&mut self) {
        if let Some(handle) = self.join_handle.take() {
            let (reply_tx, reply_rx) = mpsc::channel();
            if self.tx.send(WorkerCommand::Shutdown(reply_tx)).is_ok() {
                let _ = reply_rx.recv_timeout(Duration::from_secs(3));
            }
            let _ = handle.join();
            info!("camera session worker stopped cleanly");
        }
    }
}

impl Drop for CameraSessionWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DeadCameraDriver {
        caps: CameraCapabilities,
    }

    impl CameraDriver for DeadCameraDriver {
        fn brand(&self) -> CameraBrand {
            CameraBrand::Canon
        }
        fn connect(&mut self) -> anyhow::Result<CameraCapabilities> {
            Ok(self.caps.clone())
        }
        fn start_live_view(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn stop_live_view(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn next_frame(&mut self) -> anyhow::Result<LiveViewFrame> {
            anyhow::bail!("USB error: no such device")
        }
        fn set_property(&mut self, _prop: CameraPropertyId, _raw: u32) -> anyhow::Result<()> {
            Ok(())
        }
        fn poll_events(&mut self) -> anyhow::Result<Vec<(CameraPropertyId, PropertyDescriptor)>> {
            Ok(Vec::new())
        }
        fn trigger_autofocus(&mut self, _x: Option<f32>, _y: Option<f32>) -> anyhow::Result<()> {
            Ok(())
        }
        fn drive_manual_focus(&mut self, _step: i32) -> anyhow::Result<()> {
            Ok(())
        }
        fn capabilities(&self) -> &CameraCapabilities {
            &self.caps
        }
        fn disconnect(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn live_view_stops_with_error_when_camera_goes_silent() {
        let caps = CameraCapabilities {
            brand: CameraBrand::Canon,
            camera_model: String::from("Test"),
            lens_model: String::new(),
            firmware_version: String::new(),
            serial_number: String::new(),
            battery_percent: None,
            exposure_mode: String::new(),
            manual_mode_active: true,
            properties: HashMap::new(),
            supports_autofocus: false,
            supports_touch_autofocus: false,
            supports_manual_focus_drive: false,
        };
        let ring = Arc::new(MailboxRingBuffer::new(2));
        let mut worker =
            CameraSessionWorker::start(Box::new(DeadCameraDriver { caps }), ring).unwrap();
        worker.start_live_view().unwrap();
        assert!(worker.is_streaming());
        assert!(worker.stream_error().is_none());

        let deadline = Instant::now() + Duration::from_secs(3);
        while worker.is_streaming() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!worker.is_streaming());
        assert_eq!(
            worker.stream_error().as_deref(),
            Some(CAMERA_STOPPED_MESSAGE)
        );

        // Starting again clears the old error until the camera fails again.
        worker.start_live_view().unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(worker.stream_error().is_none());
        worker.shutdown();
    }

    #[test]
    fn windows_hint_wraps_usb_open_failures_only() {
        let usb = anyhow::Error::from(crate::ptp::PtpError::Usb(rusb::Error::NotSupported));
        assert_eq!(
            windows_usb_driver_hint(usb).to_string(),
            WINDOWS_USB_DRIVER_HINT
        );

        let other = anyhow::anyhow!("Sony SDIO_Connect phase 1 failed");
        assert_eq!(
            windows_usb_driver_hint(other).to_string(),
            "Sony SDIO_Connect phase 1 failed"
        );
    }

    #[test]
    fn extracts_embedded_jpeg_and_reads_sof_dimensions() {
        let mut payload = vec![0x00; 16];
        // Minimal valid JPEG SOI + SOF0 (1920x1080) + EOI
        payload.extend_from_slice(&[
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x04, 0x38, 0x07, 0x80, 0x03, 0x01, 0x22,
            0x00, 0xFF, 0xD9,
        ]);
        payload.extend_from_slice(&[0xAA; 8]);

        let jpeg = extract_jpeg_slice(&payload).expect("JPEG slice found");
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        assert_eq!(parse_jpeg_dimensions(jpeg), (1920, 1080));
    }
}
