//! Media Foundation camera capture, with DirectShow for devices registered only there. Native callbacks copy one bounded
//! sample and never encode or scale. Adapted from Serein's `crates/discord-voice/src/camera/windows.rs` (MIT OR
//! Apache-2.0); this path accepts any bounded camera resolution (including 1080p, 4K, portrait and odd sizes), decodes
//! MJPEG, NV12, I420, YUY2, RGB32 and RGB24, and scales to the requested target in software.
#![allow(unsafe_code)]

mod directshow;

use super::format::{self, Mode, PixelFormat, Target, valid_dimensions};
use super::frame::{self, CaptureFormat, MAX_ROW_PADDING};
use super::{CameraDevice, DeviceRef};
use crate::Result;
use crate::mfrt::Runtime;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use tracing::debug;
use windows::{
    Win32::{Media::MediaFoundation::*, System::Com::CoTaskMemFree},
    core::{GUID, HRESULT, Interface, Ref, implement},
};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const UNAVAILABLE: &str = "Camera is busy or unavailable. Check Windows Settings > Privacy & security > Camera and allow desktop apps to access your camera.";
const TIMEOUT: &str = "Camera stopped delivering frames; check the device and try again";

type R<T> = std::result::Result<T, &'static str>;

struct Source(IMFMediaSource);
impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: owned media source; Shutdown releases the camera, including on errors.
        unsafe {
            let _ = self.0.Shutdown();
        }
    }
}

struct RawSample {
    bytes: Vec<u8>,
    first: usize,
    format: CaptureFormat,
}

struct ReadResult {
    changed: bool,
    sample: Option<RawSample>,
}

#[implement(IMFSourceReaderCallback)]
struct Callback {
    send: SyncSender<R<ReadResult>>,
    format: Arc<Mutex<CaptureFormat>>,
}

impl IMFSourceReaderCallback_Impl for Callback_Impl {
    fn OnReadSample(
        &self,
        status: HRESULT,
        _: u32,
        flags: u32,
        _: i64,
        sample: Ref<'_, IMFSample>,
    ) -> windows::core::Result<()> {
        let failed = MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0;
        let changed = flags
            & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0
                | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0) as u32
            != 0;
        let result = if status.is_err() || flags & failed as u32 != 0 {
            debug!(
                ?status,
                flags, "Media Foundation camera OnReadSample failed"
            );
            Err(UNAVAILABLE)
        } else if changed {
            // Re-query the active media type on the worker thread before reading subsequent samples.
            Ok(ReadResult {
                changed: true,
                sample: None,
            })
        } else {
            let current = *self.format.lock().unwrap_or_else(|e| e.into_inner());
            sample
                .as_ref()
                .map(|sample| copy_sample(sample, current))
                .transpose()
                .map(|sample| ReadResult {
                    changed: false,
                    sample,
                })
        };
        // Only one ReadSample is outstanding; no COM sample is retained in the channel.
        let _ = self.send.try_send(result);
        Ok(())
    }

    fn OnFlush(&self, _: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnEvent(&self, _: u32, event: Ref<'_, IMFMediaEvent>) -> windows::core::Result<()> {
        // SAFETY: the event is borrowed only during this callback.
        if let Some(event) = event.as_ref()
            && let Ok(status) = unsafe { event.GetStatus() }
            && status.is_err()
        {
            debug!(?status, "Media Foundation camera event reported error");
            let _ = self.send.try_send(Err(UNAVAILABLE));
        }
        Ok(())
    }
}

/// Runs the DirectShow graph on a thread of its own: its filters (OBS's virtual camera among them) expect a
/// single-threaded apartment, while this thread is in the multithreaded one Media Foundation and the hardware encoder
/// hold. Frames come back over a channel.
fn run_directshow(
    stop: &AtomicBool,
    device: Option<DeviceRef<'_>>,
    target: Target,
    opened: &mut dyn FnMut(),
    emit: &mut dyn FnMut(Vec<u8>) -> Result<()>,
) -> Result<()> {
    enum Message {
        Opened,
        Frame(Vec<u8>),
        Done(Result<()>),
    }
    let inner_stop = AtomicBool::new(false);
    let (send, receive) = mpsc::sync_channel::<Message>(2);
    thread::scope(|scope| {
        let graph = scope.spawn(|| {
            let (opened_send, frame_send) = (send.clone(), send.clone());
            let result = directshow::run(
                &inner_stop,
                device,
                target,
                &mut || {
                    let _ = opened_send.send(Message::Opened);
                },
                &mut |frame| {
                    frame_send
                        .send(Message::Frame(frame))
                        .map_err(|_| crate::Error::failed("camera consumer ended"))
                },
            );
            let _ = send.send(Message::Done(result));
        });
        let result = loop {
            if stop.load(Ordering::Acquire) {
                inner_stop.store(true, Ordering::Release);
            }
            match receive.recv_timeout(Duration::from_millis(50)) {
                Ok(Message::Opened) => opened(),
                Ok(Message::Frame(frame)) => {
                    if let Err(error) = emit(frame) {
                        inner_stop.store(true, Ordering::Release);
                        let _ = graph.join();
                        break Err(error);
                    }
                }
                Ok(Message::Done(result)) => break result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(()),
            }
        };
        inner_stop.store(true, Ordering::Release);
        result
    })
}

