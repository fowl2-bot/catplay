#include <windows.h>
#include <d3d11.h>
#include <dxgi.h>
#include <dxva.h>
#include <cstdio>
#include <initializer_list>
#include <wrl/client.h>
using Microsoft::WRL::ComPtr;
int main(){
  ComPtr<ID3D11Device> d; ComPtr<ID3D11DeviceContext> c; D3D_FEATURE_LEVEL level;
  HRESULT hr=D3D11CreateDevice(nullptr,D3D_DRIVER_TYPE_HARDWARE,nullptr,D3D11_CREATE_DEVICE_VIDEO_SUPPORT,nullptr,0,D3D11_SDK_VERSION,&d,&level,&c);
  printf("hardware_d3d11_create=0x%08lx\n",(unsigned long)hr); if(FAILED(hr)) return 1;
  ComPtr<IDXGIDevice> dx; ComPtr<IDXGIAdapter> ad; DXGI_ADAPTER_DESC desc{}; if(SUCCEEDED(d.As(&dx))&&SUCCEEDED(dx->GetAdapter(&ad))&&SUCCEEDED(ad->GetDesc(&desc))) wprintf(L"adapter=%ls\n",desc.Description);
  ComPtr<ID3D11VideoDevice> v; hr=d.As(&v); printf("video_device=0x%08lx\n",(unsigned long)hr); if(FAILED(hr)) return 2;
  struct P {const char* name; GUID guid; DXGI_FORMAT format;};
  P ps[]={{"H264",D3D11_DECODER_PROFILE_H264_VLD_NOFGT,DXGI_FORMAT_NV12},{"HEVC_MAIN",D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,DXGI_FORMAT_NV12},{"HEVC_MAIN10",D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10,DXGI_FORMAT_P010}};
  for(auto &p:ps){ BOOL present=FALSE,format=FALSE; for(UINT i=0;i<v->GetVideoDecoderProfileCount();i++){GUID g{}; if(SUCCEEDED(v->GetVideoDecoderProfile(i,&g))&&g==p.guid)present=TRUE;}
    hr=v->CheckVideoDecoderFormat(&p.guid,p.format,&format); printf("profile=%s present=%d format=%d hr=0x%08lx\n",p.name,present,format,(unsigned long)hr);
    for(auto wh: {1080u,2160u}) { D3D11_VIDEO_DECODER_DESC vd{p.guid,wh==1080?1920u:3840u,wh,p.format}; UINT n=0; hr=v->GetVideoDecoderConfigCount(&vd,&n); printf("profile=%s height=%u configs=%u hr=0x%08lx\n",p.name,wh,n,(unsigned long)hr); if(SUCCEEDED(hr)&&n){D3D11_VIDEO_DECODER_CONFIG cfg{}; if(SUCCEEDED(v->GetVideoDecoderConfig(&vd,0,&cfg))){ComPtr<ID3D11VideoDecoder> a,b; HRESULT h1=v->CreateVideoDecoder(&vd,&cfg,&a); HRESULT h2=v->CreateVideoDecoder(&vd,&cfg,&b); printf("profile=%s height=%u simultaneous_decoder_objects=0x%08lx,0x%08lx\n",p.name,wh,(unsigned long)h1,(unsigned long)h2);}} }
  }
  return 0;
}

