import struct
import unittest
from audio_reference import AudioInput, Invalid, MAX_FRAMES
from test_rtp_reference import packet

class AudioTests(unittest.TestCase):
    def make(self):
        return AudioInput(42,97,True)
    def send(self,a,seq,ts,payload=b'\x00\x01\xff\xff',**kw):
        return a.feed(packet(seq,ts,payload,pt=97,**kw))
    def test_signed_stereo(self):
        a=self.make()
        block=self.send(a,1,10,struct.pack('!hhhh',32767,-32768,0,-1))
        self.assertEqual(block.samples,(32767,-32768,0,-1))
        self.assertEqual(block.frames,2)
        self.assertEqual(self.send(a,2,12).frames,1)
    def test_wrap(self):
        a=self.make()
        self.send(a,65535,0xffffffff)
        self.send(a,0,0)
    def test_misaligned_or_oversized(self):
        for payload in (b'\0\0',b'\0'*(4*(MAX_FRAMES+1))):
            with self.assertRaises(Invalid):
                self.send(self.make(),1,0,payload)
    def test_gap_and_no_resume(self):
        a=self.make()
        self.send(a,1,10)
        with self.assertRaises(Invalid):
            self.send(a,3,11)
        with self.assertRaises(Invalid):
            self.send(a,2,11)
    def test_timestamp_gap(self):
        a=self.make()
        self.send(a,1,10)
        with self.assertRaises(Invalid):
            self.send(a,2,12)
    def test_no_silent_rate_mismatch(self):
        with self.assertRaises(Invalid):
            AudioInput(42,97,False)
    def test_foreign_ssrc(self):
        with self.assertRaises(Invalid):
            self.send(self.make(),1,0,ssrc=43)

if __name__=='__main__':
    unittest.main()
