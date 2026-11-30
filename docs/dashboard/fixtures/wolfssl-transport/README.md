# Optional CatPlay wolfSSL transport prototype (ISSUE-342)

This is a host-tested transport candidate for the upstream handwritten
`carlinkit_otalib` HTTP server, not an alternative HTTP server and not a
production listener. The library is `no_std`, uses the existing firmware
libc version and wolfSSL's published `wolfcrypt-sys` generated bindings.
It does not vendor a second TLS library at runtime.

## Transport contract

- Provision a trusted certificate chain and its matching private key before
  creating a server context. TLS 1.3 only. The host TLS 1.2 configuration
  lacked the secure-renegotiation indication expected by OpenSSL; do not
  weaken clients to support it.
- Keep the context alive for the listener; transfer each accepted socket
  exactly once. On transfer the existing outer socket guard must relinquish
  ownership, so neither the outer accept loop nor wolfSSL closes it twice.
- Use one monotonic absolute deadline for handshake, request and response.
  The host fixture uses 1500 ms; measure and choose an appropriate ARM
  budget. Nonblocking sockets/poll wait for WANT_READ/WANT_WRITE. Writes
  retry the same data on WANT and advance only after success.
- Handshake/IO/configuration errors are terminal for that connection:
  drop it, never try plaintext, never emit an HTTP response to a failed TLS
  handshake. Do not expose TLS errors or key paths to unauthenticated users.
- Preserve the existing HTTP request size, framing and response policy.
  Read decrypted bytes through Session::read and write through
  Session::write_all; send close_notify within the same deadline after a
  complete response. Drop never performs network I/O.
- Production owner must configure the AP interface/IP and exact HTTPS
  hostname/port allowlist, adapt origin checks to HTTPS without loosening
  Host/Origin or peer restrictions, and keep administrator authorization
  unchanged. TLS is not administrator authentication. First enable only
  the explicitly opted-in read-only diagnostic scope.
- Provision persistent private keys with root-only access, never in Git or
  the image. Verify certificate validity, hostname/IP SAN, key ownership,
  rotation, entropy and trusted iPhone access during CarPlay. No client
  security exceptions. Existing plaintext manual listener behavior is
  unchanged; no fallback on an HTTPS port.
- Review cross-build bindgen ABI, actual wolfSSL options.h/library
  compatibility, license obligations and target performance. Context
  initialization/cleanup must not race other in-process wolfSSL users.
  This is a single-threaded context/session prototype, not a concurrency
  or production resource-limit proof.

## Host verification

Exact library source: wolfSSL 5.9.1, commit
1d363f3adceba9d1478230ede476a37b0dcdef24 (already cached by the radio
Yocto recipe). Native CMake MinSizeRel shared build, TLS13 and
OPENSSLEXTRA enabled; examples/crypto tests disabled. **This is not the
actual Yocto target configuration or an ARM size measurement.**

Use the pinned Cargo.lock and matching installed C headers/options.h and
library:

```sh
export WOLFSSL_INCLUDE_DIR=/path/to/wolfssl/install/include
export WOLFSSL_LIB_DIR=/path/to/wolfssl/install/lib
export LD_LIBRARY_PATH="$WOLFSSL_LIB_DIR:${LD_LIBRARY_PATH:-}"
cargo build --locked --release
python3 smoke.py target/release/probe
```

DawnHA used its existing private native host toolchain
(`/data/workspace/v851se-runtime-tooling/native-host-env.sh`), with
`BINDGEN_EXTRA_CLANG_ARGS` additionally including the Zig UAPI header
directory `/data/workspace/v851se-runtime-tooling/zig/lib/libc/include/any-linux-any`.
CMake and Ninja were reused read-only from the existing private Yocto
native sysroot. Build outputs and downloaded sources remain ignored
under `target/issue340-wolfssl`; no system packages were installed.

The loopback fixture uses a fresh port and ephemeral CA and leaf keys
inside a temporary directory. It reads fixed test bytes (not a new HTTP
parser). Tests verify trusted TLS 1.3, wrong CA/hostname, mismatched key,
TLS 1.2 rejection, plaintext refusal, an absolute handshake/request
timeout, and descriptor reuse after failed connections. The native
stripped fixture was 333560 bytes including Rust std and harness;
the non-stripped host shared C library was 1247112 bytes. Those are
not incremental firmware size. Host handshake samples varied (45–246
ms), and the stalled handshake returned after 1.502 seconds. Host RSS
samples were about 3 MiB; no production heap or target CPU measurements
are implied. Test certificate keys are generated and destroyed by the
test only.

ISSUE-340 remains the ARM measurement and production dependency gate.
Firmware routing, real parser regression, certificate provisioning and
exclusive device deployment require independent review and coordination
with the existing firmware build owner.
