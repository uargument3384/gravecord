//! Windows Graphics Capture written directly over the `windows` crate: a free-threaded frame pool on a D3D11 device,
//! one staging texture, and tightly packed BGRA frames handed to a callback. Serein uses the `windows-capture` crate
//! (`crates/discord-voice/src/screen/capture_windows.rs`, MIT OR Apache-2.0) which needs `windows` 0.61; this does the
//! same job on 0.62 so the workspace keeps one version. The consent handling and the error wording are Serein's.
#![allow(unsafe_code)]

use super::SourceId;
use crate::{Error, Result};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{
            Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
            GraphicsCaptureItem, GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus,
    System::DispatcherQueueController,
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
            DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO,
            DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
            GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HMODULE, HWND},
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                D3D11_SRV_DIMENSION_TEXTURE2D, Fxc::D3DCompile, ID3DBlob,
            },
            Direct3D11::*,
            Dxgi::{
                Common::{
                    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
                    DXGI_SAMPLE_DESC,
                },
                IDXGIDevice,
            },
            Gdi::{GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow},
        },
        System::Com::CoIncrementMTAUsage,
        System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            DispatcherQueueOptions,
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED, RoInitialize,
        },
        UI::WindowsAndMessaging::{
            DispatchMessageW, IsWindow, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_QUIT,
        },
    },
    core::{IInspectable, Interface, PCSTR},
};

const FRAME_POOL_LIMIT: usize = 2;
const POOL_BUFFERS: i32 = 3;

struct ClosingFrame(Option<windows::Graphics::Capture::Direct3D11CaptureFrame>);

impl ClosingFrame {
    fn as_ref(&self) -> Option<&windows::Graphics::Capture::Direct3D11CaptureFrame> {
        self.0.as_ref()
    }

    fn close_now(&mut self) {
        if let Some(frame) = self.0.take() {
            let _ = frame.Close();
        }
    }
}

impl Drop for ClosingFrame {
    fn drop(&mut self) {
        self.close_now();
    }
}

fn drain_latest<T>(mut next: impl FnMut() -> Option<T>) -> Option<T> {
    let mut latest = next()?;
    while let Some(newer) = next() {
        latest = newer;
    }
    Some(latest)
}

struct BufferPool(Mutex<Vec<Vec<u8>>>);

impl BufferPool {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Vec::with_capacity(FRAME_POOL_LIMIT))))
    }

    fn take(&self, needed: usize) -> Vec<u8> {
        let mut pool = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut buf = if let Some(index) = pool.iter().position(|b| b.capacity() >= needed) {
            pool.swap_remove(index)
        } else {
            pool.pop().unwrap_or_default()
        };
        buf.clear();
        if buf.capacity() < needed {
            buf.reserve(needed);
        }
        buf
    }

    fn put(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        buf.clear();
        let mut pool = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < FRAME_POOL_LIMIT {
            pool.push(buf);
        }
    }
}

/// A captured picture: tightly packed BGRA, alpha ignored.
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// When the system handed the picture over, before the read-back: its RTP timestamp, so the encode time does not
    /// jitter the viewers' playout.
    pub at: Instant,
    /// Whether this frame was captured from an HDR scRGB pool and tonemapped to SDR BGRA.
    pub hdr: bool,
    pool: Option<Arc<BufferPool>>,
}

impl Drop for Frame {
    fn drop(&mut self) {
        let data = std::mem::take(&mut self.data);
        if let Some(pool) = self.pool.take() {
            pool.put(data);
        }
    }
}

/// `E_ACCESSDENIED`; Windows 11's "Screenshots and screen recording" privacy setting returns it.
const ACCESS_DENIED: u32 = 0x8007_0005;
/// Windows 11 blocks programmatic capture for applications the user has not allowed.
const DENIED: &str = "Windows blocked screen capture for this app; allow it in Settings, Privacy & security, Screenshots and screen recording";
/// How often a pending consent wait checks whether the share was cancelled.
const CONSENT_POLL: Duration = Duration::from_millis(50);
/// A consent prompt nobody answers must not hold a share forever.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(20);

/// Moves a value to another thread when the caller guarantees it is used under a lock, one thread at a time.
struct Locked<T>(T);
// SAFETY: every use goes through the Mutex that owns it, so the value is touched by one thread at a time, and D3D11
// devices created without the single-threaded flag are free-threaded.
unsafe impl<T> Send for Locked<T> {}

/// The part of a captured texture a share sends, in texture pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A window's client area inside its capture, from screen rectangles: the capture covers the window's extended frame
/// bounds (`frame`, left/top/right/bottom), the client area starts at `client_origin` on screen and is `client_size`
/// big. The part of the client area inside the `content` WGC delivered, cut to even sides, so a share at the source's
/// size encodes the client area pixel for pixel (a borderless window's client area can reach a pixel past its frame).
/// `None` when there is no usable client area (a minimized window): the whole frame.
pub(crate) fn client_crop(
    frame: (i32, i32, i32, i32),
    client_origin: (i32, i32),
    client_size: (u32, u32),
    content: (u32, u32),
) -> Option<Crop> {
    let left = i64::from(client_origin.0) - i64::from(frame.0);
    let top = i64::from(client_origin.1) - i64::from(frame.1);
    let right = (left + i64::from(client_size.0)).min(i64::from(content.0));
    let bottom = (top + i64::from(client_size.1)).min(i64::from(content.1));
    let (x, y) = (left.max(0), top.max(0));
    let width = u32::try_from(right - x).ok()? & !1;
    let height = u32::try_from(bottom - y).ok()? & !1;
    let (x, y) = (u32::try_from(x).ok()?, u32::try_from(y).ok()?);
    (width >= 2 && height >= 2).then_some(Crop {
        x,
        y,
        width,
        height,
    })
}

