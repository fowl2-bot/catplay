# Windows receiver: local authorised MFi backend

Native build, from the repository root in an x64 MSVC developer shell:

```powershell
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path experiments/catplay_windows_receiver/Cargo.toml --features desktop-mic,catplay_carplay/vendored-native
```

The local signer option uses the existing P-256 software backend. Keep your authorised DER
PKCS#7 certificate (`certificate.p7b`) and DER PKCS#8 key (`identity.pk8`) in a private
directory outside the source tree and build output. Do not copy them into logs, source,
or the executable.

Run the executable with `--check-local-mfi-dir DIR` to check that the certificate is
nonempty and the private key can be decoded. This is a credential-load check, not proof
that the certificate and key match or that an iPhone accepts them. No radio or listener
is started.

For a live bench with a preconfigured network interface and an authorised identity:

```
catplay-windows-receiver --live BT_ADAPTER IFACE SSID --local-mfi-dir DIR --state-dir PRIVATE_STATE_DIR
```

The actual AP must use the same passphrase as the receiver's persistent lab identity;
alternatively supply the matching passphrase in the process environment as
`CATPLAY_LAB_WIFI_PASSWORD`. The receiver does not configure the AP in this entry point.
Opt in to microphone capture with `--microphone` only when needed.

Existing numeric loopback signer addresses remain supported in place of
`--local-mfi-dir DIR`. The direct local mode opens no signer listener.

### Live playback diagnostics

The window title reports newly displayed decoded frames per elapsed second
(and the negotiated FPS when available), not redraws. Once per second stderr
reports decoded frames, window submissions, mean/max decode duration and
maximum presentation-deadline lateness before native submission. These are
application-level measurements, not monitor refresh or end-to-end latency.

The receiver also reports valid visible input frames and accepted queue frames
per second, queue depth, overflow and keyframe-wait deltas, and main/alternate
PCM short-read frames and callback lock misses per measurement interval.
Short reads count missing source PCM frames, not measured device underruns;
alternate/prompt streams may legitimately be idle. A busy source snapshot is
skipped rather than blocking audio, and the next successful sample covers the
actual elapsed interval. No media payload or credentials are logged.
