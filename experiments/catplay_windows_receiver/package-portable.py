#!/usr/bin/env python3
"""Create a reproducible portable ZIP from a built Windows x64 receiver."""

import argparse
import hashlib
import struct
from pathlib import Path
from zipfile import ZIP_STORED, ZipFile, ZipInfo


EXE = "catplay-windows-receiver.exe"
ZIP_EPOCH = (1980, 1, 1, 0, 0, 0)


def read_and_check_receiver(path: Path) -> bytes:
    if path.name.casefold() != EXE or not path.is_file():
        raise ValueError(f"expected a built {EXE}")
    with path.open("rb") as binary:
        payload = binary.read()
    if len(payload) < 64 or payload[:2] != b"MZ":
        raise ValueError("receiver is not a Windows PE executable")
    offset = struct.unpack_from("<I", payload, 60)[0]
    if offset < 64 or offset > len(payload) - 26:
        raise ValueError("invalid PE header offset")
    signature, machine, sections, _, _, _, optional_size, flags, magic = struct.unpack_from(
        "<4sHHIIIHHH", payload, offset
    )
    if (
        signature != b"PE\0\0"
        or machine != 0x8664
        or sections == 0
        or optional_size < 2
        or offset + 24 + optional_size > len(payload)
        or (flags & 0x0002) == 0
        or (flags & 0x2000) != 0
        or magic != 0x20B
    ):
        raise ValueError("receiver must be a Windows x64 executable")
    return payload


def package(executable, output):
    exe_bytes = read_and_check_receiver(executable)
    if output.suffix.casefold() != ".zip":
        raise ValueError("output must end in .zip")

    readme = Path(__file__).with_name("README.md")
    if not readme.is_file():
        raise ValueError("missing README.md beside package-portable.py")
    readme_bytes = readme.read_bytes()

    # A fixed allowlist, timestamp, entry order, explicit ZipInfo metadata,
    # and writestr() make the archive deterministic across hosts.
    with output.open("xb") as destination:
        try:
            with ZipFile(destination, "w", compression=ZIP_STORED) as archive:
                for name, payload in [(EXE, exe_bytes), ("README.md", readme_bytes)]:
                    entry = ZipInfo(name, ZIP_EPOCH)
                    entry.compress_type = ZIP_STORED
                    entry.create_system = 3
                    entry.external_attr = 0o100644 << 16
                    archive.writestr(entry, payload)
        except (Exception, KeyboardInterrupt):
            destination.close()
            output.unlink(missing_ok=True)
            raise

    digest = hashlib.sha256()
    with output.open("rb") as archive:
        for chunk in iter(lambda: archive.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    try:
        digest = package(args.exe, args.output)
    except (OSError, ValueError) as error:
        parser.exit(1, f"Packaging failed: {error}\n")
    print(f"SHA-256 {digest}  {args.output}")


if __name__ == "__main__":
    main()