pub(super) fn run(
    stop: &AtomicBool,
    device: Option<DeviceRef<'_>>,
    target: Target,
    opened: &mut dyn FnMut(),
    emit: &mut dyn FnMut(Vec<u8>) -> Result<()>,
) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let _runtime = Runtime::open()?;
    let cameras = camera_sources()?;
    if matches!(device, Some(DeviceRef::DirectShow(_))) || (cameras.is_empty() && device.is_none())
    {
        return run_directshow(stop, device, target, opened, emit);
    }
    let fallback_name = match device {
        Some(DeviceRef::MediaFoundation(link)) => cameras.iter().find_map(|camera| {
            (device_link(camera).as_deref() == Some(link))
                .then(|| device_string(camera, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, 256))
                .flatten()
        }),
        _ => None,
    };
    let mut was_opened = false;
    let mf_result = run_mf(
        stop,
        cameras,
        device,
        target,
        &mut || {
            was_opened = true;
            opened();
        },
        emit,
    );
    if mf_result.is_err()
        && !was_opened
        && !stop.load(Ordering::Acquire)
        && let Ok(ds_devices) = directshow::devices()
    {
        let fallback_id = match device {
            None => ds_devices.first().map(|d| d.id.clone()),
            Some(DeviceRef::MediaFoundation(_)) => fallback_name.as_deref().and_then(|name| {
                ds_devices
                    .iter()
                    .find(|d| d.name == name)
                    .map(|d| d.id.clone())
            }),
            Some(DeviceRef::DirectShow(_) | DeviceRef::V4l2(_)) => None,
        };
        if let Some(id) = fallback_id
            && let Ok(dref) = super::parse_device_id(&id)
        {
            debug!(
                error = ?mf_result.as_ref().err(),
                fallback = %id,
                "Media Foundation camera failed before opening; falling back to DirectShow"
            );
            return run_directshow(stop, Some(dref), target, opened, emit);
        }
    }
    mf_result
}

