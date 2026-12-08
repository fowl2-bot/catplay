//! Offline native benchmark, compiled only into the test binary.
use super::*;
use crate::gpu_present::GpuFrame;
use crate::mf_d3d11::Device;
use openh264::{encoder::{Encoder, FrameType}, formats::{RgbSliceU8, YUVBuffer}};
use windows::Win32::{
    Foundation::RECT,
    Graphics::{Direct3D11::*, Dxgi::{DXGI_RATIONAL, Common::*}},
};

const W: usize = 1280;
const H: usize = 720;
const OW: u32 = 1920;
const OH: u32 = 1080;

fn packets(id: u64) -> Vec<Frame> {
    let mut encoder=Encoder::new().unwrap();
    (0..120).filter_map(|t| {
        let mut rgb=vec![0;W*H*3];
        for y in 0..H {
            for x in 0..W {
                let i=(y*W+x)*3;
                let v=if id==1 {20} else {160};
                rgb[i..i+3].fill((v+(x/32+y/32+t)%48) as u8);
            }
        }
        let encoded=encoder.encode(&YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb,(W,H)))).unwrap();
        (encoded.frame_type()!=FrameType::Skip).then(|| Frame {
            codec:Codec::H264, ownership_epoch:id,generation:id,pts_us:t as u64*33333,
            keyframe:encoded.frame_type()==FrameType::IDR,annex_b:encoded.to_vec(),
        })
    }).collect()
}

fn shared_decoder(device: &Device) -> Result<Decoder> {
    let runtime=Runtime::new()?;
    let gpu=Device::clone_for_benchmark(device);
    let dimensions=(W as u16,H as u16);
    let (transform,layout)=make_transform(Codec::H264,dimensions,Some(&gpu))?;
    Ok(Decoder {transform,codec:Codec::H264,allow_hevc:false,layout,pending:VecDeque::new(),
        ready:VecDeque::new(),generation:None,dimensions,gpu:Some(gpu),direct_present:true,
        stats:Default::default(),_runtime:runtime})
}

fn output(decoder:&mut Decoder,packet:&Frame)->Result<Option<DecodedFrame>> {
    let out=decoder.decode(Instant::now(),packet)?.map(|(_,f)|f);
    if decoder.pop_ready().is_some() { return Err("benchmark requires no reorder backlog".into()); }
    if let Some(f)=out.as_ref() {
        if f.ownership_epoch!=packet.ownership_epoch || f.generation!=packet.generation ||
            f.gpu.is_none() || !f.pixels.is_empty() { return Err("invalid GPU output ownership".into()); }
    }
    Ok(out)
}

