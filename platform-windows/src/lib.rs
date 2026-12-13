#[cfg(target_os = "windows")]
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Once};
#[cfg(target_os = "windows")]
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "windows")]
use image::ImageFormat;
#[cfg(target_os = "windows")]
use parking_lot::Mutex;
use parking_lot::RwLock;
#[cfg(target_os = "windows")]
use tracing::{debug, warn};
use truongstream_core::drivers::hdmi::{
    register_hdmi_provider, HdmiCaptureProvider, HdmiCaptureStream, HdmiDeviceInfo,
};
use truongstream_core::drivers::{FramePixelFormat, LiveViewFrame};
#[cfg(target_os = "windows")]
use truongstream_core::lut::{encode_rgb_jpeg, PREVIEW_MAX_WIDTH};
use truongstream_core::lut::{
    process_jpeg_with_lut, process_live_frame_with_lut, BuiltinLutPreset, CubeLut,
    LutRenderSettings, ProcessedFrame, VirtualCamStatus,
};

/// Embedded HLSL DirectCompute 3D LUT + BT.709 NV12 shader source.
pub const HLSL_LUT_SHADER_SOURCE: &str = include_str!("../VideoPipeline/LutPipeline.hlsl");

/// Embedded Windows Portable Devices (WPD) C++ pass-through source.
pub const WPD_TRANSPORT_SOURCE: &str = include_str!("../Transport/WpdPtpTransport.cpp");

/// Embedded Windows Media Foundation HDMI capture C++ source.
pub const MF_HDMI_CAPTURE_SOURCE: &str = include_str!("../VideoPipeline/MfHdmiCapture.cpp");

/// Embedded Media Foundation (`MFCreateVirtualCamera`) C++ sink source.
pub const MF_VIRTUAL_CAM_SOURCE: &str = include_str!("../VirtualCamSink/MfVirtualCamSink.cpp");

#[cfg(target_os = "windows")]
mod ffi {
    use std::os::raw::c_char;

    extern "C" {
        pub fn ts_win_pipeline_create(shader_source: *const c_char) -> *mut std::ffi::c_void;
        pub fn ts_win_pipeline_destroy(ptr: *mut std::ffi::c_void);
        pub fn ts_win_pipeline_upload_lut(
            ptr: *mut std::ffi::c_void,
            size: i32,
            rgba32_data: *const f32,
        ) -> bool;
        pub fn ts_win_pipeline_process_bgra(
            ptr: *mut std::ffi::c_void,
            bgra_ptr: *const u8,
            bgra_len: usize,
            src_width: u32,
            src_height: u32,
            target_width: u32,
            target_height: u32,
            intensity: f32,
            mirror_h: bool,
            flip_v: bool,
            crop_zoom: f32,
            dom_min_r: f32,
            dom_min_g: f32,
            dom_min_b: f32,
            dom_max_r: f32,
            dom_max_g: f32,
            dom_max_b: f32,
            want_nv12_bytes: bool,
            want_preview_rgb: bool,
            out_width: *mut u32,
            out_height: *mut u32,
            out_gpu_ms: *mut f32,
            out_y_ptr: *mut *mut u8,
            out_y_len: *mut usize,
            out_uv_ptr: *mut *mut u8,
            out_uv_len: *mut usize,
            out_rgb_ptr: *mut *mut u8,
            out_rgb_len: *mut usize,
        ) -> bool;
        pub fn ts_win_free_buffer(ptr: *mut u8);

        pub fn ts_win_hdmi_list_devices() -> *mut c_char;
        pub fn ts_win_hdmi_open(
            device_id: *const c_char,
            width: u32,
            height: u32,
            fps: u32,
        ) -> *mut std::ffi::c_void;
        pub fn ts_win_hdmi_set_format(
            ptr: *mut std::ffi::c_void,
            width: u32,
            height: u32,
            fps: u32,
        ) -> bool;
        pub fn ts_win_hdmi_read_frame(
            ptr: *mut std::ffi::c_void,
            out_bgra_ptr: *mut *mut u8,
            out_bgra_len: *mut usize,
            out_width: *mut u32,
            out_height: *mut u32,
            out_seq: *mut u64,
        ) -> bool;
        pub fn ts_win_hdmi_close(ptr: *mut std::ffi::c_void);
        pub fn ts_win_free_cstr(ptr: *mut c_char);

        pub fn ts_win_vcam_create() -> *mut std::ffi::c_void;
        pub fn ts_win_vcam_start(ptr: *mut std::ffi::c_void) -> i32;
        pub fn ts_win_vcam_stop(ptr: *mut std::ffi::c_void);
        pub fn ts_win_vcam_destroy(ptr: *mut std::ffi::c_void);
        pub fn ts_win_vcam_running(ptr: *mut std::ffi::c_void) -> bool;
        pub fn ts_win_vcam_consumers(ptr: *mut std::ffi::c_void) -> u32;
        pub fn ts_win_vcam_wanted_fps(ptr: *mut std::ffi::c_void) -> u32;
        pub fn ts_win_vcam_push_nv12(
            ptr: *mut std::ffi::c_void,
            y: *const u8,
            y_len: usize,
            uv: *const u8,
            uv_len: usize,
            width: u32,
            height: u32,
        );
        pub fn ts_win_vcam_clear_frame(ptr: *mut std::ffi::c_void);
        pub fn ts_win_vcam_os_supported() -> bool;
        pub fn ts_win_vcam_installed() -> bool;
        pub fn ts_win_vcam_install(dll: *const u8, len: usize) -> i32;
        pub fn ts_win_vcam_run_elevated(exe: *const u16, args: *const u16) -> i32;
        pub fn ts_win_vcam_present() -> bool;
        pub fn ts_win_vcam_uninstall() -> i32;

        pub fn ts_win_wpd_probe() -> u32;
        pub fn ts_win_wpd_open(
            vendor_id: u16,
            product_id: u16,
            serial: *const c_char,
        ) -> *mut std::ffi::c_void;
        pub fn ts_win_wpd_close(ptr: *mut std::ffi::c_void);
        pub fn ts_win_wpd_command(
            ptr: *mut std::ffi::c_void,
            opcode: u16,
            params: *const u32,
            param_count: u32,
            data_phase: i32,
            write_data: *const u8,
            write_len: u32,
            out_data: *mut *mut u8,
            out_len: *mut u32,
            out_response: *mut u16,
            out_resp_params: *mut u32,
            out_resp_param_count: *mut u32,
        ) -> i32;
    }
}

