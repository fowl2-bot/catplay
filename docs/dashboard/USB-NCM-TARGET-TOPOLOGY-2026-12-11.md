# USB NCM target topology and passive measurement plan: V851SE and AX1800M

**Orch #780 · 11 December 2026 · offline research only.**

This note closes the target-topology gap left explicit in
[USB-NCM-OFFLINE-MODEL-2026-12-10.md](USB-NCM-OFFLINE-MODEL-2026-12-10.md) §2 and §6
("neither target kernel or firmware image lives in this repository"). It reads
existing source and build metadata only. No dongle, head unit, USB controller,
radio or firmware was accessed, and no knob was changed.

Pinned inputs:

| Input | Pin |
|---|---|
| CatPlay | `b3398f954935b648eedd2ace9638408662e2bdfc` (`main`) |
| CatPlay firmware | `f086de0147a7a3bf574f3e0ee758117446f65744` (`test/v851se-20261121-reviewed`) |
| V851SE kernel source | Linux `7.2.13`, `linux-7.2.y` at `3c172eede0d6b889ead876f45cc843070209208f` |
| X1600 kernel recipe | Letux Linux `6.18.36`, `letux-6.18.y` at `a3d00c045d89b4944df82a7648c382c3a9cb1d3c` |

The exact Letux `6.18.36` tree is not present locally; kernel statements for
X1600 are therefore split into "6.18 base source" and "recipe/patch metadata".
The V851SE kernel mirror is present and was read at the pinned commit.

## 1. Target names

`V851SE` and `AX1800M` are board/port names, not USB controller names:

- CatPlay `README.md:35-40` lists the Allwinner V851S port as `V851S3` and the
  Ingenic X1600 port with vendor-ID label `AX1800M`.
- The X1600 board DTS is literally `model = "Carlinkit Mini Ultra (AX1800M)"`
  with `compatible = "carlinkit,mini-ultra", "ingenic,x1600"`
  (`catplay-firmware:meta-carlinkit-mini/recipes-bsp/carlinkit-mini-defconfig/files/arch/mips/boot/dts/ingenic/carlinkit-mini-ultra-nor.dts:9-11`).
- The firmware documentation says the AX1800M revision pairs an Ingenic
  X1600EN with an AIC8800 radio, and that the older AX1800 revision has NAND
  flash and is not supported by the current flashing package
  (`catplay-firmware:docs/Carlinkit Mini Ultra.md:5-7`).

So the two targets in this audit are the **Allwinner V851SE/V851S3** platform
and the **Ingenic X1600 AX1800M** platform. The radio chip is not the USB
controller on either.

## 2. Source topology

### 2.1 V851SE (Allwinner V851S)

