# Forkable Android + CUA on Firecracker / Cloud Hypervisor — POC design & plan

Status: draft for decision · 2026-12-26
Scope: Android first (ms-class fork/clone + Computer Use Agent), iOS secondary.
Companion inputs: research notes in conversation; all claims below link to primary sources.

---

## 1. TL;DR

1. **Build the fork primitive on Cloud Hypervisor, not Firecracker or crosvm.**
   Cloud Hypervisor ≥ v54 has `memory_restore_mode=copyonwrite`: restored VMs map the snapshot
   memory file `MAP_PRIVATE`, share its page cache with every other clone, copy nothing up front,
   and keep writes private. v55 adds **delta snapshots** of restored VMs that write only changed
   pages (reflink + dirty pages). That is the closest thing in open source to "fork a running
   Android VM in milliseconds, many times, with shared RAM".
   - **crosvm** restores memory eagerly via `read_exact` into fresh guest RAM
     (`vm_control::do_restore` → `GuestMemory::restore`): every clone duplicates all RAM, restore
     scales with RAM size, and crosvm's own book calls snapshotting "highly experimental …
     100% not supported". Cuttlefish snapshots work, but they are checkpoint/restore, not a
     fork engine.
   - **Firecracker** has the right memory model (`File` backend = `MAP_PRIVATE` page-cache sharing,
     §5.5 of its snapshot docs) but no in-tree GPU/display and weaker delta-snapshot tooling; it is
     a good fallback (Track C), not the primary bet.
2. **Android userspace: redroid-style AOSP on Cloud Hypervisor, rendered in-guest (SwiftShader),
   with ADB over TCP + droidVNC/screencap for pixels.** Cuttlefish cannot run on Cloud Hypervisor
   (its VM manager supports only crosvm, QEMU, gem5) and CH has **no** virtio-gpu (and generic
   vhost-user explicitly says virtio-gpu "is known to not work"). A Cuttlefish image needs
   virtio-gpu for display; redroid does not — this is the path of least resistance and already
   proven on Firecracker (ZoneTwelveWorkspace/android-sandbox boots Android 14/16 on FC with
   `redroid_gpu_mode=guest`). **Risk:** Android-on-CH specifically has no public prior art I
   could find; de-risk it in week 1 before committing.
3. **Keep Cuttlefish + crosvm as Track A baseline** in parallel: it is Google's reference Android
   device, snapshots are supported today, and it gives us a behavioral oracle and a working
   end-to-end CUA demo within ~2 weeks. It will not meet the ms-fork / density goal.
4. **CUA layer: agent-device** (MIT, CLI + stdio MCP + Node SDK). Put clones behind
   `agent-device proxy` + a lease/pool service (Simlock-style via `open` without `--serial`), or
   start with `--serial 127.0.0.1:<port>` for the first demo. Budget awareness: every extra hop
   costs more than the VMM restore itself.
5. **Latency reality check.**
   - VMM resumed → tens of ms (no RAM copy). This is achievable.
   - ADB connected → roughly 50–300 ms after vCPU resume if the network config is unchanged.
   - First agent snapshot/interaction → hundreds of ms to ~1 s (ADB round trips, uiautomator dump,
     SwiftShader screencap).
   - "Agent-ready in < 1 s" is a credible POC target; "millisecond CUA" is not. Hosted providers
     connect in 3.5–11 s, so even 1 s is a 4–10× differentiator. **Measure, don't assume.**
