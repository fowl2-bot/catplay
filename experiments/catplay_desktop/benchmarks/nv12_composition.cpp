// Standalone Windows D3D11 video-processor experiment, not linked into CatPlay.
// cl /nologo /EHsc /O2 /std:c++17 nv12_composition.cpp d3d11.lib dxgi.lib
#include <d3d11.h>
#include <dxgi.h>
#include <wrl/client.h>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <thread>
#include <vector>
#include <stdexcept>
using Microsoft::WRL::ComPtr;
using Clock=std::chrono::steady_clock;
constexpr UINT W=1280,H=720,OW=1920,OH=1080;
static void check(HRESULT hr,const char* what){
    if(FAILED(hr)){std::fprintf(stderr,"%s HRESULT=0x%08lx\n",what,(unsigned long)hr);throw std::runtime_error(what);}
}
static void require(bool ok,const char* what){if(!ok)throw std::runtime_error(what);}
static ComPtr<ID3D11Texture2D> source(ID3D11Device* dev,unsigned char y,unsigned char u,unsigned char v){
    std::vector<unsigned char> bytes(W*H*3/2,y);
    for(size_t i=W*H;i<bytes.size();i+=2){bytes[i]=u;bytes[i+1]=v;}
    D3D11_TEXTURE2D_DESC d{};
    d.Width=W;d.Height=H;d.MipLevels=1;d.ArraySize=1;d.Format=DXGI_FORMAT_NV12;
    d.SampleDesc.Count=1;d.Usage=D3D11_USAGE_DEFAULT;
    D3D11_SUBRESOURCE_DATA initial{bytes.data(),W,UINT(bytes.size())};
    ComPtr<ID3D11Texture2D> out;check(dev->CreateTexture2D(&d,&initial,&out),"NV12 source");return out;
}
static void finish(ID3D11DeviceContext* ctx,ID3D11Query* q){
    ctx->End(q);ctx->Flush();
    auto deadline=Clock::now()+std::chrono::seconds(5);
    BOOL done=FALSE;
    for(;;){
        auto hr=ctx->GetData(q,&done,sizeof(done),D3D11_ASYNC_GETDATA_DONOTFLUSH);
        check(hr,"GPU completion query");
        if(hr==S_OK&&done)return;
        if(Clock::now()>=deadline)throw std::runtime_error("GPU completion timeout");
        std::this_thread::yield();
    }
}
static void run(ID3D11Device* dev,ID3D11DeviceContext* ctx,ID3D11VideoDevice* vd,
                ID3D11VideoContext* vc,ID3D11Texture2D* left,ID3D11Texture2D* right,
                DXGI_FORMAT format,const char* label){
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC c{};
    c.InputFrameFormat=D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
    c.InputFrameRate={60,1};c.OutputFrameRate={60,1};
    c.InputWidth=W;c.InputHeight=H;c.OutputWidth=OW;c.OutputHeight=OH;
    c.Usage=D3D11_VIDEO_USAGE_OPTIMAL_SPEED;
    ComPtr<ID3D11VideoProcessorEnumerator> en;
    check(vd->CreateVideoProcessorEnumerator(&c,&en),"enumerator");
    UINT support=0;check(en->CheckVideoProcessorFormat(format,&support),"format support");
    if(!(support&D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT)){std::printf("%s unsupported output format\n",label);return;}
    D3D11_VIDEO_PROCESSOR_CAPS caps{};
    check(en->GetVideoProcessorCaps(&caps),"processor caps");
    std::printf("%s max_input_streams=%u max_stream_states=%u\n",label,caps.MaxInputStreams,caps.MaxStreamStates);
    require(caps.MaxInputStreams>=2&&caps.MaxStreamStates>=2,"processor cannot mix two streams");
    ComPtr<ID3D11VideoProcessor> vp;check(vd->CreateVideoProcessor(en.Get(),0,&vp),"processor");
    D3D11_TEXTURE2D_DESC d{};
    d.Width=OW;d.Height=OH;d.MipLevels=1;d.ArraySize=1;d.Format=format;
    d.SampleDesc.Count=1;d.Usage=D3D11_USAGE_DEFAULT;d.BindFlags=D3D11_BIND_RENDER_TARGET;
    ComPtr<ID3D11Texture2D> target;
    check(dev->CreateTexture2D(&d,nullptr,&target),"output texture");
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ov{};ov.ViewDimension=D3D11_VPOV_DIMENSION_TEXTURE2D;
    ComPtr<ID3D11VideoProcessorOutputView> output;
    check(vd->CreateVideoProcessorOutputView(target.Get(),en.Get(),&ov,&output),"output view");
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC iv{};iv.ViewDimension=D3D11_VPIV_DIMENSION_TEXTURE2D;
    ComPtr<ID3D11VideoProcessorInputView> input[2];
    check(vd->CreateVideoProcessorInputView(left,en.Get(),&iv,&input[0]),"left input");
    check(vd->CreateVideoProcessorInputView(right,en.Get(),&iv,&input[1]),"right input");
    RECT src{0,0,LONG(W),LONG(H)},full{0,0,LONG(OW),LONG(OH)};
    RECT dst[2]={{0,0,LONG(OW/2),LONG(OH)},{LONG(OW/2),0,LONG(OW),LONG(OH)}};
    vc->VideoProcessorSetOutputTargetRect(vp.Get(),TRUE,&full);
    D3D11_VIDEO_PROCESSOR_STREAM streams[2]{};
    for(UINT i=0;i<2;i++){
        vc->VideoProcessorSetStreamFrameFormat(vp.Get(),i,D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        vc->VideoProcessorSetStreamAutoProcessingMode(vp.Get(),i,FALSE);
        vc->VideoProcessorSetStreamSourceRect(vp.Get(),i,TRUE,&src);
        vc->VideoProcessorSetStreamDestRect(vp.Get(),i,TRUE,&dst[i]);
        streams[i].Enable=TRUE;streams[i].pInputSurface=input[i].Get();
    }
    D3D11_QUERY_DESC qd{D3D11_QUERY_EVENT,0};
    ComPtr<ID3D11Query> q;check(dev->CreateQuery(&qd,&q),"GPU query");
    auto blit=[&]{check(vc->VideoProcessorBlt(vp.Get(),output.Get(),0,2,streams),"two-input blit");};
    blit();finish(ctx,q.Get());
    constexpr unsigned N=120;
    double sum=0,max_ms=0;
    auto start=Clock::now();
    for(unsigned i=0;i<N;i++){
        auto before=Clock::now();
        blit();finish(ctx,q.Get());
        double ms=std::chrono::duration<double,std::milli>(Clock::now()-before).count();
        sum+=ms;if(ms>max_ms)max_ms=ms;
    }
    double elapsed=std::chrono::duration<double>(Clock::now()-start).count();
    // One readback AFTER the benchmark: verify distinct halves were composed.
    d.Usage=D3D11_USAGE_STAGING;d.BindFlags=0;d.CPUAccessFlags=D3D11_CPU_ACCESS_READ;
    ComPtr<ID3D11Texture2D> staging;check(dev->CreateTexture2D(&d,nullptr,&staging),"verification staging texture");
    ctx->CopyResource(staging.Get(),target.Get());
    D3D11_MAPPED_SUBRESOURCE map{};check(ctx->Map(staging.Get(),0,D3D11_MAP_READ,0,&map),"verification map");
    auto row=static_cast<const unsigned char*>(map.pData)+map.RowPitch*(OH/2);
    unsigned l=0,r=0;
    if(format==DXGI_FORMAT_NV12){l=row[OW/4];r=row[3*OW/4];}
    else {auto a=row+4*(OW/4);auto b=row+4*(3*OW/4);l=(a[0]+a[1]+a[2])/3;r=(b[0]+b[1]+b[2])/3;}
    ctx->Unmap(staging.Get(),0);
    require(r>l+70,"output does not contain both distinct input halves");
    std::printf("%s completed=%u fps=%.1f avg_ms=%.3f max_ms=%.3f verified_left=%u right=%u\n",label,N,N/elapsed,sum/N,max_ms,l,r);
}
int main(){
    try{
        ComPtr<ID3D11Device> dev;ComPtr<ID3D11DeviceContext> ctx;
        check(D3D11CreateDevice(nullptr,D3D_DRIVER_TYPE_HARDWARE,nullptr,D3D11_CREATE_DEVICE_VIDEO_SUPPORT|D3D11_CREATE_DEVICE_BGRA_SUPPORT,nullptr,0,D3D11_SDK_VERSION,&dev,nullptr,&ctx),"hardware device");
        ComPtr<ID3D11VideoDevice> vd;check(dev.As(&vd),"video device");
        ComPtr<ID3D11VideoContext> vc;check(ctx.As(&vc),"video context");
        auto l=source(dev.Get(),40,128,128),r=source(dev.Get(),200,128,128);
        run(dev.Get(),ctx.Get(),vd.Get(),vc.Get(),l.Get(),r.Get(),DXGI_FORMAT_B8G8R8A8_UNORM,"BGRA");
        run(dev.Get(),ctx.Get(),vd.Get(),vc.Get(),l.Get(),r.Get(),DXGI_FORMAT_NV12,"NV12");
        return 0;
    }catch(const std::exception& e){std::fprintf(stderr,"FAIL: %s\n",e.what());return 1;}
}
