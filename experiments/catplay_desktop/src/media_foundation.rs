//! Synchronous Windows H.264 MFT with optional D3D11 output surfaces.
//! Both paths still convert NV12 to CPU RGB for the existing presenter.
use crate::{Frame, software::DecodedFrame};
use std::{collections::VecDeque, error::Error, mem::ManuallyDrop, time::Instant};
use windows::{
    core::Interface,
    Win32::{
        Media::MediaFoundation::*,
        System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoTaskMemFree},
    },
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Output = (Instant, DecodedFrame);

use crate::VideoCodec as Codec;

/// Enumerate synchronous HEVC transforms from the installed Windows codec
/// stack. Release each activation object and the COM-owned pointer array.
fn activate_hevc() -> Result<IMFTransform> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_HEVC };
        let mut raw = std::ptr::null_mut();
        let mut count = 0;
        MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input), None, &mut raw, &mut count)?;
        let mut selected = None;
        if !raw.is_null() {
            for i in 0..count as usize {
                if let Some(activate) = raw.add(i).read() {
                    if selected.is_none() {
                        selected = activate.ActivateObject::<IMFTransform>().ok();
                    }
                }
            }
            CoTaskMemFree(Some(raw.cast()));
        }
        selected.ok_or_else(|| "no synchronous HEVC Media Foundation decoder; install HEVC Video Extensions".into())
    }
}

const MAX_PENDING: usize = 64;
const MAX_READY: usize = 8;
const MAX_BUFFER: usize = 16 * 1024 * 1024;

// MFStartup/Shutdown and COM initialization are balanced on this same thread.
// Drop order in Decoder releases the transform before the runtime.
struct Runtime { uninitialize: bool }
impl Runtime {
    fn new() -> Result<Self> {
        unsafe {
            let status = CoInitializeEx(None, COINIT_MULTITHREADED);
            let uninitialize = status.is_ok();
            if !uninitialize && status != windows::Win32::Foundation::RPC_E_CHANGED_MODE {
                status.ok()?;
            }
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                if uninitialize { CoUninitialize(); }
                return Err(e.into());
            }
            Ok(Self { uninitialize })
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe { let _ = MFShutdown(); if self.uninitialize { CoUninitialize(); } }
    }
}

#[derive(Clone, Copy)]
struct Meta {
    deadline: Instant,
    submitted: Instant,
    ownership_epoch: u64,
    generation: u64,
    pts_us: u64,
}

#[derive(Clone, Copy)]
struct Layout {
    width: usize,
    height: usize,
    stride: usize,
    aperture: Option<(usize,usize,usize,usize)>,
}

pub(crate) struct Decoder {
    transform: IMFTransform,
    codec: Codec,
    allow_hevc: bool,
    layout: Layout,
    pending: VecDeque<Meta>,
    ready: VecDeque<Output>,
    generation: Option<u64>,
    dimensions: (u16, u16),
    gpu: Option<crate::mf_d3d11::Device>,
    direct_present: bool,
    stats: crate::video_decoder::DecoderStats,
    _runtime: Runtime,
}

fn make_transform(codec: Codec, dimensions: (u16, u16), gpu: Option<&crate::mf_d3d11::Device>) -> Result<(IMFTransform, Layout)> {
    unsafe {
        let transform: IMFTransform = match codec {
            Codec::H264 => CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?,
            Codec::HevcMain => activate_hevc()?,
        };
        // The decoder may infer dimensions from the first in-band SPS.
        if let Ok(attributes) = transform.GetAttributes() {
            if let Err(e) = attributes.SetUINT32(&MF_LOW_LATENCY, 1) {
                eprintln!("video_backend: MF low-latency attribute unavailable: {e}");
            }
        }
        if let Some(gpu) = gpu { gpu.attach(&transform)?; }
        let input = MFCreateMediaType()?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, match codec {
            Codec::H264 => &MFVideoFormat_H264,
            Codec::HevcMain => &MFVideoFormat_HEVC,
        })?;
        input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32)?;
        input.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(dimensions.0)<<32)|u64::from(dimensions.1))?;
        input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64<<32)|1)?;
        transform.SetInputType(0, &input, 0)?;
        let layout = set_nv12(&transform)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok((transform, layout))
    }
}

