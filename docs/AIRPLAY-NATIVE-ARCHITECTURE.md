# Native AirPlay mirroring: architecture decision

Status: accepted direction, implementation incomplete; offline only.
Decision date: 2026-11-25.
Supersedes UxPlay/GStreamer as the preferred production architecture;
keep the existing RTP/IPC implementation as an optional interoperability
reference, not a runtime dependency.

## Goal and constraints

Receive unprotected iPhone screen mirroring, forward the encoded H.264
picture stream to the existing CatPlay car-facing transport without local
decode/re-encode, and deliver audio via the existing audio pipeline when
supported. No GStreamer, FFmpeg, GLib, extra daemon or RTP repacketization
in the preferred runtime path. Do not claim DRM-protected playback.
V851SE memory, CPU, binary size and thermal overhead matter; no measured
resource numbers yet. AirPlay is an explicit parked-only third display
source, never an iPhone CarPlay stream impersonator.

## Alternatives and component reuse

| Candidate | Assessment | Decision |
| --- | --- | --- |
| UxPlay (pinned 48f5ce47c9ef694afccfac907c9e8828329657fe) + GStreamer | Working upstream approach; unnecessary renderer dependencies and packetization for our use | Interoperability baseline |
| libuxplay | Headless callback fork, no GStreamer build option, GLib remains; primarily Windows-tested | Backup option, validate Linux ARM and licence before adopting |
| rust-airplay 0.3.2 | Pluggable receiver, GPL-3.0; duplicates existing CatPlay infrastructure | Study interoperability and boundaries, not wholesale dependency |
| shairplay-rust 0.13.0 | Receiver, experimental screen mirroring; FairPlay provenance needs review | Compare protocol support |
| cidermill-airplay 0.2.4 | Modular protocol state machines; GPL-3.0, lacks FairPlay | Evaluate isolated state-machine reuse if licensing allows |
| rairplay 1.0.0 | Custom playback backend; Axum/Tower and bundled C component | Compare behavior; avoid duplicate runtime |
| h264-reader 0.8.0 | Dedicated H.264 parser; may reduce handwritten header parsing | Evaluate feature footprint, allocation behavior, malformed-stream robustness and license |
| rubato | Sample-rate conversion | Only adopt if negotiated audio rates require it; benchmark first |

These are screening results, not an audited dependency approval or an
assertion that any external receiver works with current iOS on this device.
No new dependencies selected yet. Do not copy GPL code into a project with
unconfirmed licence compatibility. Confirm CatPlay's actual licensing
and dependency obligations before introducing third-party source.

References (candidate versions above reflect prior-art screening):
- https://github.com/FDH2/UxPlay
- https://github.com/jerjjj/libuxplay
- https://docs.rs/rust-airplay/0.3.2/rust_airplay/
- https://github.com/metaneutrons/shairplay-rust
- https://docs.rs/cidermill-airplay/0.2.4/cidermill_airplay/
- https://docs.rs/crate/rairplay/1.0.0
- https://github.com/dholroyd/h264-reader
- https://docs.rs/rubato/

## Existing CatPlay integration map

Source audit against the runtime base 490b7a9ebc4ba6cf2bd4a2a8fb9935130ef7a960.

| Component | Existing code | What remains |
| --- | --- | --- |
| Discovery | core/catplay_bonjour; carplay/catplay_carplay/src/common/bonjour_entry.rs and features.rs | Distinct AirPlay service/profile, interface restriction and truthful capability advertisement |
| Control | carplay/catplay_carplay/src/carplay_rx/sink/receiver.rs; rtsp_frame/; rtsp_session/ | Separate receiver mode with AirPlay request/response and connection lifecycle; no relaxation of CarPlay auth |
| Pairing | core/catplay_hap; pairing/pairing_helper_rx.rs | Verify phone pairing modes, PIN policy, separate persistent trust namespace, reject downgrade |
| FairPlay session | carplay/catplay_fairplay; PairingHelperRx already routes fp-setup | Verify unprotected mirroring session compatibility; no new FairPlay implementation or protected-content bypass |
| Crypto | cipher/aes.rs derives stream key/IV; core/catplay_hap/src/aes/ctr.rs; screen/screen_frame_codec.rs | Verify wire mode, ownership of stream cipher state, header/body bounds and session reset; reuse primitives only |
| Screen framing | screen/screen_frame.rs uses 128-byte little-endian header; screen/rx/screen_rx_session.rs | Native profile must distinguish full packet type/options, config/picture/keepalive/report semantics and suspension; existing CarPlay opcode decoder cannot simply be assumed identical |
| Time | clock/media_clock.rs, timing_client.rs, media_pll.rs, rtcp_timesync.rs | Validate sender timebase and synchronized conversion; use existing clock for audio/video, not an RTP arrival-time substitute |
| Audio | carplay/catplay_audio/src/codec; c2a/catplay_c2a/src/audiov2 | Reuse negotiated codec and playback path; verify AAC/ALAC configuration, audio focus, rates and synchronization |
| Display | c2a/catplay_c2a/src/airplay_adapter.rs; proxy_rpc/overlay_manager.rs | Distinct AirPlay source, queue ownership and safe handoff; ensure actual TCP write gate and transport reset |

The upstream reference confirms avcC configuration packets and encrypted
length-prefixed AVC picture payloads inside a 128-byte mirror header
(UxPlay lib/raop_rtp_mirror.c). AirPlay and CarPlay are not interchangeable.
Do not weaken the existing receiver's encryption/pairing rules just because
the frame formats share structure.

## Architecture

    iPhone -> authenticated native AirPlay receiver/profile
           -> existing session crypto + synchronized media clock
           -> NativeVideoIngress (avcC + owned AVC picture)
           -> VideoSession (epoch/authority + bounded handoff)
           -> prepare_video -> explicit AirPlay screen owner
           -> existing car-facing transport
           -> car head unit

NativeVideoIngress uses transport-independent AccessUnit and ConfigGate.
It stages single SPS/PPS avcC, validates prefix length/configuration,
normalizes four-byte length prefixes in place, handles one/two-byte
prefixes with bounded allocation, validates picture identity, and emits
existing TimedFrame with caller-supplied synchronized Instant. No new
clock model. Other config records, codecs, in-band parameter changes and
unsupported features fail closed. Native and RTP are separate ingress
modes, but share VideoSession, HandoffQueue, authority expiry, generation
checks and transport reset outcomes.

Default queue/frame budgets are conservative proposals, not target
measurements. The existing ScreenFrameCodec accepts payloads up to 4 MiB;
the native receive path must enforce its own smaller budget before
allocation/decryption, not only after payload delivery. The new adapter
currently consumes an already-owned Vec and checks its length/capacity;
it does not yet solve upstream allocation or eliminate conversion from
BytesMut. Consider using the same owned byte storage throughout after
profiling, instead of adding a copying bridge.

