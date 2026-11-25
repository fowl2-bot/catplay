import base64
from pathlib import Path
import unittest
from h264_config import *
from rtp_reference import Unit, Reassembler
from test_rtp_reference import packet, stap

NALS=tuple(base64.b64decode(Path(__file__).with_name('sample.b64').read_bytes()).split(PREFIX)[1:])
SPS,PPS,*_=NALS
IDR=tuple(n for n in NALS if n[0]&31==5)
DELTA=tuple(n for n in NALS if n[0]&31==1)

class ConfigTests(unittest.TestCase):
    def test_real_fixture_geometry(self):
        s=parse_sps(SPS)
        self.assertEqual((s.profile,s.level,s.width,s.height),(66,30,320,240))
        self.assertEqual(parse_pps(PPS),(0,0))

    def test_real_fixture_frame(self):
        g=ConfigGate()
        f=g.feed(Unit(100,NALS[:2]+IDR))
        self.assertEqual((f.width,f.height,f.keyframe),(320,240,True))
        self.assertEqual(f.config,PREFIX+SPS+PREFIX+PPS)
        self.assertFalse(g.feed(Unit(3100,DELTA)).keyframe)

    def test_separate_config_units(self):
        g=ConfigGate()
        self.assertIsNone(g.feed(Unit(10,(SPS,))))
        self.assertIsNone(g.feed(Unit(20,(PPS,))))
        self.assertTrue(g.feed(Unit(30,IDR)).keyframe)

    def test_rtp_to_frame(self):
        r=Reassembler(42); r.feed(packet(0,0))
        g=ConfigGate()
        f=g.feed(r.feed(packet(1,3000,stap(*(NALS[:2]+IDR)))))
        self.assertEqual((f.width,f.height,f.keyframe),(320,240,True))

    def test_missing_config_and_delta_start(self):
        for nals in (IDR,NALS[:2]+DELTA,(PPS,)):
            g=ConfigGate()
            with self.assertRaises(Invalid):
                g.feed(Unit(10,nals))
            self.assertIsNone(g.sps)

    def test_missing_first_slice(self):
        g=ConfigGate()
        with self.assertRaises(Invalid):
            g.feed(Unit(10,NALS[:2]+IDR[1:]))

    def test_repeated_first_slice(self):
        g=ConfigGate()
        with self.assertRaises(Invalid):
            g.feed(Unit(10,NALS[:2]+IDR+IDR))

    def test_config_after_slice(self):
        g=ConfigGate()
        with self.assertRaises(Invalid):
            g.feed(Unit(10,NALS[:2]+IDR+(SPS,)))

    def test_bad_profile_and_truncation(self):
        for nal in (b'\x67', b'\x67\xf4\x00\x1e', SPS[:4]):
            with self.assertRaises(Invalid):
                parse_sps(nal)

    def test_reset_requires_new_config(self):
        g=ConfigGate()
        g.feed(Unit(10,NALS[:2]+IDR)); g.reset()
        with self.assertRaises(Invalid):
            g.feed(Unit(20,DELTA))

    def test_malformed_pps(self):
        with self.assertRaises(Invalid):
            parse_pps(b'\x68\x00')

if __name__=='__main__':
    unittest.main()