struct Reader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    d3d: IDirect3DDevice,
    staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    /// A shared window, cropped to its client area; `None` for a display.
    window: Option<HWND>,
    last_size: SizeInt32,
    pool_format: DirectXPixelFormat,
    sdr_white_scrgb: f32,
    tonemapper: Option<HdrTonemapper>,
    buffers: Arc<BufferPool>,
}

const TONEMAP_HLSL: &[u8] = b"
cbuffer Params : register(b0) {
    uint crop_x;
    uint crop_y;
    float inv_sdr_white;
    float _pad;
};
Texture2D<float4> srcTex : register(t0);

float4 VSMain(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float linear_to_srgb(float v) {
    v = saturate(v);
    return (v <= 0.0031308) ? (v * 12.92) : (1.055 * pow(max(v, 0.0031308), 1.0 / 2.4) - 0.055);
}

float4 PSMain(float4 pos : SV_Position) : SV_Target {
    float3 rgb = srcTex.Load(int3(int(pos.x) + int(crop_x), int(pos.y) + int(crop_y), 0)).rgb;
    float3 c = max(rgb, 0.0) * inv_sdr_white;
    float peak = max(c.r, max(c.g, c.b));
    const float KNEE = 0.85;
    if (peak > KNEE) {
        float excess = peak - KNEE;
        float head = 1.0 - KNEE;
        float new_peak = KNEE + head * (excess / (head + excess));
        c *= (new_peak / peak);
    }
    return float4(linear_to_srgb(c.r), linear_to_srgb(c.g), linear_to_srgb(c.b), 1.0);
}
";

#[repr(C)]
#[derive(Clone, Copy)]
struct TonemapParams {
    crop_x: u32,
    crop_y: u32,
    inv_sdr_white: f32,
    _pad: f32,
}

struct HdrTonemapper {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    rs: ID3D11RasterizerState,
    cb: ID3D11Buffer,
    rt: Option<(ID3D11Texture2D, ID3D11RenderTargetView, u32, u32)>,
}

fn compile_hlsl(entry: &[u8], target: &[u8]) -> windows::core::Result<ID3DBlob> {
    let mut code = None;
    // SAFETY: `TONEMAP_HLSL` is valid ASCII source; `entry` and `target` are NUL-terminated.
    unsafe {
        D3DCompile(
            TONEMAP_HLSL.as_ptr().cast(),
            TONEMAP_HLSL.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr()),
            PCSTR(target.as_ptr()),
            0,
            0,
            &mut code,
            None,
        )?;
    }
    code.ok_or_else(|| {
        windows::core::Error::from_hresult(windows::core::HRESULT(0x8000_4005_u32 as i32))
    })
}

impl HdrTonemapper {
    fn new(device: &ID3D11Device) -> windows::core::Result<Self> {
        let vs_blob = compile_hlsl(b"VSMain\0", b"vs_5_0\0")?;
        let ps_blob = compile_hlsl(b"PSMain\0", b"ps_5_0\0")?;
        let mut vs = None;
        let mut ps = None;
        // SAFETY: shader blobs come from D3DCompile above and live for the duration of creation.
        unsafe {
            let vs_bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer().cast::<u8>(),
                vs_blob.GetBufferSize(),
            );
            device.CreateVertexShader(vs_bytes, None, Some(&mut vs))?;
            let ps_bytes = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer().cast::<u8>(),
                ps_blob.GetBufferSize(),
            );
            device.CreatePixelShader(ps_bytes, None, Some(&mut ps))?;
        }
        let rs_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: false.into(),
            ..Default::default()
        };
        let mut rs = None;
        unsafe { device.CreateRasterizerState(&rs_desc, Some(&mut rs))? };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<TonemapParams>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut cb = None;
        unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cb))? };
        match (vs, ps, rs, cb) {
            (Some(vs), Some(ps), Some(rs), Some(cb)) => Ok(Self {
                vs,
                ps,
                rs,
                cb,
                rt: None,
            }),
            _ => Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x8000_4005_u32 as i32,
            ))),
        }
    }

    /// Runs the HDR scRGB -> sRGB BGRA tonemap pass into `staging`.
    ///
    /// # Safety
    /// Caller guarantees `src_tex` is an `R16G16B16A16_FLOAT` texture at least `crop.x + crop.width` by
    /// `crop.y + crop.height`, and `staging` is a `B8G8R8A8_UNORM` staging texture of size `(crop.width, crop.height)`.
    unsafe fn tonemap_to_staging(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_tex: &ID3D11Texture2D,
        crop: Crop,
        sdr_white_scrgb: f32,
        staging: &ID3D11Texture2D,
    ) -> windows::core::Result<()> {
        if self
            .rt
            .as_ref()
            .is_none_or(|(_, _, w, h)| *w != crop.width || *h != crop.height)
        {
            let rt_desc = D3D11_TEXTURE2D_DESC {
                Width: crop.width,
                Height: crop.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut rt_tex = None;
            unsafe { device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))? };
            let rt_tex = rt_tex.ok_or_else(|| {
                windows::core::Error::from_hresult(windows::core::HRESULT(0x8000_4005_u32 as i32))
            })?;
            let mut rtv = None;
            unsafe { device.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv))? };
            let rtv = rtv.ok_or_else(|| {
                windows::core::Error::from_hresult(windows::core::HRESULT(0x8000_4005_u32 as i32))
            })?;
            self.rt = Some((rt_tex, rtv, crop.width, crop.height));
        }
        let Some((rt_tex, rtv, _, _)) = self.rt.as_ref() else {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x8000_4005_u32 as i32,
            )));
        };
        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv = None;
        unsafe { device.CreateShaderResourceView(src_tex, Some(&srv_desc), Some(&mut srv))? };
        let params = TonemapParams {
            crop_x: crop.x,
            crop_y: crop.y,
            inv_sdr_white: 1.0 / sdr_white_scrgb.max(0.5),
            _pad: 0.0,
        };
        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: crop.width as f32,
            Height: crop.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            context.UpdateSubresource(&self.cb, 0, None, (&raw const params).cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            context.RSSetViewports(Some(&[vp]));
            context.RSSetState(&self.rs);
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            context.PSSetShaderResources(0, Some(&[srv]));
            context.Draw(3, 0);
            // Unbind SRV and RTV immediately so the WGC frame texture and RT have no lingering bindings.
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(Some(&[None]), None);
            context.CopyResource(staging, rt_tex);
        }
        Ok(())
    }
}

