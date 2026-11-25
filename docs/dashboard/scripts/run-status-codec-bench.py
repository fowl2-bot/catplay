#!/usr/bin/env python3
"""Build and execute an optimised, isolated HOST benchmark of CatPlay status DTO.

Generates a tiny temporary Cargo crate using the actual StatusSnapshot type
and enum definitions copied verbatim from c2a's source, not a retyped model.
The benchmark source is the existing status_codec_bench.rs example; no
firmware, device, network listener, or production package is modified.

From CatPlay root:
  source /data/workspace/v851se-runtime-tooling/native-host-env.sh
  python3 docs/dashboard/scripts/run-status-codec-bench.py --iterations 50000
"""
from __future__ import annotations

import argparse
from pathlib import Path
import os
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[3]
SOURCE = ROOT / 'c2a/catplay_c2a/src/status.rs'
EXAMPLE = ROOT / 'c2a/catplay_c2a/examples/status_codec_bench.rs'
LOCK = ROOT / 'Cargo.lock'
TARGET = ROOT / 'target/status-codec-isolated'


def main() -> None:
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument('--iterations', type=int, default=50000)
    opts = args.parse_args()
    if not 500 <= opts.iterations <= 100000:
        args.error('iterations must be between 500 and 100000')
    locked = tomllib.loads(LOCK.read_text())
    def version(name: str) -> str:
        matches = [pkg['version'] for pkg in locked['package'] if pkg['name'] == name]
        if len(matches) != 1:
            raise RuntimeError(f'Expected exactly one pinned {name} package')
        return '=' + matches[0]
    source = SOURCE.read_text()
    start_marker = '#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]\n#[serde(rename_all = "snake_case")]\npub enum LinkState'
    end_marker = '#[derive(Clone, Debug)]\npub struct StatusRead'
    assert source.count(start_marker) == 1 and source.count(end_marker) == 1, 'Status DTO moved: update extractor'
    status_types = 'use serde::Serialize;\n' + source[source.index(start_marker):source.index(end_marker)]
    bench = EXAMPLE.read_text()
    match = re.search(r'use catplay_c2a::status::\{[^;]+\};', bench, re.S)
    assert match, 'Benchmark no longer imports real status DTO'
    bench = bench[:match.start()] + match.group().replace('use catplay_c2a::status::', 'use crate::status::') + '\nmod status;' + bench[match.end():]
    (TARGET/'src').mkdir(parents=True,exist_ok=True)
    (TARGET/'src/status.rs').write_text('#![allow(dead_code)]\n' + status_types)
    (TARGET/'src/main.rs').write_text(bench)
    (TARGET/'Cargo.toml').write_text(f'''[package]
name = "catplay-status-codec-isolated"
version = "0.0.0"
edition = "2024"

[workspace]

[dependencies]
serde = {{ version = "{version('serde')}", features = ["derive"] }}
serde_json = "{version('serde_json')}"
postcard = {{ version = "{version('postcard')}", default-features = false }}

[profile.release]
opt-level = "s"
lto = true
codegen-units = 1
''')
    env = dict(os.environ, CATPLAY_CODEC_ITERS=str(opts.iterations), CARGO_TARGET_DIR=str(TARGET/'build'))
    print('Isolated native HOST: real StatusSnapshot declarations; pinned crate versions;',
          'opt-level=s, LTO, codegen-units=1. Not target ARM.', flush=True)
    subprocess.run(['cargo','run','--offline','--release','-j1','--quiet','--manifest-path',str(TARGET/'Cargo.toml')],
                   check=True,env=env)
    binary = TARGET/'build/release/catplay-status-codec-isolated'
    print(f'Combined benchmark executable: {binary.stat().st_size} bytes; '
          'contains both codecs and cannot isolate firmware code-size delta.')

if __name__ == '__main__':
    main()
