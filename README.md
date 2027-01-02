<img src="./c2a/catplay_c2a/assets/logo_hires.png" width="300">

> **Fork Status Board (`fowl2-bot/catplay`, default branch `main`)**
>
> Upstream `master` (`catplay-labs/catplay` mirror) is kept untouched for clean syncs. Active fork work lives on **`main`**. Companion firmware repo: [`fowl2-bot/catplay-firmware` (`port/v851se-i2c`)](https://github.com/fowl2-bot/catplay-firmware).
>
> Snapshot 2027-01-02: `main` = `98846868`, firmware `port/v851se-i2c` flashed build = `fa612d9c` (hub latest pushed `1c89bc7b` with PR #1076; this offline refresh did not push to GitHub). Verified on the host: the offline `jbit-agent` FIT build at `fa612d9c` is `13,087,619` B (12.48 MiB), SHA-256 `fcf03a27816a03751911f7207666738f16e9c58da9be2303bb18233ea711d875` (3,670/3,670 tasks, 18m 44s); `jlap` dongle flash + cold boot is verified (evidence `out-flash-exec-fa612d9c-20270102T095604Z`, dual-pass backup `nand-backup-20270102T095956Z-flash-exec`, `mtd0`/`mtd2` untouched, USB `05ac:12a8`, kernel `7.2.13-c2a`, `/props` 200 (25 switches), `/api/v1/firmware` 200, `/api/v1/media/{now-playing,album-art}` 503 — routes live, no media session yet). Remaining live acceptance: Geely EX5 `E245EU` live drive/connect test, CatPlay runtime source pin bump past `8fba0bf4`, production `SplitVideoBackend` registration, and WebUI OTA activation prerequisites (U-Boot persistent `BootSlotState` switching, signing, auth, bad-block equivalence).
>
> | Area | Status | Notes |
> | --- | --- | --- |
> | **Upstream base** | `v0.40.0` (`bcbc40e1`) merged | Also contains recorded upstream HEAD `e1cf6b04`, 3 commits past v0.40.0 (upstream not re-fetched) |
> | **Audio negotiation v2 & knobs** | Integrated in firmware `e4b7f222` | Upstream v2 patch (`#84`/`#77`), PR #44 (75 ms `MainHighAudio`), PR #86 (RTP PLC clamp), runtime switches `audio_codec_profile` / `audio_fallback` / `audio_buffer_ms` |
> | **Adaptive music queue & interruption smoothing** | `main` `8464e147`; firmware `18a72a9b` (`#1151`) | Opt-in, music only; 60–400 ms adaptive backlog target and 5 ms fade-in after a pause/stop discard. Firmware switch `music_adaptive_queue` (default off) applies at the next music SETUP |
> | **Phone controls & charcoal idle screen** | Firmware `e67e401b` (`#1147`) | Packages phone disconnect/resume/priority/forget, device name, radio validation, logo and `#0E1112` background |
> | **Native dashboard entry from CarPlay** | `main` `552cb3b4` (`#1153`); firmware `d89b3653` (`#1157`) | The CarPlay icon opens a native home during a session. Opt-in (`CATPLAY_NATIVE_DASHBOARD=1` on `main`, `native_dashboard` in firmware), default off |
> | **Pairing redesign & setup progress** | `main` `91682739` (`#1154`); firmware `d89b3653` (`#1157`) | 800x480 Pair/Cancel screen, six-digit code validation, "continue setup on your phone" screen |
> | **Connections phone picker** | `main` `5f575ea8` (`#1155`, PR #989) | One-time switch that leaves the saved priority list unchanged |
> | **Dismissible setup guidance** | `main` `f1c0a3a4` (`#1158`, PR #990) | `Back to CatPlay` button; fallback pairing explains how to decline on the phone |
> | **Single session home** | `main` `360ccf28` (`#1159`, PR #992) | `Connections`, `Diagnostics`, `About`, `Resume CarPlay`, `Back to car` |
> | **Firmware packaging of picker, dismissal & home** | Firmware `6b9607ac` (`#1156`, PR #993) | Patches `0021`–`0023` on top of `#1157` (`d89b3653`); host tests only, not built or run on a device |
> | **Support export & stale panels** | `main` `f3d709ce` (`#1161`, PR #996) | Old diagnostics stay in the export and panels, labelled stale; HTTP 403 clears them, and turning log export off evicts logs |
> | **Head-unit `/info` inventory** | `main` `e54566b0` + `79299748` (`#1162`/`#1163`, PR #999/#1000); firmware patch `0025` | Redacted, write-once, keyed by content hash; at most 10 × 64 KiB; no RTC needed; per-session view-area fields removed. Not checked against real car captures |
> | **Blender idle clip preview** | `main` `97368552` (`#1149`, PR #998); firmware patch `0024` | Opt-in, manual, interruptible `Pickup`/`Play`/`Charge.h264`; clips are not in the repo; head-unit acceptance of the stream unchecked ([docs](docs/NATIVE-DASHBOARD.md#idle-clip-preview-1149)) |
> | **Split-screen layout designer** | `main` `a1003f43` + `a42fd2d5` (`#1164`/`#1171`, PR #1002/#1012) | `CATPLAY_LAYOUT_DESIGNER=1` inside `CATPLAY_NATIVE_DASHBOARD=1`, default off; Apply atomically writes `[split_screen]` to the loaded config (`./c2a.toml` or `/etc/catplay/catplay.conf`), preserving comments, other keys, mode and symlink; live fullscreen ↔ split-screen switching via PR #1051 (below). Not ported to firmware |
> | **Split-screen startup persistence** | `main` `950a3b68` (`#1233`, PR #1071) | The loaded initial `[split_screen]` layout is recorded as a single-use handoff and drained into `OverlayManager::set_split_config` on startup/reconcile before any live change, preserving safe Fullscreen fallback when no suitable backend is attached; the same PR refreshed README/STATUS for `ae179538` / `453b30ca` |
> | **Split-screen strip max** | `main` `d03582d1` (`#1166`, PR #1004) | `split_strip` max is proportional: up to 50% of the display axis, even-aligned (`1920x720` 960 side / 360 bottom; `2560x1600` 1280 side / 800 bottom). Default stays quarter-capped at 480/240 |
> | **Bounded IDR gate** | `main` `c274dfe1` (`#1134`, PR #1006) + `935f38d4` (`#1173`, PR #1008) | `idr_gate` is wired into both main-screen passthrough (`OverlayManager`) and `AltScreenManager`: drops until IDR, at most two keyframe requests per switch, bounded fallback |
> | **Now Playing producer & album art** | `main` `b1b68685` (`#1130`, PR #1007) + `563fb3bc` (`#1211`, PR #1048) + `78dc3b14` (`#1211`, PR #1053) | Opt-in wireless iAP2 producer with `CATPLAY_NOW_PLAYING=1`; text `NowPlayingStore` (30 s stale/confirm) and `now-playing-v1.json` status export; bounded in-memory `AlbumArtStore` (256 KiB cap, JPEG/PNG magic, generation/transfer-ID guard, zero disk I/O) and live bounded iAP2 album-art FileTransfer (256 KiB pre-allocation cap, partial-update safety, `Arc<[u8]>`). Transport controls and live UI qualification remain; default off |
> | **Day/night native UI theme** | `main` `93523a34` (`#1172`, PR #1009) | Driven by the car's `night_mode` / `SetNightMode`; Night charcoal default (also when unreported), Day light-grey. Recolours finished render ops so layout and hit areas cannot differ; live switch keeps focus and held touch |
> | **In-app clock from phone** | `main` `7a4c948a` (`#1174`, PR #1011) | `DeviceTimeUpdate` (`0x4E0B`) feeds a bounded in-app clock with time zone/DST; producer via `CATPLAY_DEVICE_TIME=1`, opt-in system clock write via `CATPLAY_SYNC_OS_CLOCK=1` (`CAP_SYS_TIME`). No RTC needed |
> | **Call state & hangup fade-in** | `main` `1cf4c1a9` (`#1170`, PR #1010) | Passive `CallStateUpdate` (`0x4155`) store on the `CATPLAY_NOW_PLAYING=1` session; bounded, redacted, no call-packet logs. Last call end triggers a 120 ms raised-cosine fade-in for resuming music |
> | **NMEA location parser** | `main` `386edeae` (`#1175`, PR #1013) | Passive `LocationInformation` (`0xFFFB`) NMEA parser/store for GGA/RMC/HDT, bounded and checksummed, coordinates redacted in `Debug`. `FeedGpsNmea` path wired behind `CATPLAY_TELEMETRY=1`; live car-side NMEA producer still pending (`#1189`) |
> | **Power & communications stores** | `main` `9bd85bec` (`#1176`, PR #1014) | Bounded `PowerUpdate` (`0xAE01`) and `CommunicationsUpdate` (`0x4158`) stores (battery/charging/USB current; signal/registration/airplane/mute/carrier/call and voicemail counts/call controls); carrier redacted. Wired into the wireless iAP2 session behind `CATPLAY_TELEMETRY=1` (`#1184`, PR #1024) |
> | **Paged widget strip model & card formatting** | `main` `7e6e6432` (`#1178`, PR #1015) + `c2f89ac2` (`#1205`, PR #1047) | `catplay_raster::WidgetStripPager`: up to 5 cards per page, bounded side/left/bottom strip, prev/next controls, touch hit-test and rotary paging; `widget_cards` formatting for all 9 `WidgetKind`s (Audio, Media/Now Playing, Route+EV, Call with Unicode digit masking, Power, Comms, Vehicle, Clock, Link). Now wired into the live split widget strip path via PR #1072 (below); full split-screen live rendering and touch routing remain `#1123` |
> | **Route guidance & EV stores** | `main` `aa5f71a1` (`#1177`, PR #1016) | Bounded `RouteGuidanceUpdate` (`0x5201`) + `RouteGuidanceManeuverInformation` (`0x5202`) store: next maneuver, roads, lanes, ETA/distance, charging stations and arrival/departure/completed-trip battery levels; `NoRouteSet` clears route data. Wired into the wireless iAP2 session behind `CATPLAY_TELEMETRY=1` (`#1184`, PR #1024) |
> | **Video codec trait seam** | `main` `d4826e2d` (PR #1017) | `VideoDecoder`/`VideoEncoder` NV12 trait seam for split-screen and AltScreen; not yet wired to live rendering |
> | **NV12 bounds & widget docs** | `main` `0f12cf26` (`#1182`, PR #1020) | `Nv12Surface` `isize::MAX` guard, `from_vec` trim, `hit_test` doc fix and `WidgetKind::parse("connection")` → `Link` |
> | **Bluetooth metrics** | `main` `5bcdbf8c` (PR #1019) + `22d6affe` (`#1183`, PR #1022) + `461f8606` (`#1212`, PR #1050) | Per-backend `BtMetrics` for `BlueZ` and `Kernel` backends with read-only snapshots; atomic `0600` `bt-metrics-v1.json` export (≤ 4 KiB) |
> | **Telemetry session wiring** | `main` `1bb95f1b` (`#1184`, PR #1024) | `PowerUpdate`, `CommunicationsUpdate`, `RouteGuidance` and honest `FeedGpsNmea` wiring behind `CATPLAY_TELEMETRY=1`; private telemetry log redaction. Live car-side NMEA producer still pending (`#1189`) |
> | **Protocol conformance audit** | `main` `7e07abaa` (`#630`, PR #240) | `docs/PROTOCOL-CONFORMANCE-AUDIT-2026-12-06.md` (document pinned at `1f0f14e8`) |
> | **Kernel BT phone picker bonds** | `main` `f2a7c7d6` (`#1190`, PR #1027) | Kernel Bluetooth bond listing via in-memory `BondSnapshot` and transactional `forget()` |
> | **Day-theme logo fix** | `main` `98aca870` (`#1186`, PR #1026) | `logo_day.png` derived from `logo_hires.png`; border flood-fill preserves interior dark line art and chin arc; `#1A1E21` wordmark; `day_v2:` cache key |
> | **Vehicle data store & widget** | `main` `07edbc9e` (`#1196`, PR #1028) | PA-07 `VehicleData` store, opt-in `VehicleDataEmulator` (`CATPLAY_VEHICLE_EMULATOR=1`), `WidgetKind::Vehicle`; car source wins over emulated |
> | **Now Playing API contract** | `main` `6f488d2d` (`#1193`, PR #1031); firmware `ec2553ce` (`#1202`, PR #1039) | `/api/v1/media/now-playing` route contract + `now_playing_telemetry_summary()` on `main`; real HTTP route in firmware `carlinkit-otalib` reads `/run/catplay/now-playing-v1.json` with schema verified against `catplay` |
> | **PA-10 format mask preservation** | `main` `7c14b387` (`#1195`, PR #1029) | Preserves low 64 bits (including bit 63) across binary/XML/`Value` and emits a bounded MIPS32-safe warning when bits 64..127 are dropped |
> | **Idle-gap scheduler** | `main` `f948bea3` (`#1198`, PR #1033) | Experimental default-off `IdleGapScheduler` behind `CATPLAY_IDLE_GAP_OVERLAY=1`; pure state machine, not wired into live passthrough |
> | **Sensitive log redaction** | `main` `1bcdacdc` (`#1192`, PR #1030) | Wi-Fi passphrase, MFi/auth/pairing/call-data debug logs redacted; `trace_packet()` cfg-gated |
> | **Experimental feature opt-in** | `main` `5630f3b1` (`#1194`, PR #1032) | `CATPLAY_EXPERIMENTAL_FEATURES=1` gates `H264Level51`, `Hevc` and `CornerMasks` (judged on relayed displays) |
> | **Bitstream splicing diagnostics** | `main` `00046795` (`#1197`, PR #1034) | Experimental default-off H.264 bottom-strip bitstream splicing and diagnostics behind `CATPLAY_BITSTREAM_SPLICE`; openh264 decoded 320×384 frame; offline only, not wired to live path |
> | **Unknown protocol observations** | `main` `4e3385c9` (`#1191`, PR #1037) + `461f8606` (`#1212`, PR #1050) | Bounded, deduplicated `UnknownProtocolObservations` collector + `CsmUnknownPacket`; length-only `Debug`; `unreachable!` removed; atomic `0600` `unknown-protocol-v1.json` snapshot (≤ 16 KiB, opt-in `capture`) |
> | **32-bit MIPS atomics** | `main` `7fb9bdd0` (`#1199`, PR #1038) + `801213b4` (`#1203`, PR #1041) | All workspace `AtomicU64` sites replaced with `Mutex<u64>` for 32-bit MIPS |
> | **VideoPlayback proxy** | `main` `d39242ce` (`#1200`, PR #1036) | Opt-in `VideoPlayback` behind `CATPLAY_EXPERIMENTAL_FEATURES=1`: `videoPlaybackInfo`, stream type `130`, 16 playback `/command` messages, `X-Apple-StreamID`, redacted logging and disconnect teardown |
> | **Raw unknown capture** | `main` `0edc6103` + `cbe31c1f` (`#1201`, PR #1040) | Opt-in bounded fail-open raw hex capture behind `CATPLAY_CAPTURE_UNKNOWNS=1`: sensitive denylist, `1024 B × 64` cap, zeroizing `clear()`, RTCP `200..=206` excluded; `cbe31c1f` fails closed when payload cannot be scanned |
> | **Now Playing WebUI card** | `main` `eab57f95` (`#1206`, PR #1043) | WebUI Now Playing card calls `GET /api/v1/media/now-playing`; host-only so far |
> | **WebUI H.264 Video Bridge** | `main` `b1e54b59` (`#1209`, PR #1046) + `f2c259e4` (`#1213`, PR #1049) | `docs/dashboard/video-bridge.js` source + sink using WebCodecs over same-origin WebSockets; mounted in `admin.html` / `spa-entry.ts` collapsed and click-to-start; H.264 level 3.1 at `1280×720` ≤ 30 fps with queue and generation guards. Experimental; live firmware WebSocket endpoints still pending |
> | **Live fullscreen ↔ split-screen switching** | `main` `849b35d2` (`#1214`, PR #1051) | Wired into `OverlayManager` and `LayoutDesigner` `Apply` with safe passthrough fallback; live split-screen rendering and touch routing remain `#1123` |
> | **Native widget strip renderer** | `main` `17890655` (`#1218`, PR #1056) + `d5f7620a` (`#1221`, PR #1059) | `widget_strip_render.rs` renders `WidgetCardPage` to bounded `RenderOp`s with Night/Day themes; 10/11 px legibility floor, secondary wrap/ellipsis, ASCII route badge glyphs and larger pager controls. Now called from the live split widget strip path via PR #1072 (below) |
> | **WebUI firmware update (A/B OTA) panel** | `main` `094f8d27` (`#1231`, PR #1069) | `docs/dashboard/firmware-update.js` + tests mounted in a collapsed `admin.html` card: calm default status, 503 `ota_disabled`/`reboot_unavailable`, 409 `not_persisted_in_recovery`, ≤ 16 MiB FIT pre-read with `0xD00DFEED` magic check, SHA-256 via `crypto.subtle` with pure-JS fallback, strict manifest (no `byte_len`), explicit click-only upload, polling only while active, separate `pending_reboot` reboot button with second-click confirmation; no auto-reboot, `innerHTML`, storage, cookies or console logging |
> | **WebUI diagnostics cards** | `main` `857bd708` (`#1216`, PR #1055) | Read-only dashboard panels for `GET /api/v1/diagnostics/{bt-metrics,unknown-protocol}`: BlueZ vs kernel numeric table, bounded unknown-protocol table and optional live capture. Host-only |
> | **Private album-art snapshot pair** | `main` `08ecff4b` (`#1220`, PR #1058) | Atomic `0600` `album-art-v1.json` (≤ 1024 B) + `album-art-v1.bin` (≤ 256 KiB) alongside `now-playing-v1.json`, gated by `CATPLAY_PRIVATE_SNAPSHOT_EXPORT=1` + `CATPLAY_NOW_PLAYING=1`; removed on clear/track change/session end; raw bytes and track metadata never logged |
> | **Now Playing WebUI album art** | `main` `cb534259` (`#1225`, PR #1063) | Bounded same-origin `GET /api/v1/media/album-art` on the Now Playing card: JPEG/PNG ≤ 256 KiB, Blob object URLs revoked on replace/clear/error, `blob:` CSP image source, 403 clears art. Host-only |
> | **Native Media widget album art** | `main` `ae179538` (`#1226`, PR #1067) | Cached in-memory `AlbumArtStore` thumbnails (192×192 RGBA, aspect-fill) through bounded ≤ 2048×2048 / 16 MiB decode and `BlitRgba` RenderOp; text-only fallback when art is absent, corrupt, oversized or unsupported; no disk I/O |
> | **Live native widget strip album art** | `main` `98846868` (`#1234`, PR #1072) | Wires live in-memory `AlbumArtStore` snapshots into the real split widget strip render path via `live_widget_card_context()` and a persistent `WidgetAlbumArtCache`; decodes ≤ 1024×1024 (≤ 1,048,576 px, ≤ 4 MiB RGBA), rejects progressive (SOF2) and 4:2:2 JPEG sampling with calm text-only fallback, and blends rounded corners; zero disk I/O and no image/track metadata logs |
> | **Geely EX5 start-session fix** | `main` `7c95f0a4` (`#1222`, PR #1060) | Accept `IdentificationInformation` when the accessory advertises `CarPlayStartSession` (`0x4301`) and ignore incoming `0x4301`; old rejection stays opt-in via `CATPLAY_IAP2_REJECT_START_SESSION=1`; E245EU regression fixture |
> | **Support export log lines** | `main` `2b6569b9` (`#1228`, PR #1065) + firmware `453b30ca` (`#1227`, PR #1066) | 4096-byte line cap client and firmware, strict 1 MiB browser / 256 KiB serialized firmware bounds, live kernel ring-buffer dmesg tail with fallback files, and USB `SerialNumber` redaction (review 1770). Rebuilt dashboard asset pinned to `2b6569b9` |
> | **Firmware Bluetooth backend prop** | Firmware `881ccea8` (`#1185`, PR #1021) | `bt_backend` (`bluez` or `kernel`, default `bluez`) restart-required enum prop and strict init-script validation (validates before `restart` stop) |
> | **Firmware contract test fixes** | Firmware `95c1ea3d` (`#1187`, PR #1023) + `7ab7f6b6` (`#1188`, PR #1025) | Stale v851se boot/wireless contract assertions fixed + single-pass DTS comment stripping; `jbit-agent` v851se `checks` green 745/745 (`job-4cdfb8d4d5a3`, 22 skipped) |
> | **Firmware USB gadget mode switching** | Firmware `eb72dd6a` (`#1207`, PR #1044) | Automatic USB gadget mode switching design doc + state-machine prototype (`28/28` pytest); not deployed or hardware-validated |
> | **Firmware feature opt-in props** | Firmware `d9fd41a3` (`#1208`, PR #1045) | All 9 opt-in restart-required feature props in `props.tsv` + `catplay.sh` (`bitstream_splice=experimental` → `bottom-strip`); these require a runtime bump past `8fba0bf4`, which is still pending. Host-only, not built or run on a device |
> | **Firmware diagnostics routes** | Firmware `b64348af` (`#1215`, PR #1052) | Real `GET /api/v1/diagnostics/{bt-metrics,unknown-protocol}` routes in `carlinkit-otalib`; schema verified against `catplay` |
> | **Firmware A/B OTA engine** | Firmware `21ccbf49` (`#1223`, PR #1061) | Offline default-off `carlinkit-otalib` A/B WebUI OTA engine and `POST /api/v1/firmware/update` route for the 16 MiB `fit_a`/`fit_b` layout: bounded FIT manifest/integrity validation, inactive-slot writes and state machine; preflight gates, 503 default, `ota_write_enabled` not settable via web props; no reboot/activation; host-only |
> | **Firmware do_patch fix + FIT build** | Firmware `991fc891` (`#1229`, PR #1064) | Converts bare-shell `do_patch` append/prepend tasks to Python across catplay, kernel DTS, U-Boot and AIC layers; verified offline FIT image build `13,034,371` B, SHA-256 `51d1a5c00e24618c69175651a66738bf88d84378f0464f13748011294ef17b30` (historical baseline; superseded by the verified `fa612d9c` build below) |
> | **Firmware OTA status/reboot contract** | Firmware `33382d2` (`#1230`, PR #1068) | `GET /api/v1/firmware/update/status` (GET-only `405`/`Allow: GET`, LocalDiagnostics gate, bounded JSON with `state`, `ota_enabled`, `active_slot`, `target_slot`, `boot_attempts`, safe `error`) and `POST /api/v1/firmware/reboot` (strict local same-origin + `X-CatPlay-Action`, `503 ota_disabled`, `409 no_pending_update`, fail-closed `RebootBackend`); 16-byte CRC32 `BootSlotState` with serialize/parse helpers, pending/attempt/confirm transitions, active-slot overwrite protection and CRC fail-safe to `fit_a`; `docs/WEBUI-OTA-DESIGN.md` updated |
> | **Firmware album-art route & serial redaction** | Firmware `f4a94db` (`#1232`, PR #1070) | Real `GET /api/v1/media/album-art` in `carlinkit-otalib` against the LocalDiagnostics gate and private snapshot pair (metadata ≤ 1024 B, binary ≤ 262144 B); validates schema/freshness/length/JPEG-PNG magic, re-reads metadata after the binary to catch pair races, returns exact Content-Type + `no-store` + `nosniff`, fails closed 503 `unavailable`, and allows same-boot binary with fresh metadata; `TO_EOL_KEYS` adds `serialnumber` for space/punctuation USB serials |
> | **Firmware buildpath fixes** | Firmware `ac34e506` (`#1236`, PR #1073) + `fa612d9c` (`#1237`, PR #1075) | `catplay-g-iphone` and radio module recipes pass `-ffile-prefix-map=${TMPDIR}=` via `KCFLAGS` (`aic8800` without `INSANE_SKIP`; audit applies the mapping to `bcmdhd`, `moal`, `realtek.inc`); rebases `0001-musl-stat-mtime.patch` onto post-#1070 `src/web/tools.rs` preserving `max_age_secs` and musl `st_mtim`; focused `.ci/tests` regressions (`370` passed, `34` skipped) |
> | **Firmware verified offline FIT build** | `fa612d9c` (`jbit-agent`) | `13,087,619` B (12.48 MiB), SHA-256 `fcf03a27816a03751911f7207666738f16e9c58da9be2303bb18233ea711d875`; 3,670/3,670 tasks, 18m 44s |
> | **jLap dongle flash & cold boot** | Verified @ firmware `fa612d9c` | Evidence `out-flash-exec-fa612d9c-20270102T095604Z`; dual-pass backup `nand-backup-20270102T095956Z-flash-exec`; `mtd0`/`mtd2` untouched; USB `05ac:12a8`, kernel `7.2.13-c2a`; `/props` 200 (25 switches), `/api/v1/firmware` 200, `/api/v1/media/{now-playing,album-art}` 503 (routes live, no media session yet) |
> | **Cedrus E230 RGBA input** | Firmware `56bf40e0` (`#1133`, PR #995) | `RGBA32` no longer advertised; format negotiation falls back to `NV12`. `#889` stays open for a guarded hardware re-enable |
> | **Firmware recipe patches** | Firmware `6edf2fe4` (`#1165`, PR #1001), `451fc801` (`#1219`, PR #1057), `7cc2e742` (`#1224`, PR #1062); firmware HEAD `fa612d9c` | Adds `0024`–`0032`: idle clip preview and head-unit inventory (`0024`/`0025`), MIPS32 atomics/BtMetrics/BondSnapshot (`0026`–`0030`), Geely EX5 start-session with packet-log redaction and MIPS32 ring/server atomics (`0031`/`0032`). `0001`–`0032` apply with `patch -p1 -F0` (no fuzz or rejects); source pin stays `8fba0bf4`, and bumping the runtime pin past `8fba0bf4` with remaining newer slices is still pending |
> | **WebUI Audio Cockpit** | Merged on `main` (`37368f69`) | Live hop diagram, bitmask decoder for `/api/v1/diagnostics/audio/negotiation`, collapsible `<details>` protocol notes, session strip, settings catalog |
> | **Phone priority & control IPC** | Merged on `main` (`6b464ae5`) | Upstream PR #88 (`/persist/phone_priority.txt`), disconnect/forget/resume file IPC (`phone_control.txt`, 16-id replay protection), `device_name.txt`, anti-lockout radio validator |
> | **Single-phone split screen** | Helpers `main` `6b464ae5`; offline qualification `dbdb7f67` (`#1150`, PR #997) | `catplay_raster::split_screen`, `SplitScreenRuntime`, `compose_split_nv12`; end-to-end host replay at `800x480` and `1920x720`. No dual phone; live video proxy not wired ([gaps](docs/SPLIT-SCREEN-OFFLINE-QUALIFICATION.md)) |
>
> **Open work**
> - `#1148`: WebUI live audio path (PR #991, changes requested)
> - `#889`: guarded hardware check before re-enabling Cedrus `RGBA32`
> - `#1123`: wire split screen into the live video and touch path (strip max, widget strip model, NV12 trait seam, native widget strip renderer and live album-art wiring are on `main`; production `SplitVideoBackend` registration (`#1239`), live rendering and touch routing still pending)
> - `#1130`: Now Playing bridge (opt-in producer, bounded album-art store/FileTransfer/export, Now Playing WebUI card, native Media widget album art, live native widget strip album art, endpoint contracts and firmware `GET /api/v1/media/{now-playing,album-art}` routes are in place; end-to-end live UI qualification is still open, with transport controls under `#1169`)
> - `#1131`: head-unit input tester (ring and synthetic events on `main`; not wired to live HID or HTTP)
> - `#1169`: master telemetry backlog; clock (`CATPLAY_DEVICE_TIME=1` or `CATPLAY_SYNC_OS_CLOCK=1`), call (`CATPLAY_NOW_PLAYING=1`), and NMEA `FeedGpsNmea` / power / comms / route / EV (`CATPLAY_TELEMETRY=1`) are wired into the wireless iAP2 session, but still need live car-side NMEA producer (`#1189`), UI wiring and PII review
> - **Pending live acceptance:** Geely EX5 `E245EU` live drive/connect test; bumping the `catplay` runtime source pin past `8fba0bf4` and porting remaining newer slices into `catplay-firmware`; production `SplitVideoBackend` registration (`#1239`); WebUI OTA activation prerequisites (U-Boot persistent `BootSlotState` switching, signing, auth, bad-block equivalence); live firmware WebSocket endpoints for `video-bridge.js`; live car-side NMEA producer (`#1189`); zero-copy Cedrus HW decode/encode wiring into live split-screen / idle-gap / bitstream-splice paths. Offline FIT build @ `fa612d9c` and jLap flash/cold boot are verified in the rows above
>
> **Upstreaming Index (4-wave plan, see [`docs/upstreaming/STATUS.md`](docs/upstreaming/STATUS.md))**
> - **Wave 1 (tiny fixes):** `audio-discontinuity-reset`, `iap2-packet-length`, `iap2-ident-retry`, `iap2-client-shutdown`, `hap-pairing-revocation`, `iap2-transport-tests`, `annexb`, `hid-multi`, `ncm-ntb`, `nv12-compose`, plus test results for upstream audio v2 (`#84`/`#77`) and PR #44/#86
> - **Wave 2 (opt-in portability):** `netif`, `mfi`, `tracing-portable`, `ring-portable`, `hap-aes-portable`, `tokio-tcp-portable`, `udp-windows`, `bonjour-portable` → `windows-dnssd`
> - **Wave 3 (runtime knobs & UX):** phone priority/control (`#88` + `phone_control.txt`), audio A/B switches + negotiation snapshot, `catplay_raster::split_screen`
> - **Wave 4 (large ports):** V851SE firmware port (`catplay-firmware`, after vehicle acceptance) and optional WebUI

## CatPlay

CatPlay is a complete implementation of CarPlay protocol, dual-role(transmitter/receiver) with both USB and WiFi/Bluetooth support.

This includes implementations of AirPlay, HomeKit, MFi and iAP2 protocols; as well as all the necessary "glue" for the embedded Linux ecosystem.

It **DOES NOT** require any CarPlay SDKs to run - everything has been implemented from scratch - in Rust.

Thanks to that, the project stays independent of quirks assosciated with given versions of CarPlay SDK frozen in time, as well as issues caused by lack of memory safety in the SDK.

## Why?

CarPlay modding has been almost dead over last few years, and dominated entirely by buggy closed-source Chineese firmwares.

I got a popular Carlinkit wireless-to-wired adapter, but it's software quality and stability was extremely bad.

CatPlay was created so I could finally enjoy flawless wireless CarPlay in my car ;) 

The project comes with it's own "**Carplay2Air**" software, which right now is almost at feature parity with Carlinkit,
while offering much better performance and stability.

## Running
CatPlay is designed to run on so-called "wireless CarPlay dongles"; this is because an Apple MFi chip is a requirement to run it.  
  
CatPlay ships with a custom, heavily customized Yocto-based firmware.

## Firmware
The main CatPlay firmware port is the Carlinkit Mini Ultra (Ingenic X1600EN/AIC8800D80) port.  
As a result of heavy R&D, from the first public release it already offers unmatched levels of performance, stability and boot time.  

## Quick start

| Port Status     | Marketing ID                                                            | SoC               | Radio      | Vendor ID                  | Bundle                                                                                                          | Flashing tut                                                                                                             |
|-----------------|-------------------------------------------------------------------------|-------------------|------------|----------------------------|-----------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------|
| ✅ Stable        | Carlinkit Mini Ultra 1<br>Wooboobox M5<br>Wooboobox M6<br>Wooboobox M11 | Ingenic X1600     | AIC8800D80 | AX1800M                    | [x1600-aic8800d80.7z](https://github.com/catplay-labs/catplay/releases/latest/download/x1600-aic8800d80.7z) | [Carlinkit Mini Ultra.md](https://github.com/catplay-labs/catplay-firmware/blob/master/docs/Carlinkit%20Mini%20Ultra.md) |
| ✅ Stable        | Carlinkit Mini Ultra 1<br>Wooboobox B12<br>EKIY EC03                    | Allwinner V821B   | RTL8733BS  | ly5190<br>ly5166<br>ly5101 | [v821b-rtl8733bs.7z](https://github.com/catplay-labs/catplay/releases/latest/download/v821b-rtl8733bs.7z)       | [V821.md](https://github.com/catplay-labs/catplay-firmware/blob/master/docs/V821.md)                                     |
| ✅ Beta          | Wooboobox T2                                                            | Allwinner V851S   | AIC8800D80 | V851S3                     | [v851s3-aic8800d80.7z](https://github.com/catplay-labs/catplay/releases/latest/download/v851s3-aic8800d80.7z)   | [V851S.md](https://github.com/catplay-labs/catplay-firmware/blob/master/docs/V851S.md)                                   |
| ✅ Beta          | Carlinkit Mini Ultra 6                                                  | Allwinner V553    | AIC8800D80 | V553                       | [v553-aic8800d80.7z](https://github.com/catplay-labs/catplay/releases/latest/download/v553-aic8800d80.7z)       | [V851S.md](https://github.com/catplay-labs/catplay-firmware/blob/master/docs/V851S.md)                                   |
| ✅ Beta          | Carlinkit Mini Ultra 3<br>Carlinkit CCPA-C2Air                          | Allwinner V821B   | AIC8800D80 | -                          | [v821b-aic8800d80.7z](https://github.com/catplay-labs/catplay/releases/latest/download/v821b-aic8800d80.7z)       | [V821.md](https://github.com/catplay-labs/catplay-firmware/blob/master/docs/V821.md)                                     |
| ✅ Beta          | Carlinkit Mini Ultra 1                                                  | Anyka AN3918AV130 | AIC8800D80 | AK3918AN                   | [ak3918av130-aic8800d80.7z](https://github.com/catplay-labs/catplay/releases/latest/download/ak3918av130-aic8800d80.7z) | [Anyka.md](https://github.com/catplay-labs/catplay-firmware/blob/master/docs/Anyka.md)                                   |
| ⏳ Port in queue | Carlinkit 3.0/4.0/5.0                                                   | IMX6ULL           | -          | -                          | -                                                                                                               | -                                                                                                                        |
| ⏳ Port in queue | Carlinkit CCPA-C2Air                                                    | Axera AX520       | AIC8800D80 | -                          | -                                                                                                               | -                                                                                                                        |

Not sure which to flash?  
Future releases will ship a script which can ID your dongle.    
For now, you can just try both stable releases and rest assured that the process protects against bricking incompatible dongles - it just won't progress.  
If neither of them works, you're likely on the incompatible side right now.

## Car compatibility

Some incompatibilities with different cars are expected at this stage (resulting in no detection of the dongle).  
The reasons for this have _mostly_ been mapped, however fixing them requires some trial-and-error with live access to given car, which will continue to happen over time.

| Car                    | HU                                | OS                   | Compatible | Issues | Carplay SDK |
|------------------------|-----------------------------------|----------------------|------------|--------|-------------|
| Mercedes W213          | NTG5.5                            | Windows Embedded (?) | Yes        | None   | 280.33.12.1 |
| Mercedes 2018-2020     | MBUX 1 NTG 6.0                    | Linux 3.18           | Yes*       | None   | 320.17.3    |
| SEAT Leon 5F (2019)    | TechniSat MIB2/MST2               | QNX                  | Yes        | None   | 210.81      |
| Audi/Porsche ~2020 era | HARMAN MIB2/MHI2                  | QNX                  | Yes        | None   | 210.81      |
| Mazda 3                | Desay SV                          | Unknown              | Yes        | None   | 320.17.6    |
| Peugeot 208 II (2023)  | Continental NAC W4                | Linux                | Yes*       | None   | Unknown     |
| Peugeot 2018-2019      | Continental NAC W3                | Linux                | Yes*       | None   | Unknown     |
| Hyundai Solaris        | Hyundai Mobis (Telechips TCC802x) | Linux                | Yes        | None   | 320.17.3    |
| Ford Fiesta (SYNC 3)   | Ford SYNC 3                       | QNX                  | Yes        | None   | Unknown     |

\* compatibility might be limited to Ingenic port

## iOS compatibility
Only iOS 26+ was tested.

## CarPlay Ultra mode

Note that CarPlay Ultra mode is currently not supported.  
If you have a spare Aston Martin 2025 with CarPlay Ultra collecting dust, please consider donating it towards the project to help development!  
(DM me for shipping instructions)

## Known limitations
- incomplete GPS sync
- incomplete "now playing" sync
- aggresive reconnects (pulling the dongle in and out several times) after few random times, trigger an iOS bug that makes it such that _all_ CarPlay invites will be ignored, until you pull out the phone and _manually_ disconnect the Wi-Fi network. there is however one way to detect this and unglitch the phone remotely, which may be implemented in the future.
- remembering the dongle's network as "auto connect" is a trigger for the exact same iOS bug. please never do this

## Preferred iPhone order and device settings

`/persist/phone_priority.txt` lists iPhone Bluetooth addresses, highest priority first, one
`XX:XX:XX:XX:XX:XX` per line (at most 16; blank lines and `#` comments are ignored). The
Wi-Fi inviter and the Bluetooth reconnect pager prefer this order. The pager gives each phone
5 seconds before trying the next, then falls back to the last-connected phone. A newly
connected phone is appended at the bottom. A pinned receiver ignores the list. With no file,
the previous last-connected behavior applies.

```
# Driver first
02:11:22:33:44:55
02:11:22:33:44:66
```

`/persist/device_name.txt` (first line, at most 32 bytes) overrides the configured Bluetooth
name at the next start. It does not change the Wi-Fi SSID; to align hostapd, call
`catplay_carplay::device_settings::load_device_name(persist_dir/device_name.txt, <default>)`.

`catplay_c2a::validate_radio_config` checks a candidate configuration before it is saved. It
does not run when a configuration is loaded.

### Phone commands

With the gadget enabled, the receiver polls `<persist_dir>/phone_control.txt` every 500 ms.
Write a temporary file and rename it over this path. Every line ends with a newline.

```
v1
id=<1..32 of A-Z a-z 0-9 _ ->
command=disconnect_phone | forget_phone | resume_phone_connections | set_phone_priority
mac=XX:XX:XX:XX:XX:XX
```

`forget_phone` takes one `mac`. `set_phone_priority` takes up to 16 in priority order, and none
clears the list. The other commands take no `mac`. Each new request needs a new `id`; the ids of
the last 16 handled requests, run or rejected, are not handled again.

`<persist_dir>/phone_control_status.txt` is rewritten when it changes:

```
v1
id=<last handled id>
result=none | ok | error
error=<empty | malformed | unsupported_version | unknown_command | invalid_address | no_receiver | failed>
user_disconnected=0 | 1
priority_count=<number | unknown>
recent_ids=<up to 16 handled ids, comma-separated, oldest first>
```

A request without a readable `id` is logged and leaves the status describing the last identified
request.

Replay protection across restarts comes from this file, which is written after the command runs.
A crash between the two, or a missing or unreadable status file, may run the request still in
`phone_control.txt` again. A status file with no valid `recent_ids=` line (such as one without
the line at all) protects only its `id=`.

The receiver exists only while the car session is live. Without it, `disconnect_phone` and
`forget_phone` answer `no_receiver` (`forget_phone` also needs Bluetooth to be up), and a
disconnect hold ends with the car session. Symlinked or oversized (over 8 KiB) request files
are ignored without a status change. The priority list is always `/persist/phone_priority.txt`.