| Property | Source-verified fact | Evidence |
|---|---|---|
| Architecture | ARM32, Allwinner V851SE; single-core (`CONFIG_SMP` not enabled) | `catplay-firmware:meta-sunxi/recipes-kernel/linux-sunxi/files/defconfig:273,300`; `.../v851s3-dtb/files/v851se-yunlian.dts:36-39` (64 MiB RAM) |
| Kernel | Linux 7.2.13, branch `linux-7.2.y`, SRCREV `3c172ee` | `catplay-firmware:meta-sunxi/recipes-kernel/linux-sunxi/linux-sunxi_git.bb:124-127` |
| USB controller | MUSB `allwinner,sun8i-a33-musb` at `usb@4100000`, IRQ 29; USB PHY `phy@4100400`; separate EHCI `usb@4101000` and OHCI `usb@4101400` children | `catplay-firmware:meta-sunxi/recipes-kernel/linux-sunxi/files/arch/arm/boot/dts/allwinner/sun8i-v853.dtsi:662-715` |
| Board USB mode | `&usb_otg { dr_mode = "peripheral"; usb-role-switch; status = "okay"; }`, PHY enabled | `catplay-firmware:meta-sunxi/recipes-kernel/v851s3-dtb/files/v851se-yunlian.dts:99-107` |
| Role split | In host mode the userspace role switch hands the PHY to the separately instantiated generic EHCI/OHCI pair; MUSB stays the device-side controller | `catplay-firmware:meta-sunxi/recipes-kernel/linux-sunxi/files/drivers/usb/musb/0003-usb-musb-sunxi-expose-userspace-role-switch.patch:4-11`; `.../0004-usb-musb-sunxi-hand-off-V821-PHY-to-linked-host-HCDs.patch:4-7`; `catplay-firmware:.ci/check-v851se-kernel-dtb.py:162-179` |
| CatPlay UDC (reference V851 profile) | UDC `musb-hdrc.2.auto`, role switch `4100000.usb`, role-switch name `4100000.usb` | `catplay-firmware:meta-carlinkit/recipes-bsp/carlinkit-otalib/src/boot/boot_platform.rs:251-256` |
| CatPlay UDC (Yunlian board profile) | UDC, role switch, role-switch name, MFi bus/address are deliberately `None`; CatPlay USB is not started until verified | `catplay-firmware:.../boot_platform.rs:284-297`; `.../boot/boot_ultra.rs:215-217` |
| Gadget config | `USB_MUSB_HDRC=y`, `USB_MUSB_DUAL_ROLE=y`, `USB_MUSB_SUNXI=y`, `MUSB_PIO_ONLY=y` | `catplay-firmware:meta-sunxi/.../defconfig:2012-2025` |
| NCM config | `USB_NET_CDC_NCM=y`, `USB_GADGET=y`, `USB_F_NCM=y`, `USB_CONFIGFS=y`, `USB_CONFIGFS_NCM=y` | `catplay-firmware:meta-sunxi/.../defconfig:1176,2075-2123` |
| DMA | Device mode is PIO-only. Host mode owns the port through EHCI/OHCI, which are separate bus-mastering HCDs; do not label the whole board "PIO". | `defconfig:2025`; `linux 7.2.13:drivers/usb/musb/musb_core.c:435-441,1793-1831,2418-2476`; `.../musb/sunxi.c:247,319-327,629-665`; role-split evidence above |
| CarPlay `cdc_ncm` patch | Applied to the host-side driver; maximizes NTB RX/TX and MTU, forces carrier up, matches the filter, and raises `MAX_QUEUE_MEMORY` from `60 * 1518` to `512 * 1518` | `catplay-firmware:.../linux-sunxi_git.bb:14`; `.../files/carplay/0001-cdc-ncm-fix-linking-with-generic-CarPlay-Headunits.patch:24-29,75-82,111-123,129-141,163-165,182-185` |

V851SE's CI contract states the same assumptions, including
`MUSB_PIO_ONLY=y  # current unverified throughput limitation`
(`catplay-firmware:.ci/check-v851se-kernel-artifacts.py:61-81`) and rejects
DWC2 (`:109-110`). It also requires `dr_mode = "peripheral"` for the CarPlay
gadget (`catplay-firmware:.ci/check-v851se-kernel-config.py:142-155`;
`.ci/check-v851se-kernel-dtb.py:150-160`).

### 2.2 AX1800M (Ingenic X1600)

| Property | Source-verified fact | Evidence |
|---|---|---|
| Architecture | MIPS32 (`CONFIG_MIPS=y`, `CONFIG_32BIT=y`); board OPP table spans 184 MHz to 1.104 GHz | `catplay-firmware:meta-carlinkit-mini/recipes-bsp/carlinkit-mini-defconfig/files/clk-mini-ultra-nor_defconfig:202-203,301`; `.../carlinkit-mini-ultra-nor.dts:13-38` |
| Kernel | Letux Linux 6.18.36, branch `letux-6.18.y`, SRCREV `a3d00c0` | `catplay-firmware:meta-carlinkit-mini/recipes-letux/linux-letux/linux-letux_6.18.bb:72-75` |
| USB controller | DWC2 dual-role OTG; CatPlay addresses it as `13500000.usb` for both UDC and role switch | `catplay-firmware:.../boot_platform.rs:151-156`; `.../linux-letux_6.18.bb` DWC2 patch set at `:36-38,45-46` |
| Board USB mode | `&otg { dr_mode = "otg"; usb-role-switch; vbus-supply = <&vbus_otg>; g-use-dma; device-using-dma = <1>; status = "okay"; }`, PHY enabled | `catplay-firmware:meta-carlinkit-mini/.../carlinkit-mini-ultra-nor.dts:479-494` |
| Gadget config | `USB_DWC2=y`, `USB_DWC2_DUAL_ROLE=y`, `USB_GADGET=y` | `catplay-firmware:.../clk-mini-ultra-nor_defconfig:1767-1774,1824` |
| NCM config | `USB_NET_CDC_NCM=m`, `USB_F_NCM=m`, `USB_CONFIGFS=m`, `USB_LIBCOMPOSITE=m`, `USB_CONFIGFS_NCM=y` | `catplay-firmware:.../clk-mini-ultra-nor_defconfig:1061,1848-1878` |
| DMA | DWC2 is DMA-capable when the core is not slave-only; host DMA is auto-selected in 6.18 base, and gadget DMA auto-selects from hardware capability. The DTS requests gadget DMA, but no reader for `g-use-dma`/`device-using-dma` was found in the 6.18 base `drivers/usb/dwc2` tree. Resolved value is unknown. | `linux 6.18:drivers/usb/dwc2/params.c:510-555`; board DTS `:484-485` |
| CarPlay `cdc_ncm` patch | Same CarPlay `cdc_ncm` change set as V851SE (including `MAX_QUEUE_MEMORY (512 * 1518)`) | `catplay-firmware:meta-carlinkit-mini/recipes-letux/linux-letux/linux-letux_6.18.bb:20`; `.../files/0004-cdc-ncm-fix-linking-with-generic-CarPlay-Headunits.patch:25-30,76-82,112-120,130-138,164-165,183-186` |