struct Mixer {
    vd:ID3D11VideoDevice,
    vc:ID3D11VideoContext,
    en:ID3D11VideoProcessorEnumerator,
    vp:ID3D11VideoProcessor,
    target:ID3D11Texture2D,
    output:ID3D11VideoProcessorOutputView,
    fence:ID3D11Query,
}
impl Mixer {
    fn new(gpu:&Device)->Result<Self>{
        unsafe {
            let vd=gpu.device.cast::<ID3D11VideoDevice>()?;
            let vc=gpu.context.cast::<ID3D11VideoContext>()?;
            let rate=DXGI_RATIONAL{Numerator:60,Denominator:1};
            let desc=D3D11_VIDEO_PROCESSOR_CONTENT_DESC{
                InputFrameFormat:D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate:rate,InputWidth:W as u32,InputHeight:H as u32,
                OutputFrameRate:rate,OutputWidth:OW,OutputHeight:OH,Usage:D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let en=vd.CreateVideoProcessorEnumerator(&desc)?;
            let vp=vd.CreateVideoProcessor(&en,0)?;
            let desc=D3D11_TEXTURE2D_DESC{Width:OW,Height:OH,MipLevels:1,ArraySize:1,
                Format:DXGI_FORMAT_NV12,SampleDesc:DXGI_SAMPLE_DESC{Count:1,Quality:0},
                Usage:D3D11_USAGE_DEFAULT,BindFlags:D3D11_BIND_RENDER_TARGET.0 as u32,CPUAccessFlags:0,MiscFlags:0};
            let mut target=None;
            gpu.device.CreateTexture2D(&desc,None,Some(&mut target))?;
            let target=target.ok_or("output target")?;
            let mut output=None;
            vd.CreateVideoProcessorOutputView(&target,&en,&D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC{
                ViewDimension:D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous:D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0{Texture2D:D3D11_TEX2D_VPOV{MipSlice:0}}
            },Some(&mut output))?;
            let output=output.ok_or("output view")?;
            let full=RECT{left:0,top:0,right:OW as i32,bottom:OH as i32};
            vc.VideoProcessorSetOutputTargetRect(&vp,true,Some(&full));
            for i in 0..2 {
                vc.VideoProcessorSetStreamFrameFormat(&vp,i,D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                vc.VideoProcessorSetStreamAutoProcessingMode(&vp,i,false);
                let dst=RECT{left:(OW/2*i) as i32,top:0,right:(OW/2*(i+1)) as i32,bottom:OH as i32};
                vc.VideoProcessorSetStreamDestRect(&vp,i,true,Some(&dst));
            }
            let mut fence=None;
            gpu.device.CreateQuery(&D3D11_QUERY_DESC{Query:D3D11_QUERY_EVENT,MiscFlags:0},Some(&mut fence))?;
            Ok(Self{vd,vc,en,vp,target,output,fence:fence.ok_or("event query")?})
        }
    }
    fn blit(&self,gpu:&Device,frames:[&GpuFrame;2])->Result<()> {
        unsafe {
            let mut views=Vec::with_capacity(2);
            for (i,frame) in frames.iter().enumerate() {
                let (texture,slice,rect)=frame.benchmark_surface();
                self.vc.VideoProcessorSetStreamSourceRect(&self.vp,i as u32,true,Some(&rect));
                let desc=D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC{FourCC:0,ViewDimension:D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous:D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0{Texture2D:D3D11_TEX2D_VPIV{MipSlice:0,ArraySlice:slice}}};
                let mut view=None;
                self.vd.CreateVideoProcessorInputView(texture,&self.en,&desc,Some(&mut view))?;
                views.push(view.ok_or("input view")?);
            }
            let mut streams=[D3D11_VIDEO_PROCESSOR_STREAM::default(),D3D11_VIDEO_PROCESSOR_STREAM::default()];
            for (s,view) in streams.iter_mut().zip(views) {
                s.Enable=true.into();s.pInputSurface=ManuallyDrop::new(Some(view));
            }
            let result=self.vc.VideoProcessorBlt(&self.vp,&self.output,0,&streams);
            for s in &mut streams { ManuallyDrop::drop(&mut s.pInputSurface); }
            result?;
            gpu.context.End(&self.fence);
            gpu.context.Flush();
            let deadline=Instant::now()+std::time::Duration::from_secs(5);
            loop {
                // GetData returns S_FALSE while pending; completion data is authoritative.
                let mut done=0i32;
                gpu.context.GetData(&self.fence,Some((&mut done as *mut i32).cast()),4,D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32)?;
                if done!=0 {break;}
                if Instant::now()>=deadline {return Err("GPU completion timeout".into());}
                std::thread::yield_now();
            }
            Ok(())
        }
    }
    fn verify(&self,gpu:&Device)->Result<()> {
        unsafe {
            let mut desc=D3D11_TEXTURE2D_DESC::default();
            self.target.GetDesc(&mut desc);
            desc.Usage=D3D11_USAGE_STAGING;desc.BindFlags=0;desc.CPUAccessFlags=D3D11_CPU_ACCESS_READ.0 as u32;
            let mut stage=None;
            gpu.device.CreateTexture2D(&desc,None,Some(&mut stage))?;
            let stage=stage.ok_or("verification staging texture")?;
            gpu.context.CopyResource(&stage,&self.target);
            let mut map=D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context.Map(&stage,0,D3D11_MAP_READ,0,Some(&mut map))?;
            let row=map.pData.cast::<u8>().add(map.RowPitch as usize*(OH/2) as usize);
            let left=*row.add((OW/4) as usize);
            let right=*row.add((OW*3/4) as usize);
            gpu.context.Unmap(&stage,0);
            println!("combined verification left={left} right={right}");
            if u16::from(right)<=u16::from(left)+60 {return Err("distinct input halves not present".into());}
            Ok(())
        }
    }
}

#[test]
#[ignore = "native Windows D3D11 shared-device benchmark"]
fn shared_device_dual_decode_compose() {
    // Source encoding outside timed path. Bound the workload to paired AUs;
    // independently skipped source frames are not counted as decoder loss.
    let a=packets(1);let b=packets(2);
    assert!(a.len()>=60 && b.len()>=60);
    let _runtime=Runtime::new().unwrap();
    let gpu=Device::new().unwrap();
    let mut da=shared_decoder(&gpu).unwrap();
    let mut db=shared_decoder(&gpu).unwrap();
    let mixer=Mixer::new(&gpu).unwrap();
    let mut completed=0usize;
    let mut decode=std::time::Duration::ZERO;
    let mut compose=std::time::Duration::ZERO;
    let mut max=std::time::Duration::ZERO;
    let start=Instant::now();
    for (pa,pb) in a.iter().zip(&b) {
        let before=Instant::now();
        let fa=output(&mut da,pa).unwrap();
        let fb=output(&mut db,pb).unwrap();
        decode+=before.elapsed();
        let (Some(fa),Some(fb))=(fa,fb) else {continue;};
        let after_decode=Instant::now();
        // Both sample leases remain alive until the GPU completion fence.
        mixer.blit(&gpu,[fa.gpu.as_ref().unwrap(),fb.gpu.as_ref().unwrap()]).unwrap();
        compose+=after_decode.elapsed();max=max.max(before.elapsed());completed+=1;
    }
    let elapsed=start.elapsed();
    mixer.verify(&gpu).unwrap();
    let pairs=a.len().min(b.len());
    println!("combined inputs={pairs} completed={completed} wall_ms={:.3} fps={:.1} decode_pair_mean_ms={:.3} compose_mean_ms={:.3} max_pair_ms={:.3}",
        elapsed.as_secs_f64()*1000.,completed as f64/elapsed.as_secs_f64(),
        decode.as_secs_f64()*1000./pairs as f64,compose.as_secs_f64()*1000./completed as f64,max.as_secs_f64()*1000.);
    assert_eq!(completed,pairs);
    assert_eq!(da.take_stats().buffered,0);
    assert_eq!(db.take_stats().buffered,0);
}
