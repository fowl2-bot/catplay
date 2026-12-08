# Synthetic two-source presentation (#727)

This is offline scaffolding, not live dual-iPhone support. #726 remains the
transport/physical acceptance gate. Keep the existing single-source native
and GPU paths unchanged.

## Reference policy

- A/B are fixed presentation slots, not phone identity. Each installed
  surface has a strictly increasing incarnation (including reconnect and
  generation changes) and a receiver-local generation. The eventual adapter
  must allocate incarnations, bind the actual source instance and never route
  on local generation alone.
- Side-by-side and stacked layouts divide the client area without gaps.
  Each pane uses its own negotiated HID aspect ratio and independent raster.
  The CPU reference compositor intentionally uses nearest-neighbor sampling
  and black bars; it is not the production GPU pipeline.
- Touch starts only in the visible viewport. Each pane can hold one
  independent single-touch contact, and crossing the divider retains the
  original destination. A second contact in the same pane is not advertised
  as native multitouch. Invalid geometry cancels a held contact.
- Keyboard focus follows a successful touch or explicit selection.
  Main audio and mic are separate, explicit, initially ungranted focus
  channels. Focus revisions prevent stale grants surviving A/B/A switches.
  Removing a surface clears its ownership without affecting the other pane.
- On replacement, dispatch the returned neutral contact only to the previous
  source if its exact session is still valid. Never send it to the replacement.
  Native capture must require a fresh physical down edge after cancellation.

## Remaining native work

1. Bind two independent synthetic PresentationSource instances and decoders
   to a native preview window, using independent frame queues, clocks,
   ownership/generation tracking and cancellation. Exercise resize and
   asymmetric geometry, stalled/failed decoder and source replacement.
2. Route real single/multi-touch and keyboard HID to the exact bound source.
   Clear held contacts and key-repeat state on focus loss and lifecycle changes.
3. Integrate the explicit grant policy with the existing audio controller and
   receiver mic leases. The policy alone is NOT a device gate: tear down or
   synchronously revoke the old callback/capture lease before activating the
   new owner, reset converter buffers, ensure stale callbacks produce silence,
   and verify no mic capability or samples leak to the non-owner.
4. Verify Windows native rendering and input, GPU-path parity and latency.
   Actual simultaneous phones, pairing, discovery and protocol acceptance
   remain a separate operator-approved gate under #726.

Run portable policy and reference compositor tests with:
`cargo test --offline --locked --manifest-path experiments/catplay_desktop/Cargo.toml --lib split::`