#[cfg(target_os = "windows")]
unsafe fn take_c_vec(ptr: *mut u8, len: usize) -> Vec<u8> {
    if ptr.is_null() || len == 0 {
        if !ptr.is_null() {
            ffi::ts_win_free_buffer(ptr);
        }
        return Vec::new();
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    let vec = slice.to_vec();
    ffi::ts_win_free_buffer(ptr);
    vec
}

#[cfg(target_os = "windows")]
struct NativeD3D11Pipeline {
    ptr: *mut std::ffi::c_void,
}

#[cfg(target_os = "windows")]
unsafe impl Send for NativeD3D11Pipeline {}

#[cfg(target_os = "windows")]
impl Drop for NativeD3D11Pipeline {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffi::ts_win_pipeline_destroy(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

#[cfg(target_os = "windows")]
impl NativeD3D11Pipeline {
    fn new(shader_source: &str, initial_lut: &CubeLut) -> Option<Self> {
        let c_shader = CString::new(shader_source).ok()?;
        let ptr = unsafe { ffi::ts_win_pipeline_create(c_shader.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let native = Self { ptr };
        native.upload_lut(initial_lut);
        Some(native)
    }

    fn upload_lut(&self, lut: &CubeLut) {
        let ok = unsafe {
            ffi::ts_win_pipeline_upload_lut(
                self.ptr,
                lut.size as i32,
                lut.data.as_ptr().cast::<f32>(),
            )
        };
        if !ok {
            warn!(size = lut.size, "failed uploading 3D LUT to D3D11 texture");
        }
    }

    fn process_bgra(
        &self,
        bgra_bytes: &[u8],
        (src_width, src_height): (u32, u32),
        lut: &CubeLut,
        settings: &LutRenderSettings,
        want_nv12_bytes: bool,
        want_preview_jpeg: bool,
    ) -> Option<ProcessedFrame> {
        let mut out_w = 0u32;
        let mut out_h = 0u32;
        let mut out_gpu_ms = 0f32;
        let mut out_y_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_y_len = 0usize;
        let mut out_uv_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_uv_len = 0usize;
        let mut out_rgb_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_rgb_len = 0usize;

        let ok = unsafe {
            ffi::ts_win_pipeline_process_bgra(
                self.ptr,
                bgra_bytes.as_ptr(),
                bgra_bytes.len(),
                src_width,
                src_height,
                settings.output_width,
                settings.output_height,
                settings.intensity,
                settings.mirror_horizontal,
                settings.flip_vertical,
                settings.crop_zoom,
                lut.domain_min[0],
                lut.domain_min[1],
                lut.domain_min[2],
                lut.domain_max[0],
                lut.domain_max[1],
                lut.domain_max[2],
                want_nv12_bytes,
                want_preview_jpeg,
                &mut out_w,
                &mut out_h,
                &mut out_gpu_ms,
                &mut out_y_ptr,
                &mut out_y_len,
                &mut out_uv_ptr,
                &mut out_uv_len,
                &mut out_rgb_ptr,
                &mut out_rgb_len,
            )
        };

        if !ok {
            unsafe {
                if !out_y_ptr.is_null() {
                    ffi::ts_win_free_buffer(out_y_ptr);
                }
                if !out_uv_ptr.is_null() {
                    ffi::ts_win_free_buffer(out_uv_ptr);
                }
                if !out_rgb_ptr.is_null() {
                    ffi::ts_win_free_buffer(out_rgb_ptr);
                }
            }
            return None;
        }

        let y_plane = unsafe { take_c_vec(out_y_ptr, out_y_len) };
        let uv_plane = unsafe { take_c_vec(out_uv_ptr, out_uv_len) };
        let rgb_bytes = unsafe { take_c_vec(out_rgb_ptr, out_rgb_len) };
        let have_rgb = want_preview_jpeg && !rgb_bytes.is_empty();
        let want_full = have_rgb && settings.full_res_jpeg && out_w > PREVIEW_MAX_WIDTH;
        let preview_jpeg = if have_rgb {
            encode_rgb_jpeg(&rgb_bytes, out_w, out_h, PREVIEW_MAX_WIDTH).ok()?
        } else {
            Vec::new()
        };
        // The full-size 4K JPEG for the MJPEG feed is slow on the CPU, so the pixels go back
        // to the app, which encodes them on spare cores without holding up the next frame.
        let full_rgb = if want_full { rgb_bytes } else { Vec::new() };
        Some(ProcessedFrame {
            width: out_w,
            height: out_h,
            iosurface_id: 0,
            y_plane,
            uv_plane,
            preview_jpeg,
            full_jpeg: Vec::new(),
            full_rgb,
            pipeline_ms: out_gpu_ms,
        })
    }
}

/// Queries connected Windows Portable Devices (WPD / MTP / PTP) camera count.
pub fn probe_wpd_camera_count() -> u32 {
    #[cfg(target_os = "windows")]
    unsafe {
        ffi::ts_win_wpd_probe()
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

/// Lets USB cameras open through Windows' own camera driver (WPD), so no driver swap with
/// Zadig is needed. libusb is still tried first for cameras that already use WinUSB.
pub fn ensure_wpd_transport_registered() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        #[cfg(target_os = "windows")]
        truongstream_core::ptp::register_fallback_transport(wpd::open);
    });
}

#[cfg(target_os = "windows")]
mod wpd {
    use std::ffi::CString;

    use truongstream_core::ptp::{response, PtpError, PtpResponse, PtpTransportBackend};

    use super::{ffi, take_c_vec};

    const PHASE_NONE: i32 = 0;
    const PHASE_IN: i32 = 1;
    const PHASE_OUT: i32 = 2;

    /// Raw PTP pass-through over Windows Portable Devices (`IPortableDevice` MTP extensions).
    pub struct WpdPtpBackend {
        ptr: *mut std::ffi::c_void,
        tx_id: u32,
    }

    // The native handle is a free-threaded COM object, and each call joins the MTA itself.
    unsafe impl Send for WpdPtpBackend {}

    pub fn open(
        vendor_id: u16,
        product_id: Option<u16>,
        serial: Option<&str>,
    ) -> Result<Box<dyn PtpTransportBackend>, PtpError> {
        let serial = serial.and_then(|s| CString::new(s).ok());
        let ptr = unsafe {
            ffi::ts_win_wpd_open(
                vendor_id,
                product_id.unwrap_or(0),
                serial.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            )
        };
        if ptr.is_null() {
            return Err(PtpError::DeviceNotFound);
        }
        Ok(Box::new(WpdPtpBackend { ptr, tx_id: 1 }))
    }

    impl WpdPtpBackend {
        fn run(
            &mut self,
            opcode: u16,
            params: &[u32],
            phase: i32,
            data: &[u8],
        ) -> Result<(Vec<u8>, PtpResponse), PtpError> {
            let mut out_data: *mut u8 = std::ptr::null_mut();
            let mut out_len = 0u32;
            let mut code = 0u16;
            let mut resp_params = [0u32; 5];
            let mut n_resp = 0u32;
            let hr = unsafe {
                ffi::ts_win_wpd_command(
                    self.ptr,
                    opcode,
                    params.as_ptr(),
                    params.len() as u32,
                    phase,
                    data.as_ptr(),
                    data.len() as u32,
                    &mut out_data,
                    &mut out_len,
                    &mut code,
                    resp_params.as_mut_ptr(),
                    &mut n_resp,
                )
            };
            let bytes = unsafe { take_c_vec(out_data, out_len as usize) };
            if hr < 0 {
                return Err(wpd_error(opcode, hr));
            }
            let tx = self.tx_id;
            self.tx_id = self.tx_id.wrapping_add(1).max(1);
            let resp = PtpResponse {
                code,
                transaction_id: tx,
                params: resp_params[..(n_resp as usize).min(5)].to_vec(),
            };
            match resp.code {
                response::OK | response::SESSION_ALREADY_OPEN => Ok((bytes, resp)),
                response::DEVICE_BUSY => Err(PtpError::DeviceBusy),
                other => Err(PtpError::ProtocolError {
                    opcode,
                    code: other,
                }),
            }
        }
    }

    /// Windows reports a camera that went away as "device not connected" (0x8007048F)
    /// or "no such device" (0x800701B1); everything else is a transfer failure.
    fn wpd_error(opcode: u16, hr: i32) -> PtpError {
        match hr as u32 {
            0x8007_048F | 0x8007_01B1 | 0x8007_0015 => PtpError::DeviceNotFound,
            0x8007_00AA => PtpError::DeviceBusy,
            other => PtpError::MalformedContainer(format!(
                "Windows camera driver failed opcode 0x{opcode:04X} (HRESULT 0x{other:08X})"
            )),
        }
    }

    impl PtpTransportBackend for WpdPtpBackend {
        fn command_nodata(&mut self, opcode: u16, params: &[u32]) -> Result<PtpResponse, PtpError> {
            self.run(opcode, params, PHASE_NONE, &[]).map(|(_, r)| r)
        }

        fn command_data_in(
            &mut self,
            opcode: u16,
            params: &[u32],
        ) -> Result<(Vec<u8>, PtpResponse), PtpError> {
            self.run(opcode, params, PHASE_IN, &[])
        }

        fn command_data_out(
            &mut self,
            opcode: u16,
            params: &[u32],
            data: &[u8],
        ) -> Result<PtpResponse, PtpError> {
            self.run(opcode, params, PHASE_OUT, data).map(|(_, r)| r)
        }

        // Windows' driver numbers transactions itself.
        fn reset_transaction_ids(&mut self) {
            self.tx_id = 1;
        }
    }

    impl Drop for WpdPtpBackend {
        fn drop(&mut self) {
            unsafe { ffi::ts_win_wpd_close(self.ptr) };
        }
    }
}

/// Registers the Windows Media Foundation HDMI capture provider with `truongstream-core`.
pub fn ensure_hdmi_provider_registered() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        register_hdmi_provider(Arc::new(WindowsHdmiProvider));
    });
}

struct WindowsHdmiProvider;

impl HdmiCaptureProvider for WindowsHdmiProvider {
    fn enumerate_devices(&self) -> Vec<HdmiDeviceInfo> {
        #[cfg(target_os = "windows")]
        unsafe {
            let ptr = ffi::ts_win_hdmi_list_devices();
            if ptr.is_null() {
                return Vec::new();
            }
            let raw = CStr::from_ptr(ptr).to_string_lossy().into_owned();
            ffi::ts_win_free_cstr(ptr);
            raw.lines()
                .filter_map(|line| {
                    let mut cols = line.splitn(5, '\t');
                    let device_id = cols.next()?.trim().to_string();
                    let model_name = cols.next()?.trim().to_string();
                    let max_width = cols.next()?.trim().parse::<u32>().unwrap_or(1920);
                    let max_height = cols.next()?.trim().parse::<u32>().unwrap_or(1080);
                    let max_fps = cols.next()?.trim().parse::<u32>().unwrap_or(60);
                    if device_id.is_empty() || model_name.is_empty() {
                        return None;
                    }
                    Some(HdmiDeviceInfo {
                        device_id,
                        model_name,
                        max_width,
                        max_height,
                        max_fps,
                        usb_speed_mbps: 5000,
                    })
                })
                .collect()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Vec::new()
        }
    }

    fn open_stream(
        &self,
        device_id: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> anyhow::Result<Box<dyn HdmiCaptureStream>> {
        #[cfg(target_os = "windows")]
        {
            let c_id = CString::new(device_id)?;
            let ptr = unsafe { ffi::ts_win_hdmi_open(c_id.as_ptr(), width, height, fps) };
            if ptr.is_null() {
                anyhow::bail!(
                    "Failed to open Windows Media Foundation HDMI capture device '{device_id}'"
                );
            }
            Ok(Box::new(WindowsHdmiStream { ptr }))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (device_id, width, height, fps);
            anyhow::bail!("Media Foundation HDMI capture requires Windows")
        }
    }
}

#[cfg(target_os = "windows")]
struct WindowsHdmiStream {
    ptr: *mut std::ffi::c_void,
}

#[cfg(target_os = "windows")]
unsafe impl Send for WindowsHdmiStream {}

#[cfg(target_os = "windows")]
impl HdmiCaptureStream for WindowsHdmiStream {
    fn next_uncompressed_frame(&mut self) -> anyhow::Result<LiveViewFrame> {
        let start = Instant::now();
        let mut bgra_ptr: *mut u8 = std::ptr::null_mut();
        let mut bgra_len = 0usize;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut sequence = 0u64;
        let ok = unsafe {
            ffi::ts_win_hdmi_read_frame(
                self.ptr,
                &mut bgra_ptr,
                &mut bgra_len,
                &mut width,
                &mut height,
                &mut sequence,
            )
        };
        if !ok || bgra_ptr.is_null() || bgra_len == 0 {
            if !bgra_ptr.is_null() {
                unsafe { ffi::ts_win_free_buffer(bgra_ptr) };
            }
            anyhow::bail!("waiting for uncompressed Windows HDMI frame");
        }
        let raw_pixels = unsafe { take_c_vec(bgra_ptr, bgra_len) };
        let timestamp_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        Ok(LiveViewFrame {
            jpeg_bytes: Vec::new(),
            raw_pixels,
            pixel_format: FramePixelFormat::Bgra8,
            sequence,
            timestamp_us,
            width,
            height,
            usb_transfer_ms: start.elapsed().as_secs_f32() * 1000.0,
        })
    }

    fn set_format(&mut self, width: u32, height: u32, fps: u32) -> anyhow::Result<()> {
        let ok = unsafe { ffi::ts_win_hdmi_set_format(self.ptr, width, height, fps) };
        if !ok {
            anyhow::bail!("failed configuring Windows HDMI format {width}x{height}@{fps}");
        }
        Ok(())
    }

    fn stop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffi::ts_win_hdmi_close(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsHdmiStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Windows D3D11 + HLSL 3D LUT video pipeline wrapper.
pub struct WindowsGpuPipeline {
    lut: RwLock<CubeLut>,
    settings: RwLock<LutRenderSettings>,
    #[cfg(target_os = "windows")]
    native: Mutex<Option<NativeD3D11Pipeline>>,
}

impl Default for WindowsGpuPipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsGpuPipeline {
    pub fn new() -> Self {
        ensure_hdmi_provider_registered();
        ensure_wpd_transport_registered();
        let initial_lut = BuiltinLutPreset::Neutral.build_lut();
        #[cfg(target_os = "windows")]
        let native = {
            let created = NativeD3D11Pipeline::new(HLSL_LUT_SHADER_SOURCE, &initial_lut);
            if created.is_some() {
                debug!("initialized native Windows D3D11 + HLSL DirectCompute 3D LUT pipeline");
            } else {
                warn!("D3D11 compute unavailable; falling back to portable CPU LUT pipeline");
            }
            Mutex::new(created)
        };

        Self {
            lut: RwLock::new(initial_lut),
            settings: RwLock::new(LutRenderSettings::default()),
            #[cfg(target_os = "windows")]
            native,
        }
    }

    pub fn is_gpu_accelerated(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.native.lock().is_some()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    pub fn set_lut(&self, lut: CubeLut) {
        #[cfg(target_os = "windows")]
        if let Some(native) = self.native.lock().as_ref() {
            native.upload_lut(&lut);
        }
        *self.lut.write() = lut;
    }

    pub fn set_settings(&self, settings: LutRenderSettings) {
        *self.settings.write() = settings;
    }

    pub fn settings(&self) -> LutRenderSettings {
        self.settings.read().clone()
    }

    pub fn process_ungraded_preview(&self, jpeg_bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut settings = self.settings.read().clone();
        settings.intensity = 0.0;
        let lut = self.lut.read();

        #[cfg(target_os = "windows")]
        if let Some(frame) = self.try_gpu_jpeg(jpeg_bytes, &lut, &settings, false, true)? {
            return Ok(frame.preview_jpeg);
        }

        Ok(process_jpeg_with_lut(jpeg_bytes, &lut, &settings, false)?.preview_jpeg)
    }

    pub fn process_ungraded_live_preview(&self, frame: &LiveViewFrame) -> anyhow::Result<Vec<u8>> {
        if frame.pixel_format == FramePixelFormat::Jpeg {
            return self.process_ungraded_preview(&frame.jpeg_bytes);
        }
        let mut settings = self.settings.read().clone();
        settings.intensity = 0.0;
        let lut = self.lut.read();
        Ok(self
            .process_raw_with_settings(frame, &lut, &settings, false, true)?
            .preview_jpeg)
    }

    pub fn hlsl_shader_source(&self) -> &'static str {
        HLSL_LUT_SHADER_SOURCE
    }

    pub fn process_frame(
        &self,
        jpeg_bytes: &[u8],
        export_nv12: bool,
    ) -> anyhow::Result<ProcessedFrame> {
        let lut = self.lut.read();
        // A snapshot, so a slider change never waits for a frame to finish.
        let settings = self.settings.read().clone();

        #[cfg(target_os = "windows")]
        if let Some(frame) = self.try_gpu_jpeg(jpeg_bytes, &lut, &settings, export_nv12, true)? {
            return Ok(frame);
        }

        process_jpeg_with_lut(jpeg_bytes, &lut, &settings, export_nv12)
    }

    pub fn process_live_frame(
        &self,
        frame: &LiveViewFrame,
        export_nv12: bool,
    ) -> anyhow::Result<ProcessedFrame> {
        if frame.pixel_format == FramePixelFormat::Jpeg {
            return self.process_frame(&frame.jpeg_bytes, export_nv12);
        }
        let lut = self.lut.read();
        // A snapshot, so a slider change never waits for a frame to finish.
        let settings = self.settings.read().clone();
        self.process_raw_with_settings(frame, &lut, &settings, export_nv12, true)
    }

    #[cfg(target_os = "windows")]
    fn try_gpu_jpeg(
        &self,
        jpeg_bytes: &[u8],
        lut: &CubeLut,
        settings: &LutRenderSettings,
        want_nv12: bool,
        want_preview: bool,
    ) -> anyhow::Result<Option<ProcessedFrame>> {
        if self.native.lock().is_none() {
            return Ok(None);
        }
        let decoded =
            image::load_from_memory_with_format(jpeg_bytes, ImageFormat::Jpeg)?.to_rgba8();
        let w = decoded.width();
        let h = decoded.height();
        let mut bgra = decoded.into_raw();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let guard = self.native.lock();
        if let Some(native) = guard.as_ref() {
            return Ok(native.process_bgra(&bgra, (w, h), lut, settings, want_nv12, want_preview));
        }
        Ok(None)
    }

    fn process_raw_with_settings(
        &self,
        frame: &LiveViewFrame,
        lut: &CubeLut,
        settings: &LutRenderSettings,
        export_nv12: bool,
        encode_preview_jpeg: bool,
    ) -> anyhow::Result<ProcessedFrame> {
        #[cfg(target_os = "windows")]
        {
            let owned_bgra;
            let bgra = match frame.pixel_format {
                FramePixelFormat::Bgra8 => frame.raw_pixels.as_slice(),
                FramePixelFormat::Yuy2 => {
                    owned_bgra = truongstream_core::drivers::hdmi::yuy2_to_bgra8(
                        &frame.raw_pixels,
                        frame.width,
                        frame.height,
                    );
                    &owned_bgra
                }
                FramePixelFormat::Nv12 => {
                    owned_bgra = truongstream_core::drivers::hdmi::nv12_to_bgra8(
                        &frame.raw_pixels,
                        frame.width,
                        frame.height,
                    );
                    &owned_bgra
                }
                FramePixelFormat::Jpeg => {
                    return process_live_frame_with_lut(frame, lut, settings, export_nv12);
                }
            };

            if let Some(native) = self.native.lock().as_ref() {
                if let Some(processed) = native.process_bgra(
                    bgra,
                    (frame.width, frame.height),
                    lut,
                    settings,
                    export_nv12,
                    encode_preview_jpeg,
                ) {
                    return Ok(processed);
                }
            }
        }

        let _ = encode_preview_jpeg;
        process_live_frame_with_lut(frame, lut, settings, export_nv12)
    }
}

/// The virtual camera's media source DLL, built by build.rs and installed on first use.
/// Empty when the build had no MSVC toolchain.
#[cfg(target_os = "windows")]
static VIRTUAL_CAMERA_DLL: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/truongstream_vcam.dll"));

/// Command-line switch for the short admin step that installs the virtual camera.
pub const INSTALL_VIRTUAL_CAMERA_ARG: &str = "--install-virtual-camera";

/// The admin step, run as `TruongStream.exe --install-virtual-camera` behind the Windows
/// prompt: copies the media source DLL embedded in this build to Program Files and registers
/// it. Takes nothing from the command line besides the switch. Returns the process exit code.
pub fn install_virtual_camera() -> i32 {
    #[cfg(target_os = "windows")]
    {
        if VIRTUAL_CAMERA_DLL.is_empty() {
            return 2;
        }
        let hr = unsafe {
            ffi::ts_win_vcam_install(VIRTUAL_CAMERA_DLL.as_ptr(), VIRTUAL_CAMERA_DLL.len())
        };
        if hr < 0 {
            warn!(
                hresult = format_args!("{:#010x}", hr as u32),
                "virtual camera install failed"
            );
            return 1;
        }
        0
    }
    #[cfg(not(target_os = "windows"))]
    {
        1
    }
}

/// Command-line switch for the admin step that removes the virtual camera when the app is
/// uninstalled.
pub const UNINSTALL_VIRTUAL_CAMERA_ARG: &str = "--uninstall-virtual-camera";

/// The admin step, run as `TruongStream.exe --uninstall-virtual-camera` behind the Windows
/// prompt: removes the camera's registration and its DLLs from Program Files. Returns the
/// process exit code.
pub fn uninstall_virtual_camera() -> i32 {
    #[cfg(target_os = "windows")]
    {
        let hr = unsafe { ffi::ts_win_vcam_uninstall() };
        if hr < 0 {
            warn!(
                hresult = format_args!("{:#010x}", hr as u32),
                "virtual camera removal failed"
            );
            return 1;
        }
        0
    }
    #[cfg(not(target_os = "windows"))]
    {
        1
    }
}

/// For an uninstall: when the virtual camera was ever added to this PC, asks Windows for admin
/// rights once and removes it. Does nothing when it was never added.
pub fn remove_virtual_camera() {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        if !unsafe { ffi::ts_win_vcam_present() } {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let args_w: Vec<u16> = UNINSTALL_VIRTUAL_CAMERA_ARG
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let code = unsafe { ffi::ts_win_vcam_run_elevated(exe_w.as_ptr(), args_w.as_ptr()) };
        if code != 0 {
            warn!(code, "virtual camera was not removed");
        }
    }
}

#[cfg(target_os = "windows")]
struct NativeVcamHandle {
    ptr: *mut std::ffi::c_void,
}

#[cfg(target_os = "windows")]
unsafe impl Send for NativeVcamHandle {}
#[cfg(target_os = "windows")]
unsafe impl Sync for NativeVcamHandle {}

#[cfg(target_os = "windows")]
impl Drop for NativeVcamHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffi::ts_win_vcam_destroy(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

/// TruongStream Virtual Camera on Windows 11, made with Windows' own `MFCreateVirtualCamera`
/// (no driver). It exists while the app runs, so Zoom, Teams or the Camera app can pick it
/// even before a camera is connected; they see a dark frame until one is.
#[derive(Clone)]
pub struct WindowsVirtualCamSink {
    /// MJPEG feed viewers (OBS and the like), set by the app.
    consumers: Arc<AtomicU32>,
    /// Apps reading the Windows virtual camera, polled from the native side.
    vcam_consumers: Arc<AtomicU32>,
    /// Highest frame rate those apps chose (30 or 60), polled with them.
    vcam_fps: Arc<AtomicU32>,
    last_surface_id: Arc<AtomicU32>,
    resolution: Arc<RwLock<(u32, u32, u32)>>,
    last_error: Arc<RwLock<Option<String>>>,
    #[cfg(target_os = "windows")]
    native: Arc<NativeVcamHandle>,
    #[cfg(target_os = "windows")]
    last_push: Arc<parking_lot::Mutex<Option<Instant>>>,
}

impl Default for WindowsVirtualCamSink {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsVirtualCamSink {
    pub fn new() -> Self {
        Self {
            consumers: Arc::new(AtomicU32::new(0)),
            vcam_consumers: Arc::new(AtomicU32::new(0)),
            vcam_fps: Arc::new(AtomicU32::new(0)),
            last_surface_id: Arc::new(AtomicU32::new(0)),
            resolution: Arc::new(RwLock::new((1920, 1080, 60))),
            last_error: Arc::new(RwLock::new(None)),
            #[cfg(target_os = "windows")]
            native: Arc::new(NativeVcamHandle {
                ptr: unsafe { ffi::ts_win_vcam_create() },
            }),
            #[cfg(target_os = "windows")]
            last_push: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    fn os_supported() -> bool {
        #[cfg(target_os = "windows")]
        {
            unsafe { ffi::ts_win_vcam_os_supported() }
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn installed() -> bool {
        #[cfg(target_os = "windows")]
        {
            unsafe { ffi::ts_win_vcam_installed() }
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn running(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            !self.native.ptr.is_null() && unsafe { ffi::ts_win_vcam_running(self.native.ptr) }
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    /// Creates the Windows virtual camera when it's installed and not running yet. Called at
    /// launch, so it's there for Zoom or Teams for as long as TruongStream runs.
    pub fn ensure_started(&self) -> Result<(), String> {
        if self.running() {
            return Ok(());
        }
        if !Self::os_supported() {
            return Err(String::from("needs Windows 11"));
        }
        if !Self::installed() {
            return Err(String::from("not set up"));
        }
        #[cfg(target_os = "windows")]
        {
            if self.native.ptr.is_null() {
                return Err(String::from("unavailable"));
            }
            let hr = unsafe { ffi::ts_win_vcam_start(self.native.ptr) };
            if hr < 0 {
                let msg = format!("{:#010x}", hr as u32);
                warn!(hresult = %msg, "Windows virtual camera did not start");
                *self.last_error.write() = Some(msg.clone());
                return Err(msg);
            }
            *self.last_error.write() = None;
            debug!("Windows virtual camera started");
        }
        Ok(())
    }

    /// Records the output size. The virtual camera itself keeps running between camera
    /// sessions; it is started at launch and with the button.
    pub fn start(&self, width: u32, height: u32, fps: u32) {
        *self.resolution.write() = (width, height, fps);
    }

    /// The camera was disconnected: apps using the virtual camera get the dark frame.
    pub fn stop(&self) {
        self.last_surface_id.store(0, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        if !self.native.ptr.is_null() {
            unsafe { ffi::ts_win_vcam_clear_frame(self.native.ptr) };
        }
    }

    /// Removes the virtual camera from Windows as TruongStream quits.
    pub fn shutdown(&self) {
        #[cfg(target_os = "windows")]
        if !self.native.ptr.is_null() {
            unsafe { ffi::ts_win_vcam_stop(self.native.ptr) };
        }
        self.vcam_consumers.store(0, Ordering::Relaxed);
        self.vcam_fps.store(0, Ordering::Relaxed);
    }

    pub fn set_consumer_count(&self, count: u32) {
        self.consumers.store(count, Ordering::Relaxed);
    }

    pub fn consumer_count(&self) -> u32 {
        self.consumers
            .load(Ordering::Relaxed)
            .saturating_add(self.vcam_consumers.load(Ordering::Relaxed))
    }

    /// Apps that asked the virtual camera for a picture in the last two seconds.
    pub fn poll_consumers(&self) {
        #[cfg(target_os = "windows")]
        if !self.native.ptr.is_null() {
            let count = unsafe { ffi::ts_win_vcam_consumers(self.native.ptr) };
            let fps = unsafe { ffi::ts_win_vcam_wanted_fps(self.native.ptr) };
            self.vcam_consumers.store(count, Ordering::Relaxed);
            self.vcam_fps.store(fps, Ordering::Relaxed);
        }
    }

    /// True when an app is watching and this frame is due at the rate it chose (30 or 60 a
    /// second), so the GPU only reads NV12 back for frames that are shown. Pushing at that rate
    /// rather than on a timer keeps frames evenly spaced: from a 60 fps camera a 30 fps reader
    /// gets every second frame.
    pub fn wants_frame(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            if self.vcam_consumers.load(Ordering::Relaxed) == 0 {
                return false;
            }
            let fps = match self.vcam_fps.load(Ordering::Relaxed) {
                0 => 30,
                fps => fps.min(60),
            };
            // A little under one interval, so camera timing jitter never skips a frame.
            let min_gap = std::time::Duration::from_micros(850_000 / u64::from(fps));
            self.last_push.lock().is_none_or(|t| t.elapsed() >= min_gap)
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    /// Hands a graded NV12 frame (tightly packed planes) to the virtual camera.
    pub fn push_nv12(&self, y: &[u8], uv: &[u8], width: u32, height: u32) {
        #[cfg(target_os = "windows")]
        {
            if self.native.ptr.is_null() || y.is_empty() || uv.is_empty() {
                return;
            }
            *self.last_push.lock() = Some(Instant::now());
            unsafe {
                ffi::ts_win_vcam_push_nv12(
                    self.native.ptr,
                    y.as_ptr(),
                    y.len(),
                    uv.as_ptr(),
                    uv.len(),
                    width,
                    height,
                )
            };
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (y, uv, width, height);
        }
    }

    pub fn publish_surface(&self, surface_id: u32, _width: u32, _height: u32, _sequence: u64) {
        self.last_surface_id.store(surface_id, Ordering::Relaxed);
    }

    pub fn last_iosurface_id(&self) -> u32 {
        self.last_surface_id.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> VirtualCamStatus {
        let (output_width, output_height, fps_cap) = *self.resolution.read();
        let active = self.running();
        let backend = if active {
            "Windows virtual camera"
        } else if !Self::os_supported() {
            "Needs Windows 11"
        } else if !Self::installed() {
            "Not set up"
        } else if self.last_error.read().is_some() {
            "Couldn't start"
        } else {
            "Off"
        };
        VirtualCamStatus {
            active,
            device_name: String::from("TruongStream Virtual Camera"),
            backend: String::from(backend),
            consumer_count: self.consumer_count(),
            output_width,
            output_height,
            fps_cap,
        }
    }

    /// The button in the app. On Windows 11 the first click shows one admin prompt to add the
    /// camera to Windows, then turns it on. Blocks until that's done, so call it off the UI
    /// thread.
    pub fn activate_camera_extension(&self) -> String {
        const ON: &str = "The TruongStream Virtual Camera is on. Pick it as the camera in Zoom, Teams or the Camera app.";
        if self.running() {
            return String::from(ON);
        }
        if !Self::os_supported() {
            return String::from(
                "The virtual camera needs Windows 11. On Windows 10, add http://127.0.0.1:49210/stream.mjpeg as a Media Source in OBS and use OBS Virtual Camera.",
            );
        }
        if !Self::installed() {
            if let Err(msg) = self.request_install() {
                return msg;
            }
        }
        match self.ensure_started() {
            Ok(()) => String::from(ON),
            Err(code) => format!(
                "Windows didn't start the virtual camera (error {code}). Quit TruongStream from the tray, open it again and try once more."
            ),
        }
    }

    fn request_install(&self) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::ffi::OsStrExt;
            const ERROR_CANCELLED_HRESULT: i32 = 0x800704C7_u32 as i32;
            if VIRTUAL_CAMERA_DLL.is_empty() {
                return Err(String::from(
                    "This build of TruongStream doesn't include the virtual camera.",
                ));
            }
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
            let args_w: Vec<u16> = INSTALL_VIRTUAL_CAMERA_ARG
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let code = unsafe { ffi::ts_win_vcam_run_elevated(exe_w.as_ptr(), args_w.as_ptr()) };
            if code == ERROR_CANCELLED_HRESULT {
                return Err(String::from(
                    "Windows asks once before adding the virtual camera. Click the button again and choose Yes.",
                ));
            }
            if code != 0 || !Self::installed() {
                warn!(code, "virtual camera install step failed");
                return Err(format!(
                    "The virtual camera couldn't be added to Windows (code {code:#x}). Try again, or use the OBS feed in the meantime."
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(String::from("The virtual camera needs Windows 11."))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_native_sources_are_embedded() {
        assert!(HLSL_LUT_SHADER_SOURCE.contains("CSMain"));
        assert!(WPD_TRANSPORT_SOURCE.contains("IPortableDevice"));
        assert!(MF_HDMI_CAPTURE_SOURCE.contains("MFCreateSourceReaderFromMediaSource"));
        assert!(MF_VIRTUAL_CAM_SOURCE.contains("MFCreateVirtualCamera"));
    }

    #[test]
    fn grades_uncompressed_bgra_frame_to_1080p_and_4k() {
        let pipeline = WindowsGpuPipeline::new();
        pipeline.set_lut(BuiltinLutPreset::TealOrange.build_lut());
        pipeline.set_settings(LutRenderSettings {
            output_width: 1920,
            output_height: 1080,
            intensity: 1.0,
            ..Default::default()
        });
        let raw_frame = LiveViewFrame {
            jpeg_bytes: Vec::new(),
            raw_pixels: vec![140u8; 64 * 36 * 4],
            pixel_format: FramePixelFormat::Bgra8,
            sequence: 1,
            timestamp_us: 1,
            width: 64,
            height: 36,
            usb_transfer_ms: 0.2,
        };
        let out_1080 = pipeline.process_live_frame(&raw_frame, true).unwrap();
        assert_eq!((out_1080.width, out_1080.height), (1920, 1080));
        assert_eq!(out_1080.y_plane.len(), 1920 * 1080);
        assert!(out_1080.preview_jpeg.starts_with(&[0xFF, 0xD8]));

        pipeline.set_settings(LutRenderSettings {
            output_width: 3840,
            output_height: 2160,
            intensity: 0.85,
            ..Default::default()
        });
        let out_4k = pipeline.process_live_frame(&raw_frame, false).unwrap();
        assert_eq!((out_4k.width, out_4k.height), (3840, 2160));
        assert!(out_4k.preview_jpeg.starts_with(&[0xFF, 0xD8]));
    }

    #[test]
    fn virtual_cam_records_output_size_and_waits_for_viewers() {
        let sink = WindowsVirtualCamSink::new();
        sink.start(3840, 2160, 30);
        let status = sink.status();
        assert_eq!(status.output_width, 3840);
        assert_eq!(status.output_height, 2160);
        assert_eq!(status.fps_cap, 30);
        // Nothing is watching, so no frames are read back for it.
        assert!(!sink.wants_frame());
        sink.stop();
    }

    /// Loads the media source DLL embedded in this build, activates it the way Windows does,
    /// starts it and checks that it hands out a frame. Skipped where Media Foundation isn't
    /// installed (some Windows Server and N editions) or the build had no MSVC toolchain.
    #[cfg(target_os = "windows")]
    #[test]
    fn virtual_camera_source_dll_delivers_a_frame() {
        use std::os::windows::ffi::OsStrExt;
        extern "system" {
            fn LoadLibraryW(name: *const u16) -> *mut std::ffi::c_void;
            fn GetProcAddress(
                module: *mut std::ffi::c_void,
                name: *const std::ffi::c_char,
            ) -> Option<unsafe extern "system" fn() -> i32>;
        }
        if VIRTUAL_CAMERA_DLL.is_empty() {
            eprintln!("skipped: no MSVC-built virtual camera DLL");
            return;
        }
        let system32 = std::env::var("SystemRoot").unwrap_or_else(|_| String::from("C:\\Windows"));
        if !std::path::Path::new(&system32)
            .join("System32")
            .join("mfplat.dll")
            .exists()
        {
            eprintln!("skipped: Media Foundation isn't installed");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("truongstream-vcam-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("truongstream_vcam.dll");
        std::fs::write(&path, VIRTUAL_CAMERA_DLL).unwrap();
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        assert!(!module.is_null(), "virtual camera DLL didn't load");
        let self_test = unsafe { GetProcAddress(module, c"TsVcamSelfTest".as_ptr()) }
            .expect("TsVcamSelfTest export");
        let hr = unsafe { self_test() };
        if hr == 1 {
            eprintln!("skipped: Media Foundation didn't start");
            return;
        }
        assert!(
            hr >= 0,
            "virtual camera self-test failed: {:#010x}",
            hr as u32
        );
    }
}
