# Car-facing USB NCM: offline source audit and deterministic latency/throughput model

**Orch #780 · 10 December 2026 · offline research and model only.**

Base source: CatPlay `main` `cb8dbf972e389f137fee54246a3fb4c9275f01d8`.
This document and its companion test model make **no target measurement**: no
dongle, head unit, USB controller, firmware image, network or hardware was
touched. All numbers in §5 are outputs of a synthetic discrete-event model, not
V851SE/AX1800 performance. Model completion (S2) is the USB request boundary,
never head-unit or application receipt (H0). See #505 and
[LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md](LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md)
for the shared boundary vocabulary and measurement discipline.

## 1. Scope and non-claims

The issue asks to audit the V851SE and AX1800 controller/kernel topology, DMA,
NCM NTB aggregation/flush, qmult, queue disciplines and USB request completion,
then establish source-verified knobs and passive measurements with matched
audio/video/control load and p50/p95/p99 queue latency. This slice does the part
that needs no target:

1. records what the CatPlay source actually establishes (§2);
2. defines a deterministic, host-only event model of the car-facing transmit
   path with explicit, labelled assumptions (§3);
3. validates the model against hand-calculated traces (§4);
4. reports matched-load and one-variable sensitivity runs (§5);
5. lists what remains unidentifiable without a separately authorised read-back
   or bench (§6).

It does not select, change or recommend a target knob.

## 2. Source-verified inventory at `cb8dbf9`

Facts below are from this repository at the base SHA. Line numbers are from that
tree. "Path A" is the production car-facing link (dongle is USB host after a
role switch and the Linux kernel `cdc_ncm`/usbnet driver binds the head unit's
NCM interface); "Path B" is the configfs gadget NCM used by the phone-facing
gadget and the `dummy_hcd` test rig.

| Fact | Evidence |
|---|---|
| The host-side NCM receiver resolves a selected USB attachment and requires configuration value 6, an interface with class `0x02`/subclass `0x0d`, driver `cdc_ncm`, and exactly one netdev. It revalidates the attachment and fails closed on ambiguity or change. | `catplay_carplay_rx_gadget/src/host_ncm_linux.rs:50-90, 145-188` |
| The wired projection lifecycle reads only this interface's usable, non-tentative link-local IPv6 addresses, binds a listener, and rechecks readiness and address stability before admitting a session. It is an example probe path, not evidence of production receiver wiring. | `catplay_carplay_rx_gadget/src/host_projection.rs:1-25, 90-190`; `examples/wired_host_probe.rs` |
| `NcmHelper` configures IPv6 link-local addresses, RA/DAD sysctls and neighbour timers (`delay_first_probe_time=0`, `retrans_time_ms=100`, `mcast_solicit=100`). It sets no MTU, qdisc, `txqueuelen`, socket buffer or NCM aggregation parameter. Its observed caller is the phone-facing `carplay_phone_gadget.rs` path. | `usb/catplay_iap2_usb/src/ncm_helper.rs:50-155`; `usb/catplay_iap2_usb_host/src/carplay_phone_gadget.rs:389-399` |
| `qmult = 10` is written on the configfs gadget NCM builder. The NCM function is added only when `is_carplay`, and the production receive-gadget path (`rx_usb`) is commented out. It is not a verified production car-facing host-side control. | `usb/catplay_iap2_usb_gadget/src/gadget/gadget.rs:73, 92-110`; `c2a/catplay_c2a/src/prod_gadget.rs:55, 144, 191-192, 267`; `usb-gadget 0.7.6 function/net.rs` (`qmult` configfs write) |
| UDC selection is exact when a board requests a controller, errors when it is absent, and falls back to the alphabetically first UDC only when unset. | `usb/catplay_iap2_usb/src/udc_helper.rs:12-57` |
| Controller-name mappings in the in-tree gadget shim are hints only: `2184200.usb -> ci_hdrc.1`, `musb-hdrc.1.auto -> 44100000.usb` (the latter annotated V821). They do not identify a specific V851SE's controller, speed, DMA mode or IRQ. | `usb/catplay_iap2_usb_host/g_iphone/gadget/iphone_rs.c:24-28` |
| The iAP2 bulk transport submits URBs with `usb_submit_urb`, uses `kmalloc` buffers and a bounded in-flight pool (3 TX + 3 RX). URB completion proves transfer completion at the HCD boundary, not head-unit receipt. No `dma_alloc_*` call exists in the USB tree, so a DMA/PIO choice is not source-proven. | `usb/catplay_iap2_usb_host/g_iphone/iap2_usb_bulk/iap2_usb_bulk.c:151, 213, 241, 262, 392, 405`; `iap2_char/iap2_transport.h:7-8` |
| The RTP sender paces audio: write-ahead is zero except `MainHighAudio` (150 ms); the UDP GCRA interval is `min(packet_duration/2, 1 ms)` with a 4-packet burst. PCM is packetised at 352 frames per packet. | `carplay/catplay_carplay/src/rtp/record/rtp_recorder.rs:90-100, 131-136`; `rtp_tx_pacer.rs:47-70`; `rtp_session_tx.rs` |
| `AX1800M` is a vendor-ID label in the port table next to the Ingenic X1600 port; `V851SE` is the Allwinner V851S port (`V851S3`). Neither is a USB controller name, and neither target kernel or firmware image lives in this repository. | `README.md:36-39` |
| The CatPlay repository contains no NCM NTB-size, aggregation-timer, qdisc, `tx_queue_len`, MTU or socket-buffer setting for the host-side car path. Those are kernel/peer properties until read back on the target. | repository-wide search of `usb/`, `catplay_carplay_rx_gadget/`, `catplay_carplay_tx_gadget/`, `c2a/`, `core/` |

