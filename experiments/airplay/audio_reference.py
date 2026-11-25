"""UxPlay -artp L16 44.1k stereo offline contract; not A/V sync."""
from dataclasses import dataclass
import struct
from rtp_reference import Packet, Invalid

RATE=44100
CHANNELS=2
FRAME_BYTES=4
MAX_FRAMES=2048

@dataclass(frozen=True)
class PcmBlock:
    timestamp: int
    samples: tuple[int,...]
    @property
    def frames(self):
        return len(self.samples)//CHANNELS

class AudioInput:
    def __init__(self,ssrc,payload_type,car_supports_44100_stereo):
        if not car_supports_44100_stereo:
            raise Invalid("44.1k stereo unavailable; resampler required")
        self.ssrc=ssrc
        self.pt=payload_type
        self.next_seq=None
        self.next_ts=None
        self.failed=False
    def feed(self,data):
        if self.failed:
            raise Invalid("new audio epoch required")
        try:
            p=Packet.parse(data,self.pt)
            if p.ssrc!=self.ssrc:
                raise Invalid("foreign audio SSRC")
            if len(p.payload)%FRAME_BYTES or len(p.payload)>MAX_FRAMES*FRAME_BYTES:
                raise Invalid("invalid PCM block length")
            if self.next_seq is not None and (p.seq!=self.next_seq or p.timestamp!=self.next_ts):
                raise Invalid("audio discontinuity")
            # Network-order L16 to signed host-order sample values. The output
            # player, not this layer, chooses its serialized byte order.
            block=PcmBlock(p.timestamp,struct.unpack("!%dh"%(len(p.payload)//2),p.payload))
            self.next_seq=(p.seq+1)&65535
            self.next_ts=(p.timestamp+block.frames)&0xffffffff
            return block
        except Invalid:
            self.failed=True
            raise
