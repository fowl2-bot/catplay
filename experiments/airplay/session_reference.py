"""Test-only composition of RTP, config, clock and revocable queue.
No socket writes, encryption, real vehicle telemetry or head-unit guarantees.
"""
from collections import deque
from dataclasses import dataclass
from rtp_reference import Reassembler, Clock, Invalid
from h264_config import ConfigGate, Frame

@dataclass(frozen=True)
class Permit:
    epoch: int
    valid_until_ns: int

@dataclass(frozen=True)
class Pending:
    epoch: int
    frame: Frame
    pts_ns: int

    @property
    def bytes(self):
        return len(self.frame.annexb)+len(self.frame.config)

class Session:
    def __init__(self, max_bytes=1024*1024, max_frames=3):
        self.max_bytes=max_bytes
        self.max_frames=max_frames
        self.epoch=None
        self.last_epoch=-1
        self.permit=None
        self.queue=deque()
        self.bytes=0
        self.rtp=None
        self.config=ConfigGate()
        self.clock=Clock()
        self.close_required=False
        self.handoff_required=False
        self.output_started=False
        self.inflight=None

    def begin(self, permit, ssrc, now_ns):
        if self.close_required or self.handoff_required:
            raise Invalid("previous output has not been safely handed off")
        if permit.epoch<=self.last_epoch or permit.valid_until_ns<=now_ns:
            raise Invalid("invalid epoch or expiry")
        if self.epoch is not None:
            raise Invalid("active epoch")
        self.last_epoch=self.epoch=permit.epoch
        self.permit=permit
        self.rtp=Reassembler(ssrc)
        self.config.reset()
        self.clock=Clock()
        self.output_started=False

    def _valid(self, now_ns):
        return self.epoch is not None and now_ns<self.permit.valid_until_ns

    def revoke(self):
        self.queue.clear()
        self.bytes=0
        self.config.reset()
        self.clock=Clock()
        self.epoch=None
        self.permit=None
        self.rtp=None
        # In-flight bytes may already have been serialized, partially written,
        # or handed to the kernel. Model close+safe handoff, not byte deletion.
        self.close_required |= self.inflight is not None or self.output_started
        self.handoff_required |= self.output_started
        self.inflight=None
        self.output_started=False

    def safe_handoff_observed(self):
        """Test hook only; real close/blank acknowledgment is unsolved."""
        if self.epoch is not None:
            raise Invalid("active epoch")
        self.close_required=self.handoff_required=False

    def tick(self, now_ns):
        if self.epoch is not None and not self._valid(now_ns):
            self.revoke()

    def feed(self, epoch, data, now_ns):
        self.tick(now_ns)
        if epoch!=self.epoch or self.epoch is None:
            raise Invalid("stale epoch")
        try:
            unit=self.rtp.feed(data)
            if unit is None:
                return
            frame=self.config.feed(unit)
            if frame is None:
                return
            pending=Pending(epoch,frame,self.clock.map(frame.timestamp,now_ns))
            if (len(self.queue)+int(self.inflight is not None)>=self.max_frames or
                    self.bytes+pending.bytes>self.max_bytes):
                raise Invalid("output budget")
            self.queue.append(pending)
            self.bytes+=pending.bytes
        except Invalid:
            # conservative policy: loss requires new source epoch; no
            # retransmit, guessing, or playing through corruption.
            self.revoke()
            raise

    def take_for_serialization(self, now_ns):
        self.tick(now_ns)
        if self.epoch is None or not self.queue:
            return None
        if self.inflight is not None:
            raise Invalid("output still in flight")
        item=self.queue[0]
        if item.epoch!=self.epoch or abs(item.pts_ns-now_ns)>500_000_000:
            self.revoke()
            raise Invalid("stale output")
        self.inflight=self.queue.popleft()
        self.output_started=True
        return item

    def before_socket_write(self, epoch, now_ns):
        self.tick(now_ns)
        return (self.epoch is not None and epoch==self.epoch
                and self.inflight is not None and self.inflight.epoch==epoch)

    def complete_write(self, epoch, now_ns):
        if not self.before_socket_write(epoch,now_ns):
            raise Invalid("revoked output")
        self.bytes-=self.inflight.bytes
        self.inflight=None