Consequence: the dongle-side car-facing aggregation behaviour is negotiated by
the peer's CDC-NCM descriptors and implemented by the firmware kernel, not by
this repository. qmult is reachable only on the gadget/emulator path. Any
"controller tuning" brief must first name a board and image and read back the
UDC family, speed, DMA mode and kernel config; the repository alone cannot
answer it.

## 3. Deterministic model

Implementation: `usb/catplay_iap2_usb/tests/ncm_ntb_model/` (host-only, `std`
only, no device or network APIs). Run:

```sh
cargo test -p catplay_iap2_usb --test ncm_ntb_model -- --nocapture
```

### 3.1 Modelled system

One FIFO netdev queue shared by audio, video and control; NTB aggregation with
a byte cap, a datagram cap and a flush deadline started by the first datagram in
an open NTB; a finite pool of USB requests; and a serialised USB service. A
datagram that cannot enter the queue is dropped (`QueueFull`); one larger than
the NTB byte cap is dropped (`Oversize`) instead of looping.

### 3.2 Equations

For datagram `i`:

- `S0_i` = enqueue time (socket acceptance is upstream and not modelled);
- `S1_i` = submission time of the request carrying it (the NTB is first
  sealed, then submitted; `S1_i` includes aggregation dwell and any wait for a
  free request slot);
- `S2_i` = completion of the request carrying it.

NTB seal: `min(first datagram deadline, bytes >= ntb_max_bytes, datagrams >=
ntb_max_datagrams)`. Request service:

```text
serialization(bytes) = ceil(bytes * 1e9 / service_bytes_per_sec)
service_start        = max(submitted, bus_free_at)
completed            = service_start + serialization(request_bytes) + request_overhead
bus_free_at          = completed
```

Stage samples are `S0->S1 = S1_i - S0_i`, `S1->S2 = S2_i - S1_i`,
`S0->S2 = S2_i - S0_i`. Percentiles are nearest-rank
(`ceil(p/100 * n)`-th smallest). `S0->S2` is computed per datagram; stage
percentiles are never added.

### 3.3 Parameter provenance

No parameter below is a verified target value. Defaults in `Config::default`.