fn linear_to_srgb_cpu(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// CPU reference matching [`TONEMAP_HLSL`] for testing highlight roll-off and SDR white normalization.
#[allow(dead_code)]
pub(crate) fn tonemap_scrgb_pixel(r: f32, g: f32, b: f32, sdr_white_scrgb: f32) -> [u8; 3] {
    let inv = 1.0
        / if sdr_white_scrgb.is_finite() {
            sdr_white_scrgb.max(0.5)
        } else {
            1.0
        };
    let clean = |x: f32| {
        if x.is_finite() {
            x.max(0.0) * inv
        } else {
            0.0
        }
    };
    let mut c = [clean(r), clean(g), clean(b)];
    let peak = c[0].max(c[1]).max(c[2]);
    const KNEE: f32 = 0.85;
    if peak > KNEE {
        let excess = peak - KNEE;
        let head = 1.0 - KNEE;
        let new_peak = KNEE + head * (excess / (head + excess));
        let scale = new_peak / peak;
        c[0] *= scale;
        c[1] *= scale;
        c[2] *= scale;
    }
    [
        (linear_to_srgb_cpu(c[0]) * 255.0).round() as u8,
        (linear_to_srgb_cpu(c[1]) * 255.0).round() as u8,
        (linear_to_srgb_cpu(c[2]) * 255.0).round() as u8,
    ]
}

/// Returns `Some(sdr_white_scrgb)` when Windows HDR (Advanced Color) is enabled for `source`'s monitor.
fn detect_hdr_for_source(source: SourceId) -> Option<f32> {
    let monitor = match source {
        SourceId::Display(handle) => HMONITOR(handle as usize as _),
        SourceId::Window(handle) => unsafe {
            MonitorFromWindow(HWND(handle as usize as _), MONITOR_DEFAULTTONEAREST)
        },
    };
    if monitor.0.is_null() {
        return None;
    }
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(monitor, (&raw mut mi).cast()) }.as_bool() {
        return None;
    }
    let monitor_len = mi
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(mi.szDevice.len());
    let monitor_name = &mi.szDevice[..monitor_len];

    let mut paths = Vec::new();
    for _ in 0..2 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        if unsafe {
            GetDisplayConfigBufferSizes(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                &mut mode_count,
            )
        } != ERROR_SUCCESS
        {
            return None;
        }
        paths.resize(path_count as usize, DISPLAYCONFIG_PATH_INFO::default());
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if err == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            break;
        }
        if err != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
    }

    for path in &paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&raw mut src_name.header) } != 0 {
            continue;
        }
        let name_len = src_name
            .viewGdiDeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(src_name.viewGdiDeviceName.len());
        if &src_name.viewGdiDeviceName[..name_len] != monitor_name {
            continue;
        }
        let mut color_info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                size: size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&raw mut color_info.header) } != 0 {
            return None;
        }
        // Bit 1 (0x2) in `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO` is `advancedColorEnabled`.
        let hdr_enabled = unsafe { (color_info.Anonymous.value & 0x2) != 0 };
        if !hdr_enabled {
            return None;
        }
        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let sdr_white = if unsafe { DisplayConfigGetDeviceInfo(&raw mut white.header) } == 0
            && white.SDRWhiteLevel > 0
        {
            (white.SDRWhiteLevel as f32 / 1000.0).clamp(1.0, 6.0)
        } else {
            2.5
        };
        return Some(sdr_white);
    }
    None
}

/// The official `graphicsCaptureStaleFrameTimeoutMs` (`eJ` = 5 s in module 754712, passed to `setGoLiveSource`): how
/// long a Windows Graphics Capture source may deliver nothing before the capturer acts on it.
pub(crate) const GRAPHICS_CAPTURE_STALE: Duration = Duration::from_secs(5);

/// What a share does about a source that stopped delivering frames. The native capturer logs both, in this order of
/// words: "stale frame, asking for repaint" and "stale frame, resetting".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stale {
    /// Ask the shared window to paint again, so the compositor hands over a new frame.
    Repaint,
    /// Recreate the frame pool, as after a resize.
    Reset,
}

/// The step due after `since_fresh` without a new frame when `taken` steps have already been taken since the last
/// fresh one: a repaint after one timeout, then a reset after each further one.
pub(crate) fn stale_step(since_fresh: Duration, taken: u32) -> Option<Stale> {
    if since_fresh < GRAPHICS_CAPTURE_STALE.saturating_mul(taken.saturating_add(1)) {
        return None;
    }
    Some(if taken == 0 {
        Stale::Repaint
    } else {
        Stale::Reset
    })
}

type SharedReader = Arc<Mutex<Locked<(Reader, Box<dyn FnMut(Frame) + Send>)>>>;