6. **iOS: no open, verified ms-fork path.** iOS Simulator is processes on macOS; Apple
   Virtualization.framework has no confirmed public save/restore API (doc URL 404'd); Corellium
   (CHARM type-1 ARM hypervisor) is the only virtual-iOS vendor with a plausible clone primitive
   but pricing/API are gated. Defer iOS out of this POC; if needed, use warm macOS-host pools
   (seconds, not ms) or commercial Corellium.

Recommended POC: **6–8 engineer-weeks, 1–2 engineers**, organized as a 3-day kill/go spike (P0)
followed by two parallel tracks (A: Cuttlefish baseline; B: CH + redroid fork engine) and CUA
integration.

---

## 2. Goals, non-goals, assumptions

**Goals**
- G1: From one warm Android "golden" template, create N independent clones and start the agent
  loop on each in well under the 3.5–11 s hosted-provider connect time; target sub-second
  agent-ready p50.
- G2: Each clone is genuinely isolated: separate RAM writes (COW), separate writable disks, own
  network identity, own re-identifiable Android userspace.
- G3: A clone can be checkpointed/branched cheaply (delta snapshot) and restored again.
- G4: CUA works through agent-device without custom forks: accessibility tree + selectors + refs
  + screenshots + replay.
- G5: Compare honestly against hosted clouds (price, connect, snapshot/clone).
- G6: POC runs on the existing Firecracker/CH infrastructure (Linux hosts with KVM).

**Non-goals (POC)**
- 3D GPU acceleration (gaming, Maps, video-heavy apps). The only snapshot-compatible Cuttlefish
  mode is 2D guest SwiftShader; CH has no virtio-gpu. Treat GPU as a separate research track.
- Play-Integrity/attestation-grade device spoofing, camera/sensors/NFC fidelity (redroid lacks
  them; Cuttlefish emulates many), iOS ms-fork, multi-tenant hostile-security hardening,
  production billing.

**Assumptions (validate in P0)**
- Linux hosts (x86_64 or arm64) with KVM, kernel ≥ 5.16 (Firecracker `clock_realtime` needs it;
  CH needs modern KVM too), XFS or btrfs with reflink on the VM storage filesystem.
- Hosts in a CPU compatibility class are homogeneous (snapshot/restore is pinned to CPU feature
  set + exact guest kernel; CH v55 even added CPUID compatibility checks).
- Images: AOSP-based (redroid or Cuttlefish AOSP builds) for POC, not Google Play images.
- Agent runs on the same Linux host as the VMM (or one hop away) so ADB latency is minimal.

---

## 3. What "fork/clone in ms" actually means

Separate the latency ladder and measure each rung:

| Rung | Event | Expectation (hypothesis, to measure) | Bound by |
|---|---|---|---|
| L0 | VMM state mapped + vCPUs resumed | **tens of ms** on CH `copyonwrite`; ~100 ms for UFFD cold pages; crosvm eager restore = RAM_size / memcpy (+ lz4 decode if compressed) | kernel mmap/page faults, vCPU restore, device state |
| L1 | Guest answers on its unchanged network | + few ms (ARP/L2; per-clone netns means no DHCP) | guest virtio-net + ARP |
| L2 | `adb connect` succeeds / `get-state` = device | + ~50–300 ms | adbd reconnect, host adb server, TCP setup |
| L3 | agent-device `open` + first snapshot (accessibility tree) | + ~0.3–1.0 s | uiautomator dump, SwiftShader composition, JSON parse |
| L4 | Interactive loop (tap → settle → snapshot, screenshot) | ~0.1–1 s per step | CPU-rendered UI; ADB round trips |

Evidence for each bound:
- CH v54.0: "`memory_restore_mode=copyonwrite` maps the snapshot memory file copy-on-write …
  nothing is copied up front, pages fault in from the page cache — so many VMs restored from the
  same snapshot share it — and guest writes stay private to each VM." v55: delta snapshots only
  write changed pages; `ondemand_no_background_fetch_pages` added.
- crosvm: `do_restore` restores vCPUs/irqchip, then `vm.get_memory().restore(...)` and logs
  "snapshot: memory restored {MB} in {ms}"; `GuestMemory::restore` does `read_exact` over the
  data ranges (optional LZ4). No sharing between clones.
- Hosted provider connect medians (agent-device router, 7-day data as of 2026-12-25): ADC 3.5 s,
  Limrun 3.7/4.0 s, run.cloud ~4 s, Revyl iOS 11 s. run.cloud's "<200 ms warm resume" applies to
  its Linux code sandboxes, not Android devices — that is precisely the gap we're aiming at.

**Product primitives** (different semantics, different costs):
- **Resume** — restore a specific snapshot of the *same* logical device. State continuity; guest
  wall clock is stale, ADB drops and must reconnect, host-side secrets persist. Use for
  checkpoint/restore of a long-running session.
- **Fork** — fan out N clones from a *golden template* (launcher idle, no target app running).
  Each clone is re-identified and launches the app fresh after restore. This is the CUA fan-out
  primitive, and the one that avoids stale app-level RNG and identity leakage.

---

## 4. VMM and hypervisor stack comparison

| | **Cloud Hypervisor** | **Firecracker** | **crosvm (+ Cuttlefish)** | **rust-vmm** |
|---|---|---|---|---|
| Role | Full-featured rust-vmm VMM (`vmm` + `virtio-devices`) | Minimal microVM | ChromeOS/Android VMM; Cuttlefish VM manager | Crates (`kvm`, `vm-memory`, `vm-virtio`, `vm-device`, `vhost`, `linux-loader`, `acpi_tables`, `vm-fdt`, …) + separate `vhost-device-*` daemons |
| Devices in tree | virtio-block, net, console, vsock, balloon, pmem, rng, rtc, watchdog, vhost-user-fs/net/blk, VFIO, vDPA, IOMMU | virtio-net, block, vsock, serial, balloon, rng, pmem; PCI hotplug & VFIO preview | virtio-gpu (virgl/gfxstream/2D), input, sound, fs, net, block, vsock, console, USB, etc. | Not a VMM. `vhost-device-gpu` (virglrenderer incl. venus; gfxstream partial, 2D output only), `-input`, `-sound`, `-scsi`, `-media`, `-vsock`, … |
| GPU / display | **None.** Generic vhost-user: Virtio-GPU "known to *not* work" (needs `VHOST_USER_GPU_SET_SOCKET`) | **None** | **Yes** — required by Cuttlefish display | vhost-device-gpu exists but cannot plug into CH today |
| Snapshot memory restore | eager `copy`; **`ondemand` / `ondemand_no_background_fetch_pages` (UFFD)**; **`copyonwrite` (mmap MAP_PRIVATE snapshot file, shared page cache)** | `File` (MAP_PRIVATE lazy COW page-cache sharing), `Uffd`, `SharedMemfd` (UFFD + memfd) | Eager copy into private RAM (`read_exact`); snapshot format unstable | crates only |
| Delta / incremental snapshot | **Yes** — delta snapshot of a copyonwrite-restored VM (changed pages only, reflink of base) | Diff snapshots (DPR, must merge with base for restore); `track_dirty_pages` | No shipped delta; snapshot = new full file set | — |
| Snapshot maturity | Supported, actively improved (v54/v55 notes) | Supported; well-documented constraints | "Highly experimental … not supported" (crosvm book), yet used by Cuttlefish `cvd snapshot_take` | — |
| Notable snapshot constraints | copyonwrite: plain private RAM only (no shared/hugepages/VFIO/vDPA/mergeable/pvmemcontrol/hotplug fields, page-aligned single-region extents), snapshot memory file immutable and on same reflink FS for delta, no prefault. UFFD: no VFIO, vhost-user backends need PAGEFAULT; `/dev/userfaultfd` ACL or `vm.unprivileged_userfaultfd=1` | Same kernel/host CPU config; backing disks, TAPs, vsock socket must exist at same relative paths (or be overridden); vsock reset on snapshot; guest wall clock frozen (`clock_realtime` on x86 kvm-clock); VMGenID re-seeds kernel CRNG | Only crosvm; single-instance; Cuttlefish flags `--snapshot_compatible --enable_virtiofs=false --enable_usb=false --gpu_mode=guest_swiftshader`; 3D GPU restore unsupported; QEMU unsupported | — |
| Best role here | **Primary fork engine (Track B)** | Fallback fork engine (Track C) + existing platform | **Baseline & fidelity oracle (Track A)**, possible patched-COW contingency | Building blocks; do not write a VMM for the POC |

Takeaways:
- **CH wins on fork mechanics** (explicit COW, delta snapshots, maintenance velocity) and loses on
  devices (no GPU). Android-with-software-rendering does not need a GPU device; Cuttlefish does.
- **crosvm is not a fork engine** without patching: making `GuestMemory::restore` map the snapshot
  file `MAP_PRIVATE` (COW) per region instead of `read_exact` is the single highest-leverage patch
  if Cuttlefish fidelity is mandatory (Track D contingency, upstream-discussion-worthy, not POC).
- **Firecracker** is already in the platform and has shared page-cache restore, but no virtio-gpu
  (same redroid requirement) and no first-class delta snapshots; it is a solid A/B comparison.

---

## 5. Android-specific blockers and how the design answers them

1. **Display / GPU is the gating constraint.**
   - Cuttlefish display requires virtio-gpu; snapshot-compatible mode is `guest_swiftshader` (2D,
     CPU). 3D GPU + snapshot is unsupported.
   - CH has no virtio-gpu; vhost-user virtio-gpu is explicitly non-functional in CH.
   - redroid-on-FC works with `androidboot.redroid_gpu_mode=guest` (SwiftShader) and can also be
     booted on CH, where it presents the same GPU-less interface as FC. Pixels are pulled from
     inside the guest: `screencap`/droidVNC-NG (as android-sandbox does), or Compose/SurfaceFlinger
     via in-guest encoder later.
   - Consequence: POC targets CPU-rendered 2D UI at modest resolution/FPS (android-sandbox defaults
     480×854@30 fps). Accept slower heavy UI; CUA mostly reads the accessibility tree.

2. **Kernel.** Need an Android-capable kernel: `binder` (+ hwbinder/vndbinder), ashmem via
   `CONFIG_ASHMEM` or memfd shim (`androidboot.use_memfd=1`), Android cgroup/selinux bits. FC/CH do
   not provide the host modules redroid-in-Docker relies on, so use the android-sandbox recipe
   (`kernel/android.fragment`, `android16.fragment`, `ashmem-memfd-compat.patch`, direct-boot
   `vmlinux`). Expected to carry over to CH unchanged; verify.

3. **Container-style userspace init.** redroid's `/init` expects mounts, `/dev/device-mapper`
   symlink, network setup, and `androidboot.*` args (`init=/fc-init` shim in android-sandbox).
   On CH: direct kernel boot (`--kernel`, `--cmdline`) with the same shim or a cleaner initrd;
   pass `androidboot.hardware=redroid androidboot.use_memfd=1 androidboot.redroid_gpu_mode=guest
   androidboot.redroid_width=480 androidboot.redroid_height=854 androidboot.redroid_fps=30`-style
   args. On AArch64 with direct kernel boot, add `acpi=on` (needed by the VM Generation ID
   device, see below).

4. **Network without touching the guest.** The snapshot captures guest IP/MAC/routing
   (`172.30.0.2/30` on eth0, default via `172.30.0.1`). Two options:
   - **Per-clone network namespace (recommended):** each clone gets its own netns, a veth pair,
     tap at `172.30.0.1/30`, and NAT/forwarding. The guest configuration is identical for all
     clones, so **nothing in the guest needs to re-DHCP** and there is no IP conflict. Host exposes
     clone services through per-clone loopback ports forwarded into the netns (ADB 5555, VNC,
     future gRPC), allocated from a port range. Cost: one netns + veth + tap per clone (cheap:
     hundreds is fine; measure).
   - Alternative: bridge + unique IP per clone + DHCP renewal (`network_overrides` in FC;
     CH external FDs). More guest churn, slower L1, and DHCP after restore is flaky. Use only if
     netns proves operationally awkward.

5. **ADB and the CUA transport.**
   - `adbd` listens on TCP 5555 inside the guest (redroid default). The agent host runs an `adb`
     server; clone endpoint = `127.0.0.1:<port>` (forwarded to guest 5555).
   - Snapshot/restore resets host-side TCP; host adb must `connect` again after L0. Because the
     guest side survives in memory, no `wait-for-device` boot wait is needed — just reconnect.
     Retry/backoff belongs in the fork controller, *before* handing the serial to agent-device.
   - agent-device needs `adb` on PATH and accepts `--serial`. Pooled/leased semantics come from
     `agent-device proxy` on the device host (bearer token, leases expire after 5 min idle); the
     `open` command without `--serial/--udid` lets a service in front pick a device by spec
     (`--os`, `--image-tag`, `--device-mode`, `--device-baseline`, `--vendor`, …), which is how
     Simlock-style own pools are documented. POC start: hand out a serial per clone directly;
     POC end: proxy + lease API.

6. **Clone identity / RNG / time.** After restore, every clone is a byte-identical copy of the
   template's userspace. Needed before the agent sees the device:
   - **Kernel entropy / time:** CH v54 added a VM Generation ID device (always present, value
     changes on every restore; x86_64 and AArch64). Before it, all VMs restored from one snapshot
     produced identical `/dev/urandom` until reseeded. Guest kernels built with `CONFIG_VMGENID`
     reseed the kernel CRNG after restore (verify the Android kernel config, and `acpi=on` for
     AArch64 direct boot). Apps that seed their own RNG (BoringSSL/OpenSSL) keep that state and
     must draw fresh randomness. Guest wall clock resumes from snapshot time; fix via guest-side
     time sync (`date`/NTP) or CH restore options where available.
   - **Per-clone re-identification hook:** an in-guest script or tiny daemon invoked over ADB right
     after reconnect (before agent handoff): set Android ID (`settings put secure android_id …`),
     advertising ID, device/hostname, clear keyguard; restart or force-stop app processes so each
     clone's app draws fresh BoringSSL/OpenSSL entropy. Deep identity (Play Integrity, hardware
     attestation, Wi-Fi MAC) is out of POC scope and fails on all virtual devices anyway.
   - **Prefer Fork-over-checkpoint for fan-out:** template has no target app running; clones launch
     the app after restore so app-level state and RNG are fresh by construction. Re-identification
     then only needs Android ID + time + launcher state.
   - Boot-id/serial: ADB serial is host `ip:port`; `ro.serialno` immutability only matters for apps
     that read it (restricted since Android 10). Note as follow-up.

