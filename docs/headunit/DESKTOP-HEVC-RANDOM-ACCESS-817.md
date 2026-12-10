# Desktop HEVC random-access qualification (#817, 2026-12-08)

Scope: desktop receiver only. Do not enable CRA or HEVC on a downstream
car head unit from these results (#820/#827). Production IDR-only
admission, monotonic queue, ownership and memory limits are unchanged.

## Timestamp evidence

ScreenFrame::video_decode (screen/screen_frame_ext.rs) reads one NTP-format
timestamp from header.params[0], maps via MediaClock::decode_remote and
falls back to arrival time when the mapping is absent or RespectTimestamps
is false. It does not carry a separate decode timestamp. Receiver Screen
process_frame then clamps relative Instant to nonnegative microseconds and
queues the original input order. VideoQueue::push_at rejects backward PTS,
clears the generation's queue and requests IDR. Desktop pop_video maps PTS
back to a presentation deadline. MF sends PTS as 100-ns SampleTime and
matches output to pending metadata; pending<=64 and ready<=8. The current
native startup probe only uses low-delay IDR/trailing units with no B
pictures. This does not demonstrate real phone timestamp semantics.

Do not sort encoded packets by PTS. Decode in arrival/decode order;
presentation order must be established by the decoder. Real timestamp
provenance (clock sync vs arrival fallback), duplicate/rounded timestamps,
discontinuity detection, deadline scheduling and bound exhaustion must
be separately qualified. Current MF output matching divides SampleTime by
10 and matches the first same microsecond value; exact 100-ns and duplicate
ambiguity deserve follow-up before supporting reordered traffic.

## Reproducible synthetic fixture

Generated with FFmpeg 7.1.5 and libx265 on 2026-12-08. Original 64x64 red
Main/8-bit source; no third-party video. The fixture is a text file with
presentation microseconds, decode microseconds, and normalized Annex B hex
per access unit in packet/decode order.

```sh
ffmpeg -f lavfi -i 'color=c=red:s=64x64:r=30' -frames:v 25 -pix_fmt yuv420p \
  -c:v libx265 -preset ultrafast \
  -x265-params 'pools=none:frame-threads=1:aud=1:repeat-headers=1:info=0:keyint=8:min-keyint=8:scenecut=0:open-gop=1:bframes=2:b-adapt=0:log-level=error' fixture.mp4
ffmpeg -i fixture.mp4 -c copy -bsf:v hevc_mp4toannexb -f hevc fixture.hevc
ffprobe -v error -select_streams v:0 -show_entries packet=pts_time,dts_time,flags,size -of json fixture.mp4
```

Split on AUD NAL (35), retain all NALs, normalize start codes to four
bytes, pair units to ffprobe packets in order. The 25 units have strictly
increasing DTS and several decreasing PTS. CRA units are indices 7,15,23;
RASL indices 8,16,24 (zero-based). The fixture is under
experiments/catplay_desktop/src/fixtures/hevc_open_gop.txt, SHA256
01aa2fe66b19bdc3c70d6e1984bcb4f9a59532064ae8c2a1a2f58a69ad184579.
Verified exact fixture bytes and successful FFmpeg decode: 25 frames
continuous; 17 frames starting at index 7 and dropping only index 8.

## Qualification tests (not production policy)

Portable test-only classifier validates basic single-layer NAL headers,
first-slice boundaries and consistent picture type. It deliberately
does not parse full slice syntax, reference lists or POC. The candidate
join model resets on an explicit owner/generation transition (caller must
already reject stale frames); it awaits IDR/CRA, suppresses only RASL
associated with the initial CRA join, preserves subsequent continuous
CRA/RASL and RADL, rejects malformed/mixed units. A regression test
demonstrates existing queue rejection on the third fixture unit and
continued IDR-only gate. No new admission path.

The opt-in Windows test native_hevc_open_gop_d3d11_qualification bypasses
the production queue only in the test. It submits decode-ordered units,
uses native D3D11 output, explicitly drains delayed frames, verifies
presentation-ordered output PTS, exact input-set coverage, deadline,
owner/generation, geometry, GPU surfaces and zero residual metadata.
Continuous and CRA-join sequences are exercised. Constant red imagery
does not prove individual decoded content-to-timestamp association;
a moving/numbered fixture is a later strengthening. No native run yet.

Gate before changing production: portable tests, native Windows
qualification including output timestamp association and drain behavior,
bounded metadata/queue under pressure and resets, then actual phone
RespectTimestamps/clock behavior. Keep default IDR-only/monotonic policy
until evidence supports the alternative.

## Numbered-content qualification (#847)

The supplementary `hevc_numbered_open_gop.txt` fixture replaces the
constant red source with a 25-frame binary picture marker. Same x265
settings, PTS/DTS sequence and CRA/RASL topology as above. Source:
64x64 yuv420p at 30 fps, background Y=96, U=V=128. For frame n (0..24),
each of five 8x32 rectangles at x=8+8*bit, y=16 has Y=220 if the
corresponding bit of n is set, otherwise Y=32. The remaining pixels
are unchanged. Input to FFmpeg is rawvideo instead of lavfi:
`-f rawvideo -pix_fmt yuv420p -s 64x64 -r 30 -i numbered.yuv`.
Encode and extract using the earlier commands. SHA256 of the normalized
fixture text:
852b72fba24f31346f438cf96022117a75cbf8ed770e51d42248d417b78b8b03.

FFmpeg 7.1.5 software decoding verified independent luma markers:
all 25 pictures in order 0..24, and 17 pictures in order 8..24 after
CRA join at index 7 excluding the initial RASL at index 8. The native
opt-in `native_hevc_numbered_open_gop_content` test uses D3D11 decode
with staging readback to check actual picture markers against metadata,
not just output timestamps; retains the existing direct-surface test
for the GPU presentation path. It checks exact output coverage, order,
ownership, deadlines and zero residual metadata. Marker thresholds leave
a margin for lossy encoding and YUV-to-RGB conversion. Native execution
remains unverified; jDev and jLap build slots were occupied.