// The initial decoder output type may not yet have dimensions. A stream
// change after the SPS must resolve the layout before any pixels are read.
fn set_nv12(transform: &IMFTransform) -> Result<Layout> {
    unsafe {
        for index in 0..32 {
            let ty = transform.GetOutputAvailableType(0, index)?;
            if ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 { continue; }
            transform.SetOutputType(0, &ty, 0)?;
            let ty = transform.GetOutputCurrentType(0)?;
            let size = ty.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let width = (size >> 32) as usize;
            let height = size as u32 as usize;
            let stride = ty.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(width as i32);
            if stride < 0 { return Err("MF negative NV12 stride unsupported".into()); }
            if width != 0 || height != 0 {
                validate_layout(width, height, stride as usize)?;
            }
            // Frame size can describe the padded coded surface rather than
            // the displayed H.264 picture. Honour explicit MF aperture data.
            let mut aperture = None;
            for key in [&MF_MT_MINIMUM_DISPLAY_APERTURE, &MF_MT_GEOMETRIC_APERTURE] {
                let mut area = MFVideoArea::default();
                let bytes = std::slice::from_raw_parts_mut(
                    (&mut area as *mut MFVideoArea).cast::<u8>(), std::mem::size_of::<MFVideoArea>());
                let mut size = 0;
                if ty.GetBlob(key,bytes,Some(&mut size)).is_ok() && size as usize == bytes.len()
                    && area.OffsetX.fract == 0 && area.OffsetY.fract == 0 {
                    if let (Ok(x),Ok(y),Ok(w),Ok(h)) = (
                        usize::try_from(area.OffsetX.value),usize::try_from(area.OffsetY.value),
                        usize::try_from(area.Area.cx),usize::try_from(area.Area.cy)) {
                        if w > 0 && h > 0 && x%2==0 && y%2==0 && w%2==0 && h%2==0
                            && x+w<=width && y+h<=height && w<=1920 && h<=1080 {
                            aperture = Some((x,y,w,h));
                            break;
                        }
                    }
                }
            }
            if crate::diagnostics::diagnostic() { eprintln!("video_mft_layout: coded={width}x{height} stride={stride} aperture={aperture:?}"); }
            return Ok(Layout { width, height, stride: stride as usize, aperture });
        }
    }
    Err("Media Foundation did not expose NV12".into())
}

fn validate_layout(w: usize, h: usize, stride: usize) -> Result<usize> {
    if !(2..=1920).contains(&w) || !(2..=1088).contains(&h) ||
        w % 2 != 0 || h % 2 != 0 || stride < w || stride % 2 != 0 || stride > 8192 {
        return Err("unsupported Media Foundation NV12 geometry".into());
    }
    stride.checked_mul(h + h / 2).filter(|n| *n <= MAX_BUFFER)
        .ok_or_else(|| "Media Foundation NV12 buffer too large".into())
}

fn nv12_to_rgb(bytes: &[u8], layout: Layout) -> Result<Vec<u32>> {
    nv12_to_rgb_padded(bytes, layout, layout.height)
}

fn nv12_to_rgb_padded(bytes: &[u8], layout: Layout, plane_height: usize) -> Result<Vec<u32>> {
    let Layout {width:w,height:h,stride:s,..} = layout;
    validate_layout(w,h,s)?;
    if plane_height < h || plane_height > 1152 || plane_height % 2 != 0 {
        return Err("invalid NV12 coded height".into());
    }
    let required = s.checked_mul(plane_height + h/2).ok_or("NV12 size overflow")?;
    if bytes.len() < required || required > MAX_BUFFER { return Err("truncated Media Foundation NV12 output".into()); }
    let (luma,chroma) = bytes.split_at(s*plane_height);
    let mut pixels = vec![0;w*h];
    // Reuse each chroma pair across its 2x2 luma block. Preserve the previous
    // BT.601 limited-range matrix bit-for-bit; avoid per-pixel UV indexing.
    for row in 0..h/2 {
        let y0 = &luma[row*2*s..row*2*s+w];
        let y1 = &luma[(row*2+1)*s..(row*2+1)*s+w];
        let uv = &chroma[row*s..row*s+w];
        let (out0,out1) = pixels[row*2*w..(row*2+2)*w].split_at_mut(w);
        for ((((a,b),c),p),q) in y0.chunks_exact(2).zip(y1.chunks_exact(2))
            .zip(uv.chunks_exact(2)).zip(out0.chunks_exact_mut(2)).zip(out1.chunks_exact_mut(2)) {
            let u = i32::from(c[0])-128;
            let v = i32::from(c[1])-128;
            let r = 409*v+128;
            let g = -100*u-208*v+128;
            let b_add = 516*u+128;
            let rgb = |y: u8| {
                let l = 298*(i32::from(y)-16).max(0);
                ((((l+r)>>8).clamp(0,255) as u32)<<16) |
                ((((l+g)>>8).clamp(0,255) as u32)<<8) |
                (((l+b_add)>>8).clamp(0,255) as u32)
            };
            p[0]=rgb(a[0]); p[1]=rgb(a[1]);
            q[0]=rgb(b[0]); q[1]=rgb(b[1]);
        }
    }
    Ok(pixels)
}