pub(crate) struct Capture {
    pool: Direct3D11CaptureFramePool,
    reader: SharedReader,
    window: Option<u64>,
    hdr_capable: bool,
    closed_flag: Arc<AtomicBool>,
    dispatcher_queue: Option<DispatcherQueueController>,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    arrived: i64,
    closed: i64,
    /// Keeps the capture thread out of Windows EcoQoS throttling for the lifetime of the share.
    _unthrottled: crate::throttle::Guard,
}

impl Capture {
    /// Starts capturing `source`. `want` is asked before each frame is read back, so a frame the consumer would drop
    /// costs no copy. `deliver` runs on a system thread-pool thread for each frame that was wanted. `cancel` abandons
    /// a pending consent prompt.
    pub(crate) fn start(
        source: SourceId,
        cursor: bool,
        fps: u32,
        cancel: &AtomicBool,
        want: impl Fn() -> bool + Send + Sync + 'static,
        deliver: impl FnMut(Frame) + Send + 'static,
        on_closed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        // SAFETY: WinRT activation needs an initialized apartment on this thread; an already-initialized mode is
        // harmless because only the calls below decide the outcome. The process-wide MTA usage keeps the
        // multithreaded apartment (and the activation factories cached in it) alive when the last thread that
        // initialized it exits, which otherwise leaves later captures calling a freed factory.
        unsafe {
            static MTA: std::sync::OnceLock<()> = std::sync::OnceLock::new();
            MTA.get_or_init(|| {
                let _ = CoIncrementMTAUsage();
            });
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        // `GraphicsCaptureItem::Closed` is delivered via a DispatcherQueue bound to the creating thread. Creating one
        // here lets WinRT post closure notifications into this thread's message queue (pumped in `pump_events`).
        // SAFETY: plain stack options struct; a thread that already owns a DispatcherQueue returns an error ignored here.
        let dispatcher_queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })
        }
        .ok();
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(Error::unavailable(
                "Windows Graphics Capture is unavailable on this Windows build",
            ));
        }
        // Windows 11 keeps a per-application consent; an application that never asks is denied and the Settings page
        // lists no request. Asking here shows the system prompt once.
        request_access(cancel)?;
        let item = create_item(source)?;
        let size = item.Size().map_err(|e| refusal(&e))?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(Error::unavailable("the selected source has no size"));
        }
        let (device, context) = create_device()?;
        let dxgi: IDXGIDevice = device.cast().map_err(|e| failed("dxgi device", &e))?;
        // SAFETY: `dxgi` is a live DXGI device on the D3D11 device above.
        let d3d: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|inspectable| inspectable.cast())
            .map_err(|e| failed("WinRT device", &e))?;
        let mut pool_format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let mut sdr_white_scrgb = 1.0_f32;
        let mut tonemapper = None;
        let mut hdr_capable = false;
        let mut pool = None;
        if let Some(sdr_white) = detect_hdr_for_source(source) {
            match (
                HdrTonemapper::new(&device),
                Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &d3d,
                    DirectXPixelFormat::R16G16B16A16Float,
                    POOL_BUFFERS,
                    size,
                ),
            ) {
                (Ok(tm), Ok(hdr_pool)) => {
                    tracing::info!(
                        sdr_white,
                        "enabled HDR scRGB capture with GPU tonemapping"
                    );
                    pool_format = DirectXPixelFormat::R16G16B16A16Float;
                    sdr_white_scrgb = sdr_white;
                    tonemapper = Some(tm);
                    hdr_capable = true;
                    pool = Some(hdr_pool);
                }
                (Err(err), _) | (_, Err(err)) => {
                    tracing::warn!("HDR capture init failed, falling back to SDR BGRA: {err}");
                }
            }
        }
        let pool = match pool {
            Some(pool) => pool,
            None => Direct3D11CaptureFramePool::CreateFreeThreaded(
                &d3d,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                POOL_BUFFERS,
                size,
            )
            .map_err(|e| failed("frame pool", &e))?,
        };
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| failed("capture session", &e))?;
        {
            let _ = session.SetIsCursorCaptureEnabled(cursor);
        }
        // Pace WGC callbacks proportionally to the requested stream rate (with a 10% phase margin) instead of waking
        // every 1 ms regardless of stream FPS. Builds without the property keep the default.
        let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan {
            Duration: min_update_interval_100ns(fps),
        });
        // Hide the yellow border where the system allows it; older builds keep the default.
        let _ = session.SetIsBorderRequired(false);
        let reader: SharedReader = Arc::new(Mutex::new(Locked((
            Reader {
                device,
                context,
                d3d,
                staging: None,
                window: match source {
                    SourceId::Window(handle) => Some(HWND(handle as usize as _)),
                    SourceId::Display(_) => None,
                },
                last_size: size,
                pool_format,
                sdr_white_scrgb,
                tonemapper,
                buffers: BufferPool::new(),
            },
            Box::new(deliver) as Box<dyn FnMut(Frame) + Send>,
        ))));
        let handler = {
            let reader = reader.clone();
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                // Keep WinRT's free-threaded frame-arrival thread-pool thread out of Windows EcoQoS throttling
                // while the app is unfocused (e.g. Alt-Tabbed to a game/fullscreen window during screen share).
                thread_local! {
                    static CALLBACK_UNTHROTTLED: crate::throttle::Guard = crate::throttle::Guard::acquire();
                }
                CALLBACK_UNTHROTTLED.with(|_| {});
                let Some(pool) = pool.as_ref() else {
                    return Ok(());
                };
                let Some(frame) =
                    drain_latest(|| pool.TryGetNextFrame().ok().map(|f| ClosingFrame(Some(f))))
                else {
                    return Ok(());
                };
                if !want() {
                    return Ok(());
                }
                let at = Instant::now();
                let Ok(mut guard) = reader.try_lock() else {
                    return Ok(());
                };
                let Locked((reader, deliver)) = &mut *guard;
                if let Ok(Some(captured)) = read_frame(reader, pool, frame, at) {
                    deliver(captured);
                }
                Ok(())
            })
        };
        let arrived = pool
            .FrameArrived(&handler)
            .map_err(|e| failed("frame events", &e))?;
        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_signal = closed_flag.clone();
        let closed_handler =
            TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed_signal.store(true, Ordering::Release);
                on_closed();
                Ok(())
            });
        let closed = item
            .Closed(&closed_handler)
            .map_err(|e| failed("close events", &e))?;
        session.StartCapture().map_err(|e| refusal(&e))?;
        Ok(Self {
            pool,
            reader,
            window: match source {
                SourceId::Window(handle) => Some(handle),
                SourceId::Display(_) => None,
            },
            hdr_capable,
            closed_flag,
            dispatcher_queue,
            session,
            item,
            arrived,
            closed,
            _unthrottled: crate::throttle::Guard::acquire(),
        })
    }
}

