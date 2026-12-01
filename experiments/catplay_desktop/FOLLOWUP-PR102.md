# Follow-up blockers — PR #102 (review #195), PR rev/3 candidate

This revision (targeted fixes on `refs/orch/prs/102/rev/2` @
`73ec077b7d8eae7798632c6fc27b52bdd71958aa`, review #195 on PR #102, issue
#479) deliberately fixes **only** the persistence-safety and dirty/save-state
items below. It makes **no** presentation-lifecycle edits: issue #483 worker(s)
(`ws-307-ha6gww`, `ws-324-s1zyj9`, PR #103, inhibition lifecycle on
presentation/main) own `presentation.rs` lifecycle. Nothing here is merged;
this is a CAS-published pinned revision only.

## Fixed in this revision

- **Safe ownership-aware atomic settings save (no symlink overwrite).**
  `settings::save_settings` (src/settings.rs): previously `fs::write` to a
  *predictable sibling* `<name>.json.tmp` followed symlinks, and
  `fs::create_dir_all` + atomic `rename` did not protect the temp; an elevated
  (e.g. root) receiver with a user-controlled config directory could be
  tricked into overwriting an arbitrary symlink target. Now:
  - no symlink components in the config-directory path (checked before
    creation and again on the canonicalized path; a symlinked parent dir is
    refused);
  - verified directory: real directory (not a symlink/reparse point), owned by
    the effective user, not group/world-writable (Unix; Windows applies
    symlink checks — full ACL ownership verification is a noted gap below);
  - exclusive temp creation (`create_new`, O_EXCL; unpredictable name
    `.{name}.{pid}.{nanos}.{seq}.tmp`; `0600` on Unix) inside the verified
    directory; retry on `AlreadyExists`; a pre-existing predictable legacy
    `*.tmp` sibling is never opened;
  - contents `write_all` + `sync_all`, file closed, then atomic `rename`
    replace **of the destination itself** (replaces a symlink at the
    destination rather than writing through it); temp removed on any failure;
    containing directory `sync_all`ed on Unix. `0600` result on Unix.
  - safe failure surfaces as `SettingsError::Io`; callers keep `dirty`.
- **Correct dirty/save-failure semantics** (src/ui.rs): `activate(Save)` no
  longer clears `dirty` before I/O; `dirty` clears only via `mark_saved()`
  after a confirmed durable save; `mark_save_failed(msg)` keeps `dirty` and
  records the error; failed save no longer suppresses retry or exit-time save.
- **Windows config directory**: `default_config_dir` uses `XDG_CONFIG_HOME`
  if set, else on Windows `%APPDATA%\catplay`, fallback
  `%USERPROFILE%\AppData\Roaming\catplay`, last resort `%HOME%...`; Unix
  `$HOME/.config/catplay`; ownership re-verified before writing. (Native
  Windows MSVC build itself is not exercised in this sandbox; `cargo check
  --target x86_64-pc-windows-msvc` on the library passes; `cfg!(windows)`
  branch is unit-tested via `config_dir_from_env`.)
- **Tests**: symlink-attack regressions (legacy predictable tmp symlink,
  destination symlink, symlinked parent, exclusive-temp saturation), atomic
  replace, missing-parent creation, no temp leftovers, ownership policy
  (`dir_facts_secure`), Windows path resolution (`config_dir_from_env`),
  dirty/save semantics + input regressions (`ui::tests`).

## Remaining blockers for follow-up (NOT addressed here; do not overlap #483)

### Geometry (review #195 P1, `presentation.rs`)

- `run_source_with_ui` captures `(w, h)`, `blank`, `overlay_buf`, decoder
  frame-size assumptions **once before the loop** (presentation.rs:148-152;
  touch mapping `Viewport { display }` from initial `source.display_size()`).
  After pending geometry applied on session close, the receiver advertises
  new dimensions but the running presentation rejects different-aspect frames
  forever (`f.width * h == f.height * w`) and maps touch against the old
  display even when aspect is unchanged.
- **Required:** rebuild/update per session epoch (window size, blank, decoder
  reset, touch cancel, pending/blank reset, overlay rebuild), keep HID
  coordinate range separate from decoded raster size; accept same-aspect size
  changes; test `800x480 -> 1280x720` reconnect and same-aspect size change.
- Overlay uses initial w/h with raw decoded pixels even when decoder output
  differs at same aspect -> wrong strides or buffer submission failure.
- Track **active vs desired** config; handle **revert of staged change**;
  retain reconnect-pending status until the session confirms active geometry.

### Reconnect / lifecycle (review #195 P1, `presentation.rs`; overlaps #483)

- No actual reconnect mechanism: `UiAction::ReconnectRequested` is
  panel-local; `run_source_with_ui_actions`' callback has **no real caller**;
  `run_source` passes `None`; `main` is synthetic with callback `None`.
- `UiAction::ReconnectRequested` handler `set_reconnect_required(false)` when
  no callback is attached (presentation.rs:201) **clears reconnect
  state without any reconnect**; `Desktop.reconnect_required` is not synced.
- A successful callback cannot explicitly **acknowledge active geometry**;
  retain pending until session confirms.
- `UiAction::SettingsChanged` is ignored by presentation; no wiring to
  `Desktop::apply_desktop_settings` / `set_negotiated_display`; no real
  startup/settings/reconnect lifecycle (review #178 finding 1 / #195 P1).
- **Escape** closes the panel and immediately exits the application in the
  same tick (presentation.rs:206-208): `handle_key(Escape)` sets
  `visible=false`, then `if !ui_visible && window.is_key_down(Escape) break`.
  Panel-level test added here only asserts panel state; end-to-end fix needs
  lifecycle rework. (review #195 P2.)
- Review #178 also notes non-display settings are persistence-only seams;
  receiver stages pending display, applies on `close()`, marks
  reconnect-required; "explicit reconnect required" is surfaced, not enforced.
- **Coordination:** these items overlap issue **#483** (native desktop
  projection display power inhibition; active workers `ws-307-ha6gww`,
  `ws-324-s1zyj9`, PR #103) and earlier coordination notes in PR #102
  (#468/#96, #475/#97, #465/#93 on `presentation/main` + receiver
  signatures). Re-verify Orch queue + active workers before editing
  `presentation.rs`.

### No-op / misleading controls (review #195 P1; NOT disabled here)

Stored + rendered but **not applied** end-to-end in this revision; either
implement or explicitly mark unsupported in UI:

- **Audio `Disabled`**: `audio_backend=Disabled` only stores; presentation
  gate checks only `play_audio`, so a user selecting Disabled may still play.
- **Audio backend** (`auto` / `system-default`) and **audio device**: stored;
  presentation uses default output device; `audio_device` not applied.
- **Volume**: applied per-stream but **recreates device every keypress**;
  should update gain live without reopening output. (Noted as fixed-not-
  applied here; recreate-per-keypress remains.)
- **Window mode** (`windowed`/`fullscreen`) and **window sizing**: stored;
  not applied to `minifb::Window`.
- **Aspect ratio**: stored; not applied to frame admission / scaling /
  HID range.
- **Trace** (`trace_enabled`): stored; no tracing toggle wired.
- **Auto reconnect** (`auto_reconnect`): stored; no reconnect policy wired
  (see Reconnect above).
- Non-display settings persistence-only seams generally (review #178 #3).

## Persistence hardening — remaining known limits

- **TOCTOU**: without `openat2`/`dirfd` + `renameat2` (RENAME_NOREPLACE /
  exchange), a local attacker with write access to a verified directory
  cannot be 100% excluded; policy is fail-closed (strict ownership +
  not-group/world-writable + no symlink components + exclusive temp +
  atomic replace + replace-symlink-not-through).
- **Windows ACL ownership** is not verified (no `windows-sys`); symlink
  checks apply; Unix uid/mode checks are `#[cfg(unix)]`.
- **Rename semantics on Windows**: relies on `std::fs::rename` replacing an
  existing non-directory destination; replacing a symlink at the destination
  on Windows is not exercised in this sandbox (no MSVC/Windows linker here);
  native Windows CI must verify.
- **Durability**: directory `sync_all` is best-effort on Unix; on Windows
  directory flushing is not performed.
- **`load_settings`** reads `path` (following symlinks); only **saving** is
  symlink-hardened. Root reading a user-controlled symlinked settings file
  is out of scope here.
- **`default_config_dir`** env (`XDG_CONFIG_HOME`, `APPDATA`,
  `USERPROFILE`, `HOME`) trust + verified-at-write-time policy: a
  user-controlled directory owned by someone else is refused at save time.
- Existing `main.rs` exit-time retry `let _ = save_settings(...)`
  (src/main.rs:173) swallows the retry result; with corrected `dirty`
  semantics the retry now runs, but its outcome is not reported. Left
  untouched to avoid overlapping presentation/main changes with #483;
  follow-up should surface exit-save failure. (review #195 P2 phrasing.)

## Test receipts for this revision

See PR body / Orch ops. Default-feature and `desktop`-feature suites run
offline; exact counts recorded in the Orch `orch exec` operation logs.