7. **Snapshot-compatibility hygiene.**
   - Build the golden template once per (image, kernel, host CPU class); freeze after warm-up
     (launcher ready, helper APK/VNC installed, animations off, unnecessary packages disabled).
   - Flush disks (`sync`) and quiesce the guest before snapshotting (Cuttlefish suspend does this;
     on CH/FC pause vCPUs via API before snapshot). Ensure no in-flight downloads, no active
     Play/OTA updates.
   - Disks: raw images; per-clone writable copies via reflink from the quiesced template snapshot
     (consistent with the RAM snapshot). Keep reflink FS for template store, delta snapshots, and
     clone disks.
   - Template versioning: host kernel, CH version, guest kernel, image digest, vCPU/memory shape
     are part of template metadata; restore rejects mismatches.

8. **Security/isolation.**
   - `MAP_PRIVATE` COW is kernel-enforced; clones cannot read each other's post-restore writes.
     Page-cache sharing is read-only sharing of the immutable snapshot file. Keep snapshot memory
     files immutable (CH: truncation → `SIGBUS`, in-place edit corrupts guests) and permissions
     0600; consider LUKS/encrypted storage at rest; templates contain app data and tokens.
   - Per-clone netns prevents east-west traffic by default. Don't expose ADB or VNC ports beyond
     127.0.0.1; ADB has no auth worth relying on (android-sandbox explicitly warns).
   - Residual side channels (page-cache timing, CPU) exist, same as any COW-fork system; acceptable
     for single-tenant POC, document for multi-tenant.