impl Capture {
    /// Whether this capture session initialized an HDR `R16G16B16A16Float` pool with GPU tonemapping.
    pub(crate) fn hdr_capable(&self) -> bool {
        self.hdr_capable
    }

    /// Drains queued WinRT DispatcherQueue messages on this capture thread so `GraphicsCaptureItem::Closed` fires.
    pub(crate) fn pump_events(&self) {
        if self.dispatcher_queue.is_none() {
            return;
        }
        let mut msg = MSG::default();
        for _ in 0..64 {
            // SAFETY: `msg` is stack-allocated and owned by this loop; dispatches only this thread's queued messages.
            let has = unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
            if !has {
                break;
            }
            if msg.message == WM_QUIT {
                break;
            }
            // SAFETY: `msg` came from `PeekMessageW` on this thread.
            unsafe {
                let _ = TranslateMessage(&raw const msg);
                let _ = DispatchMessageW(&raw const msg);
            }
        }
    }

    /// Whether the captured window or display is still alive. Minimizing keeps `IsWindow` true, so minimizing does not
    /// trigger closure.
    pub(crate) fn is_source_alive(&self) -> bool {
        if self.closed_flag.load(Ordering::Acquire) {
            return false;
        }
        if let Some(handle) = self.window {
            return window_handle_exists(handle);
        }
        true
    }

    /// Acts on a stale source (see [`stale_step`]). Returns `false` if the captured source is no longer alive.
    pub(crate) fn refresh(&self, step: Stale) -> bool {
        if !self.is_source_alive() {
            return false;
        }
        match step {
            Stale::Repaint => {
                // A display has nothing to repaint: a still desktop is simply still.
                let Some(handle) = self.window else {
                    return true;
                };
                // SAFETY: a stale handle makes the call fail; nothing is read back.
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::RedrawWindow(
                        Some(HWND(handle as usize as _)),
                        None,
                        None,
                        windows::Win32::Graphics::Gdi::RDW_INVALIDATE
                            | windows::Win32::Graphics::Gdi::RDW_FRAME
                            | windows::Win32::Graphics::Gdi::RDW_ALLCHILDREN,
                    );
                }
                self.is_source_alive()
            }
            Stale::Reset => {
                let Ok(size) = self.item.Size() else {
                    return self.is_source_alive();
                };
                if size.Width <= 0 || size.Height <= 0 {
                    return self.is_source_alive();
                }
                let mut guard = self.reader.lock().unwrap_or_else(|e| e.into_inner());
                let Locked((reader, _)) = &mut *guard;
                if self
                    .pool
                    .Recreate(&reader.d3d, reader.pool_format, POOL_BUFFERS, size)
                    .is_ok()
                {
                    reader.last_size = size;
                }
                true
            }
        }
    }
}

/// Checks whether a Win32 window handle still exists. Stays `true` while the window is minimized.
pub(crate) fn window_handle_exists(handle: u64) -> bool {
    if handle == 0 {
        return false;
    }
    // SAFETY: `IsWindow` validates the HWND without dereferencing user memory.
    unsafe { IsWindow(Some(HWND(handle as usize as _))).as_bool() }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.arrived);
        let _ = self.item.RemoveClosed(self.closed);
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(queue) = self.dispatcher_queue.take() {
            let _ = queue.ShutdownQueueAsync();
            let mut msg = MSG::default();
            for _ in 0..16 {
                // SAFETY: draining final dispatcher messages on shutdown.
                if !unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    break;
                }
                if msg.message != WM_QUIT {
                    // SAFETY: `msg` came from `PeekMessageW` on this thread.
                    unsafe {
                        let _ = TranslateMessage(&raw const msg);
                        let _ = DispatchMessageW(&raw const msg);
                    }
                }
            }
        }
    }
}

fn create_item(source: SourceId) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| failed("capture interop", &e))?;
    // SAFETY: the handle is only used for this call; a stale one makes it fail.
    unsafe {
        match source {
            SourceId::Display(handle) => interop
                .CreateForMonitor::<GraphicsCaptureItem>(HMONITOR(handle as usize as _))
                .map_err(|e| {
                    if e.code().0 as u32 == ACCESS_DENIED {
                        Error::unavailable(DENIED)
                    } else {
                        Error::unavailable("Selected display is no longer available")
                    }
                }),
            SourceId::Window(handle) => interop
                .CreateForWindow::<GraphicsCaptureItem>(HWND(handle as usize as _))
                .map_err(|e| {
                    if e.code().0 as u32 == ACCESS_DENIED {
                        Error::unavailable(DENIED)
                    } else {
                        Error::unavailable(
                            "Selected window is no longer available or cannot be captured",
                        )
                    }
                }),
        }
    }
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    // SAFETY: the out-pointers refer to initialized locals.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|_| Error::unavailable("The graphics driver could not start screen capture"))?;
    match (device, context) {
        (Some(device), Some(context)) => Ok((device, context)),
        _ => Err(Error::unavailable(
            "The graphics driver could not start screen capture",
        )),
    }
}