## Implementation sequence and gates

1. Direct decrypted media adapter and shared bounded ownership (this commit).
2. AirPlay-specific profile/discovery and control-state model; compare the
   protocol against maintained references and add offline request fixtures.
3. Integrate with existing pairing/authentication and media transport;
   establish per-connection epoch, bounded header/body parsing before
   allocation, synchronized media timing and fail-closed disconnect.
4. Explicit source arbitration in OverlayManager, transport byte budget
   and serialized/write-side revocation. Do not reuse stale ciphertext
   or claim queue clearing guarantees the head unit is blank.
5. Audio, diagnostics, component-library evaluation, full workspace build
   and ARM size/memory/CPU profiling. Only then plan separately authorized
   parked-only real device testing.

Do not advertise or start native mirroring until authenticated connection,
vehicle eligibility, source ownership and transport revocation are actually
wired and tested. All current work is host-only.

## Native record decoder checkpoint

`MirrorDecoder` is an incremental, transport-independent decoder for the
128-byte native mirroring header. Observed H.264 packet types/options are
based on pinned UxPlay's `lib/raop_rtp_mirror.c` and `lib/byteutils.c`;
this is not a claim of complete current-iOS interoperability.

- Length and raw sender clock are little-endian. The four type/option
  bytes are checked as a tuple; HEVC and unknown variants fail closed.
- Picture length is bounded before reservation; the encrypted record is
  returned as owned bytes, never treated as authenticated plaintext.
- Configuration length has a separate cap. Header geometry is not trusted;
  decoded SPS remains authoritative for the admitted dimensions.
- Streaming reports are discarded without a payload allocation, including
  the observed large opaque trailer. No report parsing or logging.
- A suspension header terminates the stream immediately, before reading
  its body. EOF, malformed records and absolute partial-record timeout
  cannot be used to resume the same decoder.
- Each feed returns at most one record and its consumed byte count. The
  transport owner must bound input chunks, drive the idle timer, revoke
  on terminal state, and check session/transport ownership at output.
  Cipher and synchronized clock state remain the responsibility of the
  existing CatPlay authenticated connection, not the framer.
- The encrypted-picture keyframe bit is only a hint; validation remains
  on the actual H.264 slice headers after authenticated transport and
  permitted decryption.

Synthetic tests cover every split position of a picture record, coalesced
records, malicious lengths, report discard, suspension, timeout, EOF and
feeding a real encoder avcC fixture into NativeVideoIngress. No live
AirPlay receiver, pairing, decryption, discovery or screen output is
enabled by this checkpoint.

## Connection composition and existing receiver profile

`AirPlayReceiverProfile::AppleTV` already exists in
`carplay_rx/receiver_api.rs`. The receiver has an AppleTV feature and Bonjour
profile, initial setup handling, pairing helper, reverse screen connection
and screen encryption selection. Prefer extending this profile instead of
creating a parallel RTSP server. Its current feature set, legacy pairing
acceptance, unauthenticated-media options and reverse TCP peer binding
must be audited before reuse; the profile is not currently an assurance
of authenticated parked mirroring. In particular the existing screen
receiver may use arrival-time fallback when unsynchronized and ignore
clear-screen flags. Do not enable those behaviors for the parked source.

`NativeMirrorSession` now owns the record decoder, native video session and
per-connection `MirrorMedia` adapter. Only complete picture bodies are
passed to the negotiated cipher callback; configuration and reports never
advance cipher state. Missing clock synchronization, cipher or parse
failure, permission expiration, suspension and EOF terminate the entire
generation and drop the adapter. In-flight frames still require a real
transport reset. Authority is supplied by the trusted owner and checked
on each feed/take/write check; no automatic resurrection.

`ClockBoundMirrorMedia` uses the actual CatPlay `MediaClockBox` and
`NtpU64` fixed-point representation. It rejects unsynchronized clocks,
implausible sender timestamps before conversion, and excessive local skew
after conversion. No arrival-time fallback. The negotiated cipher is an
owned callback, not a new crypto implementation. The control plane must
verify the real sender's timebase and cipher mode, authenticate the peer
and bind the socket before creating this session. This checkpoint does
not wire those call sites. AES-CTR is not message authentication.
The existing cached catplay_hap library could not be independently linked
(missing thiserror_impl), so the test exercises a synthetic cipher callback,
not a real negotiated AirPlay cipher.

The expanded exact-source harness includes CatPlay's existing clock
implementation. Its unfiltered run returned 68 passing tests and one
failure in the unchanged media_pll::tests::test_drift_effect: the existing
DISABLE_PLL constant is true, while the test expects drift correction.
The clock source is unchanged from the pinned runtime base. Do not
silently enable PLL correction for the whole runtime; resolve that
separately with clock ownership and measurements. All other tests passed
in a separately recorded filtered run.

## Restricted control profile and reverse media binding

The opt-in `AirPlayReceiver::with_verified_mirror_controller` hook now
uses the existing AppleTV receiver rather than a second RTSP server. It
requires a controller pre-enrolled in a dedicated HomeKit trust store.
The real HAP PairVerify completion exposes the verified controller UUID
and public key; the helper retains those only as verified identity,
requires the pinned key in verify-only mode, rejects enrollment and
legacy MFi authentication, and exposes the identity only after the
encrypted-control transition. A detected trust revocation invalidates
the restricted policy; subsequent re-enrollment does not authorize the
same connection. Removed logging of the PairVerify shared secret and
debug representation of intermediate PairVerify state.

The restricted dispatch explicitly denies media SETUP, RECORD and
commands until the native session and actual display owner are wired.
OPTIONS is available before authentication; after verified control,
the existing /info and /fp-setup handlers are available. This is a
development hook, not an advertised/usable AirPlay endpoint. Existing
CarPlay and legacy AppleTV constructors and dispatch remain unchanged.
The H.264-only advertised feature set is provisional; discovery and
pairing order still need a real iPhone compatibility check. Dedicated
trust-store provisioning, enrollment UX, rate limiting, and revocation
notification to the eventual media owner are not yet implemented.

`MediaPeerBinding` and `ScreenReceiverSession::with_authenticated_peer`
provide the actual reverse TCP socket restriction at the existing
TcpSession::init_stream hook, checking both local and remote IP and IPv6
scope before creating the frame codec. Ports may differ. The opt-in
screen session accepts only negotiated ChaCha and explicitly removes
PreferPolySkip even when the C2A build enables that feature. IP binding
is not cryptographic identity and legacy AES-CTR is not AEAD. The
existing screen receiver still has legacy presentation/clear-screen
behavior; this hook does not by itself make it a safe parked mirror.
No runtime caller selects either new hook.

