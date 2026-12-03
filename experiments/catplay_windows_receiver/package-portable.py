#!/usr/bin/env python3
"""Create a reproducible portable ZIP from a built Windows x64 receiver."""

import argparse
import hashlib
import shutil
import struct
from pathlib import Path
from zipfile import ZIP_STORED, ZipFile, ZipInfo


EXE = "catplay-windows-receiver.exe"
ZIP_EPOCH = (1980, 1, 1, 0, 0, 0)


def check_receiver(path):
    if path.name.casefold() != EXE or not path.is_file():
        raise ValueError(f"expected a built {EXE}")
    with path.open("rb") as binary:
        dos = binary.read(64)
        if len(dos) != 64 or dos[:2] != b"MZ":
            raise ValueError("receiver is not a Windows PE executable")
        offset = struct.unpack_from("<I", dos, 60)[0]
        if offset < len(dos) or offset > path.stat().st_size - 26:
            raise ValueError("invalid PE header offset")
        binary.seek(offset)
        header = binary.read(26)
        signature, machine, sections, _, _, _, optional_size, flags, magic = struct.unpack(
            "<4sHHIIIHHH", header
        )
        if (signature != b"PE\0\0" or machine != 0x8664 or not sections
                or optional_size < 2 or offset + 24 + optional_size > path.stat().st_size
                or not flags & 0x0002 or flags & 0x2000 or magic != 0x20B):
            raise ValueError("receiver must be a Windows x64 executable")


def package(executable, output):
    check_receiver(executable)
    if output.suffix.casefold() != ".zip":
        raise ValueError("output must end in .zip")

    readme = Path(__file__).with_name("README.md")
    # A fixed allowlist, timestamp, entry order and storage method make the
    # archive independent of host file metadata and compression libraries.
    with output.open("xb") as destination:
        try:
            with ZipFile(destination, "w", compression=ZIP_STORED) as archive:
                for name, source in [(EXE, executable), ("README.md", readme)]:
                    entry = ZipInfo(name, ZIP_EPOCH)
                    entry.create_system = 3
                    entry.external_attr = 0o100644 << 16
                    entry.file_size = source.stat().st_size
                    with source.open("rb") as data, archive.open(entry, "w") as member:
                        shutil.copyfileobj(data, member)
        except (Exception, KeyboardInterrupt):
            destination.close()
            output.unlink()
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