fn run_mf(
    stop: &AtomicBool,
    cameras: Vec<IMFActivate>,
    device: Option<DeviceRef<'_>>,
    target: Target,
    opened: &mut dyn FnMut(),
    emit: &mut dyn FnMut(Vec<u8>) -> Result<()>,
) -> Result<()> {
    let frame_interval = Duration::from_nanos(1_000_000_000 / u64::from(target.fps.max(1)));
    let source = selected_camera(cameras, device)?;
    let (send, receive) = mpsc::sync_channel(1);
    let active_format = Arc::new(Mutex::new(CaptureFormat {
        pixel: PixelFormat::Rgb32,
        width: target.width,
        height: target.height,
        stride: 0,
    }));
    let callback: IMFSourceReaderCallback = Callback {
        send,
        format: active_format.clone(),
    }
    .into();
    // SAFETY: COM objects stay on this MTA thread; the callback owns only thread-safe Rust state. All out parameters
    // are initialized and errors retain RAII cleanup.
    let reader = unsafe {
        let attributes = attributes(2)?;
        attributes
            .SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)
            .map_err(|error| {
                debug!(?error, "SetUnknown(MF_SOURCE_READER_ASYNC_CALLBACK) failed");
                UNAVAILABLE
            })?;
        // Best-effort: advanced video processing enables MF MFT colour conversion and MJPEG decoding when needed.
        if let Err(error) =
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
        {
            debug!(
                ?error,
                "MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING not set"
            );
        }
        let reader =
            MFCreateSourceReaderFromMediaSource(&source.0, &attributes).map_err(|error| {
                debug!(?error, "MFCreateSourceReaderFromMediaSource failed");
                UNAVAILABLE
            })?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|error| {
                debug!(?error, "SetStreamSelection(ALL, false) failed");
                UNAVAILABLE
            })?;
        let negotiated = negotiate_mode(&reader, target)?;
        debug!(
            ?negotiated,
            target_width = target.width,
            target_height = target.height,
            target_fps = target.fps,
            "Media Foundation camera negotiated"
        );
        *active_format.lock().unwrap_or_else(|e| e.into_inner()) = negotiated;
        reader.SetStreamSelection(VIDEO, true).map_err(|error| {
            debug!(?error, "SetStreamSelection(VIDEO, true) failed");
            UNAVAILABLE
        })?;
        reader
    };
    opened();
    let mut last_frame = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let requested = Instant::now();
        // SAFETY: the async reader returns immediately; callbacks never request more samples. A stalled device cannot
        // trap the thread in a synchronous ReadSample.
        unsafe { reader.ReadSample(VIDEO, 0, None, None, None, None) }.map_err(|error| {
            debug!(?error, "Media Foundation ReadSample failed");
            UNAVAILABLE
        })?;
        let result = loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if last_frame.elapsed() >= Duration::from_secs(5) {
                debug!("Media Foundation camera timed out waiting for frames");
                return Err(TIMEOUT.into());
            }
            match receive.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => break result?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(TIMEOUT.into()),
            }
        };
        if result.changed {
            let updated = read_active_format(&reader)?;
            debug!(?updated, "Media Foundation camera media type changed");
            *active_format.lock().unwrap_or_else(|e| e.into_inner()) = updated;
        }
        if let Some(raw) = result.sample {
            match frame::convert_to_rgba(
                &raw.bytes,
                raw.first,
                raw.format,
                target.width,
                target.height,
            ) {
                Ok(rgba) => {
                    last_frame = Instant::now();
                    if !stop.load(Ordering::Acquire) {
                        emit(rgba)?;
                    }
                }
                Err(error) if raw.format.pixel == PixelFormat::Mjpeg => {
                    // Webcams occasionally emit a partial MJPEG frame at stream start; skip it and wait for the next
                    // sample (the 5-second watchdog still fires if no valid frame arrives).
                    debug!(error, "skipping undecodable MJPEG camera sample");
                }
                Err(error) => {
                    debug!(error, format = ?raw.format, "camera sample conversion failed");
                    return Err(error.into());
                }
            }
        }
        if let Some(remaining) = frame_interval.checked_sub(requested.elapsed()) {
            thread::sleep(remaining);
        }
    }
    Ok(())
}

/// Maps a Media Foundation video subtype GUID to [`PixelFormat`].
fn pixel_format_from_guid(subtype: GUID) -> PixelFormat {
    if subtype == MFVideoFormat_NV12 {
        PixelFormat::Nv12
    } else if subtype == MFVideoFormat_I420 || subtype == MFVideoFormat_IYUV {
        PixelFormat::I420
    } else if subtype == MFVideoFormat_YUY2 {
        PixelFormat::Yuy2
    } else if subtype == MFVideoFormat_RGB32 || subtype == MFVideoFormat_ARGB32 {
        PixelFormat::Rgb32
    } else if subtype == MFVideoFormat_RGB24 {
        PixelFormat::Rgb24
    } else if subtype == MFVideoFormat_MJPG {
        PixelFormat::Mjpeg
    } else {
        PixelFormat::Other
    }
}

fn frame_size_u64(width: usize, height: usize) -> u64 {
    ((width as u64) << 32) | height as u64
}

/// Creates a partial video media type requesting `subtype` (and optionally `size`).
unsafe fn video_media_type(subtype: &GUID, size: Option<(usize, usize)>) -> R<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType().map_err(|error| {
            debug!(?error, "MFCreateMediaType failed");
            UNAVAILABLE
        })?;
        media
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|error| {
                debug!(?error, "SetGUID(MF_MT_MAJOR_TYPE) failed");
                UNAVAILABLE
            })?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype).map_err(|error| {
            debug!(?error, ?subtype, "SetGUID(MF_MT_SUBTYPE) failed");
            UNAVAILABLE
        })?;
        if let Some((width, height)) = size {
            media
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size_u64(width, height))
                .map_err(|error| {
                    debug!(?error, width, height, "SetUINT64(MF_MT_FRAME_SIZE) failed");
                    UNAVAILABLE
                })?;
        }
        Ok(media)
    }
}