Two media wire paths need to remain distinct: the bounded native record
decoder currently models the observed legacy H.264 encrypted payload
format; the existing HAP ChaCha screen codec uses its own authenticated
header/body/tag handling. Do not pass ChaCha records to an AES-shaped
callback or turn off tag verification to make a connection succeed.
Next: adapt the authenticated decoded ScreenFrame path into native
validated ingress/ownership, before enabling any media negotiation.

Verification: real offline locked Cargo check of catplay_carplay passed
using a private target directory and the existing native toolchain.
Six exact-source control policy/address tests and all 54 standalone
media tests passed. Added three real HAP PairVerify/enrollment tests
to the existing crate; Cargo's offline test dependency resolution
failed on uncached downcast 0.11.0, so these tests were not run.
Full C2A build and live testing remain outstanding.

## Authenticated ChaCha picture admission

The separate `AuthenticatedScreenDecoder` wraps the existing
`ScreenFrameCodec::chacha`, without enabling speculative prefetch or
best-effort tag skipping. The wrapper checks the 128-byte header and
record-specific body limits before splitting a complete record, never
passes a partial picture to the cipher, and destroys its codec on
framing/authentication failure or suspension. A picture has a private
constructor and can only be returned after successful codec decryption
and the expected 16-byte tag/body structure. The actual cipher is
unchanged. Clear configuration and reports are explicitly not
authenticated pictures; suspension is fail-closed even without a body.
The initial profile accepts raw avcC only, not sample-entry format
descriptions or HEVC.

`AuthenticatedMirrorIngress` composes this decoder with the existing
clock bridge and native VideoSession. It admits one initial clear
configuration, validates actual H.264 syntax and IDR, refuses
reconfiguration within the generation, and checks synchronized sender
time rather than using arrival time. It makes a bounded owned picture
copy because a split BytesMut may retain the socket allocation. This
is a conservative memory-ownership decision; no zero-copy claim.
It exposes explicit pending/configured/queued/dropped/ignored events,
a maximum read-buffer size, independent timer, authority update,
EOF, and in-flight write/release checks. The 512 KiB wire picture
budget and 500 ms partial deadline are provisional. The transport
owner must cap reads before allocation, drain complete records,
bind control and reverse socket, supply real authority, and close/reset
on terminal state. No caller yet does this in the live receiver.
Clear configuration has no AEAD guarantee; its codec syntax is
bounded/validated, but that is not cryptographic authentication.

Actual locked offline Cargo check of catplay_carplay and
catplay_c2a --no-default-features passed using the private build target.
Default-feature C2A resolution requires an uncached jemalloc crate.
The new four real-cipher tests cover record splitting, round-trip,
AAD/body/tag tampering, replay and length/suspension handling; they
have not run due to the earlier offline dev-dependency limitation.
Existing standalone media (54), control (6), Python (52) suites pass.
The default CarPlay codec and existing receiver dispatch are unchanged.

Next: implement the actual reverse TCP socket owner with bounded reads,
idle timer and teardown, select it from the restricted AppleTV receiver
after verified control, and bridge to explicit screen arbitration and
transport-level revocation. No media SETUP enablement before ownership
and write-side revocation are proven.

## Reverse TCP owner checkpoint

`MediaSocket` owns one accepted nonblocking TCP socket and a fixed
16 KiB scratch allocation, caps each read to the remaining logical
buffer budget, and shuts down on EOF, budget failure, I/O error or
drop. `AuthenticatedMirrorSocket` verifies the accepted local/peer
addresses against the control-derived binding and owns this socket,
the authenticated decoder/admission session and incremental buffer.
It checks the session's expiry before reading, processes at most one
record and one bounded read per poll, and destroys the connection
and admission state on terminal failures. Clean EOF also revokes.
The logical read buffer length is bounded; BytesMut capacity may
grow geometrically. This is not a measured absolute heap limit.

The caller must drive poll (including during idle intervals, proposed
10 ms cadence) on the serialized owner loop with fresh monotonic
timestamps. There is no autonomous listener, timer task or current
RTSP SETUP call site. Address binding is not peer cryptographic
authentication. A terminal TransportResetRequired must still be
consumed by the car-facing owner; merely dropping the input socket
does not clear the remote display or retract serialized output.

Actual C2A offline no-default-features Cargo check passed. Three
additional loopback TCP reader tests pass in the standalone suite
(57 media tests total). Three complete socket-owner tests are added,
including a real ChaCha-encrypted H.264 fixture and idle expiry after
handoff. The isolated real-library Cargo harness bypasses missing
development dependencies but bounded attempts timed out compiling
native dependencies, including fdk-aac-sys; these three owner tests
are not yet executed. The partial build is preserved in the private
target directory. Reproduce with experiments/airplay/test-real-codec.sh
socket_tests using the existing native-host toolchain environment.

Next: finish the real-codec harness, wire a single bounded socket
owner into restricted RTSP setup with a real scheduling timer,
then enforce source arbitration and actual write-side revocation.

## Exclusive car-facing TCP write boundary

`ScreenWireWriter` owns a dedicated, nonblocking car-facing TCP
connection. It permits one serialized batch at a time, caps its
allocation at 2 MiB and makes at most one 16 KiB write syscall per
poll. A supplied owner callback validates the exact epoch/PTS and
fresh monotonic time immediately before each write. Any failed check,
bad identity, invalid batch or I/O error closes the socket and
discards the remaining ciphertext. A completed batch reports its
identity, not a remote presentation acknowledgment.

`AuthenticatedMirrorBridge` exclusively owns the input socket, output
writer and fresh car-facing negotiated ScreenFrameCodec. It first polls
input/authority, validates the current in-flight picture, uses the
actual prepare_video and ScreenFrame configuration/video serializers,
and checks ownership again after serialization and at each write.
Only the first picture batch includes configuration; the authenticated
input path does not permit mid-generation reconfiguration. It releases
the source frame only on the final accepted TCP write. EOF,
unsynchronized clock, capability rejection or terminal source status
closes both sockets and discards codec state. Bounded output
serialization copies ciphertext into a single batch; it is not a
zero-copy or measured latency claim.

No active CarPlay socket/cipher may be cloned or borrowed for this
bridge. The actual display arbiter must first negotiate and transfer a
fresh exclusive transport, schedule this bridge while idle, supply
trusted parked/focus evidence, and reestablish the normal display
transport before another source takes over. TCP shutdown cannot recall
bytes already accepted by the kernel or prove head-unit blanking.
Keepalive handling and actual RTSP SETUP and transport arbitration are
still outstanding. The standalone writer and bridge do not enable any
live mirroring path.