---

## 6. Proposed architecture (Track B: forkable Android on Cloud Hypervisor)

```
                       ┌──────────────────────────── fork controller (Go) ───────────────────────────┐
                       │  template store (XFS/btrfs reflink)      clone table (id, ports, netns, pid)  │
                       │  golden snapshot + delta branches         lease/port allocator                │
                       └──────┬───────────────────────────┬──────────────────────────────┬─────────────┘
                              │ restore (CH API/socket)   │ reflink disks, netns/veth/tap │ re-identify, register
                              ▼                           ▼                              ▼
   ┌──────────────────────────────────────────────────────────┐               ┌────────────────────────┐
   │ Cloud Hypervisor (per clone, own netns)                  │               │ ADB bridge (socat/port│
   │  virtio-blk: per-clone reflinked raw disks                │               │ forward) → 127.0.0.1:p │
   │  virtio-net: tap 172.30.0.1/30, NAT inside netns          │               └───────────┬────────────┘
   │  virtio-console / vsock / rng / balloon                   │                           │
   │  memory: MAP_PRIVATE of shared snapshot memory file       │                           ▼
   │  ┌─────────────────────────────────────────────────────┐  │               ┌────────────────────────┐
   │  │ Android 16/14 (redroid userspace, AOSP kernel)      │  │               │ agent-device proxy /   │
   │  │  SurfaceFlinger → SwiftShader (guest CPU)           │  │               │ lease service (Simlock)│
   │  │  adbd :5555   droidVNC-NG   reidentify hook         │  │               └───────────┬────────────┘
   │  └─────────────────────────────────────────────────────┘  │                           │
   └──────────────────────────────────────────────────────────┘                           ▼
                                                                    agent-device CLI / stdio MCP / Node SDK
                                                                    (snapshot, press, type, screenshot, replay)
```

