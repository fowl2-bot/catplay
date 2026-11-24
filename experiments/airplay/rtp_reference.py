"""Offline H.264 RTP packetization-mode 1 contract. No socket or real receiver."""
from dataclasses import dataclass
import struct

PREFIX = b"\0\0\0\1"
MAX_DATAGRAM = 65507
MAX_AU = 512 * 1024
MAX_NALS = 64
MAX_PACKETS = 1024

class Invalid(ValueError):
    pass

@dataclass(frozen=True)
class Packet:
    seq: int
    timestamp: int
    ssrc: int
    marker: bool
    payload: bytes

    @classmethod
    def parse(cls, data: bytes, payload_type=96):
        if not 12 <= len(data) <= MAX_DATAGRAM or data[0] >> 6 != 2:
            raise Invalid("RTP header")
        flags, pt, seq, timestamp, ssrc = struct.unpack_from("!BBHII", data)
        if pt & 127 != payload_type:
            raise Invalid("payload type")
        offset = 12 + 4 * (flags & 15)
        end = len(data)
        if offset > end:
            raise Invalid("CSRC")
        if flags & 16:
            if offset + 4 > end:
                raise Invalid("extension")
            words = struct.unpack_from("!H", data, offset + 2)[0]
            offset += 4 + 4 * words
        if flags & 32:
            pad = data[-1]
            if pad == 0:
                raise Invalid("padding")
            end -= pad
        if offset >= end:
            raise Invalid("payload")
        return cls(seq, timestamp, ssrc, bool(pt & 128), data[offset:end])

@dataclass(frozen=True)
class Unit:
    timestamp: int
    nals: tuple[bytes, ...]

    @property
    def annexb(self):
        return b"".join(PREFIX + nal for nal in self.nals)

def check_nal(nal):
    if (len(nal) < 2 or nal[0] & 128 or not 1 <= (nal[0] & 31) <= 23
            or b"\0\0\1" in nal):
        raise Invalid("NAL")

class Reassembler:
    """Strict in-order localhost RTP, fixed SSRC/PT, no jitter buffer.
    Begin at next marker to avoid admitting an incomplete initial AU.
    Discontinuity clears partial AU; caller must invalidate downstream config.
    """
    def __init__(self, ssrc, payload_type=96):
        self.ssrc = ssrc
        self.payload_type = payload_type
        self.seq = None
        self.synced = False
        self.loss_epoch = 0
        self._clear()

    def _clear(self):
        self.ts = None
        self.nals = []
        self.size = 0
        self.packets = 0
        self.fu = None

    def _lose(self, marker=False):
        self.loss_epoch += 1
        self._clear()
        self.synced = marker

    def feed(self, datagram):
        try:
            p = Packet.parse(datagram, self.payload_type)
        except Invalid:
            self._lose()
            self.seq = None
            raise
        if p.ssrc != self.ssrc:
            raise Invalid("foreign SSRC")  # cannot poison owner state
        if self.seq is not None and p.seq != self.seq:
            # Don't treat a possibly late duplicate marker as a new boundary.
            self._lose()
            self.seq = None
            raise Invalid("sequence gap or reordering")
        self.seq = (p.seq + 1) & 65535
        if not self.synced:
            self.synced = p.marker
            return None
        try:
            if self.ts is None:
                self.ts = p.timestamp
            if p.timestamp != self.ts:
                raise Invalid("timestamp changed without marker")
            self.packets += 1
            if self.packets > MAX_PACKETS:
                raise Invalid("packet budget")
            self._payload(p.payload)
            if not p.marker:
                return None
            if self.fu is not None or not self.nals:
                raise Invalid("incomplete AU")
            unit = Unit(self.ts, tuple(self.nals))
            self._clear()
            return unit
        except Invalid:
            self._lose()  # conservatively discard until a subsequent marker
            raise

    def _add(self, nal):
        check_nal(nal)
        size = self.size + len(nal) + len(PREFIX)
        if size > MAX_AU or len(self.nals) >= MAX_NALS:
            raise Invalid("AU budget")
        self.size = size
        self.nals.append(bytes(nal))

    def _payload(self, payload):
        head = payload[0]
        kind = head & 31
        if head & 128:
            raise Invalid("forbidden bit")
        if kind != 28 and self.fu is not None:
            raise Invalid("interleaved FU")
        if 1 <= kind <= 23:
            self._add(payload)
        elif kind == 24:  # STAP-A
            pos = 1
            while pos < len(payload):
                if pos + 2 > len(payload):
                    raise Invalid("STAP length")
                size = int.from_bytes(payload[pos:pos+2], "big")
                pos += 2
                if not size or pos + size > len(payload):
                    raise Invalid("STAP member")
                self._add(payload[pos:pos+size])
                pos += size
            if pos == 1:
                raise Invalid("empty STAP")
        elif kind == 28:  # FU-A
            if len(payload) < 3:
                raise Invalid("FU length")
            control = payload[1]
            start, end = bool(control & 128), bool(control & 64)
            original = (head & 224) | (control & 31)
            if control & 32 or (start and end) or not 1 <= (original & 31) <= 23:
                raise Invalid("FU header")
            if start:
                if self.fu is not None:
                    raise Invalid("nested FU")
                self.fu = bytearray([original])
            if self.fu is None or self.fu[0] != original:
                raise Invalid("orphan or changed FU")
            if self.size + 4 + len(self.fu) + len(payload) - 2 > MAX_AU:
                raise Invalid("FU budget")
            self.fu.extend(payload[2:])
            if end:
                self._add(self.fu)
                self.fu = None
        else:
            raise Invalid("unsupported packetization")

class Clock:
    """Relative 90kHz RTP to monotonic ns; not a lip-sync clock."""
    def __init__(self, latency_ns=75_000_000):
        self.latency_ns = latency_ns
        self.last = None
        self.pts = None
        self.remainder = 0

    def map(self, ts, now_ns):
        if not 0 <= ts <= 0xffffffff:
            raise Invalid("timestamp")
        if self.last is None:
            pts = now_ns + self.latency_ns
            rem = 0
        else:
            delta = (ts - self.last) & 0xffffffff
            if not 0 < delta <= 90_000:
                raise Invalid("clock discontinuity")
            elapsed, rem = divmod(delta * 1_000_000_000 + self.remainder, 90_000)
            pts = self.pts + elapsed
            if abs(pts - now_ns) > 500_000_000:
                raise Invalid("clock skew")
        self.last, self.pts, self.remainder = ts, pts, rem
        return pts