/// Maps the staging texture and reads its BGRA rows into a pooled host buffer.
///
/// # Safety
/// The caller must guarantee that `CopySubresourceRegion` into `reader.staging` already ran under the reader lock.
unsafe fn map_staging(
    reader: &Reader,
    width: u32,
    height: u32,
    at: Instant,
    hdr: bool,
) -> windows::core::Result<Frame> {
    let Some((staging, _, _, _)) = reader.staging.as_ref() else {
        return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8000_4005_u32 as i32,
        )));
    };
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        reader
            .context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let row_bytes = width as usize * 4;
        let needed = row_bytes * height as usize;
        let mut data = reader.buffers.take(needed);
        let pitch = mapped.RowPitch as usize;
        let source = mapped.pData.cast::<u8>();
        if !source.is_null() && pitch >= row_bytes {
            if pitch == row_bytes {
                data.extend_from_slice(std::slice::from_raw_parts(source, needed));
            } else {
                for row in 0..height as usize {
                    data.extend_from_slice(std::slice::from_raw_parts(
                        source.add(row * pitch),
                        row_bytes,
                    ));
                }
            }
        }
        reader.context.Unmap(staging, 0);
        if data.len() != needed {
            reader.buffers.put(data);
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x8000_4005_u32 as i32,
            )));
        }
        Ok(Frame {
            width,
            height,
            data,
            at,
            hdr,
            pool: Some(Arc::clone(&reader.buffers)),
        })
    }
}

/// Where a shared window's client area sits in its capture right now.
fn window_crop(window: HWND, content: (u32, u32)) -> Option<Crop> {
    let geometry = super::enumerate::client_geometry(window)?;
    client_crop(
        geometry.frame,
        geometry.client_origin,
        geometry.client_size,
        content,
    )
}

/// Copies the frame's texture (a window's client area only) to the staging texture, releases the WGC frame, and
/// reads that same picture back. Each delivered frame is the one that just arrived, stamped with its own arrival: an
/// earlier ping-pong ring handed over the previous picture, so a still source never delivered its last one and the
/// first frame after a pause went out with the stale timestamp of the frame before it.
fn read_frame(
    reader: &mut Reader,
    pool: &Direct3D11CaptureFramePool,
    mut frame: ClosingFrame,
    at: Instant,
) -> windows::core::Result<Option<Frame>> {
    let raw_frame = frame.as_ref().ok_or_else(|| {
        windows::core::Error::from_hresult(windows::core::HRESULT(0x8000_4005_u32 as i32))
    })?;
    let content = raw_frame.ContentSize()?;
    if content.Width <= 0 || content.Height <= 0 {
        return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8000_4005_u32 as i32,
        )));
    }
    let resized =
        content.Width != reader.last_size.Width || content.Height != reader.last_size.Height;
    let surface = raw_frame.Surface()?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    // SAFETY: the texture is the frame's own; CopySubresourceRegion, Map and Unmap execute sequentially under the
    // reader lock, and the WGC frame closes before any pool.Recreate or Map.
    unsafe {
        let texture: ID3D11Texture2D = access.GetInterface()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let visible = (
            (content.Width as u32).min(desc.Width),
            (content.Height as u32).min(desc.Height),
        );
        let crop = reader
            .window
            .and_then(|window| window_crop(window, visible))
            .unwrap_or(Crop {
                x: 0,
                y: 0,
                width: visible.0,
                height: visible.1,
            });
        let is_hdr_frame = desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let staging_format = if is_hdr_frame {
            DXGI_FORMAT_B8G8R8A8_UNORM
        } else {
            desc.Format
        };
        if reader
            .staging
            .as_ref()
            .is_none_or(|(_, w, h, f)| *w != crop.width || *h != crop.height || *f != staging_format)
        {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: crop.width,
                Height: crop.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: staging_format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            reader
                .device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            reader.staging = staging.map(|tex| (tex, crop.width, crop.height, staging_format));
        }
        let Some((staging, _, _, _)) = reader.staging.as_ref() else {
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x8000_4005_u32 as i32,
            )));
        };
        if is_hdr_frame {
            let sdr_white_scrgb = reader.sdr_white_scrgb;
            let Some(tonemapper) = reader.tonemapper.as_mut() else {
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                    0x8000_4005_u32 as i32,
                )));
            };
            tonemapper.tonemap_to_staging(
                &reader.device,
                &reader.context,
                &texture,
                crop,
                sdr_white_scrgb,
                staging,
            )?;
        } else {
            let region = D3D11_BOX {
                left: crop.x,
                top: crop.y,
                front: 0,
                right: crop.x + crop.width,
                bottom: crop.y + crop.height,
                back: 1,
            };
            reader
                .context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, 0, Some(&region));
        }
        // Release the WGC frame pool slot before pool.Recreate and the CPU Map so swapchains are never held.
        drop(texture);
        drop(access);
        drop(surface);
        frame.close_now();
        if resized {
            // The source was resized: later frames come at the new size.
            reader.last_size = content;
            pool.Recreate(&reader.d3d, reader.pool_format, POOL_BUFFERS, content)?;
        }
        map_staging(reader, crop.width, crop.height, at, is_hdr_frame).map(Some)
    }
}