### 6.1 Template lifecycle
1. `template build`: boot CH VM (normal, writable disks) from kernel + rootfs + `/data`; wait for
   `sys.boot_completed=1`; install helper APK(s), configure, disable animations/unneeded packages;
   `sync`; pause vCPUs; snapshot via CH API → `templates/<id>/<rev>/` (`state`, `memory-ranges`,
   `config`); disks captured alongside (reflink into template dir).
2. `fork(template, n, spec)` per clone:
   - allocate clone id, netns/veth/tap (fixed guest addrs, unique host veth subnet), host loopback
     ports, reflink-clone writable disks from template snapshot;
   - `CH --restore source_url=file://…/rev,memory_restore_mode=copyonwrite` with overrides for
     disks/network/serial; restore returns with vCPUs running (or resume via API);
   - wait L1/L2: ARP/ping + `adb connect 127.0.0.1:<port>` + `get-state`;
   - run re-identification hook (clone UUID, time, Android ID, restart target app if spec says
     "resume-with-app"), launch app if needed;
   - register endpoint and return handle (+ timings for each rung).
3. `checkpoint(clone)` → CH snapshot (delta if clone originated from a COW restore and FS supports
   reflink; full otherwise); snapshot dir shares base `memory-ranges` by hardlink/symlink.
4. `destroy(clone)` → kill CH, remove netns/veth, remove per-clone disks; idempotent, leak-checked.

### 6.2 API surface (internal POC)
- `POST /v1/templates` (build from image ref) · `GET /v1/templates`
- `POST /v1/templates/{id}/fork` `{n, spec{app, resolution, fps}}` → `[{clone_id, adb_serial, timings}]`
- `POST /v1/templates/{id}/branch` `{from_clone, name}` (delta snapshot)
- `DELETE /v1/clones/{id}` · `GET /v1/clones/{id}/metrics`
- `POST /v1/clones/{id}/reidentify` (internal), `GET /healthz`
Two-phase internally: respond with `{clone_id, adb_serial}` as soon as L2 passes; timings streamed
for benchmarking. Optionally expose the lease layer as the pool service consumed by
`agent-device proxy`/Simlock.

### 6.3 agent-device integration
- **POC step 1 (direct):** `agent-device --serial 127.0.0.1:<port> open <app>`, then snapshot/press/
  type/screenshot; run `agent-device mcp` (stdio) behind our agent harness for MCP clients.
- **POC step 2 (pool):** run `agent-device proxy` on the device host with bearer auth, fronted by
  the fork controller acting as the pool ("own pool via Simlock" pattern: clients call `open`
  without `--serial`, specifying `--os android --vendor <ours>` etc.; controller materializes or
  hands out a clone). Verify exact proxy/Simlock protocol from `/docs/build-an-integration` before
  committing; fall back to an MCP wrapper that injects `--serial` per lease.
- Captures/evidence: agent-device screenshots over ADB are enough for POC; droidVNC-NG gives a
  human watch view. No HTTP MCP from agent-device (stdio only) — our pool MCP can be a thin HTTP
  front or the harness launches stdio per session.

---

## 7. POC plan

Schedule assumes 1–2 engineers; "week" = calendar week. Tracks A and B run in parallel after P0.

### P0 — Kill/go spike (3–5 days)
Goal: know whether CH + redroid + `copyonwrite` gives a working 2-clone fork before building
anything around it.
- Stand up host: KVM, XFS/btrfs reflink, CH pinned **v55.x** (v54.0 minimum; v55 for delta +
  `ondemand_no_background_fetch_pages`), GitHub release binaries or build from source.
- Reuse android-sandbox ingredients: build/obtain AOSP kernel (android.fragment + android16.fragment
  + ashmem-memfd patch), construct rootfs + `/data` from an AOSP/redroid image, adapt `fc-init`
  (mounts, `/dev/device-mapper`, net) for CH `--kernel/--cmdline/--disk/--net/--console`.
  Confirm `CONFIG_VMGENID=y` in the kernel config (CH RNG reseed after restore).
- Boot headless on CH; `adb connect`; `screencap` returns a frame; droidVNC optionally.
- Pause → CH snapshot → restore with `memory_restore_mode=copyonwrite` into **two** clones sharing
  the memory file (reflinked disks, separate netns); confirm both boot to home, ADB reachable,
  `screencap` works, RAM PSS is shared, writes are isolated.
- **Go criteria:** both clones agent-visible (ADR: `adb shell wm size`, `screencap` PNG valid,
  `input tap` works), memory-ranges file unchanged, no kernel oops. **No-go fallback:** Track C
  (same rootfs on Firecracker with `File` backend), or Track A + Track D (crosvm COW patch) if CH
  redroid can't be made to work in the timebox.

### Track A — Cuttlefish + crosvm snapshot baseline (2 weeks, parallel)
- Get `cvd` running on Linux KVM host with a Cuttlefish AOSP build; flags `--snapshot_compatible
  --enable_virtiofs=false --enable_usb=false --gpu_mode=guest_swiftshader`; `cvd snapshot_take
  --auto_suspend --snapshot_path=…`, `cvd start --snapshot_path=…`.
- Wire the same metric harness (L0–L4) and agent-device direct-serial loop.
- Probe: restore same snapshot under a *new* Cuttlefish instance group (clone) and record what
  breaks (serial, ports, Android ID, vsock) and restore latency vs RAM size.
- Deliverable: reference demo, baseline numbers, list of Cuttlefish fidelity features (camera,
  sensors, modem, Play images if licensed) we would lose on redroid/CH.

