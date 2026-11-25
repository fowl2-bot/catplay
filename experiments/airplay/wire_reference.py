"""AVCC-shaped offline fixture. No CarPlay network/authentication output."""
from rtp_reference import PREFIX, Invalid
from h264_config import parse_sps, parse_pps

def split_annexb(data):
    if not data.startswith(PREFIX):
        raise Invalid("expected normalized Annex-B")
    nals=data.split(PREFIX)[1:]
    if any(len(n)<2 or b'\0\0\1' in n for n in nals):
        raise Invalid("empty/unnormalized NAL")
    return nals

def configuration(frame):
    nals=split_annexb(frame.config)
    if len(nals)!=2:
        raise Invalid("one SPS/PPS required")
    s,p=nals
    sp=parse_sps(s)
    if parse_pps(p)[1]!=sp.id or (sp.width,sp.height)!=(frame.width,frame.height):
        raise Invalid("config mismatch")
    return bytes((1,s[1],s[2],s[3],255,225))+len(s).to_bytes(2,'big')+s+bytes((1,))+len(p).to_bytes(2,'big')+p

def video_payload(frame):
    # Parameter sets are delivered via the video config message; leave other
    # NALs in original order. Explicit keyframe status is from parsed VCL.
    nals=[n for n in split_annexb(frame.annexb) if n[0]&31 not in (7,8)]
    if not nals or not any(n[0]&31 in (1,5) for n in nals):
        raise Invalid("no picture")
    return b''.join(len(n).to_bytes(4,'big')+n for n in nals)

def restore_payload(data):
    out=bytearray()
    i=0
    while i<len(data):
        if i+4>len(data):
            raise Invalid("truncated length")
        n=int.from_bytes(data[i:i+4],'big')
        i+=4
        if n<2 or i+n>len(data):
            raise Invalid("truncated NAL")
        out.extend(PREFIX+data[i:i+n])
        i+=n
    return bytes(out)