/// Tries setting `reader` to one of the candidate output subtypes without forcing a resize.
unsafe fn try_converted_output(
    reader: &IMFSourceReader,
    subtypes: &[GUID],
    size: Option<(usize, usize)>,
) -> Option<CaptureFormat> {
    for subtype in subtypes {
        let Ok(output) = (unsafe { video_media_type(subtype, size) }) else {
            continue;
        };
        match unsafe { reader.SetCurrentMediaType(VIDEO, None, &output) } {
            Ok(()) => match read_active_format(reader) {
                Ok(active) => return Some(active),
                Err(reason) => debug!(reason, ?subtype, "negotiated output type unusable"),
            },
            Err(error) => {
                debug!(?error, ?subtype, ?size, "SetCurrentMediaType rejected");
            }
        }
    }
    None
}

/// Enumerates native camera modes, orders them for `target`, and negotiates the first working capture format.
unsafe fn negotiate_mode(reader: &IMFSourceReader, target: Target) -> R<CaptureFormat> {
    unsafe {
        let mut natives = Vec::new();
        let mut modes = Vec::new();
        for index in 0..512 {
            let Ok(native) = reader.GetNativeMediaType(VIDEO, index) else {
                break;
            };
            let size = native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let width = (size >> 32) as usize;
            let height = (size as u32) as usize;
            let rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let fps = ((rate >> 32) != 0 && rate as u32 != 0)
                .then(|| (rate >> 32) as f64 / (rate as u32) as f64);
            let subtype = native.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let format = pixel_format_from_guid(subtype);
            modes.push(Mode {
                width,
                height,
                fps,
                format,
            });
            natives.push(native);
        }
        let order = format::order_modes(&modes, target);
        debug!(
            enumerated = modes.len(),
            valid = order.len(),
            "enumerated Media Foundation native camera modes"
        );
        let native_reader = reader.cast::<IMFSourceReaderEx>().ok();
        let decode_targets = [
            MFVideoFormat_NV12,
            MFVideoFormat_YUY2,
            MFVideoFormat_RGB32,
            MFVideoFormat_RGB24,
        ];
        for index in order {
            let mode = modes[index];
            let native = &natives[index];
            if let Some(ex) = &native_reader
                && let Err(error) = ex.SetNativeMediaType(VIDEO, native)
            {
                debug!(?error, ?mode, "SetNativeMediaType rejected");
                continue;
            }
            match mode.format {
                PixelFormat::Nv12
                | PixelFormat::I420
                | PixelFormat::Yuy2
                | PixelFormat::Rgb32
                | PixelFormat::Rgb24 => {
                    // Prefer reading the camera's own uncompressed format directly to avoid MFT failures and aspect
                    // distortion; fall back to MF colour conversion if the reader insists.
                    if reader.SetCurrentMediaType(VIDEO, None, native).is_ok()
                        && let Ok(active) = read_active_format(reader)
                    {
                        return Ok(active);
                    }
                    if let Some(active) = try_converted_output(reader, &decode_targets, None) {
                        return Ok(active);
                    }
                }
                PixelFormat::Mjpeg => {
                    // Try Windows' built-in MJPEG decoder MFT first; if unavailable or rejected, read raw MJPG samples
                    // directly and decode them in software.
                    if let Some(active) = try_converted_output(reader, &decode_targets, None) {
                        return Ok(active);
                    }
                    match reader.SetCurrentMediaType(VIDEO, None, native) {
                        Ok(()) => match read_active_format(reader) {
                            Ok(active) => return Ok(active),
                            Err(reason) => debug!(reason, ?mode, "raw MJPG current type unusable"),
                        },
                        Err(error) => debug!(?error, ?mode, "SetCurrentMediaType(raw MJPG) failed"),
                    }
                }
                PixelFormat::Other => {
                    if let Some(active) = try_converted_output(reader, &decode_targets, None) {
                        return Ok(active);
                    }
                    if let Some(active) = try_converted_output(
                        reader,
                        &[MFVideoFormat_RGB32],
                        Some((target.width, target.height)),
                    ) {
                        return Ok(active);
                    }
                }
            }
        }
        // Final fallback: accept whatever default media type the reader opened with, or convert it to YUV/RGB.
        if let Ok(active) = read_active_format(reader) {
            return Ok(active);
        }
        if let Some(active) = try_converted_output(reader, &decode_targets, None) {
            return Ok(active);
        }
        debug!(
            enumerated = modes.len(),
            "Media Foundation could not negotiate any usable camera mode"
        );
        Err(UNAVAILABLE)
    }
}