### Track B — Fork controller + pool (weeks 1–4)
- W1–2: template builder + clone/restore path + netns/port allocator + ADB bridge; timings
  instrumentation; re-identification script (Android ID, time, hostname; app force-stop);
  `screencap`/droidVNC; CH delta-snapshot `branch` experiment.
- W2–3: side-by-side vs Track A; agent-device proxy + pool/lease integration; MCP wrapper.
- W3–4: hardening — failure handling (restore failure, adb reconnect timeout, guest hang), idle
  reaping, template versioning/GC, leak checks; 16 concurrent clones on one host; 100 sequential
  forks; measure density (private RSS per clone, page cache, CPU, tail latencies).

### Track C — Firecracker A/B (1 week, optional, weeks 3–4)
- Same kernel/rootfs on Firecracker (`init=/fc-init`, tap TAP netns, `File` backend restore,
  `drive_overrides`/`network_overrides`), same harness; compare restore latency, density, device
  gaps vs CH. Informs whether the platform's FC investment can host the fork path as well.

### Track D — Contingency research only (timebox 1 week if triggered)
- Patch crosvm to COW-map snapshot memory on restore (per-region `MAP_PRIVATE` mmap of the
  snapshot file instead of `read_exact`), letting Cuttlefish/crosvm clones share page cache.
  Assess feasibility/upstreamability; do not start unless P0 fails and Cuttlefish fidelity is a
  hard requirement.

### CUA integration (spans weeks 2–4)
- Direct serial → proxy/Simlock pool → MCP surface; replay scripts for smoke tests; JUnit-style
  smoke in CI; document agent prompt patterns.

### Deliverables at end (week 6–8)
- Runnable `fork`/`destroy` API + CLI, golden template, Track A reference, metric report, risk
  register, recommendation (CH vs FC, redroid vs Cuttlefish, GPU next steps), demo: 10+ Android
  clones from one template driven by an agent through agent-device.

---

## 8. Benchmark and acceptance criteria

Harness records per action: `t_restore_start`, `t_vmm_resumed` (CH API returns / first vCPU
activity), `t_net_ready` (ARP), `t_adb_connected`, `t_reidentified`, `t_agent_ready` (first
agent-device snapshot), `t_app_interactive`. Report p50/p95/p99; test both cold (template not in
page cache; `echo 3 > /proc/sys/vm/drop_caches`) and warm host cache, and heavily-loaded hosts.

**POC success thresholds (proposed, adjust after P0):**
| Metric | Target |
|---|---|
| L0 VMM resumed (4 GiB guest, warm) | p50 ≤ 150 ms, p95 ≤ 400 ms |
| L2 ADB connected | p50 ≤ 500 ms, p95 ≤ 1.2 s |
| L3 agent-device first snapshot (launcher) | p50 ≤ 1.5 s, p95 ≤ 3 s |
| Cold-cache L3 | ≤ 5 s (should still beat 3.5–11 s connect) |
| Clone fan-out | 16 clones from one template in ≤ 10 s wall clock on one host |
| Density | private RSS per idle clone ≤ 400 MB beyond ~0; page cache shared; support ≥ 30 clones |
| Branch | delta snapshot of a clone ≤ 500 ms warm and restorable; only changed pages written |
| Correctness | writes/ANDROID_ID/time/ADB endpoint independent across clones; 0 cross-clone bleed |
| Robustness | 100 sequential fork/destroy: no leaked netns/taps/processes/reflinks/SIGBUS corruptions |

Also capture: CPU per clone while idle and during UI action, screencap latency, boot time of
template vs fork latency, host cost/min per clone at target density (compare $0.01–$0.10/min
hosted).

---

## 9. Landscape: how this compares

Prices/connect times from agent-device's provider router (7-day medians as of 2026-12-25) and
vendor pages; marketer claims not independently verified. Always re-check before quoting.

### 9.1 CUA/agent-oriented device clouds
| Provider | Offering | Price | Connect (reported) | Snapshot / clone | Notes |
|---|---|---|---|---|---|
| **ADC** | Android/HarmonyOS VM cloud (on Hetzner) | ~$0.0006/min (listed) | 3.5 s | not advertised | Cheapest listed; suspiciously low—verify |
| **run.cloud** | iOS simulators + Android emulators (devices) + Linux code sandboxes | $0.02/min devices; Linux sandbox $0.021/h per 1 vCPU/4 GiB | ~4 s (devices); "<200 ms warm resume" for Linux sandboxes | "snapshot once / restore many", but for Linux sandboxes | Validates the demand for warm resume; not applied to Android today |
| **Limrun** | Cloud iOS/Android devices | iOS $0.08/min, Android $0.04/min | 3.7–4.0 s | not advertised | GPU, network capture, recording, rich features |
| **Revyl** | Cloud iOS/Android devices | iOS $0.06/min, Android $0.04/min | 11 s (iOS) | not advertised | VM-based |
| **Expo Simulators** | Hosted iOS simulators | $0.10/min | — | not advertised | VM per session, Metro, Play |
| **Mobilebox** | Cloud Android phones + iOS simulators + iOS builds | Android $0.01/min, iOS sim $0.03/min, build_app $0.05/min | 1.35 s to first Android screenshot; ~1.3 s iOS sim ready (vendor benchmark) | `clone_phone`, park/resume (likely disk/state copy, not runtime COW) | Closest to our fork story; Android 12–14 arm64, REST + MCP |
| **NoMac** | On-demand macOS VMs (Apple silicon) for agents | 2.5¢/min | ~30 s ready | not advertised | Xcode 27 + iOS Simulator; not a fork primitive |
| **agent-device** (router/Simlock) | OSS device layer + hosted pool router | OSS MIT | — | session/lease based | The integration layer, not a provider |

