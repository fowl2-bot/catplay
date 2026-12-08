#!/usr/bin/env python3
"""Reproduce packet-loss, join, and HEVC CRA/RASL checks from Orch #806."""
from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import tempfile
from pathlib import Path

W, H, FPS, FRAMES = 320, 240, 30, 90


def invoke(argv: list[str], *, output: Path | None = None) -> subprocess.CompletedProcess[str]:
    if output is not None and output.exists():
        raise RuntimeError(f"refusing to overwrite {output}")
    try:
        return subprocess.run(argv, check=True, text=True, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE)
    except subprocess.CalledProcessError as exc:
        detail = (exc.stderr or "").strip()
        raise RuntimeError(f"command failed with exit {exc.returncode}: {argv!r}\n{detail}") from exc


def probe_packets(ffprobe: str, path: Path) -> list[dict]:
    p = invoke([ffprobe, "-v", "error", "-select_streams", "v:0", "-show_packets",
                "-show_entries", "packet=pos,size,flags", "-of", "json", str(path)])
    packets = json.loads(p.stdout)["packets"]
    cursor = 0
    for i, packet in enumerate(packets):
        if int(packet["pos"]) != cursor:
            raise RuntimeError(f"packet coverage gap at AU {i}: expected byte {cursor}, got {packet['pos']}")
        cursor += int(packet["size"])
    if cursor != path.stat().st_size:
        raise RuntimeError(f"packet table covers {cursor} bytes, stream has {path.stat().st_size}")
    return packets


def stream_codec(ffprobe: str, path: Path) -> str:
    p = invoke([ffprobe, "-v", "error", "-select_streams", "v:0", "-show_entries",
                "stream=codec_name", "-of", "default=nw=1:nk=1", str(path)])
    return p.stdout.strip()


def access_units(path: Path, packets: list[dict]) -> list[bytes]:
    data = path.read_bytes()
    return [data[int(p["pos"]):int(p["pos"]) + int(p["size"])] for p in packets]


def annexb_nalus(data: bytes) -> list[bytes]:
    starts = []
    i = 0
    while i + 3 <= len(data):
        if data[i:i + 4] == b"\x00\x00\x00\x01":
            starts.append((i, 4)); i += 4
        elif data[i:i + 3] == b"\x00\x00\x01":
            starts.append((i, 3)); i += 3
        else:
            i += 1
    return [data[pos:starts[n + 1][0] if n + 1 < len(starts) else len(data)]
            for n, (pos, _) in enumerate(starts)]


def hevc_type(nal: bytes) -> int | None:
    start = 4 if nal.startswith(b"\x00\x00\x00\x01") else 3
    return ((nal[start] >> 1) & 0x3f) if len(nal) > start else None


def idr_count(units: list[bytes], codec: str) -> int:
    idr_types = {5} if codec == "h264" else {19, 20}
    count = 0
    for unit in units:
        for nal in annexb_nalus(unit):
            start = 4 if nal.startswith(b"\x00\x00\x00\x01") else 3
            kind = (nal[start] & 0x1f) if codec == "h264" else hevc_type(nal)
            count += kind in idr_types
    return count


def cached_parameter_sets(units: list[bytes], codec: str) -> bytes:
    wanted = {7, 8} if codec == "h264" else {32, 33, 34}
    result = []
    seen = set()
    for nal in annexb_nalus(units[0]):
        start = 4 if nal.startswith(b"\x00\x00\x00\x01") else 3
        kind = (nal[start] & 0x1f) if codec == "h264" else hevc_type(nal)
        if kind in wanted and kind not in seen:
            result.append(nal); seen.add(kind)
    if seen != wanted:
        raise RuntimeError(f"could not cache all {codec} parameter sets in initial AU: {seen}")
    return b"".join(result)


def suppress_rasl(units: list[bytes], *, selective: bool) -> bytes:
    """Remove HEVC RASL_N/RASL_R, either everywhere or only after each CRA AU."""
    output = []
    in_cra_leading_group = False
    for unit in units:
        nalus = annexb_nalus(unit)
        kinds = [hevc_type(nal) for nal in nalus]
        if selective and 21 in kinds:
            in_cra_leading_group = True
        kept = []
        has_non_rasl_vcl = False
        for nal, kind in zip(nalus, kinds):
            if kind in (8, 9) and (not selective or in_cra_leading_group):
                continue
            kept.append(nal)
            if kind is not None and kind <= 31 and kind not in (8, 9):
                has_non_rasl_vcl = True
        output.append(b"".join(kept))
        if selective and in_cra_leading_group and has_non_rasl_vcl and 21 not in kinds:
            in_cra_leading_group = False
    return b"".join(output)


