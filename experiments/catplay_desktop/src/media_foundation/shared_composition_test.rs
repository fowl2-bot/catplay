//! Offline native benchmark, compiled only into the test binary.
use super::*;
use crate::gpu_present::GpuFrame;
use crate::mf_d3d11::Device;
use openh264::{encoder::{Encoder, FrameType}, formats::{RgbSliceU8, YUVBuffer}};
use windows::Win32::{
    Foundation::RECT,
    Graphics::{Direct3D11::*, Dxgi::Common::*},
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
    // Each input is backed by a different texture, retained for the entire
    // bounded run. Never overwrite an encoder-owned surface.
    fn select_target(&mut self,gpu:&Device)->Result<()> {
        unsafe {
            let mut desc=D3D11_TEXTURE2D_DESC::default();
            self.target.GetDesc(&mut desc);
            let mut target=None;
            gpu.device.CreateTexture2D(&desc,None,Some(&mut target))?;
            let target=target.ok_or("encoder target")?;
            let mut view=None;
            self.vd.CreateVideoProcessorOutputView(&target,&self.en,&D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC{
                ViewDimension:D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous:D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0{Texture2D:D3D11_TEX2D_VPOV{MipSlice:0}}
            },Some(&mut view))?;
            self.target=target;
            self.output=view.ok_or("encoder target view")?;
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

// Hardware MFTs are asynchronous. Poll with bounded waits; never confuse
// NeedInput with output availability, nor treat a successful submit as encode.
struct HardwareEncoder {
    transform:IMFTransform,
    events:IMFMediaEventGenerator,
    input_id:u32,
    output_id:u32,
    submitted:Vec<(u64,Instant)>,
    completed:Vec<(u64,std::time::Duration,usize)>,
    format_changes:u32,
    encoded_samples:Vec<IMFSample>,
}
impl HardwareEncoder {
    fn new(gpu:&Device)->Result<Self>{
        unsafe {
            let input=MFT_REGISTER_TYPE_INFO{guidMajorType:MFMediaType_Video,guidSubtype:MFVideoFormat_NV12};
            let output=MFT_REGISTER_TYPE_INFO{guidMajorType:MFMediaType_Video,guidSubtype:MFVideoFormat_H264};
            let mut raw=std::ptr::null_mut();let mut count=0;
            MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER,MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,Some(&input),Some(&output),&mut raw,&mut count)?;
            let mut selected=None;
            if !raw.is_null() {
                for i in 0..count as usize {
                    if let Some(a)=raw.add(i).read() {
                        if selected.is_none() { selected=a.ActivateObject::<IMFTransform>().ok(); }
                    }
                }
                CoTaskMemFree(Some(raw.cast()));
            }
            let transform=selected.ok_or("no hardware H264 encoder MFT")?;
            let attrs=transform.GetAttributes()?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK,1)?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0)==0 {
                return Err("hardware encoder is not D3D11-aware".into());
            }
            let _=attrs.SetUINT32(&MF_LOW_LATENCY,1);
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER,gpu.manager.as_raw() as usize)?;
            let mut ins=[0];let mut outs=[0];
            if let Err(e)=transform.GetStreamIDs(&mut ins,&mut outs) {
                if e.code()!=windows::Win32::Foundation::E_NOTIMPL{return Err(e.into());}
            }
            let make_type=|subtype:&windows::core::GUID|->Result<IMFMediaType>{
                let ty=MFCreateMediaType()?;
                ty.SetGUID(&MF_MT_MAJOR_TYPE,&MFMediaType_Video)?;
                ty.SetGUID(&MF_MT_SUBTYPE,subtype)?;
                ty.SetUINT64(&MF_MT_FRAME_SIZE,(u64::from(OW)<<32)|u64::from(OH))?;
                ty.SetUINT64(&MF_MT_FRAME_RATE,(60u64<<32)|1)?;
                ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO,(1u64<<32)|1)?;
                ty.SetUINT32(&MF_MT_INTERLACE_MODE,MFVideoInterlace_Progressive.0 as u32)?;
                Ok(ty)
            };
            let out=make_type(&MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE,8_000_000)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE,eAVEncH264VProfile_Main.0 as u32)?;
            transform.SetOutputType(outs[0],&out,0)?;
            transform.SetInputType(ins[0],&make_type(&MFVideoFormat_NV12)?,0)?;
            let events=transform.cast::<IMFMediaEventGenerator>()?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM,0)?;
            Ok(Self{transform,events,input_id:ins[0],output_id:outs[0],submitted:Vec::new(),completed:Vec::new(),format_changes:0,encoded_samples:Vec::new()})
        }
    }
    fn event(&self,deadline:Instant)->Result<u32>{
        loop {
            unsafe {
                match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event)=>{event.GetStatus()?.ok()?;return Ok(event.GetType()?);}
                    Err(e) if e.code()==MF_E_NO_EVENTS_AVAILABLE=>{}
                    Err(e)=>return Err(e.into()),
                }
            }
            if Instant::now()>=deadline{return Err("hardware encoder event timeout".into());}
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
    }
    fn take_output(&mut self)->Result<()> {
        unsafe {
            let info=self.transform.GetOutputStreamInfo(self.output_id)?;
            let provided=info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0|MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 !=0;
            let sample=if provided{None}else{
                if info.cbSize==0 || info.cbSize as usize>MAX_BUFFER{return Err("invalid encoder output allocation".into());}
                let s=MFCreateSample()?;
                s.AddBuffer(&MFCreateAlignedMemoryBuffer(info.cbSize,info.cbAlignment.saturating_sub(1))?)?;
                Some(s)
            };
            let mut out=[MFT_OUTPUT_DATA_BUFFER{dwStreamID:self.output_id,pSample:ManuallyDrop::new(sample),dwStatus:0,pEvents:ManuallyDrop::new(None)}];
            let mut status=0;
            let result=self.transform.ProcessOutput(0,&mut out,&mut status);
            let sample=ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            if let Err(e)=result {
                if e.code()!=MF_E_TRANSFORM_STREAM_CHANGE {return Err(e.into());}
                self.format_changes+=1;
                if self.format_changes>4 {return Err("too many encoder output format changes".into());}
                let mut configured=false;
                for i in 0..32 {
                    let ty=match self.transform.GetOutputAvailableType(self.output_id,i) {
                        Ok(ty)=>ty,
                        Err(e) if e.code()==MF_E_NO_MORE_TYPES=>break,
                        Err(e)=>return Err(e.into()),
                    };
                    if ty.GetGUID(&MF_MT_SUBTYPE)?!=MFVideoFormat_H264 {continue;}
                    let size=ty.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    if size != (u64::from(OW)<<32)|u64::from(OH) {continue;}
                    self.transform.SetOutputType(self.output_id,&ty,0)?;
                    configured=true;
                    eprintln!("hardware encoder: accepted updated H264 output format");
                    break;
                }
                if !configured{return Err("no compatible changed encoder output type".into());}
                // Async MFT permits one ProcessOutput per HaveOutput event.
                // A format change consumes that event; wait for the next.
                return Ok(());
            }
            let sample=sample.ok_or("encoder returned no output")?;
            let ts=u64::try_from(sample.GetSampleTime()?)?;
            let size=sample.GetTotalLength()? as usize;
            if size==0{return Err("empty encoder output".into());}
            let index=self.submitted.iter().position(|(t,_)|*t==ts).ok_or("unexpected encoder timestamp")?;
            let (_,begin)=self.submitted.remove(index);
            self.completed.push((ts,begin.elapsed(),size));
            self.encoded_samples.push(sample);
            Ok(())
        }
    }
    // Re-decode the compressed output after timing; no GPU pixel readback
    // or software decoding contributes to the measured pipeline.
    fn verify_encoded(&self)->Result<()> {
        use openh264::formats::YUVSource;
        let mut decoder=openh264::decoder::Decoder::new()?;
        let mut count=0;
        for sample in &self.encoded_samples {
            let bytes=unsafe {
                let buffer=sample.ConvertToContiguousBuffer()?;
                let mut data=std::ptr::null_mut();
                let mut len=0;
                buffer.Lock(&mut data,None,Some(&mut len))?;
                let bytes=if data.is_null() || len==0 || len as usize>MAX_BUFFER {
                    None
                }else{Some(std::slice::from_raw_parts(data,len as usize).to_vec())};
                buffer.Unlock()?;
                bytes.ok_or("invalid compressed output buffer")?
            };
            if let Some(frame)=decoder.decode(&bytes)? {
                if frame.dimensions()!=(OW as usize,OH as usize) {
                    return Err("unexpected encoded output dimensions".into());
                }
                let (stride,_,_)=frame.strides();
                let row=stride*(OH as usize/2);
                let left=frame.y()[row+OW as usize/4];
                let right=frame.y()[row+3*OW as usize/4];
                if u16::from(right)<=u16::from(left)+60 {
                    return Err("encoded output missing distinct input halves".into());
                }
                count+=1;
            }
        }
        println!("encoded visual verification: {count}/{} decoded frames",self.encoded_samples.len());
        if count!=self.encoded_samples.len() {return Err("encoded output did not decode every frame".into());}
        Ok(())
    }
    fn wait_input(&mut self)->Result<()> {
        let deadline=Instant::now()+std::time::Duration::from_secs(5);
        loop {
            let event=self.event(deadline)?;
            if event==METransformNeedInput.0 as u32{return Ok(());}
            if event==METransformHaveOutput.0 as u32{self.take_output()?;}
        }
    }
    fn submit(&mut self,texture:&ID3D11Texture2D,index:u64,begin:Instant)->Result<()>{
        unsafe {
            let sample=MFCreateSample()?;
            let buffer=MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID,texture,0,false)?;
            buffer.SetCurrentLength(OW*OH*3/2)?;
            sample.AddBuffer(&buffer)?;
            let ts=index*166667;
            sample.SetSampleTime(ts as i64)?;
            sample.SetSampleDuration(166667)?;
            self.transform.ProcessInput(self.input_id,&sample,0)?;
            self.submitted.push((ts,begin));
            Ok(())
        }
    }
    fn drain(&mut self)->Result<()>{
        unsafe{
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM,0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN,0)?;
        }
        let deadline=Instant::now()+std::time::Duration::from_secs(5);
        loop {
            let event=self.event(deadline)?;
            if event==METransformHaveOutput.0 as u32{self.take_output()?;}
            if event==METransformDrainComplete.0 as u32{break;}
        }
        unsafe{self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING,0)?;}
        if !self.submitted.is_empty(){return Err("encoder dropped inputs".into());}
        Ok(())
    }
}
#[test]
#[ignore = "requires native Intel hardware H264 encoder and D3D11"]
fn shared_device_decode_compose_encode() {
    let a=packets(1);let b=packets(2);
    let _runtime=Runtime::new().unwrap();
    let gpu=Device::new().unwrap();
    let mut da=shared_decoder(&gpu).unwrap();
    let mut db=shared_decoder(&gpu).unwrap();
    let mut mixer=Mixer::new(&gpu).unwrap();
    let mut encoder=HardwareEncoder::new(&gpu).unwrap();
    let mut retained=Vec::new();
    let mut paired=0u64;
    // 60 distinct GPU textures (approximately 187 MB) bound the test and
    // avoid any assumption about when the encoder releases its input sample.
    let start=Instant::now();
    for (pa,pb) in a.iter().zip(&b).take(60) {
        encoder.wait_input().unwrap();
        let begin=Instant::now();
        let fa=output(&mut da,pa).unwrap().unwrap();
        let fb=output(&mut db,pb).unwrap().unwrap();
        mixer.select_target(&gpu).unwrap();
        mixer.blit(&gpu,[fa.gpu.as_ref().unwrap(),fb.gpu.as_ref().unwrap()]).unwrap();
        retained.push(mixer.target.clone());
        encoder.submit(&mixer.target,paired,begin).unwrap();
        paired+=1;
    }
    encoder.drain().unwrap();
    let elapsed=start.elapsed();
    assert_eq!(paired,60);
    assert_eq!(encoder.completed.len(),paired as usize);
    let mut latencies:Vec<_>=encoder.completed.iter().map(|(_,d,_)|d.as_secs_f64()*1000.).collect();
    latencies.sort_by(f64::total_cmp);
    let bytes:usize=encoder.completed.iter().map(|(_,_,n)|*n).sum();
    println!("decode_compose_encode pairs={paired} encoded={} bytes={bytes} fps={:.1} mean_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        encoder.completed.len(),paired as f64/elapsed.as_secs_f64(),latencies.iter().sum::<f64>()/paired as f64,latencies[(paired as usize*95).div_ceil(100)-1],latencies[paired as usize-1]);
    mixer.verify(&gpu).unwrap();
    encoder.verify_encoded().unwrap();
}