fn attributes(count: u32) -> R<IMFAttributes> {
    let mut attributes = None;
    // SAFETY: valid initialized out pointer, called after MF startup.
    unsafe { MFCreateAttributes(&mut attributes, count) }.map_err(|error| {
        debug!(?error, "MFCreateAttributes failed");
        UNAVAILABLE
    })?;
    attributes.ok_or(UNAVAILABLE)
}

fn camera_sources() -> R<Vec<IMFActivate>> {
    // SAFETY: MF owns the returned count-sized array of COM pointers. Release every activation and CoTaskMemFree the
    // array, even when activation fails.
    unsafe {
        let attributes = attributes(1)?;
        attributes
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(|error| {
                debug!(?error, "SetGUID(VIDCAP) failed");
                UNAVAILABLE
            })?;
        let mut devices = std::ptr::null_mut();
        let mut count = 0;
        MFEnumDeviceSources(&attributes, &mut devices, &mut count).map_err(|error| {
            debug!(?error, "MFEnumDeviceSources failed");
            UNAVAILABLE
        })?;
        if devices.is_null() {
            return Ok(Vec::new());
        }
        let entries = std::slice::from_raw_parts_mut(devices, count as usize);
        let result = entries
            .iter_mut()
            .take(32)
            .filter_map(Option::take)
            .collect();
        for entry in entries {
            *entry = None;
        }
        CoTaskMemFree(Some(devices.cast()));
        Ok(result)
    }
}

fn device_string(device: &IMFActivate, key: &GUID, limit: usize) -> Option<String> {
    // SAFETY: fixed-size destination; GetString verifies its capacity. No native allocation retained.
    unsafe {
        let mut buffer = [0u16; 4096];
        let length = device.GetStringLength(key).ok()? as usize;
        if length == 0 || length >= buffer.len() {
            return None;
        }
        device
            .GetString(key, &mut buffer[..length + 1], None)
            .ok()?;
        let value = String::from_utf16(&buffer[..length]).ok()?;
        (value.len() <= limit && !value.contains('\0')).then_some(value)
    }
}

/// The symbolic link Media Foundation names the device by, without our `mf:` prefix.
fn device_link(device: &IMFActivate) -> Option<String> {
    device_string(
        device,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        4093,
    )
}

pub(super) fn devices() -> Result<Vec<CameraDevice>> {
    let _runtime = Runtime::open()?;
    let mf = camera_sources();
    let ds = directshow::devices();
    if mf.is_err() && ds.is_err() {
        return Err(UNAVAILABLE.into());
    }
    let mut devices: Vec<_> = mf
        .unwrap_or_default()
        .iter()
        .filter_map(|device| {
            Some(CameraDevice {
                id: format!("mf:{}", device_link(device)?),
                name: device_string(device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, 256)?,
            })
        })
        .collect();
    // Keep backend identities distinct: virtual devices may share a friendly name.
    devices.extend(
        ds.unwrap_or_default()
            .into_iter()
            .take(32usize.saturating_sub(devices.len())),
    );
    Ok(devices)
}

fn selected_camera(cameras: Vec<IMFActivate>, selected: Option<DeviceRef<'_>>) -> R<Source> {
    let wanted = match selected {
        Some(DeviceRef::MediaFoundation(link)) => Some(link),
        _ => None,
    };
    let selected = cameras
        .iter()
        .find(|camera| wanted.is_none_or(|link| device_link(camera).as_deref() == Some(link)))
        .ok_or_else(|| {
            debug!(?wanted, "requested Media Foundation camera not found");
            crate::camera::NOT_FOUND
        })?;
    // SAFETY: activation happens only on an explicit camera-on action; Source shuts down on drop.
    unsafe {
        // Best-effort hint: some camera drivers reject this attribute or starve with a single buffer.
        let _ = selected.SetUINT32(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_MAX_BUFFERS, 2);
        selected
            .ActivateObject::<IMFMediaSource>()
            .map(Source)
            .map_err(|error| {
                debug!(?error, "IMFActivate::ActivateObject failed for camera");
                UNAVAILABLE
            })
    }
}

