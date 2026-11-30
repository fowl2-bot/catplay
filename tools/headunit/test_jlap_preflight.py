import ipaddress
import unittest
from jlap_preflight import channel_allowed, subnet_clear

class PreflightTests(unittest.TestCase):
    def test_channel(self):
        info = """
          * 2437.0 MHz [6] (22.0 dBm)
          * 5180.0 MHz [36] (22.0 dBm) (no IR)
          * 5260.0 MHz [52] (22.0 dBm) (no IR, radar detection)
          * 5745.0 MHz [149] (disabled)
        """
        self.assertTrue(channel_allowed(info, 6))
        for channel in (36, 52, 149, 165):
            self.assertFalse(channel_allowed(info, channel))

    def test_subnet(self):
        net = ipaddress.ip_network("10.42.77.0/24")
        self.assertTrue(subnet_clear([{"dst":"default"}, {"dst":"192.168.0.0/24"}], net))
        for route in ("10.42.77.1", "10.42.0.0/16", "10.42.77.128/25"):
            self.assertFalse(subnet_clear([{"dst": route}], net))
