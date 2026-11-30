# Third-Party Modified Version of the Fraunhofer FDK AAC Codec Library for Android

CatPlay imported the published `fdk-aac-sys` 0.5.0 crate unchanged in
`6313fb4f91d55e061494909ccb78f86e1bde4457`, with the Rust binding license
from the release's source revision `e3ca3de45aac24d15eb611ce627fee4d5733c1fc`.
The crates.io archive SHA-256 is
`24516d2611506d5cb1833555adc75f6baf9fe2706b9c13e6fc33a6b22c51ca83`.
The full codec license and source are in `aac/NOTICE` and `aac/`.

CatPlay modified the codec on 2026-11-30 by applying upstream commit
`1a9100c1b74e7300cfc76bf3f42912f4d4ac91c7` to
`aac/libFDK/include/common_fix.h`. It removes two duplicate short-integer
overloads that were compiled only by the non-MSVC Windows x64 toolchain.
[Upstream MinGW fix](https://github.com/mstorsjo/fdk-aac/commit/1a9100c1b74e7300cfc76bf3f42912f4d4ac91c7)

Cargo selects this copy for both the direct encoder dependency and the
decoder wrapper. Remove the local Cargo patches and regenerate both
lockfiles when a compatible published release contains the upstream fix.