The defconfig text is not the resolved configuration. For example it contains
both `# CONFIG_DEBUG_FS is not set` and `CONFIG_DEBUG_FS=y`
(`clk-mini-ultra-nor_defconfig:2959,3124`), and both `# CONFIG_CPU_FREQ is not set`
and `CONFIG_CPU_FREQ=y` (`:378,3113`). Read the built `.config` (the CI does this
for V851SE) rather than inferring from these lines.

### 2.3 Common CatPlay software facts

- `NcmHelper::configure_for_carplay` changes IPv6 link-local addressing,
  RA/DAD sysctls and neighbour timers only. It sets no MTU, qdisc,
  `txqueuelen`, socket buffer or NCM aggregation parameter
  (`catplay:usb/catplay_iap2_usb/src/ncm_helper.rs:128-155`). A separate caller
  can also release the interface from NetworkManager (`:50-67`).
- UDC selection is exact when requested, errors when absent, and falls back to
  the alphabetically first UDC only when unset
  (`catplay:usb/catplay_iap2_usb/src/udc_helper.rs:13-57`).
- The host-side NCM resolver requires the selected USB attachment, active
  configuration 6, a `0x02/0x0d` interface bound to `cdc_ncm`, and exactly one
  netdev; it revalidates and fails closed (`catplay:catplay_carplay_rx_gadget/src/host_ncm_linux.rs:47-102`).
- The configfs NCM gadget sets `qmult = 10` and adds NCM only for the CarPlay
  variant (`catplay:usb/catplay_iap2_usb_gadget/src/gadget/gadget.rs:73,92-110`).
  `usb-gadget` 0.7.6 writes that value to the `qmult` configfs attribute
  (`usb-gadget-0.7.6:src/function/net.rs:102-104`;
  `catplay:Cargo.lock:4142-4144`).
- The recovery gadget writes `qmult = 1` and loads `libcomposite`/`configfs`
  (`catplay-firmware:meta-carlinkit/recipes-bsp/carlinkit-otalib/src/boot/recovery_gadget.rs:34-36,102-117`).
- The `g_iphone` composite driver's four `iphone_configs` contain no CDC-NCM
  interface (`catplay:usb/catplay_iap2_usb_host/g_iphone/gadget/configs.h:29-58`);
  the NCM function belongs to the separate `usb-gadget` path. Do not attribute
  `qmult` to `g_iphone`.
- The `g_iphone` iAP2 bulk transport uses `usb_submit_urb`, `kmalloc` buffers
  and a bounded request pool (`catplay:usb/catplay_iap2_usb_host/g_iphone/iap2_usb_bulk/iap2_usb_bulk.c:151,213,241,262,392,405`;
  `.../iap2_char/iap2_transport.h:7-9`). That pool is for iAP2 bulk, not for NCM.

## 3. Verified knobs versus hypotheses

### 3.1 Verified in source