// Prefer the decoder's declared aperture. When it has no aperture and the
// raster exactly matches 16-pixel rounding of the negotiated display, allow
// top-left macroblock padding only; never accept arbitrary aspect mismatches.
fn visible_rect(layout: Layout, dimensions: (u16,u16)) -> (usize,usize,usize,usize) {
    if let Some(rect) = layout.aperture { return rect; }
    let (w,h) = (usize::from(dimensions.0),usize::from(dimensions.1));
    if w>0 && h>0 && w%2==0 && h%2==0
        && layout.width == w.div_ceil(16)*16 && layout.height == h.div_ceil(16)*16
        && layout.width*h != layout.height*w {
        return (0,0,w,h);
    }
    (0,0,layout.width,layout.height)
}

fn crop_rgb(pixels: Vec<u32>, width: usize, height: usize, rect: (usize,usize,usize,usize)) -> Vec<u32> {
    let (x,y,w,h) = rect;
    if (x,y,w,h)==(0,0,width,height) { return pixels; }
    let mut cropped = Vec::with_capacity(w*h);
    for row in y..y+h { cropped.extend_from_slice(&pixels[row*width+x..row*width+x+w]); }
    cropped
}

fn sample_from_packet(packet: &Frame) -> Result<IMFSample> {
    let len = u32::try_from(packet.annex_b.len())?;
    if len == 0 || len as usize > MAX_BUFFER { return Err("invalid MF input length".into()); }
    let timestamp = i64::try_from(packet.pts_us)?.checked_mul(10).ok_or("MF timestamp overflow")?;
    unsafe {
        let sample = MFCreateSample()?;
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        if ptr.is_null() {
            let _ = buffer.Unlock();
            return Err("MF input buffer returned null".into());
        }
        std::ptr::copy_nonoverlapping(packet.annex_b.as_ptr(), ptr, len as usize);
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(timestamp)?;
        if packet.keyframe { sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?; }
        Ok(sample)
    }
}

/// Exercise the actual native codec and DXGI output path before advertisement.
/// Original synthetic 64x64 Main-profile red frames; generated with:
/// ffmpeg -f lavfi -i color=c=red:s=64x64:r=30 -frames:v 12 -pix_fmt yuv420p
/// -c:v libx265 -preset ultrafast -tune zerolatency
/// -x265-params pools=none:frame-threads=1:aud=1:repeat-headers=1:info=0:keyint=60:bframes=0 -f hevc
fn probe_hevc(direct_present: bool) -> Result<()> {
    let units = [
            "000000014601100000000140010c01ffff01600000030090000003000003001eba02400000000142010101600000030090000003000003001ea020810596e92930bc05a020000003002000000303c1000000014401c07181120000012801ade0c7a7ff86abffbae29775b23ef2fe",
            "000000014601300000010201d00978817c8fcc40",
            "000000014601300000010201d011fe205d8fcc40",
            "000000014601300000010201d019fe205d8fcc40",
            "000000014601300000010201d021fe205f8fcc40",
            "000000014601300000010201d029fe205d8fcc40",
            "000000014601300000010201d031fe205f8fcc40",
            "000000014601300000010201d039fe205d8fcc40",
            "000000014601300000010201d041fe205d8fcc40",
            "000000014601300000010201d049fe205f8fcc40",
            "000000014601300000010201d051fe205d8fcc40",
            "000000014601300000010201d059fe205f8fcc40",
        ];

    let mut decoder = Decoder::new_codec(Codec::HevcMain, (64,64), true, direct_present)?;
    let mut count = 0;
    for (i, hex) in units.iter().enumerate() {
        let annex_b = (0..hex.len()).step_by(2).map(|j|u8::from_str_radix(&hex[j..j+2],16).expect("constant HEVC fixture")).collect();
        let packet = Frame {codec: Codec::HevcMain, ownership_epoch:1, generation:1, pts_us:i as u64*33333, keyframe:i==0, annex_b};
        let out = decoder.decode(Instant::now(), &packet)?;
        for (_, frame) in out.into_iter().chain(std::iter::from_fn(||decoder.pop_ready())) {
            if (frame.width,frame.height) != (64,64) || (direct_present && (frame.gpu.is_none() || !frame.pixels.is_empty()))
                || (!direct_present && frame.pixels.len() != 64*64) {
                return Err("HEVC probe returned an incompatible output".into());
            }
            count += 1;
        }
    }
    let stats = decoder.take_stats();
    if count != units.len() || stats.gpu_surfaces != count as u64 || stats.buffered != 0 {
        return Err("HEVC probe did not deliver all GPU-backed frames".into());
    }
    eprintln!("native HEVC Main: inputs={} outputs={} GPU surfaces={} pending={}",units.len(),count,stats.gpu_surfaces,stats.buffered);
    Ok(())
}

