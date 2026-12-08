//! Windows GPU-only video presentation. Keep the MF sample alive until its
//! surface has been submitted; the decoder's pool may otherwise reuse it.
use std::{error::Error, ffi::c_void, mem::ManuallyDrop};
use windows::{
    core::Interface,
    Win32::{
        Foundation::{DXGI_STATUS_OCCLUDED, CloseHandle, HANDLE, HWND, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Graphics::{Direct2D::{*, Common::*}, Direct3D11::*, Dxgi::{*, Common::*}},
        Media::MediaFoundation::{IMFDXGIBuffer, IMFSample},
        System::Threading::WaitForSingleObject,
    },
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

pub(crate) struct GpuFrame {
    // Holding only an ID3D11Texture2D reference does not lease a decoder pool slot.
    _sample: IMFSample,
    texture: ID3D11Texture2D,
    slice: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}
impl GpuFrame {
    pub fn new(sample: IMFSample, rect: (usize,usize,usize,usize)) -> Result<Self> {
        let (x,y,width,height) = rect;
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            let surface = buffer.cast::<IMFDXGIBuffer>()?;
            let mut raw: *mut c_void = std::ptr::null_mut();
            surface.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() { return Err("DXGI sample has no texture".into()); }
            let texture = ID3D11Texture2D::from_raw(raw);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let slice = surface.GetSubresourceIndex()?;
            if width == 0 || height == 0 || width > 1920 || height > 1080 ||
                width % 2 != 0 || height % 2 != 0 || desc.Format != DXGI_FORMAT_NV12 ||
                x%2 != 0 || y%2 != 0 || x.checked_add(width).is_none_or(|v| v>desc.Width as usize) || y.checked_add(height).is_none_or(|v| v>desc.Height as usize) ||
                desc.Width > 2048 || desc.Height > 1152 || desc.MipLevels != 1 ||
                slice >= desc.ArraySize || desc.SampleDesc.Count != 1 {
                return Err("unsupported DXGI decoder texture".into());
            }
            Ok(Self { _sample: sample, texture, slice, x:x as u32, y:y as u32, width: width as u32, height: height as u32 })
        }
    }
}

struct Processor {
    dims: (u32,u32,u32,u32,u32,u32,u32,u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

/// Direct2D shares the decoder/presenter's D3D11 device. Only the UI
/// bitmap is uploaded; the video processor output stays in the backbuffer.
struct Overlay {
    context: ID2D1DeviceContext,
    bitmap: ID2D1Bitmap1,
}

fn bitmap_properties(alpha: D2D1_ALPHA_MODE, options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {format:FORMAT,alphaMode:alpha},
        dpiX:96.,dpiY:96.,bitmapOptions:options,colorContext:ManuallyDrop::new(None),
    }
}

impl Overlay {
    fn new(device: &ID3D11Device, size: (u32,u32)) -> Result<Self> {
        unsafe {
            let d2d = D2D1CreateDevice(&device.cast::<IDXGIDevice>()?,None)?;
            let context = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            context.SetDpi(96.,96.);
            context.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
            let bitmap = context.CreateBitmap(D2D_SIZE_U{width:size.0,height:size.1},
                None,0,&bitmap_properties(D2D1_ALPHA_MODE_PREMULTIPLIED,D2D1_BITMAP_OPTIONS_NONE))?;
            Ok(Self{context,bitmap})
        }
    }

    fn draw(&self, back: &ID3D11Texture2D, pixels: &[u32], size: (u32,u32)) -> Result<()> {
        if pixels.len() != size.0 as usize*size.1 as usize { return Err("invalid settings raster".into()); }
        unsafe {
            self.bitmap.CopyFromMemory(None,pixels.as_ptr().cast(),size.0*4)?;
            let surface = back.cast::<IDXGISurface>()?;
            let target = self.context.CreateBitmapFromDxgiSurface(&surface,Some(&bitmap_properties(
                D2D1_ALPHA_MODE_IGNORE,D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)))?;
            self.context.SetTarget(&target);
            self.context.BeginDraw();
            self.context.DrawBitmap(&self.bitmap,None,1.,D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,None,None);
            let result = self.context.EndDraw(None,None);
            // Never retain the backbuffer across Present or ResizeBuffers.
            self.context.SetTarget(None::<&ID2D1Image>);
            result?;
            Ok(())
        }
    }
}

struct LatencyHandle(HANDLE);
impl Drop for LatencyHandle {
    fn drop(&mut self) { unsafe { let _ = CloseHandle(self.0); } }
}

pub(crate) struct Presenter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    swap: IDXGISwapChain2,
    wait: LatencyHandle,
    size: (u32,u32),
    processor: Option<Processor>,
    overlay: Option<Overlay>,
    // Only track successfully queued content; a missed slot leaves it dirty.
    last: Option<Content>,
    occluded: bool,
    stats: Stats,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Content {
    Black,
    Idle { disconnected: bool, page: u8, focus: usize },
    Video { generation: u64, serial: u64 },
    Settings,
    Lab { revision: u64 },
}
#[derive(Default)]
struct Stats { presented: u64, not_ready: u64, blit_us: u64, present_us: u64 }

fn checked_size(size: (usize,usize)) -> Result<Option<(u32,u32)>> {
    if size.0 == 0 || size.1 == 0 { return Ok(None); }
    if size.0 > 7680 || size.1 > 4320 { return Err("unsupported swap-chain dimensions".into()); }
    Ok(Some((size.0 as u32,size.1 as u32)))
}

fn destination(input: (u32,u32), output: (u32,u32)) -> RECT {
    let (iw,ih) = (u64::from(input.0),u64::from(input.1));
    let (ow,oh) = (u64::from(output.0),u64::from(output.1));
    let (w,h) = if ow*ih <= oh*iw { (ow,(ow*ih/iw).max(1)) }
        else { ((oh*iw/ih).max(1),oh) };
    RECT {left:((ow-w)/2) as i32,top:((oh-h)/2) as i32,
        right:((ow-w)/2+w) as i32,bottom:((oh-h)/2+h) as i32}
}
impl Presenter {
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext, hwnd: HWND,
        size: (usize,usize)) -> Result<Self> {
        let size = checked_size(size)?.ok_or("zero swap-chain size")?;
        unsafe {
            let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width:size.0,Height:size.1,Format:FORMAT,Stereo:false.into(),
                SampleDesc:DXGI_SAMPLE_DESC{Count:1,Quality:0},
                BufferUsage:DXGI_USAGE_RENDER_TARGET_OUTPUT,BufferCount:2,
                Scaling:DXGI_SCALING_STRETCH,SwapEffect:DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode:DXGI_ALPHA_MODE_IGNORE,Flags:FLAGS.0 as u32,
            };
            let swap = factory.CreateSwapChainForHwnd(&device,hwnd,&desc,None,None)?.cast::<IDXGISwapChain2>()?;
            factory.MakeWindowAssociation(hwnd,DXGI_MWA_NO_ALT_ENTER)?;
            swap.SetMaximumFrameLatency(1)?;
            let handle = swap.GetFrameLatencyWaitableObject();
            if handle.is_invalid() { return Err("swap-chain latency handle unavailable".into()); }
            let wait = LatencyHandle(handle);
            let video_device = device.cast::<ID3D11VideoDevice>()?;
            let video_context = context.cast::<ID3D11VideoContext1>()?;
            Ok(Self { device, context, video_device, video_context, swap, wait,
                size, processor:None, overlay:None, last:None, occluded:false,
                stats:Stats::default() })
        }
    }

    pub fn needs_redraw(&self, content: Content, size: (usize,usize)) -> bool {
        self.last != Some(content) || self.size != (size.0 as u32,size.1 as u32) ||
            content == Content::Settings || self.occluded
    }

    pub fn present(&mut self, size: (usize,usize), content: Content,
        frame: Option<&GpuFrame>, ui: Option<&[u32]>) -> Result<bool> {
        let Some(size) = checked_size(size)? else { self.last=None; return Ok(false); };
        if !self.needs_redraw(content,(size.0 as usize,size.1 as usize)) { return Ok(false); }
        unsafe {
            if self.occluded {
                let status = self.swap.Present(0,DXGI_PRESENT_TEST);
                if status == DXGI_STATUS_OCCLUDED { return Ok(false); }
                status.ok()?;
                self.occluded = false;
                self.last = None;
            }
            match WaitForSingleObject(self.wait.0,0) {
                WAIT_OBJECT_0 => {},
                WAIT_TIMEOUT => { self.stats.not_ready += 1; return Ok(false); },
                _ => return Err("swap-chain latency wait failed".into()),
            }
            if size != self.size {
                // No swap-chain buffer or view is held across calls.
                self.context.ClearState();
                self.context.Flush();
                self.swap.ResizeBuffers(0,size.0,size.1,FORMAT,FLAGS)?;
                self.size = size;
                self.processor = None;
                self.overlay = None;
                self.last = None;
            }
            let begin = std::time::Instant::now();
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            match content {
                Content::Video{..} => self.blit(&back,frame.ok_or("missing GPU frame")?)?,
                Content::Black => {
                    let mut view = None;
                    self.device.CreateRenderTargetView(&back,None,Some(&mut view))?;
                    self.context.ClearRenderTargetView(&view.ok_or("missing swap-chain render view")?,&[0.,0.,0.,1.]);
                }
                Content::Idle { .. } | Content::Settings | Content::Lab { .. } => {
                    if let Some(frame) = frame {
                        self.blit(&back,frame)?;
                    } else {
                        let mut view = None;
                        self.device.CreateRenderTargetView(&back,None,Some(&mut view))?;
                        self.context.ClearRenderTargetView(&view.ok_or("missing swap-chain render view")?,&[0.,0.,0.,1.]);
                    }
                    let pixels = ui.ok_or("missing settings pixels")?;
                    if self.overlay.is_none() {
                        self.overlay = Some(Overlay::new(&self.device,size)?);
                    }
                    self.overlay.as_ref().ok_or("missing GPU overlay")?.draw(&back,pixels,size)?;
                }
            }
            drop(back);
            let before = std::time::Instant::now();
            let hr = self.swap.Present(1,DXGI_PRESENT(0));
            if hr == DXGI_STATUS_OCCLUDED {
                self.occluded = true; self.last = None; return Ok(false);
            }
            hr.ok()?;
            self.stats.blit_us += before.duration_since(begin).as_micros() as u64;
            self.stats.present_us += before.elapsed().as_micros() as u64;
            self.stats.presented += 1;
            self.last = Some(content);
            Ok(true)
        }
    }

    unsafe fn blit(&mut self, back: &ID3D11Texture2D, frame: &GpuFrame) -> Result<()> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            frame.texture.GetDesc(&mut desc);
            let dims = (desc.Width,desc.Height,frame.x,frame.y,frame.width,frame.height,self.size.0,self.size.1);
            if self.processor.as_ref().is_none_or(|p| p.dims != dims) {
                let rate = DXGI_RATIONAL {Numerator:60,Denominator:1};
                let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC{
                    InputFrameFormat:D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate:rate,InputWidth:desc.Width,InputHeight:desc.Height,
                    OutputFrameRate:rate,OutputWidth:self.size.0,OutputHeight:self.size.1,
                    Usage:D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                };
                let en = self.video_device.CreateVideoProcessorEnumerator(&desc)?;
                if en.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)? & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0 ||
                    en.CheckVideoProcessorFormat(FORMAT)? & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
                    return Err("NV12 to BGRA video processor unsupported".into());
                }
                let processor = self.video_device.CreateVideoProcessor(&en,0)?;
                self.video_context.VideoProcessorSetStreamFrameFormat(&processor,0,D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                self.video_context.VideoProcessorSetStreamAutoProcessingMode(&processor,0,false);
                // Preserve existing limited-range BT.601 conversion convention.
                self.video_context.VideoProcessorSetStreamColorSpace1(&processor,0,DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601);
                self.video_context.VideoProcessorSetOutputColorSpace1(&processor,DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                self.video_context.VideoProcessorSetOutputBackgroundColor(&processor,false,&D3D11_VIDEO_COLOR{
                    Anonymous:D3D11_VIDEO_COLOR_0{RGBA:D3D11_VIDEO_COLOR_RGBA{R:0.,G:0.,B:0.,A:1.}}});
                let src = RECT{left:frame.x as i32,top:frame.y as i32,right:(frame.x+frame.width) as i32,bottom:(frame.y+frame.height) as i32};
                let dst = destination((frame.width,frame.height),self.size);
                let full = RECT{left:0,top:0,right:self.size.0 as i32,bottom:self.size.1 as i32};
                self.video_context.VideoProcessorSetStreamSourceRect(&processor,0,true,Some(&src));
                self.video_context.VideoProcessorSetStreamDestRect(&processor,0,true,Some(&dst));
                self.video_context.VideoProcessorSetOutputTargetRect(&processor,true,Some(&full));
                self.processor=Some(Processor{dims,enumerator:en,processor});
            }
            let p=self.processor.as_ref().ok_or("missing video processor")?;
            let in_desc=D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC{
                FourCC:0,ViewDimension:D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous:D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0{Texture2D:D3D11_TEX2D_VPIV{MipSlice:0,ArraySlice:frame.slice}}};
            let out_desc=D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC{
                ViewDimension:D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous:D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0{Texture2D:D3D11_TEX2D_VPOV{MipSlice:0}}};
            let mut input=None;let mut output=None;
            self.video_device.CreateVideoProcessorInputView(&frame.texture,&p.enumerator,&in_desc,Some(&mut input))?;
            self.video_device.CreateVideoProcessorOutputView(back,&p.enumerator,&out_desc,Some(&mut output))?;
            let output=output.ok_or("missing video output view")?;
            let mut stream=D3D11_VIDEO_PROCESSOR_STREAM::default();
            stream.Enable=true.into();
            stream.pInputSurface=ManuallyDrop::new(Some(input.ok_or("missing video input view")?));
            let result=self.video_context.VideoProcessorBlt(&p.processor,&output,0,std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            Ok(())
        }
    }

    pub fn log_stats(&mut self, enabled: bool) {
        let stats=std::mem::take(&mut self.stats);
        if !enabled { return; }
        let n=stats.presented.max(1) as f64;
        eprintln!("video_gpu_present: presented={} not_ready={} blit_submit_mean_ms={:.2} present_call_mean_ms={:.2}",
            stats.presented,stats.not_ready,stats.blit_us as f64/n/1000.,stats.present_us as f64/n/1000.);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn letterbox_matches_viewport() {
        let r=destination((1280,720),(1000,1000));
        assert_eq!((r.left,r.top,r.right,r.bottom),(0,219,1000,781));
        let r=destination((800,480),(1920,720));
        assert_eq!((r.left,r.top,r.right,r.bottom),(360,0,1560,720));
        assert_eq!(checked_size((0,720)).unwrap(),None);
    }
}

#[cfg(test)]
impl GpuFrame {
    pub(crate) fn benchmark_surface(&self) -> (&ID3D11Texture2D,u32,RECT) {
        (&self.texture,self.slice,RECT{left:self.x as i32,top:self.y as i32,
            right:(self.x+self.width) as i32,bottom:(self.y+self.height) as i32})
    }
}