| Knob / constraint | Verified value or mechanism | Evidence | Applies to |
|---|---|---|---|
| Configfs NCM `qmult` | CatPlay 10; recovery 1; kernel default 5. At high/super speed request queue length is `qmult * 2`, so 20, 2 and 10 respectively. Store is rejected while the function is bound (`refcnt != 0`). | `catplay:gadget.rs:73,95`; `catplay-firmware:recovery_gadget.rs:111`; `linux 7.2.13:drivers/usb/gadget/function/u_ether.h:19`; `.../u_ether.c:95-104`; `.../u_ether_configfs.h:98-130` | Gadget side only |
| `f_ncm` TX aggregation timer | `TX_TIMEOUT_NSECS = 300000` (300 µs), compile-time constant | `linux 7.2.13:drivers/usb/gadget/function/f_ncm.c:106-107,1147-1164,1568` | Gadget TX |
| `f_ncm` NTB and datagram limits | NTB IN/OUT 16384 B; `TX_MAX_NUM_DPE` 32; `MAX_DATAGRAM_SIZE` 8000 | `f_ncm.c:94-104,117,122-134` | Gadget |
| `f_ncm` segment size / MTU | Configfs `max_segment_size` default `ETH_FRAME_LEN` (1514), writable 0..8000 while unbound; MTU is set to `max_segment_size - ETH_HLEN` = 1500 by default | `f_ncm.c:1608-1657,1700`; `.../u_ether.c:50-54,788-790` | Gadget |
| `cdc_ncm` TX timer | `CDC_NCM_TIMER_INTERVAL_USEC = 400` (400 µs) default, runtime writable through `tx_timer_usecs` | `linux 7.2.13:include/linux/usb/cdc_ncm.h:83`; `drivers/net/usb/cdc_ncm.c:283-309` | Host side |
| `cdc_ncm` NTB defaults | RX/TX initial 16384 B, maximum 65536 B; default max datagram 8192 B; DPT maximum 40 | `include/linux/usb/cdc_ncm.h:55-61,71-78`; `cdc_ncm.c:578-603` | Host side |
| `cdc_ncm` read-only/writable attributes | `min_tx_pkt`, `ndp_to_end`, `rx_max`, `tx_max`, `tx_timer_usecs`; read-only negotiated `dwNtbInMaxSize`, `dwNtbOutMaxSize`, `wNtbOutMaxDatagrams`, `bmNtbFormatsSupported`, alignment/divisor values | `cdc_ncm.c:306-395` | Host side |
| `cdc_ncm` ethtool counters | `tx_reason_ntb_full`, `tx_reason_ndp_full`, `tx_reason_timeout`, `tx_reason_max_datagram`, `tx_overhead`, `tx_ntbs`, `rx_overhead`, `rx_ntbs` | `cdc_ncm.c:70-91,105-115` | Host side |
| USBnet queue memory | V851SE/X1600 kernels carry the CarPlay patch that changes `MAX_QUEUE_MEMORY` from `60 * 1518` to `512 * 1518`. At high speed `tx_qlen = MAX_QUEUE_MEMORY / hard_mtu` and `rx_qlen = MAX_QUEUE_MEMORY / rx_urb_size`; super speed multiplies by 5, other speeds use 4. | `linux 7.2.13:drivers/net/usb/usbnet.c:48-50,360-386`; CarPlay `cdc_ncm` patch `:163-165` | Host side |
| Netdev queue length | Default `DEFAULT_TX_QUEUE_LEN = 1000` for the NCM netdevs | `linux 7.2.13:include/net/pkt_sched.h:13`; `net/ethernet/eth.c:352` | Both |
| Qdisc availability | `CONFIG_NET_SCHED` is not set on either target defconfig | `V851SE defconfig:761`; `X1600 defconfig:646` | Both |
| Kernel tracing availability | `CONFIG_FTRACE`, `CONFIG_PERF_EVENTS`, `CONFIG_KPROBES`, `CONFIG_USB_MON`, `CONFIG_BPF_SYSCALL` and `CONFIG_DYNAMIC_DEBUG` are not set on the audited configs | V851SE `defconfig:99-106,216,450,1969,2997-3005,3171-3172`; X1600 `defconfig:85-92,189,394,1719,2924-2932,3077-3078` | Both |
| Tick rate | V851SE `HZ=250`; X1600 `HZ=1000` | `V851SE defconfig:369`; `X1600 defconfig:329` | Both |
| Debugfs | V851SE enabled (`CONFIG_DEBUG_FS=y`, MUSB `regdump`/`testmode`/`softconnect`); X1600 resolved value unknown because the defconfig has contradictory entries. DWC2 debugfs exposes `params`, `hw_params`, `dr_mode`, `state`, `fifo`, endpoint files and `regdump` when enabled. | `V851SE defconfig:3040-3042`; `linux 7.2.13:drivers/usb/musb/musb_debugfs.c:323-329`; `X1600 defconfig:2959,3124`; `linux 6.18:drivers/usb/dwc2/debugfs.c:780-801` | Both |
| Hardware timestamping / PTP | `CONFIG_NETWORK_PHY_TIMESTAMPING` and `CONFIG_PTP_1588_CLOCK` are not set | V851SE `defconfig:745,1462`; X1600 `defconfig:628,1309` | Both |