impl Decoder {
    pub(crate) fn new(dimensions: (u16, u16), d3d11: bool, direct_present: bool) -> Result<Self> {
        Self::new_codec(Codec::H264, dimensions, d3d11, direct_present)
    }

    pub(crate) fn new_codec(codec: Codec, dimensions: (u16, u16), d3d11: bool, direct_present: bool) -> Result<Self> {
        if codec == Codec::HevcMain && !d3d11 { return Err("HEVC requires the D3D11 backend".into()); }
        let runtime = Runtime::new()?;
        let gpu = if d3d11 { Some(crate::mf_d3d11::Device::new()?) } else { None };
        let (transform, layout) = make_transform(codec, dimensions, gpu.as_ref())?;
        Ok(Self {transform, codec, allow_hevc: codec == Codec::HevcMain, layout, pending: VecDeque::new(), ready: VecDeque::new(), generation:None, dimensions, gpu, direct_present, stats:Default::default(), _runtime:runtime})
    }
    pub(crate) fn hevc_enabled(&self) -> bool { self.allow_hevc }

    pub(crate) fn enable_hevc(&mut self) -> Result<()> {
        if self.gpu.is_none() { return Err("HEVC requires the D3D11 backend".into()); }
        probe_hevc(self.direct_present)?;
        self.allow_hevc = true;
        Ok(())
    }