fn read_active_format(reader: &IMFSourceReader) -> R<CaptureFormat> {
    // SAFETY: thread-owned reader. Check subtype, dimensions and stride before accepting.
    unsafe {
        let media = reader.GetCurrentMediaType(VIDEO).map_err(|error| {
            debug!(?error, "GetCurrentMediaType failed");
            "Media Foundation has no current media type for the camera"
        })?;
        let size = media.GetUINT64(&MF_MT_FRAME_SIZE).map_err(|error| {
            debug!(?error, "GetUINT64(MF_MT_FRAME_SIZE) failed");
            "The current camera media type has no frame size"
        })?;
        let width = (size >> 32) as usize;
        let height = (size as u32) as usize;
        if !valid_dimensions(width, height) {
            return Err("Camera frame dimensions are out of bounds");
        }
        let subtype = media.GetGUID(&MF_MT_SUBTYPE).map_err(|error| {
            debug!(?error, "GetGUID(MF_MT_SUBTYPE) failed");
            "The current camera media type has no subtype"
        })?;
        let pixel = pixel_format_from_guid(subtype);
        if pixel == PixelFormat::Other {
            return Err("Media Foundation negotiated an unsupported camera pixel format");
        }
        let stride = if pixel == PixelFormat::Mjpeg {
            0
        } else {
            let probe = CaptureFormat {
                pixel,
                width,
                height,
                stride: 0,
            };
            let stride = media
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|stride| stride as i32)
                .or_else(|_| MFGetStrideForBitmapInfoHeader(subtype.data1, width as u32))
                .ok()
                .or_else(|| probe.effective_stride())
                .ok_or("The camera media type has no usable stride")?;
            if stride == i32::MIN {
                return Err("The camera stride overflows");
            }
            let min_row = probe
                .min_row_bytes()
                .ok_or("The camera row size overflows")?;
            let pitch = stride.unsigned_abs() as usize;
            if pitch < min_row || pitch > min_row.saturating_add(MAX_ROW_PADDING) {
                return Err("The camera stride is outside the bounded row size");
            }
            stride
        };
        Ok(CaptureFormat {
            pixel,
            width,
            height,
            stride,
        })
    }
}

fn copy_sample(sample: &IMFSample, format: CaptureFormat) -> R<RawSample> {
    // SAFETY: the sample is borrowed only during its callback. Validate native byte budgets before mapping and copying;
    // every successful lock is unlocked on all paths.
    unsafe {
        let max_bytes = format.max_sample_bytes();
        let total_length = sample
            .GetTotalLength()
            .map_err(|_| "Camera sample length could not be read")?
            as usize;
        if total_length == 0 || total_length > max_bytes {
            return Err("Camera sample length is empty or exceeds the byte budget");
        }
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|_| "Camera sample buffer could not be read")?;
        if format.pixel != PixelFormat::Mjpeg
            && let Ok(buffer2d) = buffer.cast::<IMF2DBuffer2>()
        {
            let (mut top, mut base, mut pitch, mut length) =
                (std::ptr::null_mut(), std::ptr::null_mut(), 0, 0);
            if buffer2d
                .Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut top,
                    &mut pitch,
                    &mut base,
                    &mut length,
                )
                .is_ok()
            {
                let copied = if !base.is_null()
                    && !top.is_null()
                    && length > 0
                    && length as usize <= max_bytes
                    && let Some(first) = (top as usize).checked_sub(base as usize)
                {
                    let updated = CaptureFormat {
                        stride: pitch,
                        ..format
                    };
                    // Use the 2D view when it contains the full expected frame; otherwise fall through to Lock().
                    let expected_ok = updated
                        .expected_bytes()
                        .is_some_and(|needed| length as usize >= needed);
                    expected_ok.then(|| RawSample {
                        bytes: std::slice::from_raw_parts(base, length as usize).to_vec(),
                        first,
                        format: updated,
                    })
                } else {
                    None
                };
                let _ = buffer2d.Unlock2D();
                if let Some(raw) = copied {
                    return Ok(raw);
                }
            }
        }
        let (mut base, mut capacity, mut length) = (std::ptr::null_mut(), 0, 0);
        buffer
            .Lock(&mut base, Some(&mut capacity), Some(&mut length))
            .map_err(|_| "Camera sample buffer could not be locked")?;
        let result =
            if base.is_null() || length == 0 || length > capacity || length as usize > max_bytes {
                Err("Camera sample buffer is empty or exceeds the byte budget")
            } else {
                let first = if format.pixel != PixelFormat::Mjpeg && format.stride < 0 {
                    format.stride.unsigned_abs() as usize * (format.height - 1)
                } else {
                    0
                };
                Ok(RawSample {
                    bytes: std::slice::from_raw_parts(base, length as usize).to_vec(),
                    first,
                    format,
                })
            };
        buffer
            .Unlock()
            .map_err(|_| "Camera sample buffer could not be unlocked")?;
        result
    }
}