### 3.2 Hypotheses, not measurements

| Hypothesis | Why plausible | What would falsify it |
|---|---|---|
| Raising gadget `qmult` 5→10 lowers TX drops but raises worst-case queue age | Request pool doubles from 10 to 20 at HS; more packets can wait behind the UDC | Matched-load capture showing no drop difference and no age increase, or higher age without throughput gain |
| Raising `MAX_QUEUE_MEMORY` to 512×1518 lowers drops but increases tail latency | usbnet TX/RX queue depths scale with the patch; a FIFO holds packet age | Read-back MTU/NTB plus backlog/loss data showing no tail change or a real drop reduction |
| The `cdc_ncm` 400 µs aggregation timer dominates small audio packet dwell when the NTB is not full | Small 1472 B datagrams do not fill a 16 KiB NTB; a timer flush is required | `tx_reason_timeout` dominating while measured residence stays far below 400 µs, or timer sweeps showing no effect |
| Video bursts reduce timer waits but add head-of-line delay to audio and control | One FIFO NTB carries all classes; video fills the NTB and the USB request | Per-class delay data showing audio/control unaffected by video load |
| V851SE gadget PIO raises CPU per byte and tail latency under video | `MUSB_PIO_ONLY=y`; single core; CPU copy competes with softirq | DMA or CPU profiling (separately authorised) showing no CPU/byte difference and no tail change |
| DWC2 DMA lowers CPU per byte versus MUSB PIO but may have different descriptor/FIFO tails | DWC2 is DMA-capable; MUSB device mode is PIO-only | Paired capture on both boards with matched NTB/MTU showing no difference |
| Single-core scheduling, not USB serialization, dominates V851SE tails under video | One CPU serves IRQ, softirq, NCM copy, CatPlay and video | Softirq/process CPU and run-queue delay explaining the measured tail, or USB service-time accounting explaining it instead |
| `MAX_QUEUE_MEMORY` and NTB maximisation are additive wins | Both are in the same patch | One-knob-at-a-time data showing interaction or regression |
| EHCI/OHCI host mode and MUSB device mode have different NCM latency | Different HCDs and DMA paths | Role-stratified measurement showing no difference after matching speed/MTU |

## 4. What this changes in the existing #780 model

The model in `catplay:usb/catplay_iap2_usb/tests/ncm_ntb_model/` is deliberately
synthetic. Its parameter table (`USB-NCM-OFFLINE-MODEL-2026-12-10.md:102-120`)
should now be read with these source facts:

- In-flight requests on the CatPlay gadget TX path at high speed are **20**
  TX (and 20 RX) for `qmult = 10`, not 2. The model's `in_flight_requests = 2`
  is an assumption, not the current CatPlay default.
- Aggregation deadline is **300 µs** on the `f_ncm` gadget TX path and
  **400 µs** on the `cdc_ncm` host TX path, not a single 500 µs value.
- NTB byte/datagram caps of 16 KiB/32 match the `f_ncm` gadget defaults, but
  the host-side negotiated values must be read from `cdc_ncm` sysfs.
- Queue capacity 1000 matches the netdev default, but that is the stack queue,
  not the 20-request UDC in-flight pool. Do not collapse the two.
- `MAX_QUEUE_MEMORY` is a build-time patch, not a runtime knob, and its runtime
  effect is not directly readable.

No model or test change is made here; re-parameterising it belongs to a later
change after read-back.

## 5. Passive measurement plan

### 5.1 Principles

1. Read only; no knob writes, no traffic generation, no firmware or kernel change.
2. Identify the exact NCM netdev and its role before attributing any metric.
3. Match windows by load, role, speed, MTU, NTB size, CPU state and thermal state.
4. Report p50/p95/p99 per trial and then aggregate; never add stage percentiles.
5. Label every metric as exact, interval-censored, relative-only or unknown.
6. Change at most one knob in a later, separately authorised phase, with
   read-back and rollback.

### 5.2 Instrumentation actually available