| Parameter | Default | Provenance |
|---|---|---|
| Audio datagram | 1472 B | Derived: 352 stereo i16 frames = 1408 B (source packetisation) + 64 B assumed RTP/crypto/UDP/IPv6 allowance |
| Audio period | 7.333 ms | Derived: 352 frames / 48 kHz |
| Video | 70 × 1448 B per 16.667 ms | Assumption (60 fps, ~6.1 MB/s offered); not read from a target |
| Control | 300 B/s | Assumption (sparse keep-alive/control) |
| Aggregation deadline | 500 µs | Assumption, informed by #505 §2.4/§7 references; target timer unverified |
| NTB byte / datagram cap | 16 KiB / 32 | Assumption (typical aggregate sizes); target negotiated values unverified |
| USB service rate | 40 MB/s | Assumption (below the 60 MB/s HS 480 Mbps signalling rate); actual speed and DMA mode unverified |
| Per-request overhead | 5 µs | Assumption (submission/completion bookkeeping) |
| In-flight requests | 2 | Assumption; actual driver pool unverified |
| Queue capacity | 1000 | Hypothesis (kernel `tx_queue_len` default); must be read back |

Sweeps vary one of these at a time; they show model sensitivity only and do not
bracket any verified target value.

## 4. Hand-calculated fixtures

Each fixture is asserted exactly by the test target (full `Sample`/`Request`
equality where practical, not just exit status).

| Fixture | Setup | Exact expected result |
|---|---|---|
| A: deadline flush | 1 datagram 100 B; deadline 1 ms; 1 GB/s; no overhead | seal/submit 1 000 000 ns; complete 1 000 100 ns; one request |
| B: aggregate fills first | 2 × 100 B at 0 and 10 ns; NTB cap 200 B; deadline 1 ms | seal at 10 ns cancels the timer; one 200 B request completes at 210 ns |
| C: queue overflow | 100 B datagrams at 0/1/2/3 ns; NTB cap 1 datagram; queue 1; 1 GB/s | first completes at 100 ns; second submits at 100 ns and completes at 200 ns; the 2 ns and 3 ns datagrams are `QueueFull` drops |
| D: class FIFO/HOL | video 1000 B at 0; audio 400 B at 1 ms; control 300 B at 2 ms; 1 MB/s; one request slot | video 0→1 ms; audio and control share the next NTB, submitted 2 ms, completed 2.7 ms |
| E: percentile aggregation | two samples with swapped stage delays | `S0->S2` p99 = 1000 ns while stage p99 sum = 2000 ns |
| F: capacity aggregation | 100 B every 1 ms for 1 s; cap 10 datagrams; deadline 20 ms; 1 MB/s | 100 requests of 1000 B/10 datagrams; request `k` seals and starts at `9 + 10k` ms and completes at `10 + 10k` ms; `S0->S1` p99 = 9 ms and `S0->S2` p99 = 10 ms |

## 5. Matched-load and one-variable runs (model outputs only)

**These are synthetic model outputs, not measurements of any device.** Tables
are printed by the test target with `--nocapture`.

### 5.1 Matched-load matrix (10 s traces, default parameters)

```text
case                     class     offered delivered  s0-s1 p50  s0-s1 p99  s0-s2 p99     maxq
L0 idle/control          control        10       10     500000     500000     512500        1
L1 audio                 audio        1363     1363     500000     500000     541800        1
L2 video                 video       42000    42000     775400    2461000    2610800       48
L3 audio+video           audio        1363     1363     500000    1860374    2046974       49
L3 audio+video           video       42000    42000     776400    2461000    2646600       49
L4 audio+video+control   audio        1363     1363     500000    1860374    2046974       49
L4 audio+video+control   video       42000    42000     776400    2461000    2646600       49
L4 audio+video+control   control        10       10      10760      10960     421660       49
```

