# Adaptive music queue and handoff ramp (issue 1146)

Extends the fixed consumer-side music backlog trim from #1143 (PR 980,
`3f6ee934`). It is opt-in and music-only. Voice, Siri/telephony and microphone
streams are never trimmed, ramped or retargeted: `music_backlog_trim` in
`c2a/catplay_c2a/src/audiov2/audio_proxy.rs` still returns `None` for them.

## Modes and environment

| Mode | Environment | Behaviour |
|------|-------------|-----------|
| Disabled (default) | neither flag set | Unchanged from before #1143. |
| Fixed | `CATPLAY_MUSIC_LOW_LATENCY=1` | Unchanged from #1143: fixed `CATPLAY_MUSIC_LOW_LATENCY_TARGET_MS` (default 150). No ramp. |
| Adaptive | `CATPLAY_MUSIC_ADAPTIVE_QUEUE=1` (implies enabled) | Target starts at `CATPLAY_MUSIC_LOW_LATENCY_TARGET_MS` and moves inside `[CATPLAY_MUSIC_ADAPTIVE_MIN_MS, CATPLAY_MUSIC_ADAPTIVE_MAX_MS]` (defaults 60 and 400). |

Flags accept `1`, `true`, `yes` or `on`. All durations are clamped to
20..=2000 ms, max is raised to at least min, and the start target is clamped
into the bounds. The policy is read once per stream SETUP. Changing it on a
running session fails the session closed, as in fixed mode.

## Signals

The trim rule is the same as fixed mode. The standing backlog (window minimum
of the PCM ring plus encoded packets) has to stay above
`target + max(50 ms, target / 2)` for a whole 1 s window before the oldest
whole packets are dropped down to the target. A 0.9 s burst is never trimmed
and never changes the target.

The target moves only on measured sender lateness. Lateness is how far past
its media deadline (`RtpTxPacer::lateness`) each sent packet leaves. Growth
of that value between consecutive sent packets is time the receiver was
short of media, from either source starvation or the send loop running late.
Delivery that is bursty but ahead of real time never grows it.

- Growth of at least 20 ms raises the target by the growth, by at most the
  current target (at most doubling) and no higher than max.
- Growth of 2 s or more is an idle source, not starvation. The target stays
  the same and the stable clock restarts.
- 10 s without a late event lowers the target by 10 ms, no lower than min.
- Pause time is excluded because the session shifts the pacer anchor by the
  pause (`delay_pacing`). Pause, stop and discard also clear any pending late
  event (`reset_trim_state`), so an ordinary pause or a pause/restart race
  is not starvation.

## Handoff ramp

In adaptive mode only, the first fresh packet after an interruption fades in
linearly from silence over 5 ms (220 frames at 44.1 kHz), with one weight per
frame so the channels stay aligned. The ramp is bounded to that one packet.
It is armed when queued audio is discarded at a pause or stop boundary.
Stale PCM behind the boundary is still dropped and never replayed. It
applies to i16 and f32 PCM; other sample formats are sent unchanged. Fixed
mode keeps its #1143 behaviour with no ramp.

## Firmware port

The firmware build that carries catplay (`8fba0bf4` plus catplay patches
0001–0014 in #1109) needs this catplay delta as one more patch, plus the
environment exports. No firmware C or script logic changes.

1. Carry these catplay files from the PR commit:
   - `carplay/catplay_carplay/src/audio/backlog_trim.rs`: `AdaptiveBounds`,
     `BacklogTrim::adaptive`, `with_adaptive`, `high_for`, and the new env
     parsing in `from_env_with`.
   - `carplay/catplay_carplay/src/rtp/record/rtp_tx_pacer.rs`:
     `RtpTxPacer::lateness`.
   - `carplay/catplay_carplay/src/rtp/record/rtp_recorder.rs`:
     `AdaptiveState`, `observe_lateness` (called from
     `drain_encoded_with_clock`), `adapt` (called from `trim_backlog`),
     `effective_trim`, `ramp_pending`, and `fade_in` (applied in
     `complete_step`).
   - `carplay/catplay_carplay/src/rtp/record/rtp_session_tx.rs`: tests only.
   The `c2a` call site already passes `BacklogTrim::from_env()` and needs no
   change.
2. Export the environment for the `c2a` process next to the existing
   `music_low_latency` mapping. Suggested property names follow the
   existing ones:
   - `music_adaptive_queue` to `CATPLAY_MUSIC_ADAPTIVE_QUEUE`
   - `music_adaptive_min_ms` to `CATPLAY_MUSIC_ADAPTIVE_MIN_MS`
   - `music_adaptive_max_ms` to `CATPLAY_MUSIC_ADAPTIVE_MAX_MS`

   Leave them unset by default. Adding the dashboard settings is separate
   work.
3. Check the port offline with
   `cargo test --offline --lib rtp::record` in `carplay/catplay_carplay` and
   `cargo test --offline --lib` in `c2a/catplay_c2a`. If dbus is needed, set
   `PKG_CONFIG_PATH=/tmp/review975-dbus LD_LIBRARY_PATH=/tmp/review975-dbus/lib`.

## Limits

The tests cover sender state through the real `RtpSessionTx` control and
counters at 44.1 kHz stereo. They do not show head-unit playback or an
audible improvement. As in #1109, compare on hardware while parked at low
volume: start with defaults, then change only the adaptive flag on a new
stream, and compare the output queue, trims and interruptions.