Available read-only today: procfs/sysfs counters, netdev statistics, `ethtool`
statistics on `cdc_ncm`, `cdc_ncm` sysfs parameters, UDC state/speed, debugfs
register views where enabled, `dmesg`, `/proc/interrupts`, `/proc/softirqs`,
`/proc/net/softnet_stat`, `/proc/stat`, `/proc/<pid>/stat`, `/proc/net/snmp`,
`/proc/net/netstat`, `/proc/net/udp`, memory/load/thermal files.

Not available without a separate change: ftrace/tracefs, perf, kprobes, usbmon,
BPF, dynamic debug, `tc` qdiscs, hardware TX timestamps, PTP clock. Therefore
per-packet kernel enqueue/dequeue and URB completion timestamps are not
directly observable. A hardware USB analyser is a later, separately authorised
bench item and is not part of this plan.

### 5.3 Stage 0: provenance and read-back (no traffic change)

Record once per boot/session:

- Image and kernel build ID, kernel release, DTB hash, resolved `.config` hash
  from the build artifact (not `/proc/config.gz`; `IKCONFIG` is off).
- `uname -a`, `/proc/version`, `/proc/device-tree/compatible`, `/proc/cpuinfo`.
- `/sys/class/udc/*/{state,current_speed,maximum_speed,is_otg,function}`.
- For each NCM netdev: interface name, ifindex, MAC, MTU, `tx_queue_len`,
  driver symlink, USB attachment `busnum/devnum/bConfigurationValue`
  (use the exact-association logic in `host_ncm_linux.rs:47-102`).
- `cdc_ncm` sysfs: `rx_max`, `tx_max`, `tx_timer_usecs`, `ndp_to_end`,
  `dwNtbInMaxSize`, `dwNtbOutMaxSize`, `wNtbOutMaxDatagrams`,
  `bmNtbFormatsSupported`, alignment/divisor values.
- `ethtool -S` counter names and initial values; `ethtool -i` driver/version.
- Configfs gadget (if active): `qmult`, `max_segment_size`, `dev_addr`,
  `host_addr`, `ifname`.
- Debugfs register views where enabled: MUSB `regdump`, DWC2 `params`,
  `hw_params`, `dr_mode`, `state`, `fifo` (read-only).
- IRQ rows in `/proc/interrupts` for USB/EHCI/OHCI/DWC2/MUSB; softirq rows.
- CPU count, online CPUs, governor, frequency, thermal zones.
- 60 s idle delta of all counters to establish noise and to detect unrelated
  background traffic.

### 5.4 Stage 1: matched-load passive windows

Use ordinary CarPlay sessions; do not inject synthetic audio/video/control.
Classify each window from CatPlay's existing session/status metadata and from
per-second netdev bytes/packets, not from payload inspection.

Strata (at minimum):

| Stratum | Definition |
|---|---|
| L0 | Idle / control only |
| L1 | Audio only (media playback) |
| L2 | Audio + video (e.g. navigation or video surface) |
| L3 | Audio + video + control activity (UI interaction) |

For each window record: duration, role (host/device), HCD/driver, link speed,
MTU, negotiated NTB sizes, `cdc_ncm` timer, qmult (if gadget), offered bytes and
packets per direction, and the matching CatPlay stream metadata.

Matching rules: same role/HCD, same link speed, same MTU/NTB/timer, same
duration (±1 s), offered bytes and packet counts within a pre-declared band,
similar CPU frequency/thermal state, and no unrelated USB or network traffic.
Run ABBA blocks across strata and across boards; randomize window order.

Sampling:

- 1 Hz for slow counters (netdev, ethtool, UDP/IP, softnet, CPU, IRQ, memory).
- 100–250 Hz only for short backlog windows, reading a small fixed set of
  files; validate collector overhead by comparing collector-on/off runs.
- No per-packet logging during broad capture. Bounded marker traces are a
  separate #505-style instrumentation change, not this phase.

### 5.5 Metrics and estimators

**Loss and drops (exact counters):**

- netdev `tx_dropped`, `rx_dropped`, `tx_errors`, `rx_errors`,
  `rx_fifo_errors`, `rx_missed_errors`, `collisions`.
- `/proc/net/softnet_stat` dropped/backlog/time_squeeze deltas.
- `/proc/net/snmp` UDP `InErrors`, `RcvbufErrors`, `SndbufErrors`; IP reassembly
  failures; `/proc/net/udp` per-socket drops.
