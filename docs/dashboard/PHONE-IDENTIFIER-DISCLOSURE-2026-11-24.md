# CatPlay optional phone-identifier disclosure — ISSUE-191

**24 November 2026 · Offline UI only.** The user explicitly permits phone
names, model, Bluetooth/Wi-Fi MAC addresses and non-secret device IDs **after
a choice to Show now or Show every time**. Anonymous status and phone-slot
selection must remain separate. The firmware backend independently provides
the **read-only** explicitly confirmed POST contract under ISSUE-190, but
there is **no verified phone-identity producer or live V851SE activation**.

## Display behaviour

- The existing anonymous `GET /api/v1/phones` never requests identities.
  On normal page load, status polling, radio capture and Refresh All,
  **no request** is sent to the identifier endpoint unless this browser
  previously saved a valid *Show every time* preference.
- The collapsed **Phone names and identifiers (optional)** panel describes
  the sensitivity and presents **Show now**, **Show every time** and
  **Hide / reset**, with mobile-size controls. **Show now** makes one
  explicit same-origin request only when the current validated status-v1
  reports a connected phone and the tab is visible. No automatic refresh
  and no browser storage.
- **Show every time** performs the same single confirmed read and saves
  only the literal preference string `always` under
  `catplay.phone_identifiers.show_every_time.v1` in browser `localStorage`.
  On later dashboard visits, after a phone reconnects, or when the tab
  becomes visible again, that prior opt-in permits **one request per event**
  when the current validated phone session is connected and the page is
  visible. This is a remembered consent to read again, not just a preference
  to display previously fetched data.
  The results panel is expanded when valid details arrive. An error or
  blocked storage cannot silently persist identifiers. No identifier
  bytes, names, MACs, response payload or selected slot IDs are stored.
- **Hide / reset** aborts an in-flight request, clears DOM details and
  removes the preference. Disconnect, malformed/stale status, page hiding,
  failed response and expiration of a source observation also clear
  displayed details. Source observations expire **60 seconds** after their
  sampled timestamp, including while an otherwise healthy tab remains open.
  Expiration never triggers background polling or automatic retries.
  Late responses after Hide/disconnect/visibility change are rejected by
  a request generation fence and cannot repopulate identifiers. The Show
  controls are re-enabled immediately on abort even if the canceled network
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

- **96 Node tests** pass across the dashboard suite, including 13 dedicated
  disclosure tests: no default request, explicit Show now, remembered choice
  across visits, Hide/reset, storage refusal, malformed or oversized JSON,
  invalid Unicode/MAC/device IDs, 60s expiry, disconnect/hidden tab,
  in-flight abort/race and inert rendering.
- **2 Vitest** tests and Vite+ strict lint/type/format pass; five negative
  asset-integrity tests and precompressed SHA identity checks pass.
- Compiled production Chromium at **320×694, 390×844 and 1280×800** passes
  synthetic 503/200, inert HTML-like names, no default disclosure, local
  preference-only persistence, explicit hide/reset, persisted consent on
  reload, and no new unexpected external URLs or horizontal overflow.
- One static HTML plus hashed JS, **105,844 bytes raw / 26,225 Brotli-11 /
  30,161 gzip-9 bytes**. No framework, fonts, remote dependencies or
  browser persistence of identity payloads.

The backend source owner must separately verify that any legitimate
identifier data is safe, non-secret and actually tied to current hardware
sessions before adding its private `phone-identifiers-v1.json` producer.
Local UI source review/publication, asset re-pin, true ARM resource and
boot/recovery validation remain separate gates. **No live dongle, firmware,
USB, Wi-Fi or phone mutation was performed in ISSUE-191.**