/// Asks Windows for programmatic and best-effort borderless capture consent, giving up at once when `cancel` is set.
fn request_access(cancel: &AtomicBool) -> Result<()> {
    let Ok(operation) =
        GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Programmatic)
    else {
        // Builds without the consent API report their decision through the capture item instead.
        return Ok(());
    };
    let deadline = Instant::now() + CONSENT_TIMEOUT;
    while operation.Status().is_ok_and(|status| status.0 == 0) {
        if cancel.load(Ordering::Acquire) {
            return Err(Error::unavailable("Screen sharing was cancelled"));
        }
        if Instant::now() >= deadline {
            // Nobody answered; let the capture item give its own verdict.
            return Ok(());
        }
        std::thread::sleep(CONSENT_POLL);
    }
    match operation.GetResults() {
        // Only a decision the user made is trusted: an unpackaged executable reports NotDeclaredByApp even where
        // capture is already allowed, and that decision still belongs to the capture item.
        Ok(status)
            if status == AppCapabilityAccessStatus::DeniedByUser
                || status == AppCapabilityAccessStatus::DeniedBySystem =>
        {
            return Err(Error::unavailable(DENIED));
        }
        _ => {}
    }
    if let Ok(borderless) =
        GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
    {
        let border_deadline = Instant::now() + CONSENT_TIMEOUT.min(Duration::from_millis(250));
        while borderless.Status().is_ok_and(|status| status.0 == 0) {
            if cancel.load(Ordering::Acquire) {
                return Err(Error::unavailable("Screen sharing was cancelled"));
            }
            if Instant::now() >= border_deadline {
                break;
            }
            std::thread::sleep(CONSENT_POLL);
        }
    }
    Ok(())
}

fn refusal(error: &windows::core::Error) -> Error {
    if error.code().0 as u32 == ACCESS_DENIED {
        Error::unavailable(DENIED)
    } else {
        Error::unavailable(format!("Screen capture could not be started: {error}"))
    }
}

fn failed(what: &str, error: &windows::core::Error) -> Error {
    Error::unavailable(format!(
        "Screen capture could not be started ({what}): {error}"
    ))
}