- `cdc_ncm` `tx_reason_*`, `tx_ntbs`, `rx_ntbs`, `tx_overhead`, `rx_overhead`.
- `dmesg` USB reset/error/disconnect lines, counted by pattern.
- CatPlay RTP sequence gaps from existing metadata, reported separately from
  kernel drops and concealment (#505 lines 104-112).

**CPU (exact deltas):**

- `/proc/stat` per CPU, `/proc/softirqs` NET_TX/NET_RX, `/proc/interrupts`
  per USB IRQ, `/proc/<pid>/task/*/stat` for CatPlay threads, context switches,
  run-queue delay where exposed, frequency and thermal state.
- Report CPU% and CPU time per delivered byte/packet; V851SE has one CPU, so
  attribute by thread/IRQ, not by core.

**Queue residence (interval-censored):**

- Exact per-packet S0→S2 is not observable on these configs. Define:
  - `A(t)`: arrival count at the socket/driver boundary (CatPlay send count or
    UDP OutDatagrams deltas for the isolated NCM flow).
  - `D(t)`: departure count (`netdev tx_packets`, i.e. TX completions).
  - Backlog `B(t) = A(t) - D(t)` (adjust for drops).
- Under FIFO and no drops, estimate the virtual delay
  `d(t) = inf{s >= 0 : D(t + s) >= A(t)}` and take its p50/p95/p99. Sampling
  interval is an explicit censoring error; report it as a bound, not a
  precise value.
- With drops, report the loss fraction separately and compute residence only
  for delivered packets; never silently treat drops as infinite latency.
- NTB-level aggregation is characterised by `tx_ntbs` and the
  `tx_reason_*` split, plus inter-NTB spacing from counters. This gives
  aggregation dwell and flush-reason distribution, not per-packet residence.
- Any future bounded marker trace or kernel tracepoint can tighten these to
  exact per-packet values; that requires a separate change and authorisation.

**Percentile discipline:**

- Compute quantiles per trial, then aggregate trials (median of p95 etc. with
  interval), and report the distribution of p99 across trials.
- Use block/session bootstrap for time-correlated samples; report effective
  sample size.
- 20 valid trials are exploratory only; target ≥1000 effectively independent
  samples per condition for a rough tail estimate. Zero errors in 1000
  opportunities is still not proof of zero risk (#505 lines 408-417).
- Report max, deadline misses, and unmatched/missing samples, not only
  percentiles.

### 5.5.1 Clock domains and evidence labels (reconciliation with #505)

Every timestamp or counter in §5 belongs to exactly one clock domain, per
`LATENCY-LAB-EVIDENCE-ADDENDUM-2026-12-11.md` §3. Cross-clock subtraction
requires an explicit affine map, a stated validity epoch and propagated rate
uncertainty; equal nominal rates or a shared packet timestamp do not make two
domains one clock. USB/host timing here is `C-usb` and is not precise wire
time.

| #780 metric | Clock domain | Evidence label | Notes |
|---|---|---|---|
| UDC state/speed, debugfs register views | C-usb (host controller/gadget/NCM timing) | Exact read-back | Read-only; usbmon time is not precise wire time |
| netdev tx/rx packets, bytes, drops, errors | C-usb / kernel | Exact counter | Completion at the HCD boundary, not head-unit receipt |
| `cdc_ncm` `tx_reason_*`, `tx_ntbs`, `rx_ntbs`, overhead | C-usb | Exact counter | Aggregation dwell and flush reason, not per-packet residence |
| `/proc/interrupts`, `/proc/softirqs`, `/proc/stat`, frequency/thermal | C-dongle (dongle monotonic) in device role; host kernel clock in host role | Exact delta | CPU/IRQ attribution, not USB service time |
| Virtual delay `d(t)` backlog estimator | C-usb arrival/departure counts | Interval-censored | Sampling interval is an explicit censoring error |
| CatPlay RTP sequence gaps | C-stream | Exact sequence evidence | Reported separately from kernel drops (#505 §2.4) |
| Head-unit receipt, playout or speaker emission | C-hu | Unknown / not observable | Requires a calibrated external reference; no absolute claim |

Rules carried over from #505 §4 and §5: report intervals, not bare points;
sum systematic bounds conservatively; treat drops as loss, not infinite
latency; and never describe accepted or buffered frames as presented.

### 5.6 Stage 2: one-knob-at-a-time (plan only; not authorised here)

Only after a separate explicit authorisation, with read-back and rollback:

| Order | Knob | Change | Availability | Main confound |
|---|---|---|---|---|
| K1 | `cdc_ncm/tx_timer_usecs` | 400 → 100 → 1000 | Runtime sysfs | Aggregation vs burst/queue |
| K2 | `cdc_ncm/rx_max`, `tx_max` | negotiated → 16 KiB → 32 KiB | Runtime sysfs; may reset URBs | NTB service vs queue age |
| K3 | `cdc_ncm/ndp_to_end` | N → Y | Runtime sysfs | NDP placement/serialization |
| K4 | MTU | 1500 → negotiated max | Runtime `ip link` | Fragmentation vs serialization |
| K5 | `tx_queue_len` | 1000 → 64 → 512 | Runtime `ip link`; may be inert with `NET_SCHED` off | Queue age vs drops |
| K6 | gadget `qmult` | 10 → 5 → 2 | Configfs, requires unbound/rebind | Request pool; session interruption |
| K7 | gadget `max_segment_size` | 1514 → 8000 | Configfs, requires unbound/rebind | MTU/aggregation; session interruption |
| K8 | Role/HCD | device ↔ host | Operational mode, not a tuning knob | Entire path changes; stratify, do not compare as "knob" |
| K9 | `MAX_QUEUE_MEMORY` | 60×1518 ↔ 512×1518 | Build-time only | Not in this phase |
| K10 | `f_ncm` TX timeout | 300 µs fixed | Build-time only | Not in this phase |

For each knob: read before, write once, read back, run the same matched load,
restore, read again, and verify counters return to baseline. Reject a run if
the read-back differs, if drops increase without a declared reason, or if the
session/route changed.

### 5.7 Stop conditions

Stop and report rather than tune if: role or interface identity is ambiguous;
the USB attachment changes; unexpected playback or route change occurs; a
counter resets; the collector's own CPU cost is not demonstrably small; a knob
write does not read back exactly; or any audio/video quality or drop metric
regresses beyond its pre-declared bound.

## 6. Unknowns and gates

Explicit unknowns that this audit cannot resolve from source:

1. Which HCD actually owns the host-mode transfer at a given moment on
   V851SE (EHCI vs OHCI vs MUSB host), and the exact UDC instance for the
   Yunlian board (deliberately unset in `boot_platform.rs:284-297`).
2. Resolved DWC2 gadget/host DMA on X1600: the DTS requests gadget DMA, but
   the 6.18 base DWC2 tree does not read `g-use-dma`; the Letux delta is not
   present locally.
3. Actual negotiated NTB IN/OUT, max datagrams, `cdc_ncm` timer, MTU and
   `hard_mtu` at runtime.
4. Actual `tx_queue_len`, qdisc behaviour (with `NET_SCHED` off), and effective
   in-flight request depth per path.
5. Whether `usb_f_ncm`, `cdc_ncm`, `libcomposite` and `configfs` modules are
   installed/autoloaded in the AX1800M image (they are built as modules; module
   packaging is not established by these layer files).
6. Resolved X1600 debugfs and CPU frequency configuration (contradictory
   defconfig entries).
7. Whether the car-facing direction in a given product mode is the host
   `cdc_ncm` path or the gadget `f_ncm` path. Both exist in CatPlay; this must
   be read from UDC state and driver binding, not assumed.
8. Head-unit NCM implementation, its aggregation timer, buffers and jitter
   policy; entirely opaque from this repository.
9. Actual link speed (full/high/super), bus topology, IRQ affinity and
   controller revision on each board.

Gates before any numbers become target claims: (a) read-only Stage-0 access to
a named board/image, (b) matched-load passive capture authorisation,
(c) kernel instrumentation only if exact per-packet residence is required,
(d) one-knob change authorisation, and (e) independent hardware reference for
wire-level timing.

## 7. References

- #505: `docs/dashboard/LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md`
  §2.4 (USB network path, lines 227-247), §4 (profiling, lines 330-360),
  §5 (experiment design, lines 395-440).
- #780: `docs/dashboard/USB-NCM-OFFLINE-MODEL-2026-12-10.md` and
  `usb/catplay_iap2_usb/tests/ncm_ntb_model/`.
- CatPlay source at `b3398f9`; CatPlay firmware at `f086de0`;
  V851SE Linux 7.2.13 at `3c172ee`; Letux Linux 6.18.36 recipe at `a3d00c0`.
- Linux CDC-NCM specification (NTB/NDP/aggregation) for mechanism names;
  Linux `cdc_ncm`/`f_ncm`/`u_ether` for driver behaviour.