### 9.2 Established mobile device clouds
| Provider | Model | Pricing | Snapshot/fork | Notes |
|---|---|---|---|---|
| **Corellium** | ARM-native virtual devices/“digital twins” on CHARM type-1 hypervisor; iOS/Android | Enterprise/quote | Clone/snapshot API plausible but **not publicly confirmed** (docs JS-only, no sitemap) | Only serious virtual-iOS-at-scale vendor; could be iOS option |
| **Anbox Cloud** (Canonical) | Self-hosted/managed Android: containerized (LXD) + v1.30 fully virtualized (Cuttlefish); GPU, streaming, orchestration | Quote/self-hosted | Cuttlefish-based virtualization may expose snapshots; not a per-minute fork API | 90+ Android instances on one Arm C4A metal; dense but no ms-fork marketing |
| **Appetize.io** | Browser iOS simulators / Android emulators | Trial + paid plans (not public per-minute) | "Loads in seconds"; no fork advertised | REST/CLI, agent/docs focus |
| **Genymotion** | SaaS (browser), PaaS on AWS/GCP/Azure/Alibaba, self-hosted | Subscription/quote | No fork advertised | Partnered with cloud marketplaces; Arm images on Graviton |
| **BrowserStack** | Real devices + some virtual; App Automate/App Live | Per-parallel/enterprise | None | Broad device coverage, not virtualized fork |
| **AWS Device Farm / TestMu AI (LambdaTest)** | Real-device clouds | Subscription/per-device | None | Same |
| **Cuttlefish (self-hosted / GCP)** | Open source reference Android VMM; GCP images | Free OSS + infra | **Yes: `cvd suspend/resume/snapshot_take/start --snapshot_path`** (crosvm only; no 3D GPU snapshot) | Baseline (Track A); eager RAM restore per clone |
| **Firecracker + redroid (android-sandbox)** | OSS prior art (not a product) | OSS | Not implemented in repo (FC snapshot primitives exist) | Proves Android 14/16 on FC + SwiftShader + VNC + MCP; ~30 s boot under nested KVM |
| **This POC** | CH `copyonwrite` + delta snapshots + redroid + agent-device | Infra cost only | **COW fork + delta branch** | Differentiator: ms-class VMM start, shared page cache, state branching |

**Positioning.** Hosted providers optimize throughput/features and charge per active minute;
their session setup is seconds. None publicly markets sub-second fork of a *running, stateful*
Android instance with shared page cache. Mobilebox `clone_phone` is the nearest claim and appears
to be state/data copy at ~1 s. If Track B hits ≤1 s agent-ready and ≥30 clones/host, the wedge is
clear: cheap, elastic, stateful Android fan-out for agents (parallel exploration from one
logged-in/warm state, branchy debugging, per-eval isolation) — a complement to providers' real
device coverage.

---

## 10. iOS: reality and options

- iOS Simulator runs as macOS processes; no VM snapshot/restore. Fast boot exists (already-booted
  simulator pools, `simctl` app install), but not fork of in-memory state.
- Apple Virtualization.framework: `VZVirtualMachine.saveMachineStateToURL` is referenced in
  Apple docs but the URL I tried returned 404; no confirmation from Apple's docs of save/restore
  availability on Apple silicon for macOS guests. Even if present, it is macOS-VM state, not
  iOS-device fork, and costs ~30 s host boot in products like NoMac.
- Corellium CHARM is a type-1 ARM hypervisor with virtual iOS devices; snapshot/clone likely in
  their private API. Enterprise pricing; could be evaluated as a commercial iOS path.
- **Recommendation:** keep iOS out of the fork POC. If iOS CUA is needed soon, pair agent-device
  with warm macOS-host pools (NoMac/Anka/Tart/simulators, seconds) and revisit Corellium later.
  Do not promise millisecond iOS cloning based on current public evidence.

---

## 11. Risks and mitigations

