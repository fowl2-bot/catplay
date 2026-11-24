import random
import unittest
from rtp_reference import Invalid, Reassembler
from session_reference import Session, Permit
from test_rtp_reference import packet, stap
from test_h264_config import NALS, IDR, DELTA

START=stap(*(NALS[:2]+IDR))
NEXT=stap(*DELTA)

class SessionTests(unittest.TestCase):
    def make(self, **kw):
        s=Session(**kw)
        s.begin(Permit(1,1_000_000_000),42,0)
        s.feed(1,packet(0,0),0)
        return s

    def test_full_pipeline(self):
        s=self.make()
        s.feed(1,packet(1,3000,START),0)
        s.feed(1,packet(2,6000,NEXT),33_333_333)
        f=s.take_for_serialization(0)
        self.assertTrue(f.frame.keyframe)
        self.assertTrue(s.before_socket_write(1,10))
        s.complete_write(1,10)
        self.assertFalse(s.take_for_serialization(33_333_333).frame.keyframe)

    def test_expiry_clears_queue_without_input(self):
        s=self.make()
        s.feed(1,packet(1,3000,START),0)
        s.tick(1_000_000_000)
        self.assertEqual(s.bytes,0)
        self.assertIsNone(s.take_for_serialization(1_000_000_000))

    def test_revocation_after_serialization(self):
        s=self.make()
        s.feed(1,packet(1,3000,START),0)
        s.take_for_serialization(0)
        s.revoke()
        self.assertFalse(s.before_socket_write(1,1))
        self.assertTrue(s.close_required)
        self.assertTrue(s.handoff_required)
        with self.assertRaises(Invalid):
            s.begin(Permit(2,2_000_000_000),42,1)
        s.safe_handoff_observed()
        s.begin(Permit(2,2_000_000_000),42,1)

    def test_completed_output_still_needs_handoff(self):
        s=self.make()
        s.feed(1,packet(1,3000,START),0)
        s.take_for_serialization(0)
        s.complete_write(1,1)
        s.revoke()
        self.assertTrue(s.handoff_required)

    def test_overflow_revokes(self):
        s=self.make(max_frames=1)
        s.feed(1,packet(1,3000,START),0)
        with self.assertRaises(Invalid):
            s.feed(1,packet(2,6000,NEXT),33_333_333)
        self.assertIsNone(s.epoch)
        self.assertEqual(s.bytes,0)

    def test_inflight_counts_against_budget(self):
        s=self.make(max_frames=1)
        s.feed(1,packet(1,3000,START),0)
        f=s.take_for_serialization(0)
        self.assertEqual(s.bytes,f.bytes)
        with self.assertRaises(Invalid):
            s.feed(1,packet(2,6000,NEXT),33_333_333)
        self.assertTrue(s.close_required)

    def test_stale_source_cannot_enqueue(self):
        s=self.make()
        with self.assertRaises(Invalid):
            s.feed(0,packet(1,3000,START),0)
        self.assertEqual(s.epoch,1)

    def test_loss_cannot_reuse_epoch(self):
        s=self.make()
        with self.assertRaises(Invalid):
            s.feed(1,packet(2,3000,START),0)
        with self.assertRaises(Invalid):
            s.begin(Permit(1,2_000_000_000),42,0)

    def test_byte_budget(self):
        s=self.make(max_bytes=100)
        with self.assertRaises(Invalid):
            s.feed(1,packet(1,3000,START),0)

    def test_pending_cannot_be_taken_twice(self):
        s=self.make()
        s.feed(1,packet(1,3000,START),0)
        s.feed(1,packet(2,6000,NEXT),33_333_333)
        s.take_for_serialization(0)
        with self.assertRaises(Invalid):
            s.take_for_serialization(0)

    def test_aged_output_is_rejected(self):
        s=self.make()
        s.feed(1,packet(1,3000,START),0)
        with self.assertRaises(Invalid):
            s.take_for_serialization(700_000_000)

    def test_deterministic_malformed_packets(self):
        rng=random.Random(0)
        for _ in range(2000):
            r=Reassembler(42)
            r.feed(packet(0,0))
            data=rng.randbytes(rng.randrange(0,128))
            try:
                r.feed(packet(1,3000,data))
            except Invalid:
                pass
            self.assertLessEqual(r.size,512*1024)

if __name__=='__main__':
    unittest.main()
