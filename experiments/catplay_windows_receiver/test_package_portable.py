import hashlib
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from zipfile import ZIP_STORED, ZipFile


SCRIPT = Path(__file__).with_name("package-portable.py")
EXE = "catplay-windows-receiver.exe"


class PortablePackageTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.executable = self.root / EXE
        self.write_pe()

    def write_pe(self, *, machine=0x8664, flags=2, sections=1, optional_size=2, magic=0x20B):
        dos = bytearray(64)
        dos[:2] = b"MZ"
        struct.pack_into("<I", dos, 60, len(dos))
        header = struct.pack(
            "<4sHHIIIHHH", b"PE\0\0", machine, sections, 0, 0, 0, optional_size, flags, magic
        )
        self.executable.write_bytes(dos + header)

    def package(self, name):
        return subprocess.run(
            [sys.executable, SCRIPT, "--exe", self.executable, "--output", self.root / name],
            capture_output=True,
        )

    def test_reproducible_allowlisted_archive(self):
        (self.root / "identity.pk8").write_bytes(b"synthetic credential fixture")
        results = {}
        for name in ("first.zip", "second.zip"):
            result = self.package(name)
            self.assertEqual(result.returncode, 0, result.stderr)
            results[name] = result
        first = self.root / "first.zip"
        self.assertEqual(first.read_bytes(), (self.root / "second.zip").read_bytes())
        expected_digest = hashlib.sha256(first.read_bytes()).hexdigest()
        self.assertEqual(
            results["first.zip"].stdout.decode(),
            f"SHA-256 {expected_digest}  {first}\n",
        )
        with ZipFile(first) as archive:
            self.assertEqual(archive.namelist(), [EXE, "README.md"])
            self.assertIsNone(archive.testzip())
            self.assertEqual(archive.read(EXE), self.executable.read_bytes())
            for entry in archive.infolist():
                self.assertEqual(entry.date_time, (1980, 1, 1, 0, 0, 0))
                self.assertEqual(entry.compress_type, ZIP_STORED)
                self.assertEqual(entry.flag_bits, 0)
                self.assertEqual(entry.create_system, 3)
                self.assertEqual(entry.external_attr, 0o100644 << 16)

    def test_refuses_existing_output_and_bad_extension(self):
        existing = self.root / "existing.zip"
        existing.write_bytes(b"preserve me")
        self.assertNotEqual(self.package(existing.name).returncode, 0)
        self.assertEqual(existing.read_bytes(), b"preserve me")
        self.assertNotEqual(self.package("new.txt").returncode, 0)
        self.assertFalse((self.root / "new.txt").exists())

    def test_rejects_non_x64_images_and_dlls(self):
        for fixture in ({"machine": 0x14C}, {"flags": 0x2002}):
            with self.subTest(fixture=fixture):
                self.write_pe(**fixture)
                self.assertNotEqual(self.package("bad.zip").returncode, 0)
                self.assertFalse((self.root / "bad.zip").exists())

    def test_rejects_invalid_pe_structure(self):
        for fixture in ({"magic": 0x10B}, {"sections": 0}, {"optional_size": 100}):
            with self.subTest(fixture=fixture):
                self.write_pe(**fixture)
                self.assertNotEqual(self.package("bad.zip").returncode, 0)
                self.assertFalse((self.root / "bad.zip").exists())

    def test_rejects_non_pe_and_wrong_name(self):
        self.executable.write_bytes(b"not an executable")
        self.assertNotEqual(self.package("bad.zip").returncode, 0)
        self.executable = self.root / "different.exe"
        self.write_pe()
        self.assertNotEqual(self.package("bad.zip").returncode, 0)
        self.assertFalse((self.root / "bad.zip").exists())


if __name__ == "__main__":
    unittest.main()