Four loopback writer tests pass, including rejection before first write,
revocation after a partial write (only the bytes already written are
observed by the peer), exact completion identity and stale/double batch
rejection. Standalone media suite now passes 61 tests. Actual C2A
no-default-features Cargo check passes. A real two-socket encrypted
bridge test was added to the isolated harness. Native dependency
compilation and the test-target check hit their bounded time limits;
the four complete socket/bridge tests remain unexecuted. Do not claim
end-to-end runtime validation.

## Display reservation and actual linked codec validation

The display ownership state machine now runs through OverlayManager and
CarManager: Normal -> DrainingNormal -> AwaitingMirror -> Mirroring ->
RestoreRequired. Reservation requires fresh eligible authority and an
unused generation. The CarManager reservation hook rejects pending
normal setup or queued/in-flight transactions and schedules dropping
the old screen guard and draining the existing RTSP TEARDOWN queue.
The existing transmitter teardown task closes the old TCP transport,
sends TEARDOWN and awaits its response. Only successful completion
advances the matching reservation. Any stale or conflicting setup
completion, expiry, loss of screen mode, HID interaction, explicit
revocation or force-keyframe request fails closed. While reserved,
normal setup is fenced and legacy frames are discarded/acknowledged;
the overlay loop polls the exclusive bridge on a proposed 10 ms
cadence without waiting for a legacy video sink. Returning to normal
requires a matching explicit remote restoration/reset acknowledgment.
The fixed authority freshness is 250 ms; an in-flight negotiation
requires independently refreshed trusted evidence.

This is still opt-in: no production caller constructs a fresh exclusive
car transport or invokes the reservation. Restricted RTSP media SETUP
remains disabled. The timer is cooperative within CarManager's event
loop, not a measured or hard real-time scheduling guarantee. Local TCP
shutdown and teardown response are not evidence of safe head-unit
blanking. Trusted parked/focus data and actual remote restoration
still need implementation/validation.

The prior native build blocker was resolved by running one uninterrupted
bounded build in the private target. The actual linked CatPlay harness
now passes 74 tests, including four real encrypted TCP socket/bridge
tests, real ciphertext header/body/tag corruption and replay rejection,
four new display-state tests, and existing adapter/regression tests.
The actual C2A no-default-features Cargo check passes with the new
CarManager reservation and overlay hooks. The separate crate-level HAP
pairing tests remain unexecuted because of the missing dev dependencies.
No new dependencies or target/hardware changes.

Next: negotiate a fresh exclusive car stream through the existing RTSP
transmitter transaction machinery, connect the restricted verified
AppleTV receiver's SETUP to a bounded reverse socket accept and trusted
authority provider, and prove safe restoration before enabling a live
endpoint.

## Transmitter-negotiated exclusive main-screen lease

The existing transmitter now exposes an opt-in exclusive screen SETUP
operation. It first drains normal teardown, refuses an existing main
screen or exclusive reservation, requires a configured cipher and
synchronized clock, negotiates the actual display UUID/stream ID using
the existing RTSP client, validates the response, and connects with a
bounded TCP timeout. The returned transport contains the sole writer
socket, new stream codec, negotiated clock and non-cloneable lease.
No independent ScreenTransmitSession is started. The transmitter
retains a shutdown-only duplicate descriptor to revoke the connection
if its control session is destroyed. Lease drop shuts down the socket
before marking it released. Ordinary main-screen SETUP conflicts with
a retained exclusive reservation. An uncertain exclusive SETUP keeps
its reservation until the existing teardown drain acknowledges RTSP
TEARDOWN. The teardown future is stored across cancelled polls; errors
are sticky rather than silently releasing the reservation.

AuthenticatedMirrorBridge::from_transport takes the negotiated lease
and closes its writer before dropping it on revocation. A shutdown-only
duplicate descriptor is not a second writer. No live reservation or
SETUP caller is enabled yet; CarManager still needs to schedule this
transaction, accept only its matching generation, and coordinate
remote restoration. No claim that socket close proves blanking.

Actual C2A no-default-features locked offline check passed. Linked
real-codec harness: 76/76 passed, including two new loopback lease
tests (release and transmitter destruction). These tests exercise
actual shutdown and reservation ownership, not a simulated RTSP
peer; SETUP/TEARDOWN cancellation and response paths are compile-
checked but not exercised with a live peer. No new runtime dependency.

## CarManager exclusive negotiation transaction

CarManager now owns the admitted authenticated source throughout
reservation, normal RTSP drain, exclusive SETUP, and activation.
The reservation requires an idle transaction queue, matching epoch,
live source and screen mode. The pending source is checked for
expiry but does not ingest media until the exclusive output exists.
Authority refresh updates both the reservation and pending source.
The successful matching SETUP result transfers the unique negotiated
lease into AuthenticatedMirrorBridge; revoked or expired generations
discard late results and close the lease. After revocation, a separate
queued RTSP drain must complete before the owner can acknowledge
safe remote restoration for that epoch. Neither a successful SETUP
nor a teardown acknowledgment alone establishes trusted parking
or remote display clearing.

This integrates the opt-in transaction hooks, not a production
caller. A queued or already dispatched RTSP SETUP can still finish
after revocation; its result cannot activate and is torn down.
Cooperative timer scheduling and all RTSP paths still need mock-peer
and target validation. Restricted verified receiver SETUP, source
creation and trusted authority/restoration evidence remain absent.
The real-codec linked suite passes 77/77 including expiry-only
negotiation polling; C2A locked offline no-default-features check
passes. CarManager transaction itself is compile-checked, not
exercised against a peer. No new dependencies or hardware actions.
Native dashboard and web source convergence are separate owner
branches; do not merge unreviewed AirPlay work into them.

## Restricted receiver and bounded local owner admission

A separately constructed AppleTV receiver can now opt into one
`VerifiedMirrorOffer` handoff. The ordinary receiver constructor
and earlier verify-only control constructor still cannot negotiate
media. The explicit offer path requires the actual encrypted
PairVerify identity and pins the exact verified key, not a later
lookup. Restricted initial SETUP accepts NTP timing and mirror
session metadata only, rejects legacy media keys/updates and
does not initialize the CarPlay sink. A second SETUP allows one
nonzero-ID main screen; it creates one ephemeral TCP listener
on the concrete control interface. The one-shot offer owns the
listener, has a two-second absolute accept deadline, checks the
exact bound local and peer IP/scope and admits at most one socket.
The verified transport is opaque and single-use. Control TEARDOWN,
EOF, drop or observed pairing removal/replacement invalidates a
shared liveness capability. Media polling, taking and the actual
writer boundary recheck that capability. The restricted branch
does not send audio, legacy media or commands to the existing sink.

