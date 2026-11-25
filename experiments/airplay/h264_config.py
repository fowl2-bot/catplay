"""Strict subset of H.264 parameter/slice headers for an offline contract."""
from dataclasses import dataclass
from rtp_reference import Invalid, PREFIX

class Bits:
    def __init__(self, nal):
        rbsp = bytearray()
        zero = 0
        raw = nal[1:]
        for i, byte in enumerate(raw):
            if zero >= 2 and byte == 3:
                if i+1 == len(raw) or raw[i+1] > 3:
                    raise Invalid("bad emulation prevention")
                zero = 0
                continue
            rbsp.append(byte)
            zero = zero + 1 if byte == 0 else 0
        self.data = rbsp
        self.pos = 0

    def read(self, n):
        if self.pos+n > len(self.data)*8:
            raise Invalid("truncated bits")
        v=0
        for _ in range(n):
            v=(v<<1) | ((self.data[self.pos//8] >> (7-self.pos%8)) & 1)
            self.pos+=1
        return v

    def ue(self, max_value=65535):
        zeros=0
        while self.read(1)==0:
            zeros+=1
            if zeros>31:
                raise Invalid("exp-golomb overflow")
        v=(1<<zeros)-1+self.read(zeros)
        if v>max_value:
            raise Invalid("exp-golomb bound")
        return v

    def se(self):
        v=self.ue()
        return (v+1)//2 if v&1 else -(v//2)

@dataclass(frozen=True)
class Sps:
    id: int
    profile: int
    level: int
    width: int
    height: int
    nal: bytes

def parse_sps(nal):
    if len(nal)>4096 or not nal or nal[0]&31!=7:
        raise Invalid("SPS size/type")
    b=Bits(nal)
    profile=b.read(8)
    constraints=b.read(8)
    level=b.read(8)
    if profile not in (66,77,100) or constraints&3 or not 10<=level<=42:
        raise Invalid("unsupported profile/level")
    sid=b.ue(31)
    if profile==100:
        if b.ue(3)!=1 or b.ue(6)!=0 or b.ue(6)!=0:
            raise Invalid("requires 8-bit 4:2:0")
        b.read(1)
        if b.read(1):
            # Scaling matrices require a fuller parser.
            raise Invalid("scaling matrices unsupported")
    b.ue(12) # log2_max_frame_num_minus4
    poc=b.ue(2)
    if poc==0:
        b.ue(12)
    elif poc==1:
        b.read(1); b.se(); b.se()
        for _ in range(b.ue(255)):
            b.se()
    b.ue(16) # max_num_ref_frames
    b.read(1) # gaps flag
    w=(b.ue(119)+1)*16
    h=(b.ue(67)+1)*16
    if b.read(1)!=1:
        raise Invalid("interlaced unsupported")
    b.read(1) # direct_8x8_inference
    if b.read(1):
        left,right,top,bottom=(b.ue(2048) for _ in range(4))
        w-=2*(left+right)
        h-=2*(top+bottom)
    if not 16<=w<=1920 or not 16<=h<=1080:
        raise Invalid("geometry")
    # VUI and full decoder conformance deliberately not claimed.
    return Sps(sid,profile,level,w,h,bytes(nal))

def parse_pps(nal):
    if not nal or len(nal)>4096 or nal[0]&31!=8:
        raise Invalid("PPS size/type")
    b=Bits(nal)
    pid,sid=b.ue(255),b.ue(31)
    b.read(1); b.read(1)
    if b.ue(7)!=0:
        raise Invalid("slice groups unsupported")
    return pid,sid

def slice_header(nal):
    b=Bits(nal)
    first=b.ue(65535)
    kind=b.ue(9)%5
    pid=b.ue(255)
    if kind not in (0,2):
        raise Invalid("only I/P slices; no reorder")
    if nal[0]&31==5 and kind!=2:
        raise Invalid("IDR must be I")
    return first,kind,pid

@dataclass(frozen=True)
class Frame:
    timestamp: int
    width: int
    height: int
    annexb: bytes
    config: bytes
    keyframe: bool

class ConfigGate:
    """One active SPS/PPS pair; config-only RTP AUs may stage it.
    Caller must reset after any loss, malformed unit or sink rejection.
    No real parked authority or decoder/slice conformance proof.
    """
    def __init__(self):
        self.reset()
    def reset(self):
        self.sps=None
        self.pps=None
        self.started=False
    def feed(self,unit):
        try:
            return self._feed(unit)
        except Invalid:
            self.reset()
            raise
    def _feed(self,unit):
        slices=[]
        first_idr=None
        for nal in unit.nals:
            k=nal[0]&31
            if k in (7,8) and slices:
                raise Invalid("config after VCL")
            if k==7:
                s=parse_sps(nal)
                if s!=self.sps:
                    self.started=False
                    self.sps=s
                    self.pps=None
            elif k==8:
                pid,sid=parse_pps(nal)
                if self.sps is None or self.sps.id!=sid:
                    raise Invalid("unknown SPS")
                p=(pid,sid,bytes(nal))
                if p!=self.pps:
                    self.started=False
                    self.pps=p
            elif k in (1,5):
                if self.sps is None or self.pps is None:
                    raise Invalid("missing config")
                first,kind,pid=slice_header(nal)
                if pid!=self.pps[0]:
                    raise Invalid("unknown PPS")
                if not slices:
                    if first!=0:
                        raise Invalid("missing first slice")
                    first_idr=k==5
                elif first<=slices[-1] or (k==5)!=first_idr:
                    raise Invalid("mixed or unordered slices")
                slices.append(first)
            elif k not in (6,9):
                raise Invalid("unsupported NAL")
        if not slices:
            return None
        if not self.started and not first_idr:
            raise Invalid("fresh IDR required")
        self.started=True
        return Frame(unit.timestamp,self.sps.width,self.sps.height,unit.annexb,
                     PREFIX+self.sps.nal+PREFIX+self.pps[2],first_idr)
