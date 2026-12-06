"""Build CatPlay's multi-resolution ICO using librsvg and Cairo (Linux).
No Python packages required. Usage: python3 build-icons.py
"""
import ctypes as c
import struct
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)
rsvg = c.CDLL("librsvg-2.so.2")
cairo = c.CDLL("libcairo.so.2")
gobject = c.CDLL("libgobject-2.0.so.0")
P = c.c_void_p

class Rect(c.Structure):
    _fields_ = [(name, c.c_double) for name in ("x", "y", "width", "height")]

def bind(lib, name, result, *args):
    fn = getattr(lib, name)
    fn.restype, fn.argtypes = result, args
    return fn

load = bind(rsvg, "rsvg_handle_new_from_file", P, c.c_char_p, P)
render = bind(rsvg, "rsvg_handle_render_document", c.c_int, P, P, c.POINTER(Rect), P)
surface = bind(cairo, "cairo_image_surface_create", P, c.c_int, c.c_int, c.c_int)
create = bind(cairo, "cairo_create", P, P)
write = bind(cairo, "cairo_surface_write_to_png", c.c_int, P, c.c_char_p)
destroy = bind(cairo, "cairo_destroy", None, P)
free_surface = bind(cairo, "cairo_surface_destroy", None, P)
unref = bind(gobject, "g_object_unref", None, P)

def png_at(size, destination):
    svg = ROOT / ("catplay-micro.svg" if size <= 48 else "catplay.svg")
    handle = load(str(svg).encode(), None)
    if not handle:
        raise RuntimeError(f"Cannot load {svg}")
    image = surface(0, size, size)  # CAIRO_FORMAT_ARGB32
    ctx = create(image)
    try:
        if not render(handle, ctx, c.byref(Rect(0, 0, size, size)), None):
            raise RuntimeError(f"Cannot render {svg} at {size}")
        if write(image, str(destination).encode()):
            raise RuntimeError("Cannot write PNG")
        return destination.read_bytes()
    finally:
        destroy(ctx)
        free_surface(image)
        unref(handle)

def main():
    with tempfile.TemporaryDirectory() as directory:
        frames = [png_at(s, Path(directory) / f"{s}.png") for s in SIZES]
    header = struct.pack("<HHH", 0, 1, len(SIZES))
    offset = 6 + 16 * len(SIZES)
    entries = []
    for size, frame in zip(SIZES, frames):
        assert frame[:8] == b"\x89PNG\r\n\x1a\n"
        assert struct.unpack_from(">II", frame, 16) == (size, size)
        entries.append(struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(frame), offset))
        offset += len(frame)
    (ROOT / "catplay.ico").write_bytes(header + b"".join(entries) + b"".join(frames))

if __name__ == "__main__":
    main()
