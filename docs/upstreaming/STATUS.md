# CatPlay upstreaming status (offline snapshot)

Snapshot refreshed 2027-01-02 from Orch issue #1240, based on `main` =
`988468683e19135777148e67b98831ed22000a0f` and `catplay-firmware`
`port/v851se-i2c` flashed build = `fa612d9c4675b9ad018c3ec701bebb635b7563b3`
(hub latest pushed `1c89bc7b`, PR #1076). Earlier
snapshots: 2027-01-02 (#1233, `main` = `ae179538`), 2027-01-02 (#1217,
`main` = `78dc3b14`), 2027-01-02 (#1204, `main` = `cbe31c1f`), 2027-01-02
(#1181, `main` = `aa5f71a1`), 2027-01-01 (#1167, `main` = `a1003f43`),
2027-01-01 (#1160, `main` = `360ccf28`), 2026-12-31 (#1128, `main` =
`a75c8c5d`) and 2026-12-23 (`main` = `3dd1c76c`).
Tracking issue: Orch #1064 (continues #1050).

Scope: offline preparation only. No shared-history rewrite, no upstream
push/submission. This refresh did not fetch the upstream `catplay-labs/catplay`
remote. It is docs-only; the firmware offline FIT build and `jlap` flash/cold
boot results recorded below were separately verified before this refresh.

## Current state (2027-01-02)

- **`main`:** `988468683e19135777148e67b98831ed22000a0f`, hub
  `refs/heads/main` (this offline refresh did not push to GitHub); includes
  the `[split_screen]` startup persistence and status refresh at `1d4c11aa`
  (#1233, PR #1071) followed by live album-art widget strip wiring `983a099a`
  (#1234, PR #1072), plus PR #1069 (#1231, `094f8d27`) and the earlier
  2027-01-02 status refreshes `d7b07d8f` (#1217, PR #1054) and `17c90fdb`
  (#1204).
- **Firmware `port/v851se-i2c`:** flashed build snapshot
  `fa612d9c4675b9ad018c3ec701bebb635b7563b3`; hub
  `refs/heads/port/v851se-i2c` has since moved to
  `1c89bc7bf6f4c2e85095c738ffac3d36bb7459cc` (PR #1076), and this offline
  refresh did not push to GitHub. The firmware source work below remains
  host-verified offline only where not stated; the verified offline
  `jbit-agent` FIT build at `fa612d9c`
  produced `13,087,619` B (12.48 MiB), SHA-256
  `fcf03a27816a03751911f7207666738f16e9c58da9be2303bb18233ea711d875`
  with 3,670/3,670 tasks in 18m 44s, and the `jlap` dongle flash + cold boot
  is verified (evidence `out-flash-exec-fa612d9c-20270102T095604Z`, dual-pass
  backup `nand-backup-20270102T095956Z-flash-exec`, `mtd0`/`mtd2` untouched,
  USB `05ac:12a8`, kernel `7.2.13-c2a`, `/props` 200 (25 switches),
  `/api/v1/firmware` 200, `/api/v1/media/{now-playing,album-art}` 503 —
  routes live, no media session yet). The earlier `991fc891` build is
  superseded.

Merged on `main` between `ae179538` and `98846868`:

- WebUI firmware update (A/B OTA) panel (#1231, PR #1069, `094f8d27`, built
  on `e1c84494`): `docs/dashboard/firmware-update.js` plus tests mounted in a
  collapsed `admin.html` card; calm default status, 503 `ota_disabled` /
  `reboot_unavailable`, 409 `not_persisted_in_recovery`, bounded ≤ 16 MiB
  client-side FIT pre-read with `0xD00DFEED` magic check, SHA-256 via
  `crypto.subtle` with a pure-JS fallback for plain-HTTP non-secure contexts,
  strict manifest schema (no `byte_len`, `allow_downgrade` unchecked),
  explicit click-only same-origin upload, polling only while active, separate
  `pending_reboot` reboot button with second-click confirmation, and no
  auto-reboot, `innerHTML`, storage, cookies or console logging. Tests:
  `node --test docs/dashboard/*.test.cjs` 266 passed.
- Initial `[split_screen]` layout persistence and status refresh (#1233,
  PR #1071, `1d4c11aa`, merged `950a3b68`): `Controller::set_layout_config`
  records the loaded layout as a single-use initial handoff; `OverlayManager`
  drains it into `set_split_config` on `set_dashboard`/reconcile before any
  later live change, preserving safe Fullscreen fallback when no suitable
  backend is attached; unit tests cover startup handoff, healthy backend use
  and once-only delivery. Also refreshed README/STATUS for the previous
  `ae179538` / `453b30ca` snapshot.
- Live native widget strip album art wiring (#1234, PR #1072, `d11233ea` +
  `983a099a`, merged `98846868`): `live_widget_card_context()` reads the
  in-memory now-playing, route, power, comms, device-time and
  AlbumArtHub/AlbumArtStore snapshots into the real `WidgetCardContext`;
  `UiRenderer` holds a persistent `WidgetAlbumArtCache` and renders the active
  split widget strip from `render_framebuffer` with keyframe cache bypass
  while active; max decoded PNG/JPEG source tightened to ≤ 1024×1024
  (≤ 1,048,576 px, ≤ 4 MiB RGBA), progressive (SOF2) and 4:2:2 JPEG sampling
  rejected with calm text-only fallback, rounded corners blend without a
  square matte; zero disk I/O and no image/track metadata logs.

Merged on firmware `port/v851se-i2c` between `453b30ca` and `fa612d9c`:

- OTA status/reboot routes and persistent A/B boot-slot contract (#1230,
  PR #1068, `33382d2`): `GET /api/v1/firmware/update/status` is GET-only
  (`405` + `Allow: GET`), LocalDiagnostics gated and returns bounded JSON with
  `state`, `ota_enabled`, `active_slot`, `target_slot`, `boot_attempts` and a
  safe static `error`; `POST /api/v1/firmware/reboot` enforces strict local
  Host/exact `http://` same-origin/`X-CatPlay-Action: 1`, returns 503
  `ota_disabled` when disabled, 409 `no_pending_update` unless
  `PendingReboot`, and sits behind a fail-closed `RebootBackend` with a fake
  test backend; adds 16-byte fixed CRC32 `BootSlotState` (`active_slot`,
  `pending_slot`, `boot_attempts_remaining`, `confirmed`, `generation`,
  `crc32`) with serialize/parse/parse_checked, `mark_pending`,
  `consume_attempt` fallback to the active slot, `confirm_boot`, active-slot
  overwrite protection and CRC-corruption fail-safe to `fit_a`;
  `docs/WEBUI-OTA-DESIGN.md` documents the minimal future U-Boot persistent
  control block contract. Tests: `ota_ab` 23, `web::` 147, pytest 364
  passed/34 skipped (779 subtests).
- `GET /api/v1/media/album-art` and USB serial redaction (#1232, PR #1070,
  `f4a94db`, built on `aaa58b8` + `ce804fd`): real route in
  `carlinkit-otalib` against the LocalDiagnostics gate and private snapshot
  pair (`album-art-v1.json` ≤ 1024 B, `album-art-v1.bin` ≤ 262144 B);
  validates metadata schema/freshness, byte length, JPEG/PNG magic, re-reads
  metadata after the binary to catch pair races, returns exact Content-Type
  with `no-store` and `nosniff`, fails closed with 503
  `{"error":"unavailable"}` without leaking paths/metadata/bytes, and
  allows same-boot album-art binary with fresh metadata; adds `serialnumber`
  to `TO_EOL_KEYS` in `deep.rs` so USB serials with spaces/punctuation are
  redacted to EOL. Tests: `web::` 150, pytest 364 passed/34 skipped.
- `catplay-g-iphone` `[buildpaths]` fix (#1236, PR #1073, `ac34e506`): passes
  `-ffile-prefix-map=${TMPDIR}=` via KCFLAGS so `iap2_char.ko` no longer
  embeds the `TMPDIR` path from kernel `WARN`/`BUG`/`__FILE__` expansion,
  with no `INSANE_SKIP`; focused `.ci/tests` source-policy assertion. Tests:
  pytest 366 passed/34 skipped (779 subtests).
- Rebased musl stat patch and radio `[buildpaths]` prefix-map (#1237,
  PR #1075, `fa612d9c`): rebases `0001-musl-stat-mtime.patch` onto current
  `src/web/tools.rs` after #1070, preserving `max_age_secs` and the musl
  `st_mtim` accessor at every mtime comparison, verified with `patch -p1 -F0`;
  adds `-ffile-prefix-map=${TMPDIR}=` via KCFLAGS to `aic8800_git.bb` (no
  `INSANE_SKIP`) and audits/applies the same mapping to `bcmdhd_git.bb`,
  `moal_git.bb` and `realtek.inc`; focused `.ci/tests` regressions. Tests:
  pytest 370 passed/34 skipped (785 subtests).

Verified offline FIT build and `jlap` flash (firmware `fa612d9c`):

- **Offline `jbit-agent` FIT build @ `fa612d9c`:** `13,087,619` B
  (12.48 MiB), SHA-256
  `fcf03a27816a03751911f7207666738f16e9c58da9be2303bb18233ea711d875`,
  3,670/3,670 tasks, 18m 44s.
- **`jlap` dongle flash & cold boot @ `fa612d9c`:** evidence dir
  `out-flash-exec-fa612d9c-20270102T095604Z`, dual-pass backup
  `nand-backup-20270102T095956Z-flash-exec`, `mtd0`/`mtd2` untouched, USB
  `05ac:12a8`, kernel `7.2.13-c2a`, `/props` 200 (25 switches),
  `/api/v1/firmware` 200, `/api/v1/media/{now-playing,album-art}` 503
  (routes live, no media session yet).

Merged on `main` between `78dc3b14` and `ae179538`:

- WebUI diagnostics cards for `GET /api/v1/diagnostics/bt-metrics` and
  `unknown-protocol` (#1216, PR #1055, `857bd708`): read-only BlueZ vs kernel
  numeric table, bounded unknown-protocol table and optional live capture.
  Host-only.
- Native widget strip renderer with themed PNG previews (#1218, PR #1056,
  `17890655`): `widget_strip_render.rs` turns `WidgetCardPage` into bounded
  `RenderOp`s for Night/Day themes; legibility and ASCII route-badge polish
  followed in #1221, PR #1059 (`d5f7620a`) with a 10/11 px font floor,
  secondary wrap/ellipsis and larger pager controls. Standalone; not yet wired
  to live rendering.
- Private album-art snapshot pair (#1220, PR #1058, `08ecff4b`): atomic `0600`
  `album-art-v1.json` metadata (≤ 1024 B) plus raw validated JPEG/PNG
  `album-art-v1.bin` (≤ 256 KiB) beside `now-playing-v1.json`, gated by both
  `CATPLAY_PRIVATE_SNAPSHOT_EXPORT=1` and `CATPLAY_NOW_PLAYING=1`; removed on
  clear, track change, session end, publish error, takeover and drop; raw bytes
  and track metadata are never logged.
- Geely EX5 start-session fix (#1222, PR #1060, `7c95f0a4`): accept
  `IdentificationInformation` by default even when the accessory advertises
  `CarPlayStartSession` (`0x4301`), ignore incoming `0x4301` with a
  privacy-safe ID-only log, and keep the old rejection only behind
  `CATPLAY_IAP2_REJECT_START_SESSION=1`; includes the E245EU regression
  fixture.
- Now Playing WebUI album art (#1225, PR #1063, `cb534259`): bounded
  same-origin `GET /api/v1/media/album-art` display on the Now Playing card
  (JPEG/PNG ≤ 256 KiB, Blob object URLs revoked on replace/clear/error,
  `blob:` CSP image source, 403 clears art); host-only.
- Support export 4096-byte log-line validation (#1228, PR #1065, `2b6569b9`):
  browser validator raised from 512 to 4096 bytes while retaining the strict
  1 MiB total payload bound; pairs with firmware PR #1066.
- Native Media widget album art (#1226, PR #1067, `ae179538`): cached
  192×192 RGBA aspect-fill thumbnails from the in-memory `AlbumArtStore`,
  bounded ≤ 2048×2048 / ≤ 16 MiB decode, `BlitRgba` RenderOp and text-only
  fallback when art is absent, corrupt, truncated, oversized or unsupported;
  zero disk I/O and no raw image/track metadata logs.

Merged on firmware `port/v851se-i2c` between `b64348af` and `453b30ca`:

- CatPlay recipe patches `0026`–`0030` (#1219, PR #1057, `451fc801`): port
  32-bit MIPS `AtomicU64` removals (#1199/#1203), per-backend `BtMetrics`
  (#1179/#1183) and kernel `BondSnapshot` (#1190) onto runtime pin
  `8fba0bf4`; all `0001`–`0030` apply with `patch -p1 -F0`, source pin
  unchanged.
- Offline default-off A/B WebUI OTA engine and route (#1223, PR #1061,
  `21ccbf49`, rev2 `fbf632d7`): `carlinkit-otalib` `ota_ab.rs` validates the
  bounded 16 MiB `fit_a`/`fit_b` FIT manifest/integrity and drives inactive
  slot writes; `POST /api/v1/firmware/update` is preflight-gated and returns
  503 `ota_disabled` by default; `ota_write_enabled` cannot be set through the
  web props API; `docs/WEBUI-OTA-DESIGN.md` documents the unsigned
  integrity-only boundary and remaining bootloader prerequisites. Host-only;
  no reboot or activation path.
- CatPlay recipe patches `0031`–`0032` (#1224, PR #1062, `7cc2e742`): `0031`
  ports Geely EX5 start-session acceptance and packet-log redaction, `0032`
  removes remaining 32-bit MIPS `AtomicU64` sites in the ring buffer and
  wireless server; runtime pin stays `8fba0bf4`; all `0001`–`0032` apply
  cleanly.
- BitBake `do_patch` Python conversion (#1229, PR #1064, `991fc891`):
  converts bare-shell `do_patch` append/prepend tasks in the catplay, kernel
  DTS, U-Boot and AIC layers to Python; verified offline FIT image build
  produced `13,034,371` B with SHA-256
  `51d1a5c00e24618c69175651a66738bf88d84378f0464f13748011294ef17b30`
  (`.ci/tests`: 364 passed, 34 skipped).
- Support export long lines, live dmesg tail and USB serial redaction (#1227,
  PR #1066, `453b30ca`, built on `772cd7ba`): per-line cap raised to 4096
  bytes with redaction and a strict 256 KiB serialized bound, live kernel
  ring-buffer dmesg tail with `/persist/dmesg.log` and `/var/log/dmesg`
  fallback, USB `SerialNumber:` redaction from review 1770, and dashboard
  asset repinned to `catplay` `2b6569b9`; runtime pin stays `8fba0bf4`.
  Postdates the verified `991fc891` FIT image.

Merged on `main` between `17c90fdb` and `78dc3b14`:

- WebUI Now Playing card calling `GET /api/v1/media/now-playing` (#1206,
  PR #1043, `eab57f95`); host-only so far.
- WebUI H.264 Video Bridge source and sink (#1209, PR #1046, `b1e54b59`;
  follow-ups #1213, PR #1049, `f2c259e4`):
  `docs/dashboard/video-bridge.js`, WebCodecs over same-origin WebSockets;
  mounted in `admin.html` / `spa-entry.ts` (collapsed, click-to-start) with
  H.264 level 3.1 at `1280×720` ≤ 30 fps plus queue and generation guards.
  Experimental; live firmware WebSocket endpoints are still pending.
- `widget_cards` formatting for all 9 `WidgetKind`s (#1205, PR #1047,
  `c2f89ac2`): Audio, Media/Now Playing, Route+EV, Call with Unicode digit
  masking, Power, Comms, Vehicle, Clock and Link. Standalone model/formatting,
  not yet wired to live rendering.
- Bounded in-memory iAP2 `AlbumArtStore` (#1211, PR #1048, `563fb3bc`):
  256 KiB cap, JPEG/PNG magic, generation/transfer-ID guard and zero disk I/O.
- Atomic `0600` exports `bt-metrics-v1.json` (≤ 4 KiB) and
  `unknown-protocol-v1.json` (≤ 16 KiB, opt-in `capture`) (#1212, PR #1050,
  `461f8606`).
- Live fullscreen ↔ split-screen switching wired into `OverlayManager` and
  `LayoutDesigner` `Apply`, with safe passthrough fallback (#1214, PR #1051,
  `849b35d2`). Live split-screen rendering and touch routing remain #1123.
- Live bounded iAP2 album-art FileTransfer (#1211, PR #1053, `78dc3b14`):
  256 KiB pre-allocation cap, `CATPLAY_NOW_PLAYING=1` gated, partial-update
  safety and `Arc<[u8]>`.

Merged on `main` between `aa5f71a1` and `cbe31c1f`:

- NV12 `VideoDecoder`/`VideoEncoder` trait seam for split-screen and
  AltScreen (PR #1017, `d4826e2d`); not yet wired to live rendering.
- Per-backend Bluetooth metrics store for BlueZ vs kernel (PR #1019,
  `5bcdbf8c`), wired into both backends with read-only snapshots (#1183,
  PR #1022, `22d6affe`).
- `Nv12Surface` hardening (#1182, PR #1020, `0f12cf26`): `isize::MAX` guard,
  `from_vec` trim, `hit_test` doc fix and `WidgetKind::parse("connection")` →
  `Link`.
- CarPlay receiver/transmitter conformance audit
  `docs/PROTOCOL-CONFORMANCE-AUDIT-2026-12-06.md` (#630, PR #240, `7e07abaa`),
  pinned at `1f0f14e8`.
- Telemetry session wiring (#1184, PR #1024, `1bb95f1b`): `PowerUpdate`,
  `CommunicationsUpdate`, `RouteGuidance` and honest `FeedGpsNmea` wiring into
  the wireless iAP2 session behind `CATPLAY_TELEMETRY=1`; private telemetry
  logs redacted. The location snapshot stays `None` on live tunnels until a
  car-side NMEA producer exists (#1189).
- Kernel Bluetooth bond listing for the phone picker (#1190, PR #1027,
  `f2a7c7d6`): in-memory `BondSnapshot` and transactional `forget()`.
- Day-theme logo fix (#1186, PR #1026, `98aca870`): `logo_day.png` derived
  from `logo_hires.png`, border flood-fill preserving interior dark line art
  and chin arc, `#1A1E21` wordmark and `day_v2:` cache key.
- PA-07 `VehicleData` store, opt-in `VehicleDataEmulator`
  (`CATPLAY_VEHICLE_EMULATOR=1`) and `WidgetKind::Vehicle` (#1196, PR #1028,
  `07edbc9e`). The store is bounded/privacy-safe; the emulator is deterministic
  and default off; car data always wins over emulated data.
- `/api/v1/media/now-playing` route contract plus
  `now_playing_telemetry_summary()` (#1193, PR #1031, `6f488d2d`). The live
  HTTP server lives in `catplay-firmware` `carlinkit-otalib` PR #1039
  (`ec2553ce`).
- PA-10 format mask preservation (#1195, PR #1029, `7c14b387`): low 64 bits
  (including bit 63) preserved across binary/XML/`Value`, with a bounded
  MIPS32-safe warning when bits 64..127 are dropped.
- Experimental default-off `IdleGapScheduler` behind
  `CATPLAY_IDLE_GAP_OVERLAY=1` (#1198, PR #1033, `f948bea3`); pure state
  machine, not wired into live passthrough.
- Sensitive log redaction (#1192, PR #1030, `1bcdacdc`): Wi-Fi passphrase,
  MFi/auth/pairing/call-data debug logs redacted and `trace_packet()`
  cfg-gated.
- `CATPLAY_EXPERIMENTAL_FEATURES=1` opt-in for `H264Level51`, `Hevc` and
  `CornerMasks` (#1194, PR #1032, `5630f3b1`); corner masks are judged on
  relayed displays.
- Experimental default-off H.264 bottom-strip bitstream splicing and
  diagnostics behind `CATPLAY_BITSTREAM_SPLICE` (#1197, PR #1034, `00046795`),
  including an openh264 decoded 320×384 frame. Offline only; not wired into
  the live proxy.
- Bounded, deduplicated `UnknownProtocolObservations` collector plus
  `CsmUnknownPacket` (#1191, PR #1037, `4e3385c9`): length-only `Debug` and
  `unreachable!` removed.
- All workspace `AtomicU64` sites replaced with `Mutex<u64>` for 32-bit MIPS
  (#1199, PR #1038, `7fb9bdd0`; #1203, PR #1041, `801213b4`).
- Opt-in `VideoPlayback` proxy behind `CATPLAY_EXPERIMENTAL_FEATURES=1`
  (#1200, PR #1036, `d39242ce`): `videoPlaybackInfo`, stream type `130`,
  16 playback `/command` messages, `X-Apple-StreamID`, redacted logging and
  disconnect teardown.
- Opt-in bounded fail-open raw hex capture behind `CATPLAY_CAPTURE_UNKNOWNS=1`
  (#1201, PR #1040, `0edc6103` plus `cbe31c1f`): sensitive denylist,
  `1024 B × 64` cap, zeroizing `clear()`, RTCP `200..=206` excluded;
  `cbe31c1f` fails closed when the payload cannot be scanned for secrets.
- `#1169` telemetry backlog: clock (`CATPLAY_DEVICE_TIME=1` or
  `CATPLAY_SYNC_OS_CLOCK=1`), call (`CATPLAY_NOW_PLAYING=1`) and NMEA
  `FeedGpsNmea` / power / comms / route / EV (`CATPLAY_TELEMETRY=1`) stores now
  have wireless iAP2 session wiring; the live car-side NMEA producer (#1189),
  UI integration and PII review remain open.

Merged on firmware `port/v851se-i2c` between `ec2553ce` and `b64348af`:

- Automatic USB gadget mode switching design doc and state-machine prototype
  (#1207, PR #1044, `eb72dd6a`); `28/28` pytest, not deployed or
  hardware-validated.
- All 9 opt-in restart-required feature props in `props.tsv` + `catplay.sh`
  (`bitstream_splice=experimental` → `bottom-strip`), which require a runtime
  bump past `8fba0bf4` that is still pending (#1208, PR #1045, `d9fd41a3`).
  Host-only; not built or run on a device.
- Real `GET /api/v1/diagnostics/{bt-metrics,unknown-protocol}` routes in
  `carlinkit-otalib`, schema verified against `catplay` (#1215, PR #1052,
  `b64348af`).

Merged on firmware `port/v851se-i2c` between `6edf2fe4` and `ec2553ce`:

- `bt_backend` (`bluez` or `kernel`, default `bluez`) restart-required enum
  prop and strict init-script validation (validates before `restart` stop)
  (#1185, PR #1021, `881ccea8`).
- Stale v851se boot/wireless contract assertions fixed and single-pass DTS
  comment stripping added (#1187, PR #1023, `95c1ea3d`; #1188, PR #1025,
  `7ab7f6b6`); `jbit-agent` job `job-4cdfb8d4d5a3` v851se `checks` reported
  green at 745/745, 22 skipped (`.ci/tests` 317 + `.ci/boot` 262 +
  `tools/v851se-wireless` 164 + `.ci/runtime` 2).
- Real `GET /api/v1/media/now-playing` route in `carlinkit-otalib` reading
  `/run/catplay/now-playing-v1.json` with strict schema validation verified
  against `catplay` and the existing freshness plus 0600/0700 no-follow checks
  (#1202, PR #1039, `ec2553ce`); already pushed to GitHub.

Merged on `main` between `a1003f43` and `aa5f71a1`:

- Proportional `split_strip` max: up to half the display axis, even-aligned
  (#1166, PR #1004, `d03582d1`). On `1920x720` that is 960 side / 360 bottom;
  on `2560x1600`, 1280 side / 800 bottom. Defaults stay quarter-capped at
  480 side / 240 bottom.
- Bounded `idr_gate` now wired into both live stream switches: main-screen
  passthrough (`OverlayManager`) (#1134, PR #1006, `c274dfe1`) and
  `AltScreenManager` (#1173, PR #1008, `935f38d4`). Drops until the target
  IDR, requests a keyframe at most twice per switch and falls back on the
  hard timeout.
- Opt-in Now Playing wireless iAP2 producer behind `CATPLAY_NOW_PLAYING=1`
  (#1130, PR #1007, `b1b68685`). Adds one tunnelled wireless CarPlay iAP2
  session (text/timing only), feeds `NowPlayingStore` (30 s stale/confirm)
  and exports `now-playing-v1.json`; off by default, with no hardware session
  qualification yet. Album art, transport controls and UI wiring remain on
  #1169 / #1130.
- Native UI day/night theme driven by the car's `night_mode` / `SetNightMode`
  (#1172, PR #1009, `93523a34`). Night is the existing charcoal palette and
  is also used when unreported; Day recolours finished render ops so layout
  and hit areas cannot differ. A live switch repaints without dropping focus
  or a held touch, and keyframes cache per theme.
- In-app clock from iAP2 `DeviceTimeUpdate` (`0x4E0B`) (#1174, PR #1011,
  `7a4c948a`): bounded 2020..2100 timestamp validation, time zone +/-14 h and
  DST +/-2 h, advancing on the monotonic clock with no RTC. Producer is opt-in
  with `CATPLAY_DEVICE_TIME=1`; system clock write is opt-in with
  `CATPLAY_SYNC_OS_CLOCK=1` (`CAP_SYS_TIME`).
- Passive `CallStateUpdate` (`0x4155`) store and call-end transition (#1170,
  PR #1010, `1cf4c1a9`): bounded to 4 concurrent calls, display name sanitized
  and redacted from `Debug`, call packets never logged. On the
  `CATPLAY_NOW_PLAYING=1` session, the last call ending triggers a 120 ms
  raised-cosine fade-in for resuming music PCM.
- Atomic `[split_screen]` persistence for the layout designer's Apply (#1171,
  PR #1012, `a42fd2d5`): writes the loaded config (`./c2a.toml`, else
  `/etc/catplay/catplay.conf`) via temp file, sync and rename, preserving
  comments, other keys, owner/mode and symlinks. Failure keeps the in-memory
  layout and shows "Not saved"; video is still not changed.
- Passive NMEA `LocationInformation` (`0xFFFB`) parser/store (#1175, PR #1013,
  `386edeae`): GGA/RMC/HDT sentences, 96-byte input bound, checksum and range
  validation, coordinates redacted in `Debug`. Standalone; not yet wired into
  the live session or UI.
- `PowerUpdate` (`0xAE01`) and `CommunicationsUpdate` (`0x4158`) bounded state
  stores (#1176, PR #1014, `9bd85bec`): battery/charging/charger and current
  budgets; signal bars/registration/airplane mode/mute/carrier/call and
  voicemail counts/call-control capabilities. Carrier name sanitized and
  redacted; standalone, not yet wired into the live session/UI.
- Paged split-screen strip model (#1178, PR #1015, `7e6e6432`):
  `catplay_raster::WidgetStripPager` with 8 widget kinds, up to 5 cards per
  page, bounded side/left/bottom layouts, prev/next control band, touch
  hit-testing and rotary paging. Standalone model; not yet wired to rendering
  or the live path.
- `RouteGuidanceUpdate` (`0x5201`) +
  `RouteGuidanceManeuverInformation` (`0x5202`) state store with EV fields
  (#1177, PR #1016, `aa5f71a1`): bounded maneuvers (32), current list (8),
  lane guidance, ETA/distance, charging stations (8) and arrival/departure/
  completed-trip battery levels; text sanitized/capped and redacted from
  `Debug`; `NoRouteSet` clears route state. Standalone; not yet wired into the
  live session or UI.
- Master telemetry backlog #1169 tracks the remaining work (album art and
  transport controls, live subscription/UI wiring for the passive stores, car
  display/view-area fields, phone device info and more).

Merged on `main` between `360ccf28` and `a1003f43`:

- Support export and panels keep old diagnostics, labelled stale; HTTP 403
  clears them and turning log export off evicts logs (#1161, PR #996,
  `f3d709ce`).
- Offline end-to-end qualification of single-phone split screen at `800x480`
  and `1920x720` (#1150, PR #997, `dbdb7f67`). Tests and docs only; the live
  proxy is not wired.
- Opt-in, manual, interruptible Blender idle clip preview (`Pickup.h264`,
  `Play.h264`, `Charge.h264`) (#1149, PR #998, `97368552`). The clips are not
  in the repository, and no head unit has been checked for accepting them.
- Head-unit `/info` inventory: redacted, write-once, keyed by content hash, at
  most 10 entries of 64 KiB, no RTC dependency, volatile view-area fields
  removed (#1162/#1163, PR #999 `e54566b0` and PR #1000 `79299748`). The kept
  fields have not been checked against real car captures.
- On-screen split-screen layout designer behind `CATPLAY_LAYOUT_DESIGNER=1`
  (and `CATPLAY_NATIVE_DASHBOARD=1`) (#1164, PR #1002, `a1003f43`). Apply
  does not change the video; atomic persistence to the loaded config file was
  added in #1171 (PR #1012, `a42fd2d5`).

Merged on `main` between `a75c8c5d` and `360ccf28` (main items):

- Adaptive music backlog target and 5 ms handoff fade-in (#1146, `8464e147`),
  opt-in and music only.
- Native session home from the CarPlay icon (#1153, `552cb3b4`), opt-in with
  `CATPLAY_NATIVE_DASHBOARD=1`.
- Pairing redesign and setup progress (#1154, `91682739`).
- Native Connections phone picker with one-time switch (#1155, PR #989,
  `5f575ea8`).
- Dismissible setup guidance (`Back to CatPlay`) and truthful fallback decline
  text (#1158, PR #990, `f1c0a3a4`).
- One session home with `Connections`, `Diagnostics`, `About`,
  `Resume CarPlay` and `Back to car` (#1159, PR #992, `360ccf28`).

Packaged on firmware (recipe patches on runtime pin `8fba0bf4` through
patches `0024`–`0032`; later config/WebUI/OTA/buildpath commits through
`fa612d9c`):

| Commit | Issue | Content |
| --- | --- | --- |
| `e67e401b` | #1147 | Phone controls and charcoal idle screen (`0015`, `0016`) |
| `18a72a9b` | #1151 | Adaptive music queue and `music_adaptive_queue` switch, default off (`0017`, `0018`) |
| `d89b3653` | #1157 | Native session home and pairing screen (`0019`, `0020`) |
| `6b9607ac` | #1156, PR #993 | Phone picker, dismissible setup guidance and single session home (`0021`–`0023`) |
| `6edf2fe4` | #1165, PR #1001 | Idle clip preview from #1149 (`0024`) and head-unit inventory from #1162/#1163 (`0025`); `0001`–`0025` apply with `patch -p1 -F0`, no fuzz or rejects |
| `881ccea8` | #1185, PR #1021 | `bt_backend` (`bluez` or `kernel`, default `bluez`) restart-required prop and strict init-script validation (validates before `restart` stop) |
| `95c1ea3d` + `7ab7f6b6` | #1187/#1188, PR #1023/#1025 | Stale v851se boot/wireless contract fixes and single-pass DTS comment stripping; `jbit-agent` job `job-4cdfb8d4d5a3` v851se `checks` green 745/745 (22 skipped) |
| `ec2553ce` | #1202, PR #1039 | Real `GET /api/v1/media/now-playing` in `carlinkit-otalib` reading `/run/catplay/now-playing-v1.json`; schema verified against `catplay` |
| `eb72dd6a` | #1207, PR #1044 | Automatic USB gadget mode switching design doc + state-machine prototype (`28/28` pytest); not deployed or hardware-validated |
| `d9fd41a3` | #1208, PR #1045 | All 9 opt-in restart-required feature props in `props.tsv` + `catplay.sh` (`bitstream_splice=experimental` → `bottom-strip`); require a runtime bump past `8fba0bf4`, still pending |
| `b64348af` | #1215, PR #1052 | Real `GET /api/v1/diagnostics/{bt-metrics,unknown-protocol}` routes in `carlinkit-otalib`; schema verified against `catplay` |
| `451fc801` | #1219, PR #1057 | Recipe patches `0026`–`0030`: MIPS32 `AtomicU64` removals (#1199/#1203), per-backend `BtMetrics` (#1179/#1183) and kernel `BondSnapshot` (#1190); source pin stays `8fba0bf4`; `0001`–`0030` apply with `patch -p1 -F0` |
| `21ccbf49` | #1223, PR #1061 | Offline default-off A/B WebUI OTA engine and `POST /api/v1/firmware/update` route in `carlinkit-otalib` for the 16 MiB `fit_a`/`fit_b` layout; preflight-gated, `ota_write_enabled` not web-settable, no reboot/activation; `docs/WEBUI-OTA-DESIGN.md` |
| `7cc2e742` | #1224, PR #1062 | Recipe patches `0031` (Geely EX5 start-session acceptance + packet-log redaction) and `0032` (MIPS32 ring/`server_wireless` atomics); source pin stays `8fba0bf4`; `0001`–`0032` apply |
| `991fc891` | #1229, PR #1064 | Convert bare-shell `do_patch` append/prepend tasks to Python across catplay, kernel DTS, U-Boot and AIC layers; verified offline FIT image build `13,034,371` B, SHA-256 `51d1a5c00e24618c69175651a66738bf88d84378f0464f13748011294ef17b30` |
| `453b30ca` | #1227, PR #1066 | Support export 4096-byte line cap, 256 KiB serialized bound, live kernel ring-buffer dmesg tail with fallback files, USB `SerialNumber:` redaction (review 1770); dashboard asset pin `2b6569b9`; runtime pin stays `8fba0bf4`; postdates `991fc891` FIT image |
| `33382d2` | #1230, PR #1068 | OTA `GET /api/v1/firmware/update/status` (GET-only, LocalDiagnostics gate, bounded JSON with state/ota_enabled/active_slot/target_slot/boot_attempts/safe error), `POST /api/v1/firmware/reboot` (strict local same-origin + `X-CatPlay-Action`, 503 `ota_disabled`, 409 `no_pending_update`, fail-closed `RebootBackend`), and 16-byte CRC32 `BootSlotState` with serialize/parse/parse_checked, pending/attempt/confirm transitions, active-slot overwrite protection and CRC fail-safe to `fit_a`; `docs/WEBUI-OTA-DESIGN.md` documents the U-Boot persistent-control-block contract; host tests only (`ota_ab` 23, `web::` 147, pytest 364 passed/34 skipped) |
| `f4a94db` | #1232, PR #1070 | Real `GET /api/v1/media/album-art` in `carlinkit-otalib` against the LocalDiagnostics gate and private snapshot pair (metadata ≤ 1024 B, binary ≤ 262144 B); validates schema/freshness/length/JPEG-PNG magic, re-reads metadata after the binary to catch pair races, returns exact Content-Type + `no-store` + `nosniff`, fails closed 503 `unavailable`, allows same-boot binary with fresh metadata; `TO_EOL_KEYS` adds `serialnumber` for space/punctuation USB serials; tests `web::` 150, pytest 364 passed/34 skipped |
| `ac34e506` | #1236, PR #1073 | `catplay-g-iphone` passes `-ffile-prefix-map=${TMPDIR}=` via KCFLAGS with no `INSANE_SKIP` to strip `TMPDIR` from `iap2_char.ko`; focused `.ci/tests` regression; pytest 366 passed/34 skipped |
| `fa612d9c` | #1237, PR #1075 | Rebased `0001-musl-stat-mtime.patch` onto post-#1070 `src/web/tools.rs` preserving `max_age_secs` and musl `st_mtim`; added `-ffile-prefix-map=${TMPDIR}=` via KCFLAGS to `aic8800` (no `INSANE_SKIP`) and audited/applied to `bcmdhd`, `moal`, `realtek.inc`; focused `.ci/tests` regressions; pytest 370 passed/34 skipped/785 subtests; verified offline FIT build and `jlap` flash/cold boot above |

Also merged on firmware: Cedrus E230 no longer advertises `RGBA32`, so format
negotiation falls back to `NV12` (#1133, PR #995, `56bf40e0`). This is a
kernel patch change with no kernel build or hardware run. #889 stays open for a
guarded hardware re-enable.

Beyond the runtime pin, firmware carries patches `0001`–`0032`, including
selected post-pin fixes for MIPS32 atomics (#1199/#1203), per-backend
`BtMetrics` (#1179/#1183), kernel `BondSnapshot` (#1190), Geely EX5
start-session acceptance (#1222) and patches `0024`/`0025`
(#1149/#1162/#1163). The layout designer (#1164/#1171) and remaining `main`
work after `aa5f71a1` (day/night theme #1172, telemetry wiring #1184,
experimental feature gates #1194/#1200, idle-gap scheduler #1198, live
split-screen switching #1214, native widget strip renderer #1218, album-art
export/native rendering #1220/#1226, plus subsequent #1069/#1071/#1072) are
not packaged on firmware; firmware is at `fa612d9c` with the `bt_backend`
init prop, contract-test fixes, `now-playing` and `album-art` routes, USB
mode-switch prototype, A/B OTA engine/status/reboot contract, `do_patch` fix,
support-export fixes, diagnostics routes and buildpath prefix-map fixes.
Bumping the `catplay` runtime source pin past `8fba0bf4` and porting remaining
newer slices into `catplay-firmware` is still pending.

Open work:

- **Remaining live-acceptance items:** Geely EX5 `E245EU` live drive/connect
  test; CatPlay runtime source pin bump past `8fba0bf4` and porting remaining
  newer slices into `catplay-firmware`; production `SplitVideoBackend`
  registration (`#1239`); and WebUI OTA activation prerequisites (U-Boot
  persistent `BootSlotState` switching, signing, auth, bad-block
  equivalence). Also pending: live firmware WebSocket endpoints for
  `video-bridge.js`; live car-side NMEA producer (#1189); zero-copy Cedrus
  HW decode/encode wiring into live split-screen / idle-gap /
  bitstream-splice paths. The verified offline FIT build @ `fa612d9c`
  (`13,087,619` B, SHA-256
  `fcf03a27816a03751911f7207666738f16e9c58da9be2303bb18233ea711d875`,
  3,670/3,670 tasks, 18m 44s) and `jlap` flash/cold boot are recorded above;
  the earlier `991fc891` build is superseded.
- #1148: WebUI live audio path (PR #991, changes requested). #1152 then embeds
  the reviewed dashboard in the firmware.
- #889: guarded hardware check before re-enabling Cedrus `RGBA32`.
- #1123: live wiring of single-phone split screen (decoder with NV12 output,
  live-rate encoder, viewport negotiation, touch routing and strip renderer;
  see `../SPLIT-SCREEN-OFFLINE-QUALIFICATION.md`). The proportional strip max
  (#1166), paged widget strip model (#1178), NV12 trait seam (#1017),
  idle-gap scheduler (#1198), bitstream-splice diagnostics (#1197), native
  widget strip renderer (#1056/#1059), startup `[split_screen]` handoff
  (#1071) and live native album-art widget strip wiring (#1072) are on `main`,
  but production `SplitVideoBackend` registration (#1239), live rendering,
  touch routing and zero-copy Cedrus HW decode/encode wiring are still
  pending.
- #1130: Now Playing bridge. The opt-in wireless producer, bounded in-memory
  album-art store and live iAP2 album-art FileTransfer, private snapshot export,
  Now Playing WebUI card, native Media widget album art, live native widget
  strip album art, `/api/v1/media/now-playing` contract and firmware
  `/api/v1/media/{now-playing,album-art}` routes are in place; transport
  controls and end-to-end live UI qualification remain, coordinated with
  #1169. On the verified `fa612d9c` cold boot both media routes returned 503
  because no media session was active yet.
- #1131: head-unit input tester (ring and synthetic events on `main`; not
  wired to live HID or HTTP).
- #1169: master telemetry backlog. The clock (`CATPLAY_DEVICE_TIME=1` or
  `CATPLAY_SYNC_OS_CLOCK=1`), call (`CATPLAY_NOW_PLAYING=1`) and NMEA
  `FeedGpsNmea` / power / comms / route / EV (`CATPLAY_TELEMETRY=1`) stores are
  wired into the wireless iAP2 session behind the opt-in flags, but still need
  the live car-side NMEA producer (#1189), UI wiring and PII review.
- #1230 / #1231: the host-only OTA engine (#1061), status/reboot routes and
  CRC32 `BootSlotState` contract (#1068), and WebUI A/B OTA panel (#1069) are
  in place; live activation still needs the WebUI OTA activation
  prerequisites listed above (U-Boot persistent `BootSlotState` switching,
  signing, auth, bad-block equivalence).
- #1232: firmware `GET /api/v1/media/album-art` route is in place in
  `f4a94db`; live qualification waits on an active media session.

Upstream HEAD note: `catplay-labs/catplay` HEAD is recorded as
`e1cf6b04bc2ffba7033274e017ecca68106352ae`, 3 commits past v0.40.0
`bcbc40e1d76dd493d4c9472a28f20911f4b95c46`: `f41a6522` (g_iphone accepts
undeclared HID output reports), `be01b572` (Ford Fiesta SYNC 3 compatibility
matrix) and `e1cf6b04` (merge of PR #87). The fork already contains `e1cf6b04`
through merge `5ffe3fec`. This note comes from the fork history, not from a
fresh fetch of the upstream remote.

## Upstreaming plan (4 waves)

- **Wave 1 (tiny fixes):** `audio-discontinuity-reset`, `iap2-packet-length`,
  `iap2-ident-retry`, `iap2-client-shutdown`, `hap-pairing-revocation`,
  `iap2-transport-tests`, `annexb`, `hid-multi`, `ncm-ntb`, `nv12-compose`.
- **Wave 2 (opt-in portability):** `netif`, `mfi`, `tracing-portable`,
  `ring-portable`, `hap-aes-portable`, `tokio-tcp-portable`, `udp-windows`,
  and `bonjour-portable` followed by `windows-dnssd`.
- **Wave 3 (runtime knobs, phone UX, split-screen core):** phone priority and
  control IPC (upstream PR #88, `phone_control.txt`), audio A/B switches with
  the negotiation snapshot, and `catplay_raster::split_screen`.
- **Wave 4 (large port):** V851SE BSP port, about 33 files and about 2.5k
  lines. It starts only after car acceptance. The optional WebUI is tracked
  here too.

No wave goes upstream without explicit approval (see Hard gates).

## Refs and exact SHAs (verified locally)

| ref | object | commit |
| --- | --- | --- |
| `refs/heads/main` (hub, 2027-01-02) | commit | `988468683e19135777148e67b98831ed22000a0f` |
| `refs/heads/main` (previous snapshot, 2027-01-02) | commit | `ae17953833bc3b159078fb27385ea88f13dfa146` |
| `refs/heads/main` (earlier snapshot, 2027-01-02) | commit | `78dc3b14d5e94db14e1a86fd8d6545e0e3bf82d8` |
| `refs/heads/main` (earlier snapshot, 2027-01-02) | commit | `cbe31c1fef291e2730b666a678a0fb967ea30a1d` |
| `refs/heads/main` (earlier snapshot, 2027-01-02) | commit | `aa5f71a1b188dbcec78edf676d74465e361f84a3` |
| `catplay-firmware` `refs/heads/port/v851se-i2c` (hub latest pushed, PR #1076, 2027-01-02) | commit | `1c89bc7bf6f4c2e85095c738ffac3d36bb7459cc` |
| `catplay-firmware` `refs/heads/port/v851se-i2c` (flashed build snapshot, 2027-01-02) | commit | `fa612d9c4675b9ad018c3ec701bebb635b7563b3` |
| `catplay-firmware` `refs/heads/port/v851se-i2c` (previous snapshot, 2027-01-02) | commit | `453b30cacea0def8123396b30f5ef168533fc60b` |
| `catplay-firmware` `refs/heads/port/v851se-i2c` (earlier snapshot, 2027-01-02) | commit | `b64348aff0671fa389746801b0923a47fd87381e` |
| `catplay-firmware` `refs/heads/port/v851se-i2c` (earlier snapshot, 2027-01-02) | commit | `ec2553ce383db4bd23a7216470b01969458c5470` |
| `catplay-firmware` `refs/heads/port/v851se-i2c` (older snapshot, 2027-01-02) | commit | `6edf2fe46e5a67effceeee751b184066006920dc` |
| `refs/heads/main` (previous snapshot, 2027-01-01) | commit | `a1003f43850609d61381aae508a8e4cad2d8db2e` |
| `refs/heads/main` (origin, 2026-12-31) | commit | `a75c8c5d451a346035b75ea790d228b8f52e52de` |
| upstream `catplay-labs/catplay` HEAD note | commit | `e1cf6b04bc2ffba7033274e017ecca68106352ae` (3 past v0.40.0) |
| `refs/heads/main` (hub and local, 2026-12-23) | commit | `3dd1c76c4835208c0829b20e110c5afe8d0c06c5` |
| `refs/research/upstream/catplay-v0.40.0` | commit | `bcbc40e1d76dd493d4c9472a28f20911f4b95c46` (upstream v0.40.0) |
| upstream v0.38.0 = v0.39.0 | commit | `f348f3d1ef6976896cff1c09c80de96c2dcc1cbb` |
| `upstreaming/v0.36.0` | commit | `8002187a10d76c108433983531c3213991e90ea8` |
| `upstreaming/v0.37.0` | commit | `ac385d9f8501a33876a6e298d8b4d7c3bffa9262` |
| `upstreaming/v0.38.0` | commit | `526b90f066196d43fb83dee5a8b8c8ebacded998` (tip) |
| `refs/research/upstream/catplay-v0.35.0` | tag | `7ff35ac9d3552902ae5a9470db35eb7440a11751` -> commit `318bc03ca0b50ec3fd823e6b271fe816abe9e4b2` |
| `refs/research/upstream/catplay-v0.36.0` | tag | `fe669bb47eeedcd6cb9e978f69d6257dc921d805` -> commit `df4719140de7b59a0071f5b9cd36188b07d34a58` |
| `refs/research/upstream/catplay-v0.37.0` | tag | `52f4512f58db3179f395ee7603ba26357457b9dd` -> commit `ba5e8fc58922a7aac00273c1e5ec915afa4273e6` |
| hub `upstream-contrib/annexb` = `contrib/annexb` | commit | `292fff5f9854c0014f3b61560f333d563bc0548b` |
| hub `upstream-contrib/nv12-compose` | commit | `72aa1f2eb9165ebdbd2593cf121d7a327f5fcd8f` |
| hub `upstream-contrib/hid-multi` | commit | `19ada07f58f3963b1ad9d47bff4ac0aba4d867bc` |
| hub `upstream-contrib/ncm-ntb` | commit | `9086e4877ca8269dd3c0606338ba15037edf6fc7` |
| hub `upstream-contrib/bonjour-portable` | commit | `ec358da2eef600b68e0a0e575f9a7d1eb22a12c3` |
| hub `upstream-contrib/windows-dnssd` | commit | `d1811a8f290cf34113cf9e6c4537019a96673a25` (parent `ec358da2`) |
| hub `upstream-contrib/netif` | commit | `111e328226fbdb786e776f7b16390522b78705e1` (parent `bcbc40e1`) |
| hub `upstream-contrib/mfi` | commit | `3a64bfb768e023ed52b5a5978d9ed999192521cc` (parent `bcbc40e1`) |
| hub `upstream-contrib/tracing-portable` | commit | `40a0e334756e92bf107514295627a9404d6b939e` (parent `bcbc40e1`) |
| hub `upstream-contrib/iap2-packet-length` | commit | `1a1676009d0ac0c374bffc33ee25547851760583` (parent `bcbc40e1`) |
| hub `upstream-contrib/tokio-tcp-portable` | commit | `99ce15da234ba1871bba2f35ce172671ab926828` (parent `bcbc40e1`) |
| hub `upstream-contrib/udp-windows` | commit | `516cc515a7a7ec592de3f477bfc4f8bc1e78e81f` (parent `bcbc40e1`) |
| hub `upstream-contrib/iap2-ident-retry` | commit | `757eaaed539159e070ee292e7977df1515768d6d` (parent `bcbc40e1`) |
| hub `upstream-contrib/ring-portable` | commit | `a280fbc30bc8fce2bc079f54c72936c23d5f25b4` (parent `bcbc40e1`) |
| hub `upstream-contrib/hap-pairing-revocation` | commit | `a83890a1d42d7d9d8168333b6da25da2646179be` (parent `bcbc40e1`) |
| hub `upstream-contrib/iap2-transport-tests` | commit | `8e9f39435149db02a339e0d2bed77992cbb58157` (parent `bcbc40e1`) |
| hub `upstream-contrib/audio-discontinuity-reset` | commit | `654dfc2316d73cb1bca754beb768f7b695505326` (parent `bcbc40e1`) |
| hub `upstream-contrib/iap2-client-shutdown` | commit | `b60cde17a4099ae07b868c27fd82d3301cf3e761` (parent `bcbc40e1`) |
| hub `upstream-contrib/hap-aes-portable` | commit | `51b10c95ea12e4ae2501e51151fa9f578303c6bc` (parent `bcbc40e1`) |

## Verified facts

- v0.40.0 is present locally and is an ancestor of `main`:
  `git merge-base main bcbc40e1` returns `bcbc40e1`.
- At the 2027-01-02 latest snapshot, `main` (`98846868`) contains the
  first-parent commits/merges `e1c84494`, `094f8d27`, `950a3b68` and
  `98846868` after `ae179538`; `catplay-firmware` is at the flashed build
  snapshot `fa612d9c` (hub latest pushed `1c89bc7b` with PR #1076, after
  `453b30ca`, `b64348af` and `ec2553ce`) with verified offline FIT image
  build at `fa612d9c`: `13,087,619` B, SHA-256
  `fcf03a27816a03751911f7207666738f16e9c58da9be2303bb18233ea711d875`
  (3,670/3,670 tasks, 18m 44s) and verified `jlap` dongle flash + cold boot
  (evidence `out-flash-exec-fa612d9c-20270102T095604Z`, dual-pass backup
  `nand-backup-20270102T095956Z-flash-exec`, `mtd0`/`mtd2` untouched, USB
  `05ac:12a8`, kernel `7.2.13-c2a`, `/props` 200 (25 switches),
  `/api/v1/firmware` 200, `/api/v1/media/{now-playing,album-art}` 503 —
  routes live, no media session yet). At the previous 2027-01-02 snapshot,
  `main` (`ae179538`) contains the first-parent commits/merges `857bd708`,
  `17890655`, `d5f7620a`, `7c95f0a4`, `08ecff4b`, `2b6569b9`, `cb534259`
  and `ae179538` after `d7b07d8f`; `catplay-firmware` was at `453b30ca`
  (previously `b64348af` and `ec2553ce`) with verified offline FIT image
  build at `991fc891`: `13,034,371` B, SHA-256
  `51d1a5c00e24618c69175651a66738bf88d84378f0464f13748011294ef17b30`
  (later #1066 commits `772cd7ba`/`453b30ca` postdate that image). At the
  earlier 2027-01-02 snapshot, `main` (`78dc3b14`) contains the first-parent
  commits/merges `eab57f95`, `b1e54b59`, `c2f89ac2`, `563fb3bc`, `f2c259e4`,
  `461f8606`, `849b35d2` and `78dc3b14` after `17c90fdb`. The earlier
  2027-01-02 snapshot
  (`cbe31c1f`) contains the first-parent commits/merges `d4826e2d`,
  `5bcdbf8c`, `0f12cf26`, `22d6affe`, `7e07abaa`, `1bb95f1b`, `f2a7c7d6`,
  `98aca870`, `07edbc9e`, `6f488d2d`, `7c14b387`, `f948bea3`, `1bcdacdc`,
  `5630f3b1`, `00046795`, `4e3385c9`, `7fb9bdd0`, `801213b4`, `d39242ce`,
  `0edc6103` and `cbe31c1f` after `aa5f71a1`. Earlier first-parent merges in
  the `a1003f43..aa5f71a1` band are recorded above.
- The protocol conformance audit document
  `docs/PROTOCOL-CONFORMANCE-AUDIT-2026-12-06.md` is pinned at `1f0f14e8` and
  was merged via PR #240 (`7e07abaa`) for #630.
- The v0.38/v0.39 -> v0.40.0 band `f348f3d1..bcbc40e1` is
  `415 files changed, 69451 insertions(+), 41385 deletions(-)`.
- Local delta `f348f3d1..46455a9e` (local tip): 957 files changed; the
  upstream band `f348f3d1..bcbc40e1` changed 415; 28 files overlap. 27 of the
  overlapping files appear in `34ac1614`'s first-parent diff;
  `carplay/catplay_carplay/Cargo.toml` does not (the merge kept first-parent
  content).
- `34ac1614851f1afe72cfab0a93fd904cc843ade7` has first parent
  `46455a9e219fb18748bf4bae0c4d718eae9d4783` (#869 head) and second parent
  `bcbc40e1` (v0.40.0). It is an ancestor of `main`.
- #869 is contained in `main` through `34ac1614`'s first parent. `46455a9e`
  is already an ancestor of `main`, so merging #869 now would be a no-op; it
  must not be merged independently.
- As of the 2026-12-23 snapshot, `main` (`3dd1c76c`) was the tip after Orch PR #908 rev1 merged
  (STATUS refresh recording the iap2-client-shutdown ref; review waived,
  see the ref notes); it follows PR #907 (`545f63eb`,
  audio-discontinuity-reset ref), PR #906 (`294becdd`, iap2-transport-tests
  ref), PR #905 (`ab234994`, hap-pairing-revocation ref), PR #904
  (`7828d078`, ring-portable ref),
  PR #903 (`d9920609`, iap2-ident-retry ref),
  PR #902 (`5f195114`, udp-windows ref),
  PR #901 (`8c3f1a16`, tokio tcp-portable ref),
  PR #900 (`a7a3b915`, iap2 packet-length ref), PR #899 (`dd122025`,
  tracing-portable ref), PR #898 (`62b67b15`, mfi ref), PR #897
  (`8d1c8374`, netif ref),
  PR #896 (`bcaaee0d`, windows-dnssd ref), PR #895 (`c34cb205`,
  bonjour-portable ref), PR #894 (`0b832a92`), the ncm-ntb STATUS refresh
  `090f9319`, PR #893 (`9d16d622`), PR #892 (`f9723d52`), PR #891
  (`b8c47927`), PR #887 (`c23adb08`), the STATUS refresh `538b52bc`,
  PR #883 (`b7b8b9bc`) and PR #879 rev1 (`1c022790`).
- At the 2026-12-23 snapshot, the only remote was `dawnha -> /data/workspace/git-remotes/catplay.git` (local hub). As of 2026-12-31 the checkout remote is `origin` at the same path. No `upstream` remote is configured.
- Research refs exist for v0.35.0..v0.37.0 and v0.40.0; there are no
  v0.38.0/v0.39.0/v0.40.0 tags.

## Modify/delete triage outcomes (v0.40 integration)

Recorded and reviewed in Orch PR #879 (merged as `1c022790`).

1. `c2a/catplay_fb/src/h264.rs` -- **kept and converged**. Upstream deleted a
   much smaller encoder API; the local file is larger and was adapted to the
   upstream intra-encoder contract. PR #891 (`b8c47927`) removed the parallel
   local trait and re-exported the shared `catplay_encoder::H264Encoder`.
2. `core/catplay_hap/src/ring_sha512.rs` -- **upstream deletion accepted**;
   absent from `main`.
3. `core/catplay_hap/src/srp/allocated.rs` -- **upstream deletion accepted**;
   absent from `main`.

## Snapshot resolution

`catplay_intra tiled_pattern_decodes_to_png_snapshots` failed under the locked
openh264 0.9.9 while the goldens were made with 0.9.3. Raw I420 decode was
byte-identical between 0.9.3 and 0.9.9 for all seven tiled configurations; only
the YUV->RGB conversion differed (0.9.3 used an incorrect BT.601 green
coefficient, fixed in 0.9.9). Against a reference BT.601 limited-range
conversion, 0.9.9 has mean abs error 0.016-0.017 (max 1) versus 1.85-1.86
(max 10) for 0.9.3. The old goldens encoded the 0.9.3 bug; PNGs were
regenerated under the locked 0.9.9 without any source change. Full evidence is
in the PR #879 body.

Affected tests on the integration: `catplay_intra` 43 passed;
`catplay_fb` 81+6+6 passed. Exclusions (full-workspace run, device access,
GitHub Actions) are recorded in PR #879.

## Upstream-contribution refs (prepared, not submitted)

- **Annex-B splitter** -- `upstream-contrib/annexb` = `292fff5f`, parent
  `bcbc40e1`. Adds the pure splitter and dashboard packet demux
  (`c2a/catplay_fb/src/annexb.rs`, 514 lines, 17 unit tests) plus wiring.
  Tested on the upstream base, offline: `cargo test -p catplay_fb` -> lib 29
  passed (17 annexb), `jpeg_contract` 6, `raster_contract` 6, 0 failed.
- **NV12 region composition** -- `upstream-contrib/nv12-compose` =
  `72aa1f2e`, parent `611d67e6` (based on `bcbc40e1`). Allocation-free NV12
  region composition with independent luma/chroma strides and an explicit U/V
  offset, plus lib wiring. Independently reviewed (approve); verification was
  `rustc --edition 2024 --test` on the upstream tree: 7 passed. A full
  workspace build at the upstream base is not possible offline here because
  upstream `catplay_c2a` requires `boml 2.0.1`, which is absent from the cargo
  cache. `main`'s older `nv12_composition` module is not yet reconciled with
  this ref.
- **HID multi-contact + media routing** -- `upstream-contrib/hid-multi` =
  `19ada07f`, parent `bcbc40e1`. Extends the dependency-free `catplay_hid`
  surface with `TouchScreenMultiReport` (two fixed transducer slots with
  independent release, and a 141-byte descriptor wrapping two 48-bit finger
  collections in one application collection, each with an explicit 0..1
  transducer-index range) and `MediaTransportControl` routing onto the
  existing `MediaButton` reports with explicit `Unsupported` results. 3
  files, +265. Verified on the upstream base: `rustc --edition 2024
  --test` -> 11 passed (2 multi-touch, 5 media routing, 4 existing);
  standalone crate copy `cargo test` -> 11 passed; `rustfmt --check` clean.
  A full workspace `cargo test -p catplay_hid` at the upstream base is not
  possible offline here for the same `boml 2.0.1` reason. Independently
  reviewed by a fresh-context reviewer: approve on `5268f099`; its
  non-blocking descriptor findings were fixed and re-reviewed (approve on
  `118ac529`, N1/N2 resolved), and the final range-pinning assertion was
  checked on `19ada07f` (approve, N4 resolved). N3 (fixed offsets derived
  from `touch_single`'s layout) remains a documented non-blocking note.
- **NCM/NTB offline model** -- `upstream-contrib/ncm-ntb` = `9086e487`,
  parent `bcbc40e1`. Adds a host-only deterministic model of the car-facing
  CDC-NCM transmit path under `usb/catplay_iap2_usb/tests/ncm_ntb_model/`:
  one shared FIFO netdev queue, NTB aggregation with byte/datagram caps and
  a flush deadline, a finite in-flight USB request pool and a serialised
  bulk service, all ordered by an explicit `(time, rank, sequence)` key.
  3 files, +1158 (2 commits). Verified on the upstream base: `rustc
  --edition 2024 --test` -> 18 passed (9 integration scenarios, 9 model
  fixtures), standalone crate copy `cargo test --offline` -> 18 passed,
  `rustfmt --check` and `clippy-driver -D warnings` clean. A full
  workspace `cargo test -p catplay_iap2_usb --test ncm_ntb_model` at the
  upstream base is not possible offline here because upstream
  `catplay_c2a` requires `boml 2.0.1`, absent from the cargo cache (same
  limit as the other slices). Independent review of the first commit:
  approve with non-blocking notes (model sound; conservation held over
  4000 random configs); the actionable notes were addressed in the second
  commit; re-review of the tip: approve with non-blocking notes (all code
  findings resolved; remaining notes are submission-time authorship and
  crate placement).
- **Portable mDNS backend** -- `upstream-contrib/bonjour-portable` =
  `ec358da2`, parent `bcbc40e1`. Replaces the concrete Linux raw backend of
  `catplay_bonjour` with a `MdnsBackend` abstraction and adds a portable
  `mdns-sd` 0.22 backend pinned to one exact adapter (name/id, non-zero
  per-family interface index, family-matched addresses, no wildcard
  fallback). Registration state is exposed as a watch token
  (Pending/Active/Failed/Closed) and reannounce reports
  Reannounced/Unsupported/NotActive; adapter identity changes disable the
  backend; the mdns-sd daemon is explicitly shut down (0.22 has no `Drop`)
  on partial init, disable and last-owner drop. Linux keeps the raw
  SO_BINDTODEVICE/netlink default; `CATPLAY_BONJOUR_BACKEND` selects
  `mdns-sd` or `raw`. 10 files, +2531/-165 including `Cargo.lock`.
  Verified: standalone crate slice (catplay_bonjour + catplay_tracing)
  `cargo test --offline` -> 26 passed, 1 pre-existing hardware test failed
  (`test_wifi_register`, needs a real wlan0), 1 ignored (operator
  socket-count gate); `cargo check --offline --target
  x86_64-pc-windows-msvc` clean; `cargo check --no-default-features` clean;
  `rustfmt --check` clean; clippy leaves only pre-existing warnings. The
  merged `Cargo.lock` was validated with `cargo check -p catplay_bonjour
  --locked` on an archived copy of the tree (a local boml stub only
  bypasses the known missing offline index entry). A full workspace build
  at the upstream base is not possible offline here (`boml 2.0.1`, same
  limit as the other slices). Independent review by a fresh-context
  reviewer: request-changes on `f13063aa` (raw event bridge stopped after
  the first event with no receiver; missing lockfile), then approve on
  `6be365da` after both blocking findings and the actionable notes were
  fixed; `ec358da2` unregisters the residual stale daemon entry. Remaining
  non-blocking notes: no e2e test for the portable browse path, escaped
  DNS-SD instance names, and the bounded blocking daemon shutdown.
- **Windows native DNS-SD backend + adapter policy** --
  `upstream-contrib/windows-dnssd` = `d1811a8f`, parent `ec358da2`
  (stacked on the reviewed portable backend ref; the whole stack is on
  upstream v0.40.0 `bcbc40e1`). Adds the DNSAPI
  register/browse/resolve backend (`native.rs`) pinned to the adapter's
  exact nonzero per-family interface index, the adapter policy
  (`native_policy.rs`: one scoped registration per family, fail closed
  instead of discarding extra same-family addresses, and an inbound
  IFLIST admission gate before any resolved instance is published), the
  explicit `native` `BackendSelector` (selection off Windows fails closed
  with `Unsupported`), `mark_active` status semantics (Pending -> Active
  only; a delayed success cannot revive Failed/Closed), and the
  Windows-only `windows-sys =0.59.0` dependency. 3 commits, 8 files,
  +1773/-4 including one `Cargo.lock` edge (`catplay_bonjour ->
  windows-sys 0.59.0`, already locked). Verified offline: host tests 31
  passed (1 pre-existing hardware test failed: `test_wifi_register`
  needs a real `wlan0`; 1 ignored), `cargo check`/`clippy` clean for
  `x86_64-pc-windows-msvc` with and without the `mdns-sd` feature, and
  the Windows test target type-checks with a stub tracing
  dev-dependency (the real one is Linux-only at this base).
  Independent review by a fresh-context reviewer: request-changes on
  `6943aa3d` (six blocking FFI findings - `ERROR_IO_PENDING` instead of
  `DNS_REQUEST_PENDING` on every async start, `DnsServiceDeRegister`
  misuse, callback-owned instance leaks, one-shot resolve assumption,
  auto-IP flag lost on reconcile), request-changes on `9b8ec899` (the
  resolve key was retained forever and blocked re-resolution), then
  approve on `d1811a8f` with no blocking findings. Remaining
  non-blocking notes: a failed `DnsServiceResolveCancel` can retain a
  context until disable, and the completion/reclaim state machine has no
  executable unit test. Runtime details that need Windows hardware
  validation: IPv4 DNSAPI byte order, dual-stack duplicate fullnames and
  callback cardinality.
- **Network interface queries** -- `upstream-contrib/netif` = `111e3282`,
  parent `bcbc40e1`. Adds the self-contained `catplay_netif` crate
  (read-only interface queries shared by the Bonjour backend and the
  wireless receivers; no existing upstream crate is modified). Linux: MAC
  via `SIOCGIFHWADDR` with IFNAMSIZ/NUL validation (a nil MAC is
  rejected), an operational (`IFF_UP|IFF_RUNNING`) check, and a
  `/proc/net/if_inet6` IPv6 link-local readiness gate (`fe80::/10`;
  tentative/DAD-failed addresses rejected) before the scoped mDNS
  multicast probe. Windows: `GetAdaptersAddresses` inventory with exact
  adapter name/GUID selection, preferred-unicast addresses scoped to the
  adapter IPv6 index, conservative Wi-Fi Direct virtual-adapter
  description correlation and unique-IPv4 ownership checks. Adapter
  policy fails closed (absent/ambiguous selection, unusable MAC, down or
  non-multicast link, missing scoped ready IPv6 link-local source); only
  explicit IPv4 and scoped IPv6 addresses are offered for binding. 2
  commits, 7 files, +859: the new crate, one workspace member line and the
  matching `Cargo.lock` entry. Verified offline on the upstream base:
  standalone `cargo test` -> 9 passed; `clippy --all-targets` clean for
  the host and `x86_64-pc-windows-msvc`; `cargo fmt --check` clean;
  workspace `cargo test -p catplay_netif` -> 9 passed with a temporary
  local `boml` stub that only bypasses the missing offline index entry
  (the same reproducibility limit as the other slices). Independent
  review by a fresh-context reviewer: approve on `37a0215e` with
  non-blocking notes (Linux MAC policy asymmetry, `fe80::/16` vs
  `fe80::/10`, int ABI for `IPV6_MULTICAST_IF`, probe send-result check,
  missing unit tests); `111e3282` fixed the prefix, ABI, send check and
  nil MAC and added the feasible tests, and was re-reviewed: approve.
  Remaining non-blocking notes: no ARPHRD/multicast MAC check on Linux,
  and no executable test for the Windows `read_address`.
- **MFi signer transport hardening + offline harness** --
  `upstream-contrib/mfi` = `3a64bfb7`, parent `bcbc40e1`. Hardens the
  unauthenticated loopback MFi signer RPC: bind/connect are restricted to
  loopback with a nonzero port, concurrent clients are bounded (16) with
  per-socket I/O timeouts, responses use exact 16-bit framing with
  oversize rejection on both sides, remote status codes are validated and
  error text is checked UTF-8 instead of `from_utf8_unchecked`. Adds an
  offline loopback signer harness with synthetic devices (no Apple
  identity material, I2C hardware or secrets) and makes the I2C
  diagnostic utility explicitly Linux-only. 4 files, +483/-41. Verified
  offline on the upstream base with a standalone crate export (the crate
  has no path dependencies): `cargo test` -> 18 passed (20 with
  `--all-features`), 60 consecutive runs without flakes; `cargo clippy
  --all-targets` clean on the host (default and all features);
  `cargo check --target x86_64-pc-windows-gnu --all-features --all-targets`
  succeeds (only an unused-`libc` manifest warning); `cargo fmt --check`
  clean. A full-workspace run at the upstream base remains impossible
  offline (`boml 2.0.1`), but is not needed for this path-dependency-free
  crate. Independent review by a fresh-context reviewer: approve at
  `3a64bfb7`, no blocking findings. Remaining non-blocking notes:
  `libc` is still unconditional (Linux-only after gating), timeouts are
  per-syscall rather than per-frame, client/server request-length limits
  differ (65535 vs 1024), multi-address name selection can pick different
  families on each side, `bind` does not expose the ephemeral port, and
  the timeout/accept-limit/zero-length framing paths lack direct tests.

- **Cross-platform tracing worker** -- `upstream-contrib/tracing-portable` =
  `40a0e334756e92bf107514295627a9404d6b939e`, parent `bcbc40e1`. Gates the
  Linux-only thread-naming (`pthread_setname_np`/`pthread_self`) and
  low-priority (`SYS_gettid` + `setpriority`) blocks in
  `catplay_tracing::lowprio_queue` on `target_os = "linux"` (named no-op
  elsewhere), and moves `libc` to a Linux-only target dependency; no API
  change. 2 files, +21/-13. Verified offline: host `cargo test` -> 8 passed;
  `cargo check` for `x86_64-pc-windows-gnu` and `x86_64-pc-windows-msvc`
  succeeds while the parent fails with 7 errors each (missing
  `pthread_setname_np`, `pthread_self`, `syscall`, `SYS_gettid`, `id_t`,
  `setpriority`, `PRIO_PROCESS`); `libc` is absent from the Windows
  dependency graph (present on Linux); `cargo check` for
  `aarch64-unknown-linux-musl` and `--no-default-features` passes;
  `RUSTFLAGS=-D warnings` and clippy are clean; `rustfmt --check` is clean
  with the repository config. `Cargo.lock` needs no change. Independent
  review by a fresh-context reviewer: approve at `2d4c6550` with
  non-blocking notes (commit-message error count, rustfmt width, libc
  gating); the notes were fixed and the amended `40a0e334` was re-reviewed:
  approve, no blocking findings. Remaining non-blocking notes: thread naming
  is a no-op outside Linux (`std::thread::Builder::name` would be portable
  and could remove the pthread call), and `syn` is a pre-existing unused
  dependency.
- **iAP2 packet length validation** -- `upstream-contrib/iap2-packet-length`
  = `1a1676009d0ac0c374bffc33ee25547851760583`, parent `bcbc40e1`. The packet
  fields are public, so a caller can extend the payload after the header was
  built, or hand over a frame larger than the u16 length field can express.
  `PacketCoder::encode` wrote the header and payload before anything checked
  the declared length; it now computes the real frame length from
  `Packet::size()` and rejects a stale header (which also covers frames that
  cannot fit the u16 length field) with `InvalidLength` before touching the
  destination buffer. 1 file, +54 (3 tests). Verified offline on the upstream
  base: `cargo test -p catplay_iap2_link` -> 42 passed, 0 failed with a
  temporary local `boml` stub that only bypasses the missing offline index
  entry; the three new tests fail without the guard; the largest
  representable frame still encodes; `cargo fmt --check` clean. Independent
  review by a fresh-context reviewer: approve at `1e35b295` with no blocking
  findings (notes on formatting, a duplicated length formula, error semantics
  and test coverage); amended `1a167600` fixed the formatting, uses
  `Packet::size()`, renamed the overlength test to a transport-agnostic
  boundary pair and added the symmetric declared-longer case, and was
  re-reviewed: approve, no blocking findings. Remaining non-blocking notes:
  the `> u16::MAX` clause is redundant with the equality check,
  `InvalidLength` reports the computed length rather than the declared
  field, the `header.length == size()` invariant is re-derived instead of
  owned by `Packet`, and the overflow branch is not isolated by a test.
- **TCP helper portability** -- `upstream-contrib/tokio-tcp-portable` =
  `99ce15da234ba1871bba2f35ce172671ab926828`, parent `bcbc40e1`. Gates
  `catplay_tokio`'s Linux-only named-interface TCP binding on
  `target_os = "linux"` with fail-closed `Unsupported` stubs elsewhere (a named
  interface is never silently broadened to a wildcard listener), gates the
  libc errno arm in the listener task, and fixes the IPv4 `bind()` call to use
  `sockaddr_in`'s length instead of `sockaddr_in6`'s (a 12-byte out-of-bounds
  stack read). Adds TcpBootstrap loopback connect/accept and accept-timeout
  tests. 3 files, +102/-9. Verified offline on the upstream base:
  `cargo test -p catplay_tokio` -> 8 passed, 0 failed (temporary local `boml`
  stub for workspace resolution only); the ported `tcp_bind` module compiles
  standalone for `x86_64-pc-windows-msvc` and `x86_64-pc-windows-gnu` while the
  base version fails with 23 errors; the non-Linux stub test type-checks for
  windows-msvc; `clippy --all-targets` reports no warnings from
  `catplay_tokio`. Independent review by a fresh-context reviewer: approve at
  `99ce15da`, no blocking findings. Remaining non-blocking notes: the
  TcpBootstrap tests are a separable concern; only the module is portable
  (`catplay_tracing` and `catplay_udp` still block a full Windows build);
  `libc` is still an unconditional dependency; Android is excluded by
  `target_os = "linux"`; the IPv6 loopback test assumes `::1` exists; the bind
  length casts could use `socklen_t`; pre-existing `CString`/`SOCK_CLOEXEC`
  issues and the misleading accept-timeout message; no regression test for
  the length fix.
- **UDP batching/readiness off Linux** -- `upstream-contrib/udp-windows` =
  `516cc515a7a7ec592de3f477bfc4f8bc1e78e81f`, parent `bcbc40e1`. Keeps the
  libc `sendmmsg`/`recvmmsg` + tokio `AsyncFd` fast path on Linux; elsewhere
  drives readiness through a cloned tokio `UdpSocket`, receives one datagram
  at a time into the aligned batch buffers through a full-size scratch buffer
  (avoids Winsock `WSAEMSGSIZE`), and batches sends through a `std` socket
  fallback that preserves datagram boundaries and reports the sent prefix.
  The fallback is compiled on every platform so tests exercise it on Linux
  too; `udp_sockaddr` stays Linux-only. `local_pair` binds both ends on
  loopback, the non-Linux receive path bounds work per readiness event, the
  Linux `recvmmsg` returns early for an empty buffer list, and `ConnectionReset`
  is classified as an ICMP error (Winsock `WSAECONNRESET`). 4 files,
  +368/-61 after normalizing formatting to the repo style. Verified offline on
  the upstream base: `cargo test -p catplay_udp` -> 14 passed, 0 failed
  (temporary local `boml` stub for workspace resolution only);
  `udp_multimsg` and its tests compile standalone for
  `x86_64-pc-windows-msvc`; `cargo fmt --check` clean. Independent review by a
  fresh-context reviewer: request-changes at `4496488a` (the portable path was
  untested and the Windows ICMP classification missed `WSAECONNRESET`), then
  approve at `e74cce12` (both blocking findings fixed), then approve at
  `516cc515` after the final notes (gated import, unit-tested ICMP kind
  predicate). Remaining non-blocking notes: the non-Linux helper readiness
  path is still not exercised by in-tree tests (it was force-run on Linux and
  type-checked for Windows during review); 64 KiB zeroed scratch per portable
  receive call; the portable send can swallow a hard error after partial
  progress; a shared portable batch constant instead of a literal 128; the
  IPv6 test silently skips when `::1` is unavailable; `udp_sockaddr` is
  Linux-only rather than `cfg(unix)`; the scope could be split; the
  `UdpSender` API differs between platforms; Android takes the fallback; a
  duplicated socket handle is registered with the tokio reactor; no explicit
  yield after a full batch; and upstream submission needs a real author
  identity and sign-off.
- **iAP2 identification optionality + one-shot retry** --
  `upstream-contrib/iap2-ident-retry` =
  `757eaaed539159e070ee292e7977df1515768d6d`, parent `bcbc40e1`.
  `IdentificationInformation` (0x1D01) parameters are decoded as optional,
  and the first `IdentificationRejected` (0x1D03) strips the rejected
  parameters from our identification and re-sends it once; a second
  rejection is fatal and a rejection that strips nothing fails immediately.
  The rx gadget session keeps the retry flag in `CarPlayServerSession` so
  the second rejection is fatal in the real session. 6 files, +335/-108
  (includes the CSM snapshot shrink from absent optional fields no longer
  being encoded). Verified offline on the upstream base:
  `cargo test -p catplay_csm -p catplay_iap2_client` -> all suites passed,
  0 failed; `cargo check -p catplay_carplay_rx_gadget --all-targets` ->
  clean (a pkg-config stub satisfies the dbus build script only; the host
  has no system dbus, so a full workspace check is blocked);
  `cargo fmt --check` clean. Independent review: request-changes at
  `14f4c9b1` (the workspace did not compile because the gadget consumer was
  not updated, and the retry state lived only in the test), approve at
  `14db428c` after the gadget field/call-site adaptation, and approve at
  `757eaaed` after the final formatting/borrow notes. Remaining
  non-blocking notes: the optionality premise lacks a spec citation and the
  field docs still read as mandatory; a component-list rejection clears the
  whole list; the retry can emit an invalid identification (e.g. an emptied
  one_or_more field); `self.id` stays stripped after a retry while the flag
  resets; `retried` is not cleared on acceptance; the retry budget is one
  total retry; no gadget-level test of the wiring; and upstream submission
  needs a real author identity and sign-off.
- **Ring portability** -- `upstream-contrib/ring-portable` =
  `a280fbc30bc8fce2bc079f54c72936c23d5f25b4`, parent `bcbc40e1`.
  `catplay_ring` imported the unix-only `mmap_aligned_capacity`
  unconditionally, so it did not compile for Windows; the import (and the
  storage module's unix-only imports) are now gated on `cfg(unix)` and the
  ring falls back to the mirrored `Vec` backing. 2 files, +7/-9 (the
  unrelated `RingStats` derive from the local tree is excluded). Verified
  offline on the upstream base: `cargo test -p catplay_ring` -> 53 passed,
  0 failed; `cargo check -p catplay_ring --tests --target
  x86_64-pc-windows-msvc` clean while the parent fails with `E0432`;
  clippy clean on host and the Windows target. Independent review by a
  fresh-context reviewer: approve at `a280fbc3`, no blocking findings.
  Remaining non-blocking notes: the `MirroredVec` fallback has no direct
  test on unix hosts; `libc`/`log` remain unconditional dependencies;
  the commit message omits the behavior-preserving `spsc` refactor;
  `memfd_create_unique` is gated on Linux rather than unix; no notice of
  the Vec fallback on non-unix.
- **HomeKit pairing-key revocation** -- `upstream-contrib/hap-pairing-revocation`
  = `a83890a1d42d7d9d8168333b6da25da2646179be`, parent `bcbc40e1`.
  `HomekitStorage` gains an optional `subscribe_revocation(id, key)` returning
  a sticky, per-enrollment `PairingRevocation` (a watch-backed
  `EventSleeper`); `unpair()` and a key-replacing `add_paired()` notify it,
  existing subscribers stay revoked after a re-enrollment while new ones start
  fresh, and the revocation map is runtime-only (never serialized). 4 files,
  +121/-3 including the `tokio` sync edge in `Cargo.lock`. Verified offline on
  the upstream base: `cargo test -p catplay_hap --lib storage` -> 6 passed,
  0 failed; `--no-default-features` and `--features std` checks pass; clippy
  clean in the storage module; changed files are fmt-clean (the package has
  pre-existing fmt/test issues in the AES module). Independent review by a
  fresh-context reviewer: approve at `4a1c7b49`, no blocking findings; after
  formatting plus the dropped-store test, approve at `a83890a1`. Remaining
  non-blocking notes: the closed-sender branch and `sleep()` are untested; a
  revoked `sleep()` is permanently ready and may busy-spin; `None` conflates
  "unsupported" with "not enrolled"; the lock-order invariant is comment-only;
  the file test uses the system temp dir; coverage gaps; `std`-only and not
  re-exporting `EventSleeper`; and the API has no in-tree consumer yet.
- **iAP2 transport/checksum tests** -- `upstream-contrib/iap2-transport-tests`
  = `8e9f39435149db02a339e0d2bed77992cbb58157`, parent `bcbc40e1`.
  Test-only addition to `core/catplay_iap2_link/src/packet_coder.rs`:
  Bluetooth streams reassemble a packet split at every byte boundary (two
  chunks, and one byte at a time), strict USB transports reject a partial
  payload without consuming the buffer (a retry with the remaining bytes
  succeeds), and a payload checksum error is reported after the corrupt
  frame is consumed so a fresh coder decodes the intact frame. 1 file,
  +68. Verified offline on the upstream base: `cargo test -p
  catplay_iap2_link` -> 42 passed, 0 failed (39 at the parent); mutation
  checks make each test fail when the behavior regresses; fmt and clippy
  clean. Independent review: request-changes at `3a905848` (the
  "reconnect" test did not test reconnect; it was renamed to the checksum
  behavior it pins, the post-error buffer state is asserted, a
  byte-at-a-time pass was added and the message corrected), then approve
  at `8e9f3943`, no blocking findings. Remaining non-blocking notes:
  inputs come from the coder's own encoder; error fields not asserted;
  buffer checks only at offset 0; rebasing onto current main would collide
  with the already-present copies of two tests; "next frame" wording;
  no position context in the byte-at-a-time asserts; overlap with an
  existing fragmentation test; no partial-header case.
- **Audio discontinuity reset** -- `upstream-contrib/audio-discontinuity-reset`
  = `654dfc2316d73cb1bca754beb768f7b695505326`, parent `bcbc40e1`.
  `AudioEncoder` gains `reset_after_discontinuity()` (default `Ok(false)` =
  unsupported, so a live recorder fails closed). The native AAC/Opus encoders
  rebuild from their stored configuration, the C-backed Opus encoder resets
  in place via `OPUS_RESET_STATE` (keeping bitrate, complexity, mode and
  application), the C-backed AAC encoder rebuilds with its stored bitrate,
  PCM is stateless, and the dispatch forwards the request. 7 files, +101.
  Verified offline on the upstream base: `cargo test -p catplay_audio` ->
  all suites passed with the default features, with `aac_enc,opus_enc` and
  with `--no-default-features --features aac_enc,opus_enc`; the new test
  compares post-reset output bytes and stream description against a fresh
  encoder and fails when the reset is a no-op; `cargo fmt -p catplay_audio
  --check` clean. Independent review: request-changes at `c4e959ec` (the
  C-backed resets lost configured options and the test passed without a
  reset), then approve at `654dfc23`, no blocking findings. Remaining
  non-blocking notes: no production caller yet; the C-backed reset paths
  are untested; the test primes only buffered PCM, not codec history;
  only default `CodecOptions` are used; a pre-existing clippy
  `needless_bool`; the `Result<bool, Error>` shape is under-specified; and
  the "live recorder fails closed" contract is aspirational until a
  recorder calls it.
- **iAP2 async client transport hardening** -- `upstream-contrib/iap2-client-shutdown`
  = `b60cde17a4099ae07b868c27fd82d3301cf3e761`, parent `bcbc40e1`.
  `AsyncClientStream` treated a transport EOF as an empty frame (the session
  kept running against a closed link), accepted a zero-length write and never
  flushed the write half (buffered TLS could hold a whole iAP2 frame). Now EOF
  is `UnexpectedEof`, a zero write is `WriteZero`, a pending flush is tracked
  and served while reads stay pollable, the first transport error is kept, and
  new-frame intake waits for the flush. 1 file, +190/-6 (4 tests). Verified
  offline on the upstream base: `cargo test -p catplay_iap2_client` -> 4
  passed, 0 failed (stable over 100 runs); `cargo fmt --check` clean.
  Independent review: request-changes at `89eabe15` (the speculative
  `into_shutdown_stream` claimed a graceful shutdown that is a no-op at this
  base and had no caller/test), then approve at `b60cde17` after the method
  was dropped and the first-error/test-bound notes addressed, no blocking
  findings. Remaining non-blocking notes: the flush gate in `reconcile` is
  untested; read/write/flush error paths lack tests; the pending-flush test
  would pass if the flush branch were never polled; the branch name still
  mentions shutdown.
- **AES-CTR portability** -- `upstream-contrib/hap-aes-portable` =
  `51b10c95ea12e4ae2501e51151fa9f578303c6bc`, parent `bcbc40e1`. The
  `catplay_hap` AES-CTR backend referenced Linux-only AF_ALG types and an
  OpenSSL engine unconditionally; AF_ALG is now gated on Linux, the OpenSSL
  engine on `all(feature = "openssl", not(windows))` with the software CTR
  fallback, `openssl` moved to a `cfg(not(windows))` target dependency, and
  the benches are gated the same way. 5 files, +118/-76. Verified offline on
  the host: `cargo check -p catplay_hap` with and without the `openssl`
  feature, `--benches`, `--no-default-features` and two musl targets pass;
  aes tests 9 passed with the 8 kernel failures being the known AF_ALG
  EACCES sandbox exclusion; no new warnings versus the parent. Independent
  review: request-changes at `16f441c8` (the prefetch bench was not gated and
  failed on non-Linux; message rationale imprecise), then approve at
  `51b10c95`, no blocking findings. A direct Windows check remains blocked
  at this base by Unix-only code in `catplay_mfi`, `catplay_tracing` and
  `catplay_async`; remaining notes: the empty `Aes128CtrBackendError` off
  Linux and the unconditional `libc` dependency.

No upstream submission or push has been made for any of these refs.

## Remaining work (tracked on #1064)

- **h264/intra dedup:** done in PR #891 (`b8c47927`): `catplay_fb` re-exports
  the shared `catplay_encoder::H264Encoder`, `ui_renderer` demuxes one access
  unit, and review 1440's non-blocking notes are addressed (Annex-B prose,
  IDR-only headers fixture, post-failover NAL shape assertion).
- Reconcile `main`'s `nv12_composition` module with `72aa1f2e` if the upstream
  contribution is accepted.
- Continue subsystem slices from the local delta inventory. The HID slice,
  the NCM/NTB offline model, the `catplay_netif` interface-query crate, the
  MFi transport hardening, the `catplay_bonjour` portable and Windows
  native backends, the cross-platform tracing worker, the iAP2 packet
  length validation, the TCP helper portability, the UDP
  batching/readiness port, the iAP2 identification retry, the ring
  portability, the HomeKit pairing revocation, the iAP2 transport tests
  the audio discontinuity reset, the iAP2 client transport hardening and
  the AES-CTR portability are prepared after the v0.40 integration. The RTP live-gap fix is not independently extractable
  at the upstream base: it depends on the local live-capture recorder
  refactor (`live_capture` / `EncodeStep`). The local tree
  has not absorbed every fix made in the prepared refs (e.g. the raw event
  bridge loop and fallible address scoping exist only in the bonjour refs;
  formatting, clippy and `cfg(test)` gating fixes exist only in the netif
  and mfi refs), so reconcile the local crates with them before closing.
  Reconciliation: `catplay_tracing` and `catplay_mfi` from
  `tracing-portable`/`mfi` (PR #910), `catplay_hid` and `catplay_netif` from
  `hid-multi`/`netif` (PR #911), and `catplay_bonjour` from the stacked
  `windows-dnssd` ref; each crate now matches its ref exactly. The
  bonjour ref was confirmed to contain every local bonjour change (its
  markers postdate them all) before adopting it. The only remaining gated
  item is the `nv12_composition` reconcile, which waits for upstream
  acceptance. Next: pick the next subsystem from the delta inventory.

## Hard gates (unchanged)

No shared history rewrite without explicit approval. No upstream
submission/push without explicit approval. No hardware/live device actions as
part of this work. No GitHub Actions without explicit permission.
