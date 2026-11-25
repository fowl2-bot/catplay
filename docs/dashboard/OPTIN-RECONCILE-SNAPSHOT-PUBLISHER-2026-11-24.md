# CatPlay opt-in runtime IPC snapshot publication — ISSUE-174

**24 November 2026 — source-only, default disabled; not deployed.**

After reviewed ISSUE-165 (C2A event/head-unit snapshots) and ISSUE-166
(firmware snapshot age and reboot validation), `Main` can publish three
bounded private snapshots on the *existing* engine reconcile loop. This
changes no default behaviour, installs no service, starts no thread or
listener, creates no directory, and does not enable HTTP/device commands.

## Activation — only after independent firmware/target review

An integrator must deliberately configure
`CATPLAY_PRIVATE_SNAPSHOT_EXPORT=1` in the CatPlay engine service environment.
Any other set value fails startup rather than silently enabling a feature;
unset means **off**. The directory is fixed as `/run/catplay`: not a
user-controlled environment path. Before starting the engine, the privileged
supervisor must create it on the intended tmpfs, owned by the engine's
**effective UID**, mode exactly `0700`, with trusted non-writable ancestors.
The firmware reader must be authorised to read the `0600` files under its
actual UID/security context. A different consumer UID cannot assume access.

The engine acquires a nonblocking kernel `flock` on a `0600` regular
`.publisher.lock` file (exclusive process lease; no symlink/hardlink, correct
owner). If another publisher is active, startup fails closed. The lock inode
is deliberately not unlinked, even on shutdown, to avoid two separate lock
inodes. After successfully locking, the new process **invalidates all three
old snapshots** before publishing fresh data. Startup with an invalid
directory/flag also fails before starting the output gadget manager.

When the gadget is active, its existing event-sleeper has a 50–500ms
fallback. There is no new Tokio timer/task; the publisher is invoked as part
of each completed reconcile iteration, **no more frequently than once every
5 seconds**. If the engine loop is blocked or its output is disabled, this
is not a guaranteed wall-clock heartbeat. The firmware's independent 60s TTL
must fail closed when snapshots stop refreshing; such modes need testing on
the target before enabling this flag. Snapshots clone bounded DTOs outside
file IO, and use the same private 0600 atomically renamed JSON files with
16-KiB caps:

| File | Source | Missing or stale behaviour |
| --- | --- | --- |
| `status-v1.json` | validated `StatusReader` | no successful snapshot; remove old file |
| `events-v1.json` | 128-entry categorical boot-uptime ring | remove old file |
| `headunit-v1.json` | current car session's guarded `/info` | remove old file, including after disconnect |

On ordinary drop and the existing explicit process exit, Rust attempts to
remove its three files while it still holds the file lease. The lock file
remains. If the engine **crashes or is forcibly killed**, destructors do
not run: a previous snapshot may remain readable until the independent
firmware TTL expires (**up to 60 seconds**), or until a new producer starts
and invalidates the files. A short TTL is not an instant process-liveness
proof; to demand immediate invalidation, firmware needs a separate reliable
PID/process lease tied to the current status session. This source change
makes **no such claim**. After a kernel reboot, firmware's separate
CLOCK_BOOTTIME/boot-epoch checks still apply.

**Do not set the flag on the actual dongle yet.** Integration still needs
verified matching UIDs, tmpfs location, actual 64-MiB ARM resource/flash
budget, producer/systemd ownership, firmware HTTP listener/route policy,
exceptional crash and reboot testing, and deliberate static bundle re-pinning.
Unauthenticated *local* browser access is a separate product decision; it
does not mean the private producer files should be world-readable or that
unauthorised remote hosts should be allowed to POST disruptive actions.

## Verification

- Opt-in parser: unset = off; literal `1` = enabled; invalid values rejected.
- Rate limit: immediate first publish when the loop reaches a tick, no
  rewrite before 5s, then another due cycle; only with explicit opt-in.
  No new task/timer or write occurs when off.
- Private IPC: owner 0700 directory, 0600 snapshots, lock no symlink,
  pre-existing stale files cleared on takeover, overlapping producer
  rejected, re-acquisition works after the first owner releases.
- Head-unit capabilities: disappear on the next poll after a car session
  ends, no data survives a normal publisher destructor.
- Native Rust 65 tests, single-job `cargo check` including binary, rustfmt.
  All tests are host-only. Hardware, USB, app startup and firmware HTTP
  listener were **not** exercised.