CarManager can explicitly attach a small, single-producer local
`MirrorOwnerPort` before starting its worker. Admission consumes
the verified transport and a trusted local authority reader,
checks the live generation and negotiates the existing exclusive
screen transaction. The channel is bounded; restoration requests
require the matching completed RTSP cleanup and independent
safe-display evidence. `AuthorityPublisher` publishes actual
observation timestamps, not heartbeats, with a fixed 250 ms
freshness limit. Denial, unknown, expiry, future/regressed data,
wrong generation or provider drop is terminal. The shared feed
is checked independently of the owner's poll at the actual
write boundary. A denial cannot be overwritten by a subsequent
eligible update before the owner observes it. The publisher's
revoke method is independent of request-queue backpressure.

Validation: the isolated linked CatPlay harness passes 88/88,
including signed real PairVerify, real restricted SETUP handler
dispatch, one reverse TCP accept, duplicate SETUP rejection and
TEARDOWN revocation, exact endpoint binding and pairing replacement,
authority feed and bounded request tests. Standalone media tests
69/69; locked offline C2A no-default-features check passes.
PairVerify test exercises the real signed handshake and encryption
transition signal, not the encrypted control wire framing. The
actual car SETUP/TEARDOWN peer and full CarManager event loop still
need independent mock-peer and device validation. No new runtime
dependencies or hardware changes.

Offline ISSUE198 scope is ready for independent review and source
convergence. Runtime activation is intentionally absent: the
existing production gadget creates no owner port or restricted
listener. A verified source of parked state, explicit focus,
remote safe-display restoration and accurate negotiated receiver
features must be established before enabling it. NTP timing
freshness/authenticity, clear configuration provenance, actual
iOS protocol compatibility, audio forwarding/A-V synchronization,
discovery, and measured timer/latency/target behavior remain
follow-on work. Do not infer parking from an IP, user setting,
connection, CarPlay screen mode or limited-UI hint. No advertising,
device deployment, firmware repin or external publication.

## ISSUE245 restricted clock and AVC configuration provenance

The restricted receiver now selects an opt-in timing client. Exact
response framing, current outstanding probe timestamp, bounded
250 ms round trip, nonnegative remote processing duration and
single-use response acceptance apply during both burst and steady
state. Invalid packets do not refresh liveness. An initialized
clock expires after three seconds without accepted responses;
an observed timing discontinuity above 100 ms or an expired
probe series is terminal. Legacy CarPlay timing is unchanged.
This establishes request correlation and freshness, not
cryptographic authenticity of UDP timing.

Verified transport admission treats clear avcC as an untrusted
hint until the first authenticated AVC picture begins with byte-
identical SPS and PPS under fixed four-byte length framing.
The matching sets are stripped only after validation; normal
native admission must accept an IDR before emitting output.
No configuration or picture can be emitted from a clear record
alone. Missing/mismatched sets or a second configuration record
terminate the generation. The restricted clock must remain
synchronized once used, including idle and write checks.
This is deliberately narrower than generic iOS mirroring:
a sender that never repeats SPS/PPS in authenticated media
will not be admitted. Real iOS compatibility and timing
authentication remain unresolved.

Offline verification: 93 linked tests, 69 standalone tests,
locked offline C2A check. New tests cover unsolicited/replayed/
superseded timing responses, malformed response framing, reversed
service time, late probes, stale/discontinuous clocks, and
actual ChaCha pictures with matching/missing/altered SPS/PPS.
Car RTSP transaction peer tests remain outstanding.

## ISSUE245 car-side RTSP transaction verification

The real CatPlay RTSP receiver and transmitter codecs now exercise
the exclusive negotiation over private loopback TCP, using a mock
head-unit callback with explicitly controlled responses. Tests cover
real stream SETUP payloads, normal/exclusive writer conflict,
socket EOF before TEARDOWN, exact display UUID and stream type,
cancellation after TEARDOWN is transmitted (resumes one request),
cancellation during SETUP with a late response (explicit cleanup),
and invalid SETUP response followed by failed TEARDOWN (sticky
reservation; no blind retry).

This revealed a functional blocker in the old exclusive sender:
the transmitter's real TimingServer clock deliberately has no
remote synchronization. Its local sender timestamp domain is
valid. Exclusive negotiation and output serialization no longer
require this clock to report remote synchronization, whereas
incoming mirror PTS still require a synchronized fresh source
clock. The actual ciphertext bridge fixture now uses a real
TimingServer clock, not an always-synchronized output mock.

Linked suite 96/96 and C2A locked offline no-default-features
check passed. The tests exercise actual RTSP framing, socket
lifecycle and response correlation on loopback, not a real car
or the complete CarManager event loop. No hardware interaction,
discovery or live activation. Independent review of the earlier
published ISSUE198 revision remains pending; follow-on commits
are held locally until the reviewed boundary can advance.

## ISSUE246 native audio ingress and timestamp-preserving handoff

The native audio adapter uses the existing CatPlay ChaCha RTP
decoder. It accepts explicitly negotiated matching 44.1/48 kHz
stereo signed PCM, explicit byte order, a distinct stream key
and a trusted RTP-to-source-clock anchor. Replay/nonmonotonic
nonce, sequence/sample discontinuity, unexpected SSRC/type,
unsupported format, AEAD failure, clock loss or authority
revocation terminates the generation. Timestamp/SSRC and
payload are authenticated by the existing codec; sequence/type
are consistency checks, not authenticated fields. RTP sample
clock wrap is handled with a cumulative integer sample count,
without per-packet rounding drift. PTS mapping uses the same
source clock as video and checks mapped time against the
anchored timeline. No resampling or compressed audio decoding.

The handoff has at most eight blocks, up to 100 ms of sample
storage (at 48 kHz stereo signed 16-bit, at most 19,200 bytes
of retained PCM), configurable tighter bounds and a due-time
callback. Expiry, overflow or failed delivery discards all
queued PCM; authority is checked again immediately before
the synchronous callback. Any downstream wire transport must
independently enforce revocation and teardown. No automatic
resumption or arrival-time anchor fallback.

The existing car-facing RtpRecorder generates its own sample
counter and pacer, while PcmProxy transfers a PCM ring without
the original PTS. Simply attaching that proxy does not prove
A/V synchronization. Next integrate an explicit timestamp/
pacing boundary and exclusive audio lease with real output
tests, then restricted audio SETUP/anchor negotiation. The
current native ingress is not wired into a runtime receiver
or an output recorder, and endpoint/anchor provenance must
be established by the control owner. No new runtime
dependencies; real linked suite 101/101, standalone 72/72,
C2A locked offline no-default-features check passed.