    pub(crate) fn reset(&mut self) -> Result<()> {
        self.pending.clear();
        self.ready.clear();
        self.generation = None;
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?; }
        let (transform, layout) = make_transform(self.codec, self.dimensions, self.gpu.as_ref())?;
        self.transform = transform;
        self.layout = layout;
        Ok(())
    }
    pub(crate) fn resize(&mut self, dimensions: (u16, u16)) -> Result<()> {
        self.dimensions = dimensions;
        self.reset()
    }
    pub(crate) fn backend(&self) -> &'static str {
        if self.direct_present { "media-foundation-d3d11-present" } else if self.gpu.is_some() { "media-foundation-d3d11" } else { "media-foundation" }
    }
    pub(crate) fn presenter(&self, hwnd: windows::Win32::Foundation::HWND, size: (usize,usize)) -> Result<Option<crate::gpu_present::Presenter>> {
        if !self.direct_present { return Ok(None); }
        let gpu = self.gpu.as_ref().ok_or("GPU presentation requires D3D11 decoding")?;
        Ok(Some(crate::gpu_present::Presenter::new(gpu.device.clone(),gpu.context.clone(),hwnd,size)?))
    }
    pub(crate) fn take_stats(&mut self) -> crate::video_decoder::DecoderStats {
        let mut stats = std::mem::take(&mut self.stats);
        stats.buffered = self.pending.len();
        stats.ready = self.ready.len();
        stats
    }
    pub(crate) fn pop_ready(&mut self) -> Option<Output> { self.ready.pop_front() }

    pub(crate) fn decode(&mut self, deadline: Instant, packet: &Frame) -> Result<Option<Output>> {
        if packet.codec == Codec::HevcMain && (!self.allow_hevc || self.gpu.is_none()) {
            return Err("HEVC not enabled on this decoder".into());
        }
        if self.generation == Some(packet.generation) && self.codec != packet.codec {
            return Err("codec changed within one video generation".into());
        }
        if self.generation != Some(packet.generation) {
            if !packet.keyframe { return Ok(None); }
            if self.codec != packet.codec {
                // Retain the D3D11 device and presenter; discard all old
                // outputs and start a fresh transform on the new codec.
                self.pending.clear();
                self.ready.clear();
                self.generation = None;
                let (transform, layout) = make_transform(packet.codec, self.dimensions, self.gpu.as_ref())?;
                self.transform = transform;
                self.layout = layout;
                self.codec = packet.codec;
            } else if self.generation.is_some() {
                self.reset()?;
            }
            self.generation = Some(packet.generation);
        }
        if self.pending.len() >= MAX_PENDING { return Err("MF input metadata queue exceeded bound".into()); }
        let submitted = Instant::now();
        let sample = sample_from_packet(packet)?;
        unsafe {
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    self.drain_output()?;
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        self.pending.push_back(Meta {deadline, submitted, ownership_epoch:packet.ownership_epoch, generation:packet.generation, pts_us:packet.pts_us});
        self.drain_output()?;
        Ok(self.pop_ready())
    }

    fn drain_output(&mut self) -> Result<()> {
        // Both output count and stream changes are bounded per input.
        for _ in 0..16 {
            let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
            let provided = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 ||
                (self.gpu.is_some() && info.dwFlags & MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32 != 0);
            let sample = if provided { None } else {
                if info.cbSize == 0 || info.cbSize as usize > MAX_BUFFER { return Err("invalid MF output allocation size".into()); }
                unsafe {
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateAlignedMemoryBuffer(info.cbSize, info.cbAlignment.saturating_sub(1))?)?;
                    Some(s)
                }
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {dwStreamID:0, pSample:ManuallyDrop::new(sample), dwStatus:0, pEvents:ManuallyDrop::new(None)}];
            let mut status = 0;
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut status) };
            // The API can allocate events/sample even on error. Always release
            // ownership returned through the ABI, including stream change.
            let sample = unsafe { ManuallyDrop::take(&mut output[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut output[0].pEvents) });
            match result {
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => { self.layout = set_nv12(&self.transform)?; continue; }
                Err(e) => return Err(e.into()),
                Ok(()) => {}
            }
            if output[0].dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32 == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32 {
                continue;
            }
            let sample = sample.ok_or("MF returned no output sample")?;
            if self.ready.len() >= MAX_READY { return Err("MF decoded output queue exceeded bound".into()); }
            let ts = unsafe { sample.GetSampleTime()? };
            let pts = u64::try_from(ts)? / 10;
            let index = self.pending.iter().position(|meta| meta.pts_us == pts)
                .ok_or("MF output has no corresponding input timestamp")?;
            let meta = self.pending.remove(index).ok_or("MF metadata missing")?;
            // Only a fresh exact matching input timestamp can transfer ownership.
            let copy_start = Instant::now();
            let wait_us = copy_start.saturating_duration_since(meta.submitted).as_micros() as u64;
            let mut surface_frame = None;
            let rect = visible_rect(self.layout,self.dimensions);
            let (_,_,visible_width,visible_height) = rect;
            let pixels = if self.direct_present {
                surface_frame = Some(crate::gpu_present::GpuFrame::new(sample, rect)?);
                self.stats.gpu_surfaces += 1;
                Vec::new()
            } else if let Some(gpu) = self.gpu.as_mut() {
                let buffer = unsafe { sample.GetBufferByIndex(0)? };
                let surface = buffer.cast::<IMFDXGIBuffer>().map_err(|_| "D3D11 mode returned a non-DXGI sample")?;
                let layout = self.layout;
                let pixels = gpu.with_nv12(&surface, layout.width, layout.height, |bytes, pitch, coded_h| {
                    nv12_to_rgb_padded(bytes, Layout {stride:pitch, ..layout}, coded_h)
                })?;
                self.stats.gpu_surfaces += 1;
                pixels
            } else { read_pixels(&sample, self.layout)? };
            let pixels = if self.direct_present { pixels } else {
                crop_rgb(pixels,self.layout.width,self.layout.height,rect)
            };
            let copy_us = copy_start.elapsed().as_micros() as u64;
            self.stats.outputs += 1;
            self.stats.decode_us += wait_us;
            self.stats.decode_max_us = self.stats.decode_max_us.max(wait_us);
            self.stats.copy_us += copy_us;
            self.stats.copy_max_us = self.stats.copy_max_us.max(copy_us);
            self.ready.push_back((meta.deadline, DecodedFrame {ownership_epoch:meta.ownership_epoch, generation:meta.generation, pts_us:meta.pts_us,width:visible_width,height:visible_height,pixels,gpu:surface_frame}));
        }
        Err("MF output drain did not reach need-more-input".into())
    }
}

