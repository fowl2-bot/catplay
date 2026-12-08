#!/usr/bin/env python3
"""Reproduce the synthetic dashboard AVC/HEVC quality sweep for Orch #806."""
from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

W, H, FPS, FRAMES = 800, 480, 30, 90
PRESETS = ("veryfast", "medium")
QPS = (22, 26, 30)


def run(args: list[str], *, capture: bool = False) -> str:
    try:
        result = subprocess.run(args, check=True, text=True,
                                stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                                stderr=subprocess.PIPE)
    except subprocess.CalledProcessError as exc:
        detail = (exc.stderr or "").strip()
        raise RuntimeError(f"command failed with exit {exc.returncode}: {args!r}\n{detail}") from exc
    return result.stdout if capture else ""


def font(size: int) -> ImageFont.FreeTypeFont:
    candidates = ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                  "/usr/share/fonts/TTF/DejaVuSans.ttf",
                  "/usr/local/share/fonts/DejaVuSans.ttf")
    for name in candidates:
        if Path(name).is_file():
            return ImageFont.truetype(name, size)
    raise RuntimeError("DejaVuSans.ttf not found; install the DejaVu fonts package")


def frame(i: int) -> Image.Image:
    im = Image.new("RGB", (W, H), "#121d2a")
    d = ImageDraw.Draw(im)
    f22, f15, f42 = font(22), font(15), font(42)
    d.rectangle((0, 0, 799, 54), fill="#202b38")
    d.text((20, 12), "Navigation     12:41", font=f22, fill="white")
    d.rounded_rectangle((16, 70, 515, 461), radius=16, fill="#dce4db")
    d.rounded_rectangle((532, 70, 784, 255), radius=16, fill="#283c51")
    d.rounded_rectangle((532, 270, 784, 461), radius=16, fill="#334557")
    for j in range(6):
        y = 100 + j * 55 + (i // 3) % 20
        d.line((32, y, 500, y + 12), fill="white", width=8)
    for j in range(6):
        x = 45 + j * 79
        d.line((x, 85, x + 20, 440), fill="#f7f7f2", width=7)
    d.line([(45, 408), (180, 330), (200, 235), (330, 195), (465, 100)],
           fill="#307de0", width=10, joint="curve")
    x, y = 80 + int(i * 3.2), 400 - int(i * 2.5)
    d.ellipse((x - 9, y - 9, x + 9, y + 9), fill="#115bc0", outline="white", width=2)
    for j in range(6):
        d.text((50 + j * 105, 130 + j * 65), f"{j + 1}th St", font=f15, fill="#46545b")
    d.text((550, 90), "Next turn", font=f22, fill="white")
    d.text((550, 135), f"{400 - i * 3} m", font=f42, fill="white")
    d.text((550, 292), "Now playing", font=f22, fill="white")
    d.text((550, 335), "Synthetic track", font=f22, fill="white")
    d.rounded_rectangle((550, 390, 765, 397), radius=4, fill="#677b8e")
    d.rounded_rectangle((550, 390, 550 + i * 2, 397), radius=4, fill="#75b8fe")
    return im


def probe(path: Path, ffprobe: str) -> dict:
    data = run([ffprobe, "-v", "error", "-select_streams", "v:0", "-count_frames",
                "-show_entries", "stream=codec_name,nb_read_frames:frame=key_frame", "-show_frames",
                "-of", "json", str(path)], capture=True)
    return json.loads(data)


def idr_count(path: Path, codec: str) -> int:
    data = path.read_bytes()
    starts = []
    i = 0
    while i + 3 <= len(data):
        if data[i:i + 4] == b"\x00\x00\x00\x01":
            starts.append((i, 4)); i += 4
        elif data[i:i + 3] == b"\x00\x00\x01":
            starts.append((i, 3)); i += 3
        else:
            i += 1
    idr_types = {5} if codec == "avc" else {19, 20}
    count = 0
    for pos, prefix in starts:
        if pos + prefix < len(data):
            nal_type = data[pos + prefix] & 0x1f if codec == "avc" else (data[pos + prefix] >> 1) & 0x3f
            count += nal_type in idr_types
    return count


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", type=Path, required=True, help="new or existing output directory; names are unique per codec/preset/QP/GOP")
    ap.add_argument("--ffmpeg", default="ffmpeg")
    ap.add_argument("--ffprobe", default="ffprobe")
    ns = ap.parse_args()
    for exe in (ns.ffmpeg, ns.ffprobe):
        if shutil.which(exe) is None:
            raise SystemExit(f"required executable not found: {exe}")
    ns.out.mkdir(parents=True, exist_ok=True)
    if (ns.out / "results.json").exists():
        raise SystemExit(f"refusing to overwrite existing output: {ns.out / 'results.json'}")
    records = []
    with tempfile.TemporaryDirectory(prefix="codec806-") as td:
        source_rgb = Path(td) / "dashboard.rgb"
        with source_rgb.open("wb") as f:
            for i in range(FRAMES):
                f.write(frame(i).tobytes())
        source_yuv = Path(td) / "dashboard.yuv"
        run([ns.ffmpeg, "-v", "error", "-n", "-f", "rawvideo", "-pixel_format", "rgb24",
             "-video_size", f"{W}x{H}", "-framerate", str(FPS), "-i", str(source_rgb),
             "-frames:v", str(FRAMES), "-threads", "1", "-pix_fmt", "yuv420p", "-f", "rawvideo", str(source_yuv)])
        if not source_yuv.is_file() or source_yuv.stat().st_size != W * H * 3 // 2 * FRAMES:
            raise RuntimeError("common yuv420p source was not created with exactly 90 frames")
        for preset in PRESETS:
            for codec, encoder in (("avc", "libx264"), ("hevc", "libx265")):
                for qp in QPS:
                    for gop, keyint in (("gop30", 30), ("all_idr", 1)):
                        extension = "h264" if codec == "avc" else "hevc"
                        name = f"{codec}_{preset}_qp{qp}_{gop}.{extension}"
                        output = ns.out / name
                        if output.exists():
                            raise SystemExit(f"refusing to overwrite existing output: {output}")
                        xparams = f"keyint={keyint}:min-keyint={keyint}:scenecut=0:open-gop=0"
                        if codec == "avc":
                            xparams += f":threads=1:qp={qp}"
                        else:
                            xparams += f":pools=none:frame-threads=1:log-level=error:qp={qp}"
                        t0 = time.perf_counter()
                        run([ns.ffmpeg, "-v", "error", "-n", "-f", "rawvideo", "-pixel_format", "yuv420p",
                             "-video_size", f"{W}x{H}", "-framerate", str(FPS), "-i", str(source_yuv),
                             "-frames:v", str(FRAMES), "-an", "-c:v", encoder, "-preset", preset,
                             "-tune", "zerolatency", "-threads", "1",
                             ("-x264-params" if codec == "avc" else "-x265-params"), xparams,
                             "-g", str(keyint), "-keyint_min", str(keyint), "-sc_threshold", "0", str(output)])
                        elapsed = time.perf_counter() - t0
                        if not output.is_file() or output.stat().st_size == 0:
                            raise RuntimeError(f"encoder did not produce {name}")
                        probe_data = probe(output, ns.ffprobe)
                        decoded = int(probe_data["streams"][0]["nb_read_frames"])
                        actual_codec = probe_data["streams"][0]["codec_name"]
                        wanted_codec = "h264" if codec == "avc" else "hevc"
                        idrs = idr_count(output, codec)
                        wanted_idrs = FRAMES if gop == "all_idr" else FRAMES // 30
                        if decoded != FRAMES:
                            raise RuntimeError(f"{name}: expected 90 decoded frames, got {decoded}")
                        if actual_codec != wanted_codec:
                            raise RuntimeError(f"{name}: expected {wanted_codec} stream, got {actual_codec}")
                        if idrs != wanted_idrs:
                            raise RuntimeError(f"{name}: expected {wanted_idrs} IDR pictures, got {idrs}")
                        ssim_args = [ns.ffmpeg, "-v", "info", "-i", str(output), "-f", "rawvideo",
                                     "-pixel_format", "yuv420p", "-video_size", f"{W}x{H}", "-framerate", str(FPS),
                                     "-i", str(source_yuv), "-lavfi", "[0:v][1:v]ssim", "-frames:v", str(FRAMES),
                                     "-f", "null", "-"]
                        try:
                            result = subprocess.run(ssim_args, check=True, text=True,
                                                    stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
                        except subprocess.CalledProcessError as exc:
                            detail = (exc.stderr or "").strip()
                            raise RuntimeError(f"command failed with exit {exc.returncode}: {ssim_args!r}\n{detail}") from exc
                        ssim_line = next((line.strip() for line in result.stderr.splitlines() if "SSIM Y:" in line), None)
                        if ssim_line is None or "All:nan" in ssim_line:
                            raise RuntimeError(f"{name}: SSIM filter did not produce a finite summary")
                        records.append({"file": name, "codec": codec, "preset": preset, "qp": qp, "gop": gop,
                                        "bytes": output.stat().st_size, "decoded_frames": decoded,
                                        "idr_pictures": idrs,
                                        "key_frames": sum(int(f.get("key_frame", 0)) for f in probe_data.get("frames", [])),
                                        "ssim_summary": ssim_line,
                                        "process_elapsed_seconds": round(elapsed, 6)})
    result_path = ns.out / "results.json"
    if result_path.exists():
        raise SystemExit(f"refusing to overwrite existing output: {result_path}")
    result_path.write_text(json.dumps({"ffmpeg_version": run([ns.ffmpeg, "-version"], capture=True).splitlines()[0],
                                       "width": W, "height": H, "fps": FPS, "frames": FRAMES,
                                       "source": "synthetic dashboard rendered with Pillow then converted once to yuv420p",
                                       "results": records}, indent=2) + "\n")
    print(result_path)


if __name__ == "__main__":
    main()