## ISSUE246 timestamp-aware native UDP output

The new restricted PCM output adopts a fresh exclusive connected
UDP socket with concrete control IP/scope and exact negotiated
peer port. The owner supplies a car sample-time/monotonic PTS
anchor, distinct negotiated cipher and matching stereo format.
Each due block is converted to big-endian PCM (matching the
existing CatPlay PCM encoder) and encrypted by the actual
CatPlay ChaCha RTP codec. One MTU-bounded datagram, no internal
send queue. Cumulative sample counter and exact PTS continuity
prevent silent retimestamping; a gap, oversize, expired block or
failed send terminates the generation. Authority is rechecked
immediately before the nonblocking send.

NativeAudioBridge owns the connected input and output together.
Each poll delivers at most one due block and accepts at most one
datagram. One extra receive byte detects over-limit truncation.
Both halves must share the same actual authority capability,
generation and PCM format. Either failure closes both sockets
and discards retained data. No detached task or deferred writer.
Already transmitted UDP data cannot be recalled.

Actual loopback ciphertext test passes phone RTP through
authenticated PCM ingress, shared monotonic timeline and the
new car-facing ciphertext output. Tests also verify wrap,
PCM endian, discontinuity rejection and revocation. Full linked
suite 105/105, standalone 73/73, locked offline C2A check passes.
This is not yet an RTSP-negotiated audio lease. Existing car
RTCP handler does not implement an audio clock anchor; sample
time fields are presently unused. Next establish the actual
negotiated source/car anchors, exclusive stream reservation,
control disconnect propagation and audio TEARDOWN before any
runtime wiring. Neither timing alignment nor audible A/V sync
has been measured on hardware. No advertising, live activation,
hardware interaction or new runtime dependency.

## ISSUE246 exclusive negotiated car PCM output

The transmitter has an explicit restricted MainAudio PCM
SETUP/TEARDOWN reservation. Only negotiated ChaCha stereo
44.1/48 kHz, one-way media, bounded 32–100 ms latency, concrete
control endpoints, exact response stream ID/type and nonzero
data/control ports are accepted. No redundant/high-accuracy
timestamp extensions are selected. MainAudio/MainHighAudio
normal setup is excluded while the reservation exists.
An uncertain SETUP reserves the slot until TEARDOWN succeeds;
a cancelled drain reuses its pending request. Failed teardown
remains sticky. Neither setup nor an acknowledged teardown
proves playback or a cleared remote audio buffer.

ExclusiveAudioLease shares one owner of both UDP sockets and
the cipher with the transmitter, with no duplicate writable
FD. Lease or transmitter drop closes both sockets and cipher;
RTSP queue closure is checked at each send. The leased native
output requires an explicit sample-domain anchor and checks
fresh authority immediately before the nonblocking syscall.
The car's raw SETUP sample-time/timestamp fields are preserved
as metadata, not treated as verified anchors.

Real loopback RTSP and encrypted UDP tests cover accepted
negotiation, ciphertext PCM/sample timestamp, exclusive
conflict, revoke then exact MainAudio TEARDOWN, wrong stream ID
cleanup, late SETUP response and cancelled drain resumption.
108/108 linked tests, 73/73 standalone, locked offline C2A
check passed. No new runtime dependency. The mock supplies an
explicit synthetic anchor; real car/phone timing semantics,
restricted receiver audio negotiation and integrated A/V owner
lifecycle remain outstanding. No device, advertising or live
activation. Follow-on work remains locally committed while the
published ISSUE198 review boundary is pending.

## ISSUE246 verified receiver-side audio offer

A separate opt-in one-shot MainAudio offer is available only
alongside verified mirror control, after screen SETUP. It
requires a distinct nonzero stream ID, explicit concrete
remote data/control ports, matching 44.1/48 kHz stereo PCM,
one-way media, 32–100 ms latency, and no legacy or extended
audio features. Both UDP sockets bind the control interface
and connect the exact negotiated ports. The offer expires
after two seconds and carries the same pinned controller
trust and receiver clock as video. No automatic discovery
or default receiver callsite is added.

The bridge can consume this opaque transport together with a
negotiated car output, explicit trusted audio anchor and SSRC.
It retains both sockets, checks the shared control trust on
poll and immediately before sending PCM, and revokes the
whole audio path on failure. Teardown invalidates the control
trust for video and audio. The source anchor is still an
explicit caller obligation; neither undocumented RTCP data
nor arrival time is accepted as proof. Actual iOS senders may
not provide the required data port or supported PCM profile.

The signed PairVerify/RTSP fixture tests video-first admission,
stream-ID collision rejection, missing-port rejection, exact
peer binding, single-use offers and shared control revocation.
109/109 linked tests, 73/73 standalone, and locked offline C2A
check pass. No real iOS, vehicle timing, integrated A/V owner
or hardware activation is proven.

## ISSUE246 A/V owner identity and anchor evidence (2026-11-25)

Prior art confirms that realtime RAOP audio uses a separate
RTP-to-NTP mapping, not the video timestamp itself:

- https://openairplay.github.io/airplay-spec/audio/rtp_streams.html
  (unofficial protocol documentation; realtime sync datagrams).
- UxPlay exact cached source 48f5ce47c9ef694afccfac907c9e8828329657fe,
  lib/raop_rtp.c around lines 504–535: parses RTP/NTP sync
  fields from a control datagram. Later code has an arrival-based
  approximation for initial AAC sync. Neither supplies authenticated
  timestamp-anchor provenance in our restricted profile.
- https://emanuelecozzi.net/docs/airplay2/rtp/ describes encrypted
  data RTP with timestamp/SSRC AAD, not authentication of the
  separate realtime sync datagram.
- https://github.com/music-assistant/airplay-cli/blob/main/DESIGN.md
  distinguishes realtime type 96 from buffered type 103 and
  SETRATEANCHORTIME. Buffered/PTP negotiation is not implemented.
- Local CatPlay has sample_time/timestamp/timestamp_raw_ns
  plist fields but no consuming anchor implementation; existing
  RTCP handler ignores payloads. Actual car timing semantics and
  the exact iOS stream/profile/port negotiation remain unverified.

Do not infer an authenticated anchor from the UDP packet's source
address, arrival time, or raw control payload. No anchor producer
has been added. For actual compatibility, distinguish correlation
and timing-quality evidence from cryptographic authentication;
decide an explicit trust policy only after protocol evidence.
Our restricted PCM offer and sample timestamp assumptions are
not yet demonstrated to interoperate with an iPhone or car.

