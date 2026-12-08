# Exact Media Foundation timestamp correlation (#848)

## Current path

In experiments/catplay_desktop/src/media_foundation.rs, sample_from_packet
converts the input microsecond PTS to signed 100-ns units using checked
multiplication. drain_output divides GetSampleTime by 10 and picks the
first pending entry matching that truncated value. Thus an output of
1001..1009 ticks can claim the input submitted at 1000 ticks. Two pending
inputs sharing a timestamp also cannot be distinguished by that lookup.

The existing native transform queues are bounded (64 input metadata
entries, 8 ready outputs). Reset reconstructs a transform and clears
pending/ready. Production HEVC admission remains IDR-only and the encoded
queue retains its monotonic PTS rule. This change is qualification only.

## Model and proposed integration

The portable test-only model uses exact checked conversion and exact raw
100-ns equality, rejects duplicate pending PTS and unknown output, supports
out-of-order output and bounded occupancy, and retains each input's opaque
metadata. An explicit owner/generation/transform epoch reset clears state;
stale input and output scope cannot change it. A separate preflight check
does not commit metadata until ProcessInput succeeds.

For native integration, preserve the current bounded queue and do not
change sample timestamps or sort encoded inputs. Bind pending/ready
metadata to the actual transform lifetime and owning session; obtain
scope from the transform/caller, not from a fabricated output tag.
After MF_E_NOTACCEPTING, drain existing outputs and recheck bounds before
retrying. On input rejection, missing or ambiguous output timestamp,
fail the current chain, clear pending and ready, reconstruct the transform,
and request a keyframe using the existing recovery path. Do not silently
round, substitute nearest timestamps or assign a stale output to a new
session.

## Limits and native gate (#847)

The test model is not proof that the native transform preserves exact
100-ns sample times, emits one output per accepted access unit, or drains
all leading/B pictures. In particular it only rejects simultaneous
duplicate pending PTS: a repeated output with a reused PTS after the old
entry was consumed is indistinguishable from the new input on timestamp
alone. Likewise, scope checking requires actual transform isolation; a
scope asserted by the caller cannot establish the provenance of a late
sample. No unbounded history, synthetic timestamp rewriting or
production fail-closed behavior is introduced here.

Native tests should measure raw returned sample times (including duplicate,
fractional, negative or absent values), output ordering, drain/reset
behavior and surface identity with distinct content. If real MF rounds or
changes timestamps, derive an explicit evidence-based policy rather than
enabling the strict candidate blindly. Actual phone timestamp/clock
provenance remains a separate validation requirement.
