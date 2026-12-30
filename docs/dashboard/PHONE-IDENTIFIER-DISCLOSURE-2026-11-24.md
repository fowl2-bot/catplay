# CatPlay optional phone-identifier disclosure — ISSUE-191

**24 November 2026 · Offline UI only.** The user explicitly permits phone
names, model, Bluetooth/Wi-Fi MAC addresses and non-secret device IDs **after
an explicit Show now action**. Anonymous status and phone-slot
selection must remain separate. The firmware backend independently provides
the **read-only** explicitly confirmed POST contract under ISSUE-190, but
there is **no verified phone-identity producer or live V851SE activation**.

## Display behaviour

- The existing anonymous `GET /api/v1/phones` never requests identities.
  On normal page load, status polling, radio capture and Refresh All,
  **no request** is sent to the identifier endpoint.
- The collapsed **Phone names and identifiers (optional)** panel describes
  the sensitivity and presents **Show now** and **Hide**. **Show now**
  makes one explicit same-origin `POST /api/v1/phones/identifiers` with
  body `{"confirm":true}` only when the current validated status-v1
  reports a connected phone and the tab is visible. No automatic refresh.
- There is **no "Show every time"** option and no browser storage of any
  kind (`localStorage`, `sessionStorage`, cookies, IndexedDB). Every reveal
  needs a fresh click. No identifier bytes, names, MACs or response payload
  enter storage, URLs, logs, support exports, activity or Wi-Fi history.
- **Hide** aborts an in-flight request and clears DOM details. Disconnect, malformed/stale status, page hiding,
  failed response and expiration of a source observation also clear
  displayed details. Source observations expire **60 seconds** after their
  sampled timestamp, including while an otherwise healthy tab remains open.
  Expiration never triggers background polling or automatic retries.
  Late responses after Hide/disconnect/visibility change are rejected by
  a request generation fence and cannot repopulate identifiers. The Show
  control is re-enabled immediately on abort even if the canceled network
  request never settles; an old finalizer cannot affect a newer request.
- This read-only list **never joins with** the separate anonymous phone
  selection inventory. An identifier response cannot enable a Select
  phone button, authorise a POST to `/phones/select`, or imply a paired
  inventory exists. The source file and any displayed slot number reflect
  only a single observation, not a stable identity-to-slot binding.

## Exact wire contract — only when opted in

`POST /api/v1/phones/identifiers` with fixed
`Content-Type: application/json`, `X-CatPlay-Action: 1`, JSON body
`{"confirm":true}`, same-origin request mode/credentials, redirect error,
no-store, four-second abort and **one request** (never an automatic retry).
The backend requires an explicitly enabled trusted local context, exact
Host/Origin/header and bounded body; neither the POST nor the stored
preference constitutes authentication, and the page has no account login.

A response is accepted only with HTTP **200**, UTF-8 JSON **≤4,096 bytes**,
`schema_version:1`, an RFC3339 `sampled_at` no older than 60 seconds
or >5 seconds in the future, and an exact object with up to four unique
anonymous slots. The following is a **synthetic test fixture**, not an
observed phone or hardware claim:

```json
{
  "schema_version": 1,
  "sampled_at": "2026-11-24T10:00:00Z",
  "phones": [{
    "slot": 1,
    "name": "Example Phone",
    "model": "Example Model",
    "bluetooth_mac": "00:11:22:33:44:55",
    "wifi_mac": null,
    "device_id": "example-source.1"
  }]
}
```

All six phone object keys must exist; nonobserved identifiers are `null`.
Name and model are **≤128 UTF-8 bytes**, nonempty if not null, with no
control/bidi formatting characters. MAC addresses are exactly six
colon-separated hexadecimal bytes. `device_id` is at most 64 ASCII
alphanumerics or `._:-`, **not** a credential or stable pairing secret.
Unknown fields and extra data are rejected. The browser uses `textContent`
only; a malicious-looking `<img>`/`<script>` name remains inert text.
Streaming responses stop reading when they exceed the 4-KiB cap and
reject invalid UTF-8. Backend/source protections are independent of the
browser and remain mandatory.

No actual names, pairing tokens, PINs, keys or raw Bluetooth records are
collected by this change. The firmware source is *default unavailable*
until a separately reviewed, verified owner-private source producer is
provided. A 503 displays “unavailable,” never its raw error body.

## Acceptance and remaining work

- **14 dedicated Node tests** in `phone-identifiers.test.cjs` cover: no default
  request, explicit Show now, Hide, malformed or oversized JSON,
  invalid Unicode/MAC/device IDs, 60s expiry, disconnect/hidden tab,
  in-flight abort/race, inert rendering, and no storage, logging or export
  of identifiers. There is no remembered choice across visits.
- **2 Vitest** tests and Vite+ strict lint/type/format pass; five negative
  asset-integrity tests and precompressed SHA identity checks pass.
- `compiled-spa-smoke.py` passes in Chromium at 320, 390 and 1280 px. It
  checks that no identity request is sent by default, that Show now sends
  one POST with `{"confirm":true}` and `X-CatPlay-Action: 1`, that rows
  render as inert text, and that Hide, expiry and a 503 clear the rows
  without re-requesting. It also checks that identifiers stay out of
  browser storage, the activity CSV and the support report.
- The same smoke found that the bundled support export returned every
  section as `null`, because the bundle's CommonJS shim made `support.js`
  call `require()`. This bug was already present on the base commit.
  `support.js` now uses the browser global first.
- Static HTML plus hashed JS, 114,314 bytes raw / 27,832 Brotli-11 /
  32,194 gzip-9 bytes. No framework, fonts, remote dependencies or
  browser persistence of identity payloads.

The backend source owner must separately verify that any legitimate
identifier data is safe, non-secret and actually tied to current hardware
sessions before adding its private `phone-identifiers-v1.json` producer.
Local UI source review/publication, asset re-pin, true ARM resource and
boot/recovery validation remain separate gates. **No live dongle, firmware,
USB, Wi-Fi or phone mutation was performed in ISSUE-191.**