| Risk | Severity | Mitigation / trigger |
|---|---|---|
| Android-on-CH (redroid) doesn't boot or snapshot cleanly in P0 | High | 5-day timebox; fall back Track C (FC) or Track A/D; android-sandbox recipe de-risks kernel/rootfs |
| CH `copyonwrite` rejected/falls back to eager copy | Med | Constraints are explicit: plain private RAM, no hugepages/shared/VFIO, page-aligned extents, static zone; validate config in P0; `ondemand` UFFD as fallback (needs `/dev/userfaultfd`) |
| Guest UI too slow under SwiftShader for meaningful CUA | Med | Accessibility-tree-first agent loop; 480×854@30 fps baseline; disable animations; GPU research track |
| Clone identity / RNG / time bugs (session bleed, login conflicts, crash) | High | Fork-from-idle template + fresh app launch; ADB-side reidentify hook; explicit clone-id propagation; test suite for ANDROID_ID/time/token independence; apps that seed own RNG restarted |
| ADB flaky right after restore (stale host connections, port collisions) | Med | Per-clone netns + port allocator; reconnect with backoff before handoff; never reuse ports until netns gone; health probe |
| Agent-device own-pool/proxy semantics don't support our materialize-on-open flow | Med | Direct `--serial` per lease is sufficient for demo; MCP wrapper injects serial; confirm Simlock/`--vendor` protocol in week 2 |
| Snapshot compatibility drift (kernel/CH/CPU) across host fleet | Med | Template metadata pins guest kernel + CH version + CPU class; schedule rebuilds; reject mismatched hosts; homogeneous pools |
| Reflink unsupported → slow clones / no delta snapshots | Med | XFS/btrfs required in host spec (verify `cp --reflink=always`); fallback full copies with warning; no ext4 |
| Page-cache sharing silently lost (e.g. hotplugged memory-pinning device) | Low | Avoid VFIO/vDPA/hotplug per CH docs; monitor private RSS vs shared; alarm on per-clone RSS jump |
| Snapshot files mutated/leaked → SIGBUS or data exposure | Med | Immutable dirs, 0600, checksum/length verify, exclusive ownership, GC of orphan rlinks; encrypt at rest if multi-tenant |
| Multi-tenant side channels | Low–Med | Single-tenant POC; dedicated hosts for hostile workloads; document |
| Cuttlefish fidelity gaps in redroid (camera, Bluetooth, sensors, modem, Play images) | Med | Track A quantifies gaps; keep Cuttlefish for fidelity-sensitive tests; camera not needed for first CUA flows |
| Cuttlefish snapshot not clone-safe across instances | Med | Probe in Track A; if broken, limit Cuttlefish to restore-same-instance baseline |
| Scope creep into 3D GPU, iOS, production security | High | Explicit non-goals and phase gates |

---

## 12. Open questions to resolve in week 1

1. Host fleet: x86_64 vs arm64? Kernel versions? XFS/btrfs reflink availability? `/dev/userfaultfd`
   ACL policy?
2. Which Android image is the product target (AOSP 14/16, arm64 only, Play services needed)?
   GMS/Play images change the feasibility of redroid vs Cuttlefish.
3. Non-root ADB allowed? (Re-identification and settings writes need root/shell privileges; POC
   uses userdebug/eng builds.)
4. Does Cuttlefish restore a snapshot into a fresh instance group (clone), or only the same
   instance? What identity fields survive?
5. Exact agent-device own-pool/Simlock contract: which flags trigger `open` without serial, what
   tokens/headers are required, does the proxy expect a fixed lease TTL (5 min idle)?
6. Is "state continuity resume" or "fresh fan-out fork" the primary product primitive? (Design
   supports both; prioritization changes re-identify depth.)
7. Where is pixel evidence required: agent screenshots only, or live human view/recording too?
8. Minimum host footprint per clone and target density/cost per active minute we must beat.

---

## 13. Sources

- Cloud Hypervisor — snapshot/restore & COW/delta docs: https://github.com/cloud-hypervisor/cloud-hypervisor/blob/main/docs/snapshot_restore.md
  · releases v54.0 (copyonwrite), v55.0 (delta only-changed-pages, `ondemand_no_background_fetch_pages`):
  https://github.com/cloud-hypervisor/cloud-hypervisor/releases
  · generic vhost-user (virtio-gpu "known to not work"): https://github.com/cloud-hypervisor/cloud-hypervisor/blob/main/docs/generic-vhost-user.md
  · device list (no virtio-gpu/input/sound): https://github.com/cloud-hypervisor/cloud-hypervisor/tree/main/virtio-devices/src
- Firecracker — snapshot docs (File=MAP_PRIVATE, Uffd, SharedMemfd, vsock reset, clock, VMGenID, overrides):
  https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/snapshot-support.md · README: https://github.com/firecracker-microvm/firecracker
- crosvm — snapshotting book: https://crosvm.dev/book/architecture/snapshotting.html
  · `do_restore`: https://github.com/google/crosvm/blob/main/vm_control/src/lib.rs
  · `GuestMemory::restore` (`read_exact`): https://github.com/google/crosvm/blob/main/vm_memory/src/guest_memory.rs
- Cuttlefish — snapshot CLI help & constraints: `base/cvd/cuttlefish/host/commands/cvd/cli/commands/snapshot.cpp`;
  e2e test: `e2etests/cvd/cvd_snapshot_tests/main_test.go`; VM managers (crosvm/qemu/gem5 only):
  `base/cvd/cuttlefish/host/libs/vm_manager/` in https://github.com/google/android-cuttlefish
- rust-vmm — https://github.com/rust-vmm/rust-vmm · vhost-device-gpu: https://github.com/rust-vmm/vhost-device/tree/main/vhost-device-gpu
- Android on Firecracker prior art — https://github.com/ZoneTwelveWorkspace/android-sandbox
  (`scripts/run-vm.sh`, `guest/fc-init`, `guest/gralloc-shim.c`, `kernel/*.fragment`)
- redroid — https://github.com/remote-android/redroid-doc
- agent-device — https://agent-device.dev · https://agent-device.dev/docs/remote-proxy ·
  https://agent-device.dev/docs/build-an-integration · provider comparison: https://router.agent-device.dev/providers
- run.cloud — https://run.cloud/ · provider comparison: https://run.cloud/compare/sandbox-providers/
- Vendors — Mobilebox: https://mobilebox.dev · NoMac: https://nomac.app · Corellium: https://www.corellium.com/
  · Anbox Cloud: https://anbox-cloud.io/ · Appetize: https://appetize.io/ · Genymotion: https://www.genymotion.com/
