//! Synchronous Windows H.264 MFT. First integration deliberately returns
//! system-memory NV12 converted to RGB for the existing presenter. This is
//! not a claim of hardware acceleration; D3D11 surface ownership is separate.
use crate::{Frame, software::DecodedFrame};
use std::{collections::VecDeque, error::Error, mem::ManuallyDrop, time::Instant};
use windows::{
    core::Interface,
    Win32::{
        Media::MediaFoundation::*,
        System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
    },
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Output = (Instant, DecodedFrame);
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
    ownership_epoch: u64,
    generation: u64,
    pts_us: u64,
}

#[derive(Clone, Copy)]
struct Layout {
    width: usize,
    height: usize,
    stride: usize,
}

pub(crate) struct Decoder {
    transform: IMFTransform,
    layout: Layout,
    pending: VecDeque<Meta>,
    ready: VecDeque<Output>,
    generation: Option<u64>,
    dimensions: (u16, u16),
    _runtime: Runtime,
}

fn make_transform(dimensions: (u16, u16)) -> Result<(IMFTransform, Layout)> {
    unsafe {
        let transform: IMFTransform = CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
        // The decoder may infer dimensions from the first in-band SPS.
        if let Ok(attributes) = transform.GetAttributes() {
            if let Err(e) = attributes.SetUINT32(&MF_LOW_LATENCY, 1) {
                eprintln!("video_backend: MF low-latency attribute unavailable: {e}");
            }
        }
        let input = MFCreateMediaType()?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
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
            return Ok(Layout { width, height, stride: stride as usize });
        }
    }
    Err("Media Foundation did not expose NV12".into())
}

fn validate_layout(w: usize, h: usize, stride: usize) -> Result<usize> {
    if !(2..=1920).contains(&w) || !(2..=1080).contains(&h) ||
        w % 2 != 0 || h % 2 != 0 || stride < w || stride % 2 != 0 || stride > 8192 {
        return Err("unsupported Media Foundation NV12 geometry".into());
    }
    stride.checked_mul(h + h / 2).filter(|n| *n <= MAX_BUFFER)
        .ok_or_else(|| "Media Foundation NV12 buffer too large".into())
}

fn nv12_to_rgb(bytes: &[u8], layout: Layout) -> Result<Vec<u32>> {
    let Layout {width:w,height:h,stride:s} = layout;
    let required = validate_layout(w,h,s)?;
    if bytes.len() < required { return Err("truncated Media Foundation NV12 output".into()); }
    let mut pixels = Vec::with_capacity(w*h);
    let uv_offset = s*h;
    // BT.601 limited range for the first system-memory comparison; color
    // matrix/range metadata and GPU conversion are a follow-up.
    for y in 0..h {
        for x in 0..w {
            let l = (i32::from(bytes[y*s+x])-16).max(0);
            let uv = uv_offset+(y/2)*s+(x/2)*2;
            let u = i32::from(bytes[uv])-128;
            let v = i32::from(bytes[uv+1])-128;
            let r = ((298*l+409*v+128)>>8).clamp(0,255) as u32;
            let g = ((298*l-100*u-208*v+128)>>8).clamp(0,255) as u32;
            let b = ((298*l+516*u+128)>>8).clamp(0,255) as u32;
            pixels.push((r<<16)|(g<<8)|b);
        }
    }
    Ok(pixels)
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

impl Decoder {
    pub(crate) fn new(dimensions: (u16, u16)) -> Result<Self> {
        let runtime = Runtime::new()?;
        let (transform, layout) = make_transform(dimensions)?;
        Ok(Self {transform, layout, pending: VecDeque::new(), ready: VecDeque::new(), generation:None, dimensions, _runtime:runtime})
    }
    pub(crate) fn reset(&mut self) -> Result<()> {
        self.pending.clear();
        self.ready.clear();
        self.generation = None;
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?; }
        let (transform, layout) = make_transform(self.dimensions)?;
        self.transform = transform;
        self.layout = layout;
        Ok(())
    }
    pub(crate) fn resize(&mut self, dimensions: (u16, u16)) -> Result<()> {
        self.dimensions = dimensions;
        self.reset()
    }
    pub(crate) fn pop_ready(&mut self) -> Option<Output> { self.ready.pop_front() }

    pub(crate) fn decode(&mut self, deadline: Instant, packet: &Frame) -> Result<Option<Output>> {
        if self.generation != Some(packet.generation) {
            if !packet.keyframe { return Ok(None); }
            if self.generation.is_some() {
                self.reset()?;
            }
            self.generation = Some(packet.generation);
        }
        if self.pending.len() >= MAX_PENDING { return Err("MF input metadata queue exceeded bound".into()); }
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
        self.pending.push_back(Meta {deadline, ownership_epoch:packet.ownership_epoch, generation:packet.generation, pts_us:packet.pts_us});
        self.drain_output()?;
        Ok(self.pop_ready())
    }

    fn drain_output(&mut self) -> Result<()> {
        // Both output count and stream changes are bounded per input.
        for _ in 0..16 {
            let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
            let provided = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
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
            let pixels = read_pixels(&sample, self.layout)?;
            self.ready.push_back((meta.deadline, DecodedFrame {ownership_epoch:meta.ownership_epoch, generation:meta.generation, pts_us:meta.pts_us,width:self.layout.width,height:self.layout.height,pixels}));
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
    fn native_mft_decodes_synthetic_annex_b_and_resets_generation() {
        use crate::software::{SyntheticEncoder, WIDTH, HEIGHT};
        let mut encoder = SyntheticEncoder::new().unwrap();
        let mut decoder = Decoder::new((WIDTH as u16, HEIGHT as u16)).unwrap();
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

    #[test]
    fn nv12_stride_and_truncation() {
        let layout = Layout {width:2,height:2,stride:4};
        let buf = [16,235,99,99, 235,16,99,99, 128,128,99,99];
        assert_eq!(nv12_to_rgb(&buf,layout).unwrap(), [0,0xffffff,0xffffff,0]);
        assert!(nv12_to_rgb(&buf[..11],layout).is_err());
        assert!(validate_layout(1920,1081,1920).is_err());
    }
}
