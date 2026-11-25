import struct
import unittest
from rtp_reference import *

SPS = b'\x67\x42\x00\x1e\x89'
PPS = b'\x68\xce'
IDR = b'\x65\xaa\xbb\xcc'
DELTA = b'\x41\x99'

def packet(seq, ts, payload=DELTA, marker=True, ssrc=42, pt=96):
    return struct.pack('!BBHII', 128, pt | (128 if marker else 0), seq, ts, ssrc) + payload

def stap(*nals):
    return b'\x78' + b''.join(len(n).to_bytes(2, 'big') + n for n in nals)

class RtpTests(unittest.TestCase):
    def setUp(self):
        self.r = Reassembler(42)
        self.assertIsNone(self.r.feed(packet(0, 100)))

    def test_single(self):
        self.assertEqual(self.r.feed(packet(1, 200)).annexb, PREFIX + DELTA)

    def test_stap(self):
        self.assertEqual(self.r.feed(packet(1, 200, stap(SPS,PPS,IDR))).nals, (SPS,PPS,IDR))

    def test_fu(self):
        self.assertIsNone(self.r.feed(packet(1, 200, b'\x7c\x85\xaa', False)))
        self.assertIsNone(self.r.feed(packet(2, 200, b'\x7c\x05\xbb', False)))
        self.assertEqual(self.r.feed(packet(3, 200, b'\x7c\x45\xcc')).nals, (IDR,))

    def test_multi_packet_au(self):
        self.assertIsNone(self.r.feed(packet(1, 200, SPS, False)))
        self.assertIsNone(self.r.feed(packet(2, 200, PPS, False)))
        self.assertEqual(self.r.feed(packet(3, 200, IDR)).nals, (SPS,PPS,IDR))

    def test_seq_wrap(self):
        r = Reassembler(42)
        r.feed(packet(65535, 0))
        self.assertEqual(r.feed(packet(0, 1)).nals, (DELTA,))

    def test_gap_then_resync(self):
        self.r.feed(packet(1, 200, b'\x7c\x85\xaa', False))
        with self.assertRaises(Invalid):
            self.r.feed(packet(3, 200, b'\x7c\x45\xcc'))
        self.assertEqual(self.r.loss_epoch, 1)
        self.assertIsNone(self.r.feed(packet(4, 300)))
        self.assertEqual(self.r.feed(packet(5, 400)).nals, (DELTA,))

    def test_timestamp_without_marker(self):
        self.r.feed(packet(1, 200, SPS, False))
        with self.assertRaises(Invalid):
            self.r.feed(packet(2, 201, IDR))
        self.assertFalse(self.r.synced)

    def test_foreign_ssrc(self):
        with self.assertRaises(Invalid):
            self.r.feed(packet(1, 200, ssrc=99))
        self.assertEqual(self.r.loss_epoch, 0)
        self.assertIsNotNone(self.r.feed(packet(1, 200)))

    def test_duplicate(self):
        self.r.feed(packet(1, 200))
        with self.assertRaises(Invalid):
            self.r.feed(packet(1, 200))
        self.assertFalse(self.r.synced)

    def test_bad_packets(self):
        for bad in [b'', b'\x40'*12, packet(1, 200, pt=97), packet(1,200,b'')]:
            with self.subTest(bad=bad), self.assertRaises(Invalid):
                Packet.parse(bad)

    def test_csrc_extension_padding(self):
        header = struct.pack('!BBHII', 0xb1, 0xe0, 1, 200, 42)
        packet_bytes = header + b'1234' + b'\xbe\xde\x00\x01' + b'abcd' + DELTA + b'\0\x02'
        self.assertEqual(Packet.parse(packet_bytes).payload, DELTA)
        for tail in [b'', b'\x00', b'\xff']:
            with self.assertRaises(Invalid):
                Packet.parse(header+tail)

    def test_malformed_payload(self):
        for payload in [b'\x78', b'\x78\x00\x00', b'\x78\x00\x09abc',
                        stap(SPS,b'\x78abc'), b'\x7c\x45\xaa', b'\x7c\xc5\xaa',
                        b'\x7c\xa5\xaa', b'\x7dabc', b'\xe5abc', b'\x65\0\0\1']:
            with self.subTest(payload=payload):
                r=Reassembler(42); r.feed(packet(0,100))
                with self.assertRaises(Invalid):
                    r.feed(packet(1,200,payload))
                self.assertEqual(r.nals, [])
                self.assertFalse(r.synced)

    def test_incomplete_fu_at_marker(self):
        with self.assertRaises(Invalid):
            self.r.feed(packet(1, 200, b'\x7c\x85\xaa'))

    def test_au_budget(self):
        for i in range(1, 9):
            self.r.feed(packet(i, 200, b'\x41' + b'a'*60000, False))
        with self.assertRaises(Invalid):
            self.r.feed(packet(9, 200, b'\x41'+b'a'*60000))
        self.assertEqual(self.r.size, 0)

    def test_nal_budget(self):
        with self.assertRaises(Invalid):
            self.r.feed(packet(1, 200, stap(*([DELTA]*65))))

    def test_config_only(self):
        self.assertEqual(self.r.feed(packet(1, 200, stap(SPS,PPS))).nals, (SPS,PPS))

class ClockTests(unittest.TestCase):
    def test_wrap_and_fraction(self):
        c = Clock(0)
        self.assertEqual(c.map(0xffffffff,0), 0)
        self.assertEqual(c.map(0,11111), 11111)
        self.assertEqual(c.map(89999,1000000000), 1000000000)

    def test_discontinuities(self):
        for ts, now in [(99,0),(100,0),(90101,0),(90100,0)]:
            c = Clock(0); c.map(100,0)
            with self.assertRaises(Invalid):
                c.map(ts,now)
            self.assertEqual(c.last, 100)

if __name__ == '__main__':
    unittest.main()
