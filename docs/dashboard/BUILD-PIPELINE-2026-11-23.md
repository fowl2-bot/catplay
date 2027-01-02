# Off-device Vite+ and precompressed CatPlay SPA

**2026-11-23 (ISSUE-119), offline only.** Production frontend is a static
`admin.html` and one minified hashed JS asset. **The V851SE firmware does not
run Node, Vite+, a SPA server, Brotli encoder, JavaScript minifier, or any npm
package.** Our new web UI has not been installed/enabled on the dongle.

## Build and development

- Local project toolchain **Vite+ 1.7.0**, Vite 8/Rolldown, Vitest, Oxlint,
  Oxfmt and type-aware checks, pinned in `pnpm-lock.yaml`.
- **TypeScript build entry** `spa-entry.ts` imports the existing vanilla JS
  `viewer.js`, `admin.js`, and `diagnostics.js` in that order. No React/Vue,
  hydration, router runtime or framework shipped. The existing IIFEs remain
  individually executable in Node tests while a single bundle is emitted.
  Migration of these legacy JS modules to typed TS is a separate increment.
- `vite.config.ts` uses the source `admin.html` as the single entrypoint,
  `base: './'`, no source maps, no public directory or extra assets.
- `vp check` runs formatting (new TS/build scripts), Oxlint and TS type
  checks. It deliberately excludes pre-existing verified JS/HTML/fixtures
  from formatting for a reviewable migration; lint still covers JS.
- Tests: `node --test *.test.cjs` (existing 34 Node unit tests) plus `vp test run`
  (new Vitest build-contract tests).

From `docs/dashboard` on a **development/build host** with Node 22.18+:

```bash
pnpm install --frozen-lockfile
pnpm run check
pnpm test
pnpm run build
pnpm run verify:assets
pnpm run benchmark:wire
```

`pnpm run build` invokes Vite+ (`vp build`) and the deterministic
`scripts/precompress.mjs` postbuild step. The script uses Node's built-in
zlib to generate Brotli-11 **and** gzip-9 variants of HTML/JS/CSS/SVG while
retaining the identity original. `dist/asset-manifest.json` records names,
MIME types, byte lengths and SHA-256 digests; `verify-dist.mjs` reads all
three variants back and checks exact decompression to the original bytes.
The temporary Node/npm compiler on DawnHA was installed under this branch's
ignored `target/toolchain`; no global tools or device services were changed.

## Actual local artifact measurement

Vite+ 1.7.0 / Node 22.21.1, build on the `ISSUE-119` source including locked-settings handling, no live endpoint:

| Asset | Minified | Brotli q11 | gzip -9 |
| --- | ---: | ---: | ---: |
| `admin.html` | 8,335 B | 2,324 B | 2,883 B |
| hashed JS bundle | 18,476 B | 5,690 B | 6,413 B |
| **Combined** | **26,811 B** | **8,014 B** | **9,296 B** |

This is the **content asset size** (excluding the optional JSON manifest and
filesystem/HTTP headers), not a firmware runtime RAM benchmark or proof the
image can yet serve it. The firmware may choose which variants to embed in
read-only flash. No runtime recompression required.

## Firmware serving contract (not implemented by this branch)

Existing firmware owner must expose a **fixed allowlisted** path mapping:
`GET /` → `admin.html`, and GET for the single hashed `/assets/*.js`. Serve
static bytes and a fixed MIME per entry, not arbitrary files or routes.

1. If request `Accept-Encoding` permits `br` with quality greater than zero,
   return the `.br` bytes with `Content-Encoding: br`.
2. Otherwise select `.gz` with `Content-Encoding: gzip` when accepted, then
   identity bytes if not. Don't serve `br` unconditionally: ordinary private
   AP `http://` browsers may not advertise it despite supporting Brotli on
   HTTPS. Respect q=0 and wildcards if implementing content negotiation.
3. Send `Vary: Accept-Encoding`, exact compressed `Content-Length`, matching
   `Content-Type`, `X-Content-Type-Options: nosniff` and `Cache-Control`
   appropriate to HTML vs hashed JS. Don't substitute a compressed body
   into a different content-encoding route.
4. Keep CSP same-origin. **Do not re-enable unauthenticated property writes.**
   Firmware integration ISSUE-84 currently returns 403 for `/props` and
   `PUT /prop/{name}` pending administrator enrollment and secure transport;
   the SPA now explicitly shows **Settings locked** on 403. Status writer
   remains opt-in and target UID/tmpfs handoff is still unverified.
5. This is a *static asset* handoff, not authorization to enable the server,
   flash a firmware image, or change AP interfaces or credentials.

## Do binary diagnostics help here?

`pnpm run benchmark:wire` performs a reproducible, **developer-side only**
CBOR vs compact JSON comparison of the committed redacted status-v1 fixture.
`cbor-x` is a pinned **development dependency**, not imported by the SPA and
not shipped to the dongle. Standard CBOR map encoding (no shared tables):

| Encoding | Raw | Brotli q11 | gzip -9 |
| --- | ---: | ---: | ---: |
| Compact JSON | 623 B | 275 B | 357 B |
| CBOR | 502 B | 268 B | 345 B |

CBOR saves **7 bytes** over Brotli JSON in this sample; including a CBOR
browser decoder and implementing the separate no_std firmware encoder would
cost more flash and increase protocol complexity. **Keep existing strict
status-v1 JSON for low-frequency state.** A separately versioned and optional
`application/cbor` endpoint using a maintained `no_std` crate such as
`minicbor` may make sense for high-rate, repetitive event counters when
measured end-to-end. Do not invent a proprietary binary codec or silently
change the existing status schema. The current primary constraint is firmware
memory, IPC/permissions and safe HTTP routing—not LAN bandwidth.
