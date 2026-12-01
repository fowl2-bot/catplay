# catplay_desktop_mic

Desktop microphone capture components for CatPlay.

## Scope

- `AudioRecorder<i16>` implementation with explicit opt-in permission token.
- Bounded, preallocated PCM handoff into the existing CarPlay audio ring.
- No capture before negotiated stream start; stop on Stop/disconnect/ownership loss.
- Generation isolation and silence-on-underrun helpers.
- Synthetic source for deterministic tests (no live device/audio/radio).
- Optional CPAL/WASAPI backend behind `cpal-capture` feature.

## Tests

```bash
CARGO_NET_OFFLINE=true cargo test --manifest-path experiments/catplay_desktop_mic/Cargo.toml
```