A verified audio companion can now be attached to the existing
screen bridge only with both exclusive negotiated car leases,
the exact same control-session capability (not merely the
controller UUID), the same actual authority feed (not merely
the epoch), and live owners. Audio is optional until attachment;
an attempted invalid attachment fails closed, not silent fallback.
Each bridge poll checks both owners before screen output, then
runs bounded audio polling after video. Either error or video
EOF revokes both, including audio lease; the existing screen
owner's cleanup drains released stream reservations. A media
write already accepted by the kernel cannot be retracted.
No production attachment callsite is added. Positive integrated
A/V lifecycle with verified anchors remains to be tested.
The linked tests check shared control identity and denial of
unverified audio even at the matching epoch, with both video
sockets closed on denial. 110/110 linked tests; no new dependency.

## ISSUE246 combined A/V lifecycle fixture

A positive integration test combines real signed PairVerify,
restricted receiver SETUP, correlated UDP timing probes and
actual car-side RTSP SETUP of both exclusive leases. It attaches
the companion audio bridge under the same authority and exact
control identity, sends authenticated H.264 (including matching
parameter sets) and encrypted stereo PCM on their separate
media transports at a shared synthetic sender timestamp, and
decodes both resulting car ciphertext streams. Controller
TEARDOWN then closes both screen TCP endpoints and releases
both exclusive reservations; the mock car acknowledges each
RTSP TEARDOWN. The fixture uses the CatPlay timing epoch
convention, explicit synthetic source/car sample anchors and
real local monotonic clock conversion. The timestamp mapping
helper bounds both remote and local skew to 100 ms and
requires live verified control and synchronized timing; it
does not establish source timestamp authenticity.

111/111 linked tests and locked offline C2A check passed.
This is a positive combined source/bridge/lease lifecycle,
not the complete CarManager audio admission transaction,
actual iOS interoperability, measured lip sync, or a verified
real-world clock-anchor producer. Live activation remains off.

## ISSUE246 serialized CarManager A/V admission

The bounded local owner admission can carry an optional
verified audio transport and explicitly established source/car
sample anchors. Admission requires an exact shared control
session, fresh authority, valid source clock mapping and no
connected normal CarPlay phone. The existing display reservation
and normal teardown precede a single transmitter-queue A/V
SETUP transaction; neither lease is transferred until both
requested transports have succeeded. The cancellation latch
is dropped on pending-source removal, and checks control
liveness and authority at dispatch, after drains, before/after
each SETUP and before attaching sockets. Late or partial
results drop leases; uncertain reservations persist until the
existing cleanup transaction drains them. A connected normal
phone revokes the pending/active mirror. No default activation
or evidence provider is installed.

The combined real loopback fixture exercises the new
all-or-nothing transmitter transaction. Three new real RTSP
regressions cover denied dispatch, revocation during screen
SETUP (no audio SETUP sent), and revocation during audio SETUP
(both reservations released via acknowledged teardown). 114/114
linked tests and locked offline C2A compile pass. The full
CarManager event loop has not been exercised by these fixtures.
Anchor authenticity, actual iOS negotiation, vehicle-state
authority and physical display/audio restoration remain
unproven; no deployment or firmware repin.

## ISSUE246 owner-port loss and manager cancellation

Bind each admission's shared authority generation to the
non-clonable local port's lifetime. Every authority read and
publication rejects a dead port, even if the evidence
publisher is still alive and fresh. A failed queue attempt
may retry on the same port, never transfer an existing grant
to another port. This makes port loss independent of the
bounded command queue and denies the actual setup and write
guards. Manager drop and direct normal-phone connection
explicitly revoke the mirror; an overlay-initiated restoration
phase drops the pending source before evaluating any late
SETUP completion. The transmitter's closed watcher checks
the cached error before waiting for another change.

Two standalone authority tests and a signed PairVerify /
owner-port queue test cover owner loss with a still-live
publisher, competing port identities and the dispatch fence.
117/117 linked tests, 75/75 standalone and locked offline C2A
compile passed. Full C2A library test build preflight timed
out compiling dependencies; the complete CarManager event
loop and the cached-close fix have not been independently
exercised. No Bluetooth, hardware, discovery or live media
was activated. Real timing-anchor and vehicle authority
evidence remain separate blockers.

### Transmitter shutdown regression

Actual loopback transmitter proxy shutdown previously panicked
on the expected Tokio JoinError::Cancelled, before a late
subscriber could inspect its closed notification. Treat the
expected cancellation as normal shutdown; log unexpected task
failure. The real proxy test now shuts down its worker and
checks that two subsequent closed() calls immediately return
the cached disconnect error. 118/118 linked tests pass.
The full CarManager event-loop test remains outstanding.

## ISSUE247 restricted capability profile and session slot

The verify-only receiver now has a small explicit feature
allowlist, independent of the legacy AppleTV/CarPlay profile.
Without a configured screen offer it claims only HK encrypted
control; screen offers add screen mirroring, and explicit
experimental audio offers add only audio and PCM. The offline
Bonjour descriptor and authenticated /info (including
txtAirPlay) share these flags, canonical MAC identity and
model. No FairPlay, legacy unencrypted audio, HEVC, password
enrollment, CarPlay, HID or keepalive claims. Restricted info
does not invoke legacy sink initialization/info hooks; optional
audio metadata is only one-way 44.1/48 kHz stereo MainAudio
Default/Media. No fabricated display geometry or latencies.
FairPlay setup is rejected, RECORD requires an admitted screen,
and closed control cannot negotiate again.

One restricted session slot is shared by all receivers using
the same AirPlayServerShared instance. Acquisition occurs at
verified initial SETUP. The control trust retains the reservation
until all outstanding capabilities are dropped, including after
TEARDOWN revokes them; a second session cannot claim it early.
This slot is separate from the normal phone lock; CarManager
still controls phone precedence. No cross-process coordination
or new listener is introduced.

Signed PairVerify fixtures check exact feature/status and
TXT/structured info consistency for video and optional PCM,
legacy hook exclusion, FairPlay rejection, RECORD ordering,
contention and slot release after media drop. 120/120 linked
tests and locked offline C2A compile pass. Descriptor values
(including the inherited AppleTV model) are an interoperability
hypothesis, not verified iOS discovery behavior. No service
registration, live advertisement or hardware activation.
Actual encrypted control-wire fixture, iOS selection/negotiation
and vehicle authority remain outstanding.

### Restricted encrypted RTSP boundary