fn min_update_interval_100ns(fps: u32) -> i64 {
    (10_000_000_i64 / i64::from(fps.clamp(1, 240))) * 9 / 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_update_interval_scales_with_target_fps() {
        assert_eq!(min_update_interval_100ns(30), 299_999);
        assert_eq!(min_update_interval_100ns(60), 149_999);
        assert!(min_update_interval_100ns(0) > min_update_interval_100ns(30));
    }

    #[test]
    fn frame_drop_recycles_buffer_up_to_pool_limit() {
        let pool = BufferPool::new();
        let data = pool.take(4096);
        let ptr = data.as_ptr();
        let cap = data.capacity();
        assert!(cap >= 4096);

        let frame = Frame {
            width: 32,
            height: 32,
            data,
            at: Instant::now(),
            hdr: false,
            pool: Some(Arc::clone(&pool)),
        };
        drop(frame);

        let reused = pool.take(4096);
        assert_eq!(reused.as_ptr(), ptr);
        assert_eq!(reused.capacity(), cap);
        assert!(reused.is_empty());

        for _ in 0..(FRAME_POOL_LIMIT + 3) {
            pool.put(vec![0u8; 4096]);
        }
        assert_eq!(pool.0.lock().unwrap().len(), FRAME_POOL_LIMIT);
    }

    #[test]
    fn drain_latest_drops_superseded_frames_immediately_and_handles_empty() {
        use std::cell::Cell;
        use std::collections::VecDeque;
        use std::rc::Rc;

        struct Counted(usize, Rc<Cell<usize>>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.1.set(self.1.get() + 1);
            }
        }

        let empty: Option<Counted> = drain_latest(|| None);
        assert!(empty.is_none());

        let drops = Rc::new(Cell::new(0));
        let mut queue: VecDeque<Counted> =
            (1..=4).map(|id| Counted(id, Rc::clone(&drops))).collect();
        let kept = drain_latest(|| queue.pop_front()).unwrap();
        assert_eq!(kept.0, 4);
        assert_eq!(drops.get(), 3);
        drop(kept);
        assert_eq!(drops.get(), 4);
    }

    /// The crop assumes a window's capture covers its extended frame bounds: the capture item's size must equal them.
    #[test]
    #[ignore = "reads the geometry of the windows on this desktop"]
    fn window_captures_cover_the_extended_frame_bounds() {
        let mut checked = 0;
        for source in super::super::sources().unwrap() {
            let SourceId::Window(handle) = source.id else {
                continue;
            };
            let window = HWND(handle as usize as _);
            let Some(super::super::enumerate::Geometry {
                frame,
                client_origin: origin,
                client_size: client,
            }) = super::super::enumerate::client_geometry(window)
            else {
                continue;
            };
            let Ok(item) = create_item(source.id) else {
                continue;
            };
            let size = item.Size().unwrap();
            println!(
                "{:?}: item {}x{}, frame {:?} = {}x{}, client at {:?} {:?}, shared {}x{}",
                source.name,
                size.Width,
                size.Height,
                frame,
                frame.2 - frame.0,
                frame.3 - frame.1,
                origin,
                client,
                source.width,
                source.height
            );
            assert_eq!(
                (size.Width, size.Height),
                (frame.2 - frame.0, frame.3 - frame.1)
            );
            checked += 1;
        }
        println!("{checked} windows checked");
    }

    #[test]
    fn a_stale_source_is_repainted_after_five_seconds_then_reset_every_five() {
        let s = Duration::from_secs;
        assert_eq!(GRAPHICS_CAPTURE_STALE, s(5));
        assert_eq!(stale_step(Duration::from_millis(4_999), 0), None);
        assert_eq!(stale_step(s(5), 0), Some(Stale::Repaint));
        // Once repainted, nothing until a second timeout has passed, then a reset per timeout.
        assert_eq!(stale_step(s(7), 1), None);
        assert_eq!(stale_step(s(10), 1), Some(Stale::Reset));
        assert_eq!(stale_step(s(12), 2), None);
        assert_eq!(stale_step(s(15), 2), Some(Stale::Reset));
    }

    #[test]
    fn window_shares_crop_to_the_client_area_on_even_sides() {
        // A 1000x700 frame at (100, 50); the client area starts 8 px in and 31 px down and is 984x661.
        let crop = client_crop((100, 50, 1100, 750), (108, 81), (984, 661), (1000, 700)).unwrap();
        assert_eq!(
            crop,
            Crop {
                x: 8,
                y: 31,
                width: 984,
                height: 660
            }
        );
        // A client area larger than the delivered content is clamped to it.
        let crop = client_crop((0, 0, 800, 600), (0, 30), (800, 600), (800, 600)).unwrap();
        assert_eq!((crop.width, crop.height), (800, 570));
        // A client area with no size (minimized) or outside the frame keeps the whole frame.
        // A borderless client area reaching past the frame keeps the part inside it.
        let crop = client_crop((0, 0, 800, 600), (-1, -1), (802, 602), (800, 600)).unwrap();
        assert_eq!((crop.x, crop.y, crop.width, crop.height), (0, 0, 800, 600));
        assert_eq!(
            client_crop((0, 0, 800, 600), (0, 0), (0, 0), (800, 600)),
            None
        );
        assert_eq!(
            client_crop((0, 0, 800, 600), (900, 0), (10, 10), (800, 600)),
            None
        );
    }

    #[test]
    fn closed_or_destroyed_window_handle_is_not_alive() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
        };
        use windows::core::PCWSTR;

        assert!(!window_handle_exists(0));
        assert!(!window_handle_exists(0x00FF_FFFF));

        let class: [u16; 7] = [
            b'S' as u16,
            b'T' as u16,
            b'A' as u16,
            b'T' as u16,
            b'I' as u16,
            b'C' as u16,
            0,
        ];
        // SAFETY: creates and destroys a message-only STATIC window with valid null-terminated UTF-16 class name.
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .expect("message-only test window");
            let raw = hwnd.0 as usize as u64;
            assert!(window_handle_exists(raw));
            let _ = DestroyWindow(HWND(raw as usize as _));
            assert!(!window_handle_exists(raw));
        }
    }

    /// The first frames of the primary display: each one handed over is the picture that just arrived, so its
    /// arrival time is fresh when it is delivered.
    #[test]
    #[ignore = "captures the primary display"]
    fn delivered_frames_are_the_ones_that_just_arrived() {
        let display = super::super::sources()
            .unwrap()
            .into_iter()
            .find(|source| matches!(source.id, SourceId::Display(_)))
            .expect("a display");
        let (send, receive) = std::sync::mpsc::sync_channel::<(Instant, Instant)>(8);
        let cancel = AtomicBool::new(false);
        let _capture = Capture::start(
            display.id,
            false,
            60,
            &cancel,
            || true,
            move |frame| {
                let _ = send.try_send((frame.at, Instant::now()));
            },
            || {},
        )
        .unwrap();
        let (at, delivered) = receive
            .recv_timeout(Duration::from_secs(3))
            .expect("a first frame");
        // The first frame comes at once, not when a second one arrives.
        assert!(delivered.duration_since(at) < Duration::from_millis(100));
        // The read-back of each following frame, copy and map included, against a 60 fps frame interval.
        let mut waits: Vec<Duration> = (0..30)
            .filter_map(|_| receive.recv_timeout(Duration::from_secs(2)).ok())
            .map(|(at, delivered)| delivered.duration_since(at))
            .collect();
        waits.sort();
        if let (Some(median), Some(worst)) = (waits.get(waits.len() / 2), waits.last()) {
            println!(
                "{} frames: read-back median {median:?}, worst {worst:?}",
                waits.len()
            );
        }
    }

    #[test]
    fn hdr_tonemap_normalizes_sdr_white_rolls_off_highlights_and_preserves_hue() {
        assert_eq!(tonemap_scrgb_pixel(0.0, 0.0, 0.0, 2.5), [0, 0, 0]);
        assert_eq!(tonemap_scrgb_pixel(-0.2, f32::NAN, 0.0, 2.5), [0, 0, 0]);

        // Mid-gray (0.214 * sdr_white -> sRGB ~0.5 = 127)
        let mid = tonemap_scrgb_pixel(2.5 * 0.214, 2.5 * 0.214, 2.5 * 0.214, 2.5);
        assert!(mid[0] >= 125 && mid[0] <= 129, "mid={mid:?}");

        // SDR white at configured white level (2.5 scRGB = 200 nits) stays bright
        let sdr_white = tonemap_scrgb_pixel(2.5, 2.5, 2.5, 2.5);
        assert!(sdr_white[0] >= 244 && sdr_white[0] < 255, "sdr_white={sdr_white:?}");

        // Bright HDR highlights compress monotonically below/up to 255 without clipping below SDR white
        let hdr_4x = tonemap_scrgb_pixel(10.0, 10.0, 10.0, 2.5);
        let hdr_10x = tonemap_scrgb_pixel(25.0, 25.0, 25.0, 2.5);
        assert!(hdr_4x[0] > sdr_white[0] && hdr_4x[0] <= hdr_10x[0]);

        // Colored highlight preserves channel ordering
        let warm = tonemap_scrgb_pixel(8.0, 4.0, 1.0, 2.5);
        assert!(warm[0] > warm[1] && warm[1] > warm[2], "warm={warm:?}");
    }
}