No drops at the default 40 MB/s service rate. Adding video moves audio's
`S0->S2` p99 from 0.54 ms to 2.05 ms in this model, and sparse control inherits
the video aggregate's service tail.

### 5.2 Head-of-line comparison (10 s, service constrained to 10 MB/s)

```text
audio   s0-s2 p99: audio-only =   652200 ns, audio+video+control = 9809774 ns
control s0-s2 p99: control-only = 535000 ns, audio+video+control = 1640200 ns
```

Model sensitivity only: bursty video serialisation dominates the tail of the
small audio and control packets on a shared FIFO request path. This motivates
the H2/H3 passive measurements in #780's audit; it does not prove a real
controller behaves this way.

### 5.3 One-variable sweeps

Aggregation deadline (10 s audio, other parameters fixed):

```text
deadline_us   requests      s0-s1 p50      s0-s1 p99
       100       1363         100000         100000
       300       1363         300000         300000
       500       1363         500000         500000
      1000       1363        1000000        1000000
      2000       1363        2000000        2000000
      5000       1363        5000000        5000000
     10000        682       10000000       10000000
```

Until the deadline exceeds the 7.33 ms audio period, each datagram flushes
alone; beyond it, pairs aggregate (`requests` iff halves) and dwell doubles.

NTB byte cap (10 s video, other parameters fixed):

```text
 cap_bytes   requests
      2048      42000
      4096      21000
      8192       8400
     16384       4200
     32768       2400
```

Service rate (10 s audio, other parameters fixed; expected is
`ceil(1472 B * 1e9 / rate) + 5 us`, exact because each request carries one
datagram):

```text
     bytes/s      s1-s2 p50       expected
     5000000         299400         299400
    10000000         152200         152200
    20000000          78600          78600
    40000000          41800          41800
```

Queue capacity (5 s audio+video+control at 8 MB/s modelled service):

```text
  capacity    drops       maxq  delivered
         1    14209          1       7477
         4    13309          4       8377
        16     9709         16      11977
        64        0         49      21686
       256        0         49      21686
      1024        0         49      21686
```

A larger FIFO never increases drops here, but it holds packet age: at
capacity 64 the queue reaches 49 datagrams with zero drops, while capacity 1
drops most of the offered load. Which side of that trade is acceptable is a
target question the model cannot answer.

All tables are deterministic model output. Sweep inputs are assumptions, not
verified target ranges, and no row is a V851SE or AX1800 measurement.

## 6. What remains unidentified

- The actual USB controller family (MUSB, ci_hdrc/ChipIdea, DWC2), link speed,
  DMA/PIO mode and IRQ attribution for each named board/image.
- Kernel version and `.config` for `cdc_ncm`/usbnet and configfs NCM.
- Negotiated NTB input/output and max-datagram sizes, aggregation/flush timer,
  and URB pre-post depth of the head unit and firmware kernel.
- The real `tx_queue_len`, qdisc, MTU and socket-buffer defaults, and whether
  the PCM datagram fragments at the interface MTU.
- Head-unit-side buffering and stack behaviour; no model output can substitute
  for H0/H1 observation.

These require the separately authorised read-only Stage-1 checklist already
recorded on #780 (provenance, kernel config, UDC/controller identity, speed and
descriptors, `cdc_ncm` binding, qdisc/MTU/buffer read-back, counters, IRQ and a
60 s idle delta), followed by matched-load passive measurement under a new
explicit authorisation. No knob change is authorised by this document.

## 7. References

- #505 and `docs/dashboard/LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md`
  (§2.4 USB/network, §4 profiling, §5 experiment design, §7 upstream NCM
  references).
- #780 completion audit and Stage-1 checklist comments (source SHA
  `70ddc99…`), and the later source receipts at `63f8e7e…`/`cb8dbf9…`.
- Linux CDC-NCM specification (NTB, NDP, aggregation) for mechanism names;
  Linux `cdc_ncm`/`f_ncm` for driver behaviour on the relevant peer side. The
  pinned target kernel source is not in this repository.