def hashes(ffmpeg: str, stream: Path, codec: str, work: Path, label: str) -> list[str]:
    md5 = work / f"{label}.framemd5"
    invoke([ffmpeg, "-v", "error", "-f", codec, "-i", str(stream), "-f", "framemd5", str(md5)], output=md5)
    return [line.rsplit(",", 1)[-1].strip() for line in md5.read_text().splitlines()
            if line and not line.startswith("#")]


def exact_suffix(reference: list[str], candidate: list[str]) -> dict:
    for start in range(len(reference)):
        suffix = reference[start:]
        if len(candidate) >= len(suffix):
            for pos in range(len(candidate) - len(suffix) + 1):
                if candidate[pos:pos + len(suffix)] == suffix:
                    return {"reference_first_display_frame": start, "exact_suffix_frames": len(suffix),
                            "ends_at_reference_frame": start + len(suffix) - 1}
    return {"reference_first_display_frame": None, "exact_suffix_frames": 0,
            "ends_at_reference_frame": None}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", type=Path, required=True, help="new output directory (must not exist)")
    ap.add_argument("--ffmpeg", default="ffmpeg")
    ap.add_argument("--ffprobe", default="ffprobe")
    ns = ap.parse_args()
    for exe in (ns.ffmpeg, ns.ffprobe):
        if shutil.which(exe) is None:
            raise SystemExit(f"required executable not found: {exe}")
    ns.out.mkdir(parents=True, exist_ok=False)
    reports = []
    with tempfile.TemporaryDirectory(prefix="codec806-recovery-") as td:
        work = Path(td)
        src = work / "testsrc2.yuv"
        invoke([ns.ffmpeg, "-v", "error", "-f", "lavfi", "-i",
                f"testsrc2=size={W}x{H}:rate={FPS}", "-frames:v", str(FRAMES), "-threads", "1",
                "-pix_fmt", "yuv420p", "-f", "rawvideo", str(src)], output=src)
        if src.stat().st_size != W * H * 3 // 2 * FRAMES:
            raise RuntimeError("synthetic source does not contain 90 yuv420p frames")
        configs = [
            ("avc_idr", "h264", "libx264", "-x264-params", "zerolatency",
             "keyint=30:min-keyint=30:scenecut=0:open-gop=0:threads=1:qp=26", 30),
            ("avc_intra_refresh", "h264", "libx264", "-x264-params", "zerolatency",
             "keyint=30:min-keyint=30:scenecut=0:open-gop=0:threads=1:qp=26:intra-refresh=1", 30),
            ("hevc_cra_reordered", "hevc", "libx265", "-x265-params", None,
             "keyint=30:min-keyint=30:scenecut=0:open-gop=1:pools=none:frame-threads=1:bframes=4:b-adapt=0:log-level=error:qp=26", 30),
            ("hevc_cra_low_delay", "hevc", "libx265", "-x265-params", "zerolatency",
             "keyint=30:min-keyint=30:scenecut=0:open-gop=1:pools=none:frame-threads=1:bframes=0:log-level=error:qp=26", 30),
            ("hevc_idr_low_delay", "hevc", "libx265", "-x265-params", "zerolatency",
             "keyint=30:min-keyint=30:scenecut=0:open-gop=0:pools=none:frame-threads=1:bframes=0:log-level=error:qp=26", 30),
        ]
        for name, mux, encoder, param, tune, settings, gop in configs:
            stream = ns.out / f"{name}.{mux}"
            args = [ns.ffmpeg, "-v", "error", "-f", "rawvideo", "-pixel_format", "yuv420p",
                    "-video_size", f"{W}x{H}", "-framerate", str(FPS), "-i", str(src),
                    "-frames:v", str(FRAMES), "-an", "-c:v", encoder, "-preset", "ultrafast"]
            if tune:
                args += ["-tune", tune]
            args += ["-threads", "1", param, settings, "-g", str(gop),
                     "-keyint_min", str(gop), "-sc_threshold", "0", "-f", mux, str(stream)]
            invoke(args, output=stream)
            if not stream.is_file() or stream.stat().st_size == 0:
                raise RuntimeError(f"encoder did not create {stream.name}")
            expected_codec = "h264" if mux == "h264" else "hevc"
            actual_codec = stream_codec(ns.ffprobe, stream)
            if actual_codec != expected_codec:
                raise RuntimeError(f"{stream.name}: expected {expected_codec}, got {actual_codec}")
            packets = probe_packets(ns.ffprobe, stream)
            units = access_units(stream, packets)
            if len(packets) != FRAMES:
                raise RuntimeError(f"{name}: expected 90 access units, found {len(packets)}")
            idrs = idr_count(units, mux)
            expected_idrs = {"avc_idr": 3, "avc_intra_refresh": 1,
                             "hevc_cra_reordered": 1, "hevc_cra_low_delay": 1,
                             "hevc_idr_low_delay": 3}[name]
            if idrs != expected_idrs:
                raise RuntimeError(f"{name}: expected {expected_idrs} IDR pictures, found {idrs}")
            rasl_count = sum(hevc_type(nal) in (8, 9) for unit in units for nal in annexb_nalus(unit)) if mux == "hevc" else 0
            cra_count = sum(hevc_type(nal) == 21 for unit in units for nal in annexb_nalus(unit)) if mux == "hevc" else 0
            if name == "hevc_cra_reordered" and rasl_count == 0:
                raise RuntimeError("reordered CRA variant contains no RASL pictures; RASL suppression was not exercised")
            if name.startswith("hevc_cra_") and cra_count == 0:
                raise RuntimeError(f"{name}: expected at least one CRA picture, found none")
            if name == "hevc_idr_low_delay" and cra_count != 0:
                raise RuntimeError(f"{name}: expected no CRA pictures, found {cra_count}")
            if name in ("hevc_cra_low_delay", "hevc_idr_low_delay") and rasl_count != 0:
                raise RuntimeError(f"{name}: expected no leading RASL pictures, found {rasl_count}")
            ref = hashes(ns.ffmpeg, stream, mux, work, f"{name}-reference")
            if len(ref) != FRAMES:
                raise RuntimeError(f"{name}: baseline decoded {len(ref)} frames, expected 90")
            key_aus = [i for i, p in enumerate(packets) if "K" in p.get("flags", "")]
            variants = []
            for drop in (15, 45):
                damaged = ns.out / f"{name}_drop_au{drop}.{mux}"
                if damaged.exists():
                    raise RuntimeError(f"refusing to overwrite {damaged}")
                damaged.write_bytes(b"".join(unit for i, unit in enumerate(units) if i != drop))
                if not damaged.is_file() or damaged.stat().st_size == 0:
                    raise RuntimeError(f"failed to produce {damaged.name}")
                got = hashes(ns.ffmpeg, damaged, mux, work, f"{name}-drop-{drop}")
                variants.append({"kind": "drop_access_unit", "au": drop,
                                 "exact_suffix": exact_suffix(ref, got), "decoded_frames": len(got)})
            cached = cached_parameter_sets(units, mux)
            for join in (15, 30, 45, 60):
                joined = ns.out / f"{name}_join_au{join}_cached_params.{mux}"
                if joined.exists():
                    raise RuntimeError(f"refusing to overwrite {joined}")
                joined.write_bytes(cached + b"".join(units[join:]))
                if not joined.is_file() or joined.stat().st_size == 0:
                    raise RuntimeError(f"failed to produce {joined.name}")
                got = hashes(ns.ffmpeg, joined, mux, work, f"{name}-join-cached-{join}")
                variants.append({"kind": "join_with_cached_parameter_sets", "au": join,
                                 "exact_suffix": exact_suffix(ref, got), "decoded_frames": len(got)})
            if mux == "hevc":
                for variant, select in (("drop_all_rasl", False), ("drop_cra_associated_rasl", True)):
                    filtered = ns.out / f"{name}_{variant}.hevc"
                    if filtered.exists():
                        raise RuntimeError(f"refusing to overwrite {filtered}")
                    filtered.write_bytes(suppress_rasl(units, selective=select))
                    if not filtered.is_file() or filtered.stat().st_size == 0:
                        raise RuntimeError(f"failed to produce {filtered.name}")
                    got = hashes(ns.ffmpeg, filtered, mux, work, f"{name}-{variant}")
                    variants.append({"kind": variant, "exact_suffix": exact_suffix(ref, got),
                                     "decoded_frames": len(got),
                                     "note": "whole-stream frame sequence compared; selective mode suppresses RASL after each CRA AU"})
            reports.append({"stream": stream.name, "bytes": stream.stat().st_size,
                            "codec": actual_codec, "idr_pictures": idrs,
                            "cra_pictures": cra_count, "rasl_pictures": rasl_count,
                            "access_units": len(packets), "baseline_frames": len(ref),
                            "key_access_units": key_aus, "variants": variants})
    version = invoke([ns.ffmpeg, "-version"]).stdout.splitlines()[0]
    results = {"ffmpeg_version": version,
               "method": "90-frame synthetic testsrc2; ffprobe packet positions must cover the complete elementary stream; decoded frame MD5s are matched to an exact contiguous suffix ending at reference display frame 89",
               "limitations": ["FFmpeg software decoder behavior only", "synthetic content and deterministic AU drops, not a loss distribution", "host process timings are not measured", "no phone, hardware codec, or Media Foundation validation"],
               "streams": reports}
    path = ns.out / "recovery-results.json"
    path.write_text(json.dumps(results, indent=2) + "\n")
    print(path)


if __name__ == "__main__":
    main()