fn read_pixels(sample: &IMFSample, layout: Layout) -> Result<Vec<u32>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
            // IMF2DBuffer contiguous copy strips pitch padding.
            let packed = Layout { stride:layout.width, ..layout };
            let required = validate_layout(packed.width,packed.height,packed.stride)?;
            let length = two_d.GetContiguousLength()? as usize;
            if length != required { return Err("unexpected packed MF surface length".into()); }
            let mut bytes = vec![0;length];
            two_d.ContiguousCopyTo(&mut bytes)?;
            return nv12_to_rgb(&bytes, packed);
        }
        let required = validate_layout(layout.width,layout.height,layout.stride)?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let result = if !ptr.is_null() && len as usize >= required && len as usize <= MAX_BUFFER {
            nv12_to_rgb(std::slice::from_raw_parts(ptr,len as usize),layout)
        } else { Err("invalid MF output buffer length".into()) };
        buffer.Unlock()?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn padded_four_three_aperture_preserves_negotiated_geometry() {
        let layout = Layout {width:800,height:608,stride:800,aperture:None};
        assert_eq!(visible_rect(layout,(800,600)),(0,0,800,600));
        assert_eq!(visible_rect(layout,(800,480)),(0,0,800,608));
        let layout = Layout {aperture:Some((2,4,792,594)),..layout};
        assert_eq!(visible_rect(layout,(800,600)),(2,4,792,594));
        assert_eq!(crop_rgb((0..16).collect(),4,4,(1,1,2,2)),vec![5,6,9,10]);
    }

    #[test]
    fn native_mft_decodes_synthetic_annex_b_and_resets_generation() {
        use crate::software::{SyntheticEncoder, WIDTH, HEIGHT};
        let mut encoder = SyntheticEncoder::new().unwrap();
        let mut decoder = Decoder::new((WIDTH as u16, HEIGHT as u16), false, false).unwrap();
        let mut count = 0;
        for generation in [1, 2] {
            encoder.request_keyframe();
            let before = count;
            for _ in 0..30 {
                let Some(packet) = encoder.next_packet(generation, generation).unwrap() else { continue };
                let due = Instant::now();
                let output = decoder.decode(due, &packet).unwrap();
                for (_, frame) in output.into_iter().chain(std::iter::from_fn(|| decoder.pop_ready())) {
                    assert_eq!(frame.generation, generation);
                    assert_eq!(frame.ownership_epoch, generation);
                    assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
                    assert_eq!(frame.pixels.len(), WIDTH * HEIGHT);
                    assert!(frame.pixels.iter().any(|&p| p != 0));
                    count += 1;
                }
            }
            assert!(count > before, "MFT must produce output in each generation");
        }
    }

    /// Opt-in native benchmark: two independently encoded 720p streams, two
    /// MFTs on independent COM threads, DXGI output retained on the GPU.
    /// Surface delivery is not proof of video-engine utilization; no timing
    /// threshold in CI and no radio, window, or external media.
    #[test]
    #[ignore = "requires a Windows D3D11 video device"]
    fn dual_720p_d3d11_synthetic_decode() {
        use openh264::{encoder::{Encoder, FrameType}, formats::{RgbSliceU8, YUVBuffer}};
        use std::{sync::{Arc, Barrier}, thread};
        const W: usize = 1280;
        const H: usize = 720;
        const N: usize = 120;

        fn packets(id: u64) -> Vec<Frame> {
            let mut encoder = Encoder::new().unwrap();
            (0..N).filter_map(|t| {
                let mut rgb = vec![0; W * H * 3];
                for y in 0..H {
                    for x in 0..W {
                        let i = (y * W + x) * 3;
                        rgb[i] = ((x + t * 3 + id as usize * 64) % 256) as u8;
                        rgb[i + 1] = ((y + t * 5) % 256) as u8;
                        rgb[i + 2] = (((x + t * 3) / 40 + y / 30) % 2 * 180) as u8;
                    }
                }
                let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (W,H)));
                let encoded = encoder.encode(&yuv).unwrap();
                (encoded.frame_type() != FrameType::Skip).then(|| Frame {
                    codec: Codec::H264, ownership_epoch: id, generation: id, pts_us: t as u64 * 33333,
                    keyframe: encoded.frame_type() == FrameType::IDR, annex_b: encoded.to_vec(),
                })
            }).collect()
        }

        let sequences = [packets(1), packets(2)];
        assert!(sequences.iter().all(|s| s.len() >= N / 2 && s[0].keyframe));
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = sequences.into_iter().enumerate().map(|(i, seq)| {
            let barrier = barrier.clone();
            thread::spawn(move || {
                // Ensure both threads reach the start gate even on init failure.
                let decoder = Decoder::new((W as u16,H as u16),true,true);
                barrier.wait();
                let mut decoder = decoder.unwrap();
                let start = Instant::now();
                let mut count = 0;
                for packet in &seq {
                    let output = decoder.decode(Instant::now(), packet).unwrap();
                    for (_, frame) in output.into_iter().chain(std::iter::from_fn(|| decoder.pop_ready())) {
                        assert_eq!((frame.ownership_epoch,frame.generation),(i as u64+1,i as u64+1));
                        assert_eq!((frame.width,frame.height),(W,H));
                        assert!(frame.gpu.is_some() && frame.pixels.is_empty());
                        count += 1;
                    }
                }
                let elapsed = start.elapsed().as_secs_f64();
                let stats = decoder.take_stats();
                assert_eq!(stats.gpu_surfaces, count as u64);
                assert!(count >= seq.len() * 9 / 10, "too few outputs: {count}/{}",seq.len());
                println!("dual_decode stream={} inputs={} outputs={} gpu_surfaces={} wall_s={:.3} delivered_fps={:.1} pending={} backend={}", i+1,seq.len(),count,stats.gpu_surfaces,elapsed,count as f64/elapsed,stats.buffered,decoder.backend());
                (count, elapsed)
            })
        }).collect();
        let totals: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        println!("dual_decode aggregate_delivered_fps={:.1}", (totals[0].0 + totals[1].0) as f64 / totals[0].1.max(totals[1].1));
    }

    /// Tiny original synthetic HEVC Main/8-bit 64x64 red frames, generated
    /// with FFmpeg libx265 (zerolatency, AUDs, no B frames, no SEI).
    /// Explicitly run on Windows with a native HEVC extension installed.
    #[test]
    #[ignore = "requires installed HEVC Media Foundation decoder and D3D11 device"]
    fn native_hevc_main_d3d11_synthetic() {
        probe_hevc(true).unwrap();
    }

    /// Native offline qualification only: explicitly bypass the production
    /// queue to submit decode-ordered access units with presentation PTS.
    #[test]
    #[ignore = "requires installed HEVC Media Foundation decoder and D3D11 device"]
    fn native_hevc_open_gop_d3d11_qualification() {
        use crate::hevc_qualification::{classify, fixture, Decision, Join, Picture};
        use std::{collections::BTreeSet, time::Duration};
        let units = fixture();
        for start in [0,7] {
            let mut decoder = Decoder::new_codec(Codec::HevcMain,(64,64),true,true).unwrap();
            let origin = Instant::now();
            let mut expected = BTreeSet::new();
            let mut actual = Vec::new();
            let mut gate = Join::default();
            let mut record = |(deadline, frame): Output| {
                assert_eq!((frame.width,frame.height),(64,64));
                assert!(frame.gpu.is_some() && frame.pixels.is_empty());
                assert_eq!((frame.ownership_epoch,frame.generation),(1,1));
                assert_eq!(deadline,origin+Duration::from_micros(frame.pts_us));
                actual.push(frame.pts_us);
            };
            for unit in &units[start..] {
                let picture = classify(&unit.bytes).unwrap();
                if gate.observe(1,1,picture)==Decision::SuppressRasl { continue; }
                let packet = Frame {codec:Codec::HevcMain,ownership_epoch:1,generation:1,pts_us:unit.pts,
                    keyframe:matches!(picture,Picture::Idr|Picture::Cra),annex_b:unit.bytes.clone()};
                expected.insert(unit.pts);
                if let Some(output)=decoder.decode(origin+Duration::from_micros(unit.pts),&packet).unwrap() {record(output);}
                while let Some(output)=decoder.pop_ready() {record(output);}
            }
            // Delayed B-frame outputs must be drained; no relaxed matching.
            unsafe {
                decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM,0).unwrap();
                decoder.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN,0).unwrap();
            }
            decoder.drain_output().unwrap();
            while let Some(output)=decoder.pop_ready() {record(output);}
            assert_eq!(actual.len(),expected.len());
            assert_eq!(actual.iter().copied().collect::<BTreeSet<_>>(),expected);
            assert!(actual.windows(2).all(|w| w[0]<w[1]),"native output is not presentation ordered");
            let stats=decoder.take_stats();
            assert_eq!(stats.buffered,0);
            assert_eq!(stats.gpu_surfaces,actual.len() as u64);
        }
    }

    /// D3D11 decode with staging readback verifies actual content, not
    /// only the metadata assigned by the native decoder adapter.
    #[test]
    #[ignore = "requires installed HEVC Media Foundation decoder and D3D11 device"]
    fn native_hevc_numbered_open_gop_content() {
        use crate::hevc_qualification::{classify, numbered_fixture, picture_number,
            expected_picture_number, Decision, Join, Picture};
        use std::{collections::BTreeSet, time::Duration};
        let units=numbered_fixture();
        for start in [0,7] {
            let mut decoder=Decoder::new_codec(Codec::HevcMain,(64,64),true,false).unwrap();
            let origin=Instant::now();
            let mut gate=Join::default();
            let mut expected=BTreeSet::new();
            let mut actual=Vec::new();
            let mut record=|(deadline,frame):Output| {
                assert_eq!((frame.width,frame.height),(64,64));
                assert!(frame.gpu.is_none());
                assert_eq!((frame.ownership_epoch,frame.generation),(1,1));
                assert_eq!(deadline,origin+Duration::from_micros(frame.pts_us));
                let number=picture_number(&frame.pixels).expect("valid picture marker");
                assert_eq!(Some(number),expected_picture_number(frame.pts_us),"decoded content/PTS mismatch");
                actual.push(number);
            };
            for unit in &units[start..] {
                let picture=classify(&unit.bytes).unwrap();
                match gate.observe(1,1,picture) {
                    Decision::SuppressRasl => continue,
                    Decision::Decode => (),
                    other => panic!("unexpected qualification decision: {other:?}"),
                }
                let packet=Frame {codec:Codec::HevcMain,ownership_epoch:1,generation:1,pts_us:unit.pts,
                    keyframe:matches!(picture,Picture::Idr|Picture::Cra),annex_b:unit.bytes.clone()};
                expected.insert(expected_picture_number(unit.pts).unwrap());
                if let Some(output)=decoder.decode(origin+Duration::from_micros(unit.pts),&packet).unwrap() {record(output);}
                while let Some(output)=decoder.pop_ready() {record(output);}
            }
            unsafe {
                decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM,0).unwrap();
                decoder.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN,0).unwrap();
            }
            decoder.drain_output().unwrap();
            while let Some(output)=decoder.pop_ready() {record(output);}
            assert_eq!(actual,expected.into_iter().collect::<Vec<_>>());
            assert_eq!(actual,((if start==0 {0}else{8})..25).collect::<Vec<_>>());
            let stats=decoder.take_stats();
            assert_eq!(stats.buffered,0);
            assert_eq!(stats.gpu_surfaces,actual.len() as u64);
        }
    }

    #[test]
    fn nv12_stride_and_truncation() {
        let layout = Layout {width:2,height:2,stride:4,aperture:None};
        let buf = [16,235,99,99, 235,16,99,99, 128,128,99,99];
        assert_eq!(nv12_to_rgb(&buf,layout).unwrap(), [0,0xffffff,0xffffff,0]);
        assert!(nv12_to_rgb(&buf[..11],layout).is_err());
        assert!(validate_layout(1920,1081,1920).is_err());
        let padded = [16,235,99,99, 235,16,99,99, 0,0,0,0, 0,0,0,0, 128,128,99,99, 0,0,0,0];
        assert_eq!(nv12_to_rgb_padded(&padded,layout,4).unwrap(), [0,0xffffff,0xffffff,0]);
    }
}

#[cfg(test)]
mod shared_composition_test;
