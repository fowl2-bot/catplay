#!/bin/sh
# Read-only evidence capture helper for V851SE V4L2 dashboard encoder
# hardware-gated validation (Orch issue #1042).
#
# HARDWARE-ONLY / operator use on an approved target. This script does NOT
# flash, does NOT change boot config, does NOT start/stop services, and does
# NOT touch /dev. It only reads system state and writes capture files to the
# output directory given as $2.
#
# Usage:
#   sh scripts/v851se-v4l2-validation-capture.sh <label> <out-dir>
# Example:
#   sh scripts/v851se-v4l2-validation-capture.sh baseline /tmp/v4l2-val/baseline

set -eu

LABEL=${1:-}
OUT=${2:-}
if [ -z "$LABEL" ] || [ -z "$OUT" ]; then
  echo "usage: $0 <label> <out-dir>" >&2
  exit 2
fi

mkdir -p "$OUT"
TS=$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date)

{
  echo "label=$LABEL"
  echo "timestamp_utc=$TS"
  echo "hostname=$(hostname 2>/dev/null || echo unknown)"
} > "$OUT/meta.txt"

# Kernel / boot identity (critical: record exact candidate).
uname -a > "$OUT/uname.txt" 2>&1 || true
cat /proc/cmdline > "$OUT/cmdline.txt" 2>&1 || true
if [ -r /proc/device-tree/compatible ]; then
  tr '\0' ' ' < /proc/device-tree/compatible > "$OUT/device-tree-compatible.txt" 2>&1 || true
fi

# Memory / CMA (acceptance requires CmaFree/MemAvailable records).
cat /proc/meminfo > "$OUT/meminfo.txt" 2>&1 || true
grep -E '^(MemAvailable|CmaTotal|CmaFree):' /proc/meminfo > "$OUT/mem-cma-summary.txt" 2>&1 || true
free -k > "$OUT/free-k.txt" 2>&1 || true

# Video devices present (do not open them).
ls -l /dev/video* > "$OUT/video-devices.txt" 2>&1 || true

# Interrupts snapshot (acceptance requires IRQ record).
cat /proc/interrupts > "$OUT/interrupts.txt" 2>&1 || true

# Kernel messages (acceptance requires no DMA/IOMMU errors attributable to encode).
# Capture full dmesg when available; also capture filtered DMA/IOMMU lines.
if command -v dmesg >/dev/null 2>&1; then
  dmesg > "$OUT/dmesg.txt" 2>&1 || true
  dmesg | grep -Ei 'iommu|dma|cedrus|v4l2|vicodec|m2m|ve|hantro|panic|oops|fault' > "$OUT/dmesg-filtered.txt" 2>&1 || true
else
  echo "dmesg not available" > "$OUT/dmesg.txt"
  : > "$OUT/dmesg-filtered.txt"
fi

# Media/driver info when available (read-only).
if command -v v4l2-ctl >/dev/null 2>&1; then
  v4l2-ctl --list-devices > "$OUT/v4l2-list-devices.txt" 2>&1 || true
fi
if command -v media-ctl >/dev/null 2>&1; then
  media-ctl -p > "$OUT/media-ctl-p.txt" 2>&1 || true
fi

# Linked modules / driver presence (read-only).
lsmod > "$OUT/lsmod.txt" 2>&1 || true
grep -E 'cedrus|v4l2|videobuf2|dma' "$OUT/lsmod.txt" > "$OUT/lsmod-video.txt" 2>&1 || true

echo "captured label=$LABEL out=$OUT"
echo "review: $OUT/mem-cma-summary.txt and $OUT/dmesg-filtered.txt"
