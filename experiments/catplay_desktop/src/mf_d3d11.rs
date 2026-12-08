//! D3D11 device manager and bounded NV12 staging readback. The decoder can
//! produce GPU surfaces; the existing minifb renderer still needs CPU RGB.
use std::{error::Error, ffi::c_void};
use windows::{
    core::Interface,
    Win32::{
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC},
        },
        Media::MediaFoundation::*,
    },
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
pub(crate) struct Device {
    pub manager: IMFDXGIDeviceManager,
    pub(crate) device: ID3D11Device,
    pub(crate) context: ID3D11DeviceContext,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
}

impl Device {
    pub fn new() -> Result<Self> {
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None, D3D_DRIVER_TYPE_HARDWARE, None,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context),
            )?;
            let device = device.ok_or("D3D11 device missing")?;
            let context = context.ok_or("D3D11 context missing")?;
            // The decoder's internal threads can access this same device.
            let protection = context.cast::<ID3D11Multithread>()?;
            let _ = protection.SetMultithreadProtected(true);
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or("MF DXGI device manager missing")?;
            manager.ResetDevice(&device, token)?;
            Ok(Self {manager, device, context, staging: None})
        }
    }

    pub fn attach(&self, transform: &IMFTransform) -> Result<()> {
        unsafe {
            if transform.GetAttributes()?.GetUINT32(&MF_SA_D3D11_AWARE)? == 0 {
                return Err("H.264 MFT is not D3D11-aware".into());
            }
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, self.manager.as_raw() as usize)?;
        }
        Ok(())
    }

    /// The callback must consume the mapped bytes synchronously, before Unmap.
    /// Texture height may be padded independently of the visible raster.
    pub fn with_nv12<T>(&mut self, buffer: &IMFDXGIBuffer, width: usize, height: usize,
        convert: impl FnOnce(&[u8], usize, usize) -> Result<T>) -> Result<T> {
        unsafe {
            let mut raw: *mut c_void = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() { return Err("DXGI sample has no texture".into()); }
            let texture = ID3D11Texture2D::from_raw(raw);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let subresource = buffer.GetSubresourceIndex()?;
            if desc.Format != DXGI_FORMAT_NV12 || desc.Width < width as u32 ||
                desc.Height < height as u32 || desc.Width > 2048 || desc.Height > 1152 ||
                desc.Width % 2 != 0 || desc.Height % 2 != 0 ||
                desc.MipLevels != 1 || subresource >= desc.ArraySize || desc.SampleDesc.Count != 1 {
                return Err("unsupported D3D11 NV12 decoder surface layout".into());
            }
            if self.staging.as_ref().is_none_or(|(w,h,_)| *w != desc.Width || *h != desc.Height) {
                let stage_desc = D3D11_TEXTURE2D_DESC {
                    Width:desc.Width, Height:desc.Height, MipLevels:1, ArraySize:1,
                    Format: DXGI_FORMAT_NV12, SampleDesc:DXGI_SAMPLE_DESC {Count:1, Quality:0},
                    Usage:D3D11_USAGE_STAGING, BindFlags:0,
                    CPUAccessFlags:D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags:0,
                };
                let mut stage = None;
                self.device.CreateTexture2D(&stage_desc,None,Some(&mut stage))?;
                self.staging = Some((desc.Width,desc.Height,stage.ok_or("NV12 staging texture missing")?));
            }
            let stage = &self.staging.as_ref().ok_or("NV12 staging texture missing")?.2;
            self.context.CopySubresourceRegion(stage,0,0,0,0,&texture,subresource,None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(stage,0,D3D11_MAP_READ,0,Some(&mut mapped))?;
            // Map guarantees the complete NV12 resource until Unmap, including
            // the UV plane after RowPitch * coded texture height.
            let pitch = mapped.RowPitch as usize;
            let coded_h = desc.Height as usize;
            let size = pitch.checked_mul(coded_h + coded_h/2);
            let result = match size {
                Some(n) if pitch >= desc.Width as usize && pitch <= 8192 && n <= 16*1024*1024 && !mapped.pData.is_null() => {
                    convert(std::slice::from_raw_parts(mapped.pData.cast::<u8>(),n),pitch,coded_h)
                }
                _ => Err("invalid mapped D3D11 surface".into()),
            };
            self.context.Unmap(stage,0);
            result
        }
    }
}

#[cfg(test)]
impl Device {
    pub(crate) fn clone_for_benchmark(&self) -> Self {
        Self {manager:self.manager.clone(),device:self.device.clone(),context:self.context.clone(),staging:None}
    }
}