Real loopback TCP receiver tests now drive signed PairVerify M1–M4,
then authenticated control framing using the negotiated secret,
fragmented encrypted info, initial SETUP, screen SETUP and RECORD.
Unpaired SETUP cannot yield an offer even if the client later pairs.
EOF and a deliberately corrupted control ciphertext revoke existing
media trust. The restricted receiver decodes at most one plaintext
RTSP frame before encryption and rejects a transition with trailing
buffered plaintext, preventing batched or partially parsed requests
from crossing the authentication boundary. Legacy receiver batching
remains unchanged. Restricted receiver-level request/response logging
and tracing are suppressed; this is not an exhaustive audit of lower
layer logging.

124/124 linked tests and locked offline C2A compile pass. This is an
actual CatPlay control-wire fixture with synthetic enrolled identities,
not evidence of compatibility with an iPhone or of safe live media.
No advertised service, real devices, or deployment.

### ISSUE246 negotiated PCM and anchor admission hardening

The exclusive audio transport now exposes immutable negotiated
format/response metadata and a consuming lease extraction. Its
write boundary requires a fixed RTP v2 MainAudio header without
padding, extensions or CSRCs, bounded stereo PCM payload and
adequate buffer size. Aliased remote data/control ports are denied.
Poisoned mutex cleanup still drops the socket and cipher owner;
no claim of cryptographic memory zeroization.

Both audio output constructors reject anchors outside the bounded
age window. The bridge checks initial source/car anchor agreement
before attachment, using the same 1 ns tolerance as its existing
per-block timeline check. CarManager checks the correspondence
before reserving display ownership. This deliberately rejects
a changed clock mapping rather than silently retiming audio;
real-world anchor production and any justified clock adjustment
policy remain outstanding.

127/127 linked tests and locked offline C2A compile passed.
New regressions cover mismatched anchors before media, malformed
RTP header rejection with acknowledged lease cleanup, and aliased
negotiated ports. No hardware or live activation. Full manager
event-loop validation remains outstanding.

### ISSUE246 exact car-side control identity

Both exclusive car media leases must originate from the same
live RTSP client capability (shared control handle identity,
not merely matching addresses or format). The screen lease
tracks control liveness and transmitter-side release. Optional
audio attachment is allowed only before the first bridge poll.
Each screen write checks its lease and the companion lease's
session identity; each audio write checks screen lease liveness
as well as its existing own-control and authority guards.
This is a point-of-use check, not an atomic remote revocation
guarantee across a network syscall. No late audio attachment
or silent downgrade to video-only is permitted.

128/128 linked tests and locked offline C2A compile passed.
Positive combined A/V transfer and separate live car RTSP
sessions demonstrate same-session acceptance and mismatch
denial; transmitter drop invalidates its screen lease. Actual
sample anchors, real iOS interoperability, physical restoration
and full CarManager event-loop evidence remain outstanding.

### ISSUE271 manager-level offline transaction regressions

The C2A lib test suite now includes a real CarManager, actual
AirPlayTransmitterProxy worker and loopback mock head-unit RTSP
connection. The source uses signed in-memory PairVerify and
negotiated single-use media transport. Three tests exercise
admission, normal-drain completion, exclusive SETUP, installation,
revocation, late SETUP response rejection, exact screen teardown,
socket EOF and explicit restoration acknowledgement. Normal phone
arrival via the actual on_peer_connected method cancels a queued
exclusive SETUP before dispatch.

These fixtures explicitly initialize synthetic post-RECORD car
modes and start from an empty normal screen reservation. They
drive actual manager reconciliation and its serialized transaction
queue, polling only the relevant transaction wake sources rather
than the full sleep selector, because the production overlay
policy can register a real Bluetooth pairing agent. Initial
admission is primed through the owner queue before normal screen
SETUP is scheduled. Tests do not establish safe physical display
restoration, real iOS negotiation, actual audio anchor provenance,
or behavior with an already-active normal screen. The sole new
dev dependency is the existing workspace catplay_tokio crate.
No runtime logic or production dependencies changed.

Two further manager regressions start with an actually negotiated
normal screen, using normal modes assertion and SETUP. Admission is
processed by ordinary manager reconciliation. The mock head unit
observes the normal TCP stream close before acknowledging its
TEARDOWN; exclusive SETUP cannot dispatch until that acknowledgement.
After mirror revocation and teardown, explicit restoration proof
is required before a fresh normal SETUP. Revocation while the
normal teardown is outstanding prevents any mirror SETUP; a
wrong-epoch restoration acknowledgement is rejected. All five
manager transaction tests pass. These are loopback protocol and
socket observations, not proof of physical display clearing or
vehicle state. The test scheduler still deliberately excludes
production Bluetooth policy polling; no runtime changes.

### ISSUE309 (implementation portion of ISSUE281): post-SETUP audio anchor gate

Audio admission no longer accepts a car sample anchor before the
car stream exists. The trusted local provider receives exactly one
request after both exclusive SETUPs have returned, with the epoch,
source stream identity, negotiated car audio response, PCM format
and an explicit deadline. The manager holds both leases without
installing either writer while awaiting that response. The wait is
bounded by the negotiated 32–100 ms latency budget, with its own
wake deadline. No partial video-only fallback is allowed.

The provider's response must name both exact stream IDs and the
epoch, carry a nonzero sender SSRC, a post-request observation time
and source/car anchors consistent with the synchronized source clock.
It must arrive before the deadline. The manager checks the same live
car control capability, exact source control trust, current authority
and the existing bounded audio timeline again at installation and
at subsequent writes. Provider cancellation, timeout, wrong identity,
stale evidence, normal phone arrival or authority loss drops both
leases and requires acknowledged teardown and explicit restoration.

This interface accepts an attestation from an explicitly trusted
local provider. It does NOT make opaque SETUP sampleTime/timestamp
fields or UDP timing replies evidence of RTP-to-presentation
correspondence. No production provider, source-clock protocol
parser or car-specific timebase decoder is installed. Real clock
evidence remains blocked under ISSUE281; no new advertisement,
hardware access or activation. The loopback tests use synthetic
attestations, actual signed source negotiation, mock NTP replies,
actual car RTSP SETUP and encrypted PCM, and confirm that audio
does not reach the car until the post-SETUP evidence is accepted.

Independent Iceman Contributor Free review of 3f04c384 reported
two apparent omissions. Inspection of the unchanged callees
confirmed that AuthorityReader::current checks eligibility,
freshness, owner lifetime and sticky revocation, and that
ExclusiveAudioLease::same_car_session checks both live leases
through ExclusiveScreenLease::matches_client. The checks are
not merely epoch or session-ID comparisons. The valid test
coverage suggestion was addressed: the pending-anchor event
sleeper now owns both reply and deadline wakeups and the test
waits on that exact sleeper with no reply. Another regression
queues valid evidence then publishes a same-epoch denial before
manager reconciliation; no installation occurs.
