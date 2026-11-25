import unittest
from dataclasses import replace
from wire_reference import *
from h264_config import ConfigGate
from rtp_reference import Unit
from test_h264_config import NALS, IDR, DELTA, SPS, PPS

class WireTests(unittest.TestCase):
    def frame(self):
        return ConfigGate().feed(Unit(1,NALS[:2]+IDR))
    def test_config_record(self):
        frame=self.frame()
        c=configuration(frame)
        self.assertEqual(c[:6],bytes([1,66,192,30,255,225]))
        self.assertEqual(c[6:8],len(SPS).to_bytes(2,'big'))
        self.assertEqual(c[8:8+len(SPS)],SPS)
        self.assertEqual(c[-len(PPS):],PPS)
    def test_video_length_prefix_roundtrip(self):
        f=self.frame()
        payload=video_payload(f)
        self.assertEqual(payload[4]&31,5)
        self.assertEqual(f.config+restore_payload(payload),f.annexb)
    def test_dimension_mismatch(self):
        with self.assertRaises(Invalid):
            configuration(replace(self.frame(),width=1))
    def test_truncated_payload(self):
        for payload in (b'\x00',b'\0\0\0\x02\x65',b'\0\0\0\0'):
            with self.assertRaises(Invalid):
                restore_payload(payload)

if __name__=='__main__':
    unittest.main()
