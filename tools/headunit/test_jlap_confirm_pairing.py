import tempfile
import unittest
from pathlib import Path

from jlap_confirm_pairing import Request, submit


class PairingConsentTests(unittest.TestCase):
    def test_numeric_legacy_request_and_exact_confirmation(self):
        request = Request.parse("4 012345")
        self.assertEqual(request.response("012345"), "accept 4 012345\n")
        for wrong in ("12345", "pair", "yes", "reject", "012346"):
            self.assertEqual(request.response(wrong), "reject\n")

    def test_just_works_requires_explicit_consent(self):
        request = Request.parse("just-works 7 02:00:00:00:00:01")
        self.assertEqual(request.response("pair"), "accept-just-works 7 02:00:00:00:00:01\n")
        for wrong in ("yes", "012345", "reject", "", "PAIR"):
            self.assertEqual(request.response(wrong), "reject\n")

    def test_malformed_requests_fail_closed(self):
        for text in ("0 123456", "01 123456", "1 12345", "1 1234567",
                     "just-works 2 00:00:00:00:00:00", "just-works 2 invalid",
                     "unknown 2 123456", "just-works 2 02:00:00:00:00:01\nextra"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                Request.parse(text)

    def test_stale_request_cannot_publish(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            original = "1 012345"
            (directory / "request").write_text("2 012345")
            with self.assertRaises(ValueError):
                submit(directory, original, "accept 1 012345\n")
            self.assertFalse((directory / "response").exists())

    def test_atomic_private_response(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            original = "just-works 7 02:00:00:00:00:01"
            (directory / "request").write_text(original)
            response = Request.parse(original).response("pair")
            submit(directory, original, response)
            output = directory / "response"
            self.assertEqual(output.read_text(), response)
            self.assertEqual(output.stat().st_mode & 0o777, 0o600)
            self.assertEqual(sorted(p.name for p in directory.iterdir()), ["request", "response"])


if __name__ == "__main__":
    unittest.main()
