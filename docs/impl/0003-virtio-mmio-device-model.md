---
id: IMPL-0003
title: "virtio-mmio device model"
status: Completed
author: Donald Gifford
created: 2026-07-06
---
<!-- markdownlint-disable-file MD025 MD041 -->

# IMPL 0003: virtio-mmio device model

**Status:** Completed
**Author:** Donald Gifford
**Date:** 2026-07-06

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Objective](#objective)
- [Scope](#scope)
  - [In Scope](#in-scope)
  - [Out of Scope](#out-of-scope)
- [Current State](#current-state)
- [Dependencies](#dependencies)
- [Implementation Phases](#implementation-phases)
  - [Phase 1: MMIO bus and transport register file](#phase-1-mmio-bus-and-transport-register-file)
    - [Tasks](#tasks)
    - [Success Criteria](#success-criteria)
  - [Phase 2: Split virtqueue integration](#phase-2-split-virtqueue-integration)
    - [Tasks](#tasks-1)
    - [Success Criteria](#success-criteria-1)
  - [Phase 3: Device trait and interrupt plumbing](#phase-3-device-trait-and-interrupt-plumbing)
    - [Tasks](#tasks-2)
    - [Success Criteria](#success-criteria-2)
  - [Phase 4: Guest discovery and slot allocation](#phase-4-guest-discovery-and-slot-allocation)
    - [Tasks](#tasks-3)
    - [Success Criteria](#success-criteria-3)
  - [Phase 5: Null test device and end-to-end wiring](#phase-5-null-test-device-and-end-to-end-wiring)
    - [Tasks](#tasks-4)
    - [Success Criteria](#success-criteria-4)
- [Open Questions](#open-questions)
  - [1. Confirm the MMIO window base, stride, and GSI against the memory map](#1-confirm-the-mmio-window-base-stride-and-gsi-against-the-memory-map)
  - [2. Whether to depend on the unpublished virtio-device crate or define the trait in-crate](#2-whether-to-depend-on-the-unpublished-virtio-device-crate-or-define-the-trait-in-crate)
  - [3. How the vCPU-thread MMIO dispatch coordinates with the coarse device mutex](#3-how-the-vcpu-thread-mmio-dispatch-coordinates-with-the-coarse-device-mutex)
  - [4. Whether guest memory moves from GuestMemoryMmap to GuestMemoryAtomic](#4-whether-guest-memory-moves-from-guestmemorymmap-to-guestmemoryatomic)
  - [5. What the minimal test device should be](#5-what-the-minimal-test-device-should-be)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

## Objective

Build the device-agnostic virtio substrate: an MMIO bus that routes guest MMIO
vmexits to devices, a modern virtio-mmio transport register model, split
virtqueues over `vm-memory`, a `VirtioDevice` trait, and the ioeventfd/irqfd
data-plane plumbing — exercised end to end by a null test device. This ships the
foundation that block ([[0004-block-storage-via-virtio-blk]]) and net
([[0005-guest-networking-and-ssh]]) plug into; it carries no device logic itself.

**Implements:** [[0003-virtio-mmio-device-model]]

## Scope

### In Scope

- An `MmioBus` that maps `[base, base+len)` guest-physical ranges to device
  handles and dispatches `MmioRead`/`MmioWrite` from `vcpu::run`, replacing the
  defensive `bail!` arm for MMIO exits.
- The modern (virtio 1.2 §4.2.2) virtio-mmio transport register file for one
  device per fixed slot: magic/version/device-id, 64-bit windowed feature
  negotiation, queue configuration registers, and the device-status handshake.
- Split-virtqueue integration via the rust-vmm `virtio-queue` crate over guest
  memory (descriptor table, available ring, used ring).
- A `VirtioDevice` trait plus an `Interrupt` handle, with a coarse
  `Arc<Mutex<dyn VirtioDevice>>` (config plus queue state) and an
  `Arc<AtomicU32>` `InterruptStatus` (Firecracker's model).
- Queue-notify `ioeventfd` and used-ring `irqfd` registered against the `VmFd`
  and serviced by the event-loop thread from [[0001-event-loop-and-concurrency-model]].
- The `virtio_mmio.device=<size>@<addr>:<irq>` cmdline token generator and a
  fixed device-slot array (base, stride, GSI per slot).
- A null/loopback test device and the unit, virtqueue-round-trip, and
  integration tests that drive the transport.

### Out of Scope

- Any concrete device. virtio-blk is [[0004-block-storage-via-virtio-blk]];
  virtio-net is [[0005-guest-networking-and-ssh]]. This IMPL stops at the trait.
- virtio-pci or legacy virtio; multiple queues per device, indirect descriptors,
  or packed virtqueues; device hotplug or a dynamic MMIO/GSI allocator
  (`vm-allocator` is deferred, per design Q4).
- The event loop, ioeventfd/irqfd delivery path, and vCPU/IO threading
  themselves — owned by [[0001-event-loop-and-concurrency-model]]. This work
  subscribes to that machinery, it does not build it.
- CLI flags that instantiate a device (for example a block `--drive`); those
  belong to the consumer IMPLs.

## Current State

Refreshed on 2026-12-20, after [[0001-event-loop-and-concurrency-model]] and
[[0002-interactive-serial-console]] were completed.

There is no virtio anywhere in the crate today. The relevant surfaces this IMPL
must extend:

- **MMIO exit handling.** `vcpu::run` (`crates/naos-linux/src/vcpu.rs`) handles
  only `IoOut`/`IoIn` (PIO), `Hlt`, `Shutdown`, and a reset request; any MMIO
  exit falls through to the defensive `bail!("Unexpected vCPU exit")` arm. Two
  tests trigger that arm on purpose with the `READ_UNBACKED` guest, which reads
  `0x200000` (mapped by the boot page tables but backed by no memory slot):
  `run_errors_on_an_unhandled_exit` and
  `vcpu_thread_error_reaches_the_supervisor`. Adding `MmioRead`/`MmioWrite`
  arms means both need another way to make the guest fail.
- **Guest memory map.** `memory::build` (`memory.rs`) allocates one contiguous
  `GuestMemoryMmap` region from guest-physical `0`, sized by `--mem` MiB
  (default 256), with no MMIO hole. `boot.rs` identity-maps only the first 1 GiB
  (one PML4, one PDPT, one PD of 2 MiB pages) and sets the TSS at `0xFFFB_D000`
  (near 4 GiB) in `vmm.rs`. Nothing today reserves the proposed virtio window at
  `0xd0000000`, and nothing bounds `--mem` away from it. An initramfs, when
  given, is copied to the top of RAM.
- **Guest memory sharing.** `Vmm` holds the memory as `Arc<GuestMemoryMmap>` and
  the vCPU thread holds a second reference. It is not a `GuestMemoryAtomic` yet
  (see Open Question 4).
- **Command line assembly.** `Args::cmdline` in `main.rs` returns the user's
  `--cmdline`, or one of two defaults: `console=ttyS0 reboot=k panic=1 pci=off`
  without an initramfs and `console=ttyS0 reboot=k pci=off rdinit=/init` with
  one. `vmm::Vmm::new` passes the result straight to `boot::write_cmdline` /
  `boot::write_boot_params`. There is no place today that appends VMM-generated
  tokens to it.
- **IRQ infrastructure.** `vmm::Vmm::new` calls `create_irq_chip` (IOAPIC plus
  PIC) and `create_pit2` before vCPU creation, so GSI routing exists. The crate
  has one `irqfd` already: `serial::register_irq` binds the UART's eventfd to
  GSI 4. Each virtio device needs the same binding on its own GSI.
- **Threading.** The guest runs on the `vcpu0` thread and an `event-manager`
  epoll loop runs on the `event-loop` thread. `event_loop::spawn` takes the
  subscribers to serve, each an `Arc<Mutex<dyn MutEventSubscriber + Send>>`.
  The stdin subscriber (`stdin.rs`) is the only one today.
- **A device shared by both threads.** The serial device is the precedent: an
  `Arc<Mutex<SerialDevice>>` that the vCPU thread locks for each port access
  and the event loop locks to add input. `serial::lock` tolerates a poisoned
  lock.
- **Test kernel.** `scripts/build-test-kernel-x86_64.sh` builds Linux 6.12 from
  `tinyconfig` plus an explicit `KERNEL_OPTIONS` list, and fails if an option
  does not survive `olddefconfig`. No virtio option is in the list, and
  `CONFIG_VIRTIO_MENU` is off. CI caches the kernel under a hash of the script.
- **End-to-end tests.** `tests/boot_e2e.rs` boots real guests. A boot is
  limited to 30 seconds, inside nextest's 60, so that a hung guest fails with
  its console output. The file also has a pty-driven `Console` helper for
  interactive sessions.

## Dependencies

- **[[0001-event-loop-and-concurrency-model]], completed.** It delivered the
  event-loop thread, the subscriber entry point, and the shutdown protocol. It
  handed two pieces to this IMPL, both in Phase 3: ioeventfd registration with
  the GSI and address bookkeeping, and the `VirtioDevice` trait with
  `InterruptStatus`. The data plane uses two eventfds: a queue-notify
  `ioeventfd` (guest writes to the QueueNotify register fire an `EventFd`
  inside KVM with a datamatch on the queue index — no MMIO vmexit, no `MmioBus`
  dispatch) and a used-ring `irqfd` (the backend writes an `EventFd` bound to
  the device GSI and KVM injects the interrupt through the in-kernel IOAPIC).
  By contrast, the config-plane transport dispatch (probe, feature negotiation,
  status, reset) runs synchronously on the **vCPU thread** as the `MmioBus`
  handler of an `MmioRead`/`MmioWrite` vmexit. The coarse device state is
  shared across those two threads behind the device mutex, with
  `InterruptStatus` atomic.
- **New crates (rust-vmm).**
  - `virtio-queue` 0.17.0 — `Queue`/`QueueSync`, `QueueT`/`QueueOwnedT`,
    `DescriptorChain`, `Reader`/`Writer`. It depends on `vm-memory ^0.17.1`,
    which matches the crate's existing `vm-memory` 0.17.1 pin, so its
    `GuestMemory` bounds compose with our `GuestMemoryMmap` (confirm exact
    generic bounds while coding — see Open Questions).
  - `virtio-bindings` 0.2.7 — generated FFI constants: `VIRTIO_F_VERSION_1`,
    device-status bits, `VIRTQ_DESC_F_NEXT`/`VIRTQ_DESC_F_WRITE`, device-type ids.
  - The `virtio-device` trait crate named in the design is **not published to
    crates.io** (only `virtio-devices` plural and `dbs-virtio-devices` exist), so
    the `VirtioDevice` trait is defined in-crate rather than imported — see Open
    Questions.
- **Guest kernel.** The test kernel needs three options added to
  `KERNEL_OPTIONS` in `scripts/build-test-kernel-x86_64.sh`:
  - `VIRTIO_MENU` — the menu that the other two sit under. It is off in
    `tinyconfig`.
  - `VIRTIO_MMIO` — `drivers/virtio/virtio_mmio.c`. It selects `VIRTIO`.
  - `VIRTIO_MMIO_CMDLINE_DEVICES` — without it the kernel ignores the
    `virtio_mmio.device=` token, and no device is ever probed.

  Device-class symbols (`CONFIG_VIRTIO_BLK`, `CONFIG_VIRTIO_NET`) belong to the
  consumer IMPLs.

## Implementation Phases

Each phase keeps the build green. With no device configured, the boot path is
byte-for-byte identical to today, so no phase can regress the milestones beneath
it.

### Phase 1: MMIO bus and transport register file

Stand up the address-routing bus and a virtio-mmio transport register file for
one device at a fixed slot, behind a stub device, and route MMIO vmexits to it.
No queues or interrupts yet.

#### Tasks

- [x] Add `src/mmio.rs` with an `MmioBus` that owns an ordered map of
      `[base, base+len)` ranges to handles, resolves `addr - base` to a register
      offset, and returns zeroes / ignores writes for an unmapped address (the
      PIO "return 0xFF for unknown ports" convention). The bus holds the
      concrete `Arc<Mutex<MmioTransport>>`, with no bus-device trait: the
      transport is the only kind of MMIO device planned. `insert` rejects
      empty, overflowing and overlapping ranges. An access that runs off the
      end of a range belongs to no device.
- [x] Add `src/virtio/transport.rs` implementing the modern virtio-mmio register
      layout (virtio 1.2 §4.2.2): MagicValue `0x74726976`, Version `2`, DeviceID,
      VendorID, windowed DeviceFeatures/DriverFeatures via the `*Sel` registers,
      and the `Status` handshake byte, delegating identity/features to a device.
      `src/virtio/device.rs` is created here, not in Phase 3, with the three
      trait methods the transport calls so far; later phases add the rest.
- [x] Replace the `bail!` MMIO fall-through in `vcpu::run` with `MmioRead`/
      `MmioWrite` arms that call `bus.read(addr, data)` / `bus.write(addr, data)`;
      thread the `MmioBus` into `vcpu::run` and `Vmm`. The bus never changes
      after setup, so it moves to the vCPU thread by value: no `Arc`, no lock.
- [x] Give the two tests that use the `READ_UNBACKED` guest
      (`run_errors_on_an_unhandled_exit` and
      `vcpu_thread_error_reaches_the_supervisor`) another failing guest: a
      different unhandled `VcpuExit`, now that MMIO no longer bails. Done
      first, so the MMIO arms land on passing tests: the guest executes `int3`
      with `KVM_GUESTDBG_USE_SW_BP` set, which exits with `Debug`.
- [x] Write unit tests: adjacent range dispatch, unmapped-address no-op, offset
      translation at range edges; MagicValue/Version/DeviceID read back behind a
      mock device; the `Status` sequence advances only through
      `ACKNOWLEDGE` to `DRIVER` to `FEATURES_OK` to `DRIVER_OK`. Two KVM-gated
      tests in `vcpu.rs` also run a real guest that reads and writes a
      transport through the bus, and one that touches an address with no
      device.

Notes from this phase:

- `MmioBus::insert` and `MmioTransport::new` have no caller outside tests until
  Phase 4, and dead code fails the build. Both carry
  `#[cfg_attr(not(test), expect(dead_code, ...))]`, which stops compiling as
  soon as a caller exists, so it cannot be left behind.
- An illegal `Status` write sets `DEVICE_NEEDS_RESET`, as the design says. The
  config-change interrupt that should go with it needs Phase 3.
- Errors use `anyhow`, as in the rest of this binary crate. Nothing matches on
  an error's type, so no typed error was added.

#### Success Criteria

- `cargo build` and `cargo clippy` are clean; the existing suite still passes.
- MMIO reads/writes route to the registered device and unmapped MMIO is a no-op,
  proven by unit tests with no `/dev/kvm` requirement.

### Phase 2: Split virtqueue integration

Wire `virtio-queue` split virtqueues over guest memory and read the queue
configuration the guest programs through the transport registers.

#### Tasks

- [x] Add `virtio-queue` 0.17.0 and `virtio-bindings` 0.2.7 to `Cargo.toml`,
      each with a one-line rationale comment matching the crate's house style.
      `virtio-queue` is also a dev-dependency with its `test-utils` feature,
      for `MockSplitQueue`. The transport's status bits and register offsets
      now come from `virtio-bindings`.
- [x] In the transport, decode QueueSel/QueueNumMax/QueueNum/QueueReady and the
      `Queue{Desc,Driver,Device}{Low,High}` register pairs into the `QueueT`
      setters (`set_size`, `set_desc_table_address`, `set_avail_ring_address`,
      `set_used_ring_address`, `set_ready`), assembling the 64-bit addresses from
      the low/high halves. Queue registers are writable only between
      `FEATURES_OK` and `DRIVER_OK`, and a reset returns every queue to its
      defaults.
- [x] Hold the device's queues in the transport and confirm they compose with
      `GuestMemoryMmap` at `vm-memory` 0.17.1. The transport holds one `Queue`
      per entry of the new trait method `queue_max_sizes`, not a single queue:
      the count comes from the device, and virtio-net needs two.
- [x] Add a helper that walks a `DescriptorChain`, honoring `VIRTQ_DESC_F_NEXT`
      and `VIRTQ_DESC_F_WRITE`, and publishes `(head, len)` to the used ring via
      `add_used`: `serve_requests` in `src/virtio/queue.rs`. It hands each
      request to a closure as a `Reader` over the readable buffers and a
      `Writer` over the writable ones.
- [x] Write unit tests: back a `GuestMemoryMmap` with hand-built descriptor
      chains and assert `NEXT`/`WRITE` flags are honored, the right `(head, len)`
      lands in the used ring, and a malformed chain is rejected — no `/dev/kvm`.

Notes from this phase:

- A malformed chain is returned to the driver with a length of zero and never
  reaches the device. `virtio-queue` lets two kinds through that the
  specification forbids, so `queue.rs` checks for them itself: a readable
  buffer after a writable one, and a chain cut short by a loop or by an index
  outside the table.
- `serve_requests` has no caller outside tests until Phase 5, so `queue.rs`
  carries the same `expect(dead_code)` as the two items from Phase 1.
- `virtio-queue` 0.17 takes `&GuestMemoryMmap` directly. It does not need
  `GuestMemoryAtomic`: see the note on Open Question 4.

#### Success Criteria

- The transport reflects guest-programmed queue addresses/size/ready into a live
  `Queue`.
- A hand-built descriptor chain round-trips through the walk-and-`add_used`
  helper in a unit test.

### Phase 3: Device trait and interrupt plumbing

Define the `VirtioDevice` trait and the `Interrupt` handle, wrap the transport
plus device as a coarse `Arc<Mutex<dyn VirtioDevice>>` with an atomic
`InterruptStatus`, and register the two eventfds with the event loop.

#### Tasks

- [x] Add `src/virtio/device.rs` with the `VirtioDevice` trait (`device_type`,
      `device_features`, `ack_features`, `queue_max_sizes`, `read_config`,
      `write_config`, `activate`, `process_queue`) — defined in-crate, since the
      rust-vmm `virtio-device` crate is unpublished (see Open Questions). The
      file exists since Phase 1; this phase adds the last four methods and
      `reset`.
- [x] Add an `Interrupt` wrapping the device's irqfd `EventFd` plus the shared
      `Arc<AtomicU32>` `InterruptStatus`; `signal_used_buffer()` sets the
      used-buffer bit and writes the eventfd. `signal_config_change()` does the
      same with the other bit.
- [x] Drive `activate` exactly once on the `DRIVER_OK` status transition, handing
      the device its `Queue`(s), guest memory, and `Interrupt`; reset on a `0`
      write to `Status`. The transport also serves `InterruptStatus`,
      `InterruptACK`, `ConfigGeneration` and the configuration space at
      `0x100`.
- [x] Register the QueueNotify `ioeventfd` (`VmFd::register_ioevent`, datamatch on
      queue index at the device's `0x050` register) and the GSI `irqfd`
      (`VmFd::register_irqfd`, as `serial::register_irq` does for GSI 4) and
      subscribe `process_queue` to the event loop by passing a subscriber to
      `event_loop::spawn`: `QueueNotifier` in `src/virtio/notify.rs`.
- [x] Write tests: `activate` fires exactly once on `DRIVER_OK` and a `0` write
      resets (no KVM); `register_ioevent` and `register_irqfd` succeed against a
      real `VmFd` (KVM-gated, skips cleanly without `/dev/kvm`).

Notes from this phase:

- The trait has one method the plan did not list, `reset`. A device holds its
  queues after `activate`, so the transport has to be able to take them back.
- The device is given a copy of each queue at `activate`, made with
  `Queue::state`. The transport keeps its own, which go on answering the queue
  registers. Only the device's copies move.
- The lock is around the transport, which owns the device as a
  `Box<dyn VirtioDevice>`: `Arc<Mutex<MmioTransport>>`, not the
  `Arc<Mutex<dyn VirtioDevice>>` of the phase summary. One lock covers both.
- `process_queue` returns a `Result`. On an error the transport sets
  `DEVICE_NEEDS_RESET` and raises the configuration-change interrupt, which
  completes the handling the Phase 1 note deferred.
- The KVM-gated tests go further than "the registrations succeed". A guest
  writes `QueueNotify` and the test waits for the device to be asked to serve
  that queue on the event-loop thread. For the interrupt, the test signals
  and then reads the in-kernel interrupt controller to see line 5 pending.
  No test has a guest take the interrupt: that needs a guest driver, which
  arrives with virtio-blk in IMPL-0004.
- `QueueNotifier` and three transport methods have no caller outside tests
  until Phase 4.

An independent review of Phases 1 to 3 found no defect in thread-safety,
guest-triggerable panics, or address routing. Its findings that were fixed: a
broken available ring made a queue stall silently and is now an error; a
request starting outside the descriptor table was blamed on the used ring;
`SHMLenLow/High` read as zero where the specification says all ones; and four
tests could pass with the code under test broken. Three it found are left as
known limits, none of which a working Linux driver reaches:

- After the driver sets `FAILED`, only a reset is accepted. Linux can bind a
  driver again without resetting, and that second attempt would hang.
  Firecracker's transport has the same limit.
- Writing 0 to `QueueReady` while the device runs is ignored. A driver that
  deletes its queues without resetting first gets a kernel warning.
- `serve_requests` serves until the queue is empty, holding the transport's
  lock and the event-loop thread. A guest that refills the queue as fast as
  it is served keeps both busy, and `Ctrl-a x` waits behind it. The first
  real device (IMPL-0004) should bound a pass and re-arm its own eventfd.

#### Success Criteria

- A `DRIVER_OK` transition activates the backend once and a reset tears it down,
  proven without KVM.
- The ioeventfd and irqfd bind to a real `VmFd` under the KVM-gated test.

### Phase 4: Guest discovery and slot allocation

Generate the discovery cmdline token and define the fixed device-slot table,
confirmed against the guest memory map.

#### Tasks

- [x] Add a fixed device-slot array (base `0xd0000000`, `0x1000` stride, GSI from
      5 per slot — pending the memory-map confirmation in Open Questions); a
      device claims the next free slot at construction. `Slot` in
      `src/virtio/slot.rs`. There are three slots: see the notes.
- [x] Generate the `virtio_mmio.device=<size>@<addr>:<irq>` token per configured
      device and add it to the kernel cmdline in `vmm::Vmm::new`, preserving an
      explicit user `--cmdline` (add, never override) before
      `boot::write_cmdline`. The tokens go in front of the user's text, not
      after it: see the notes.
- [x] Add `VIRTIO_MENU`, `VIRTIO_MMIO` and `VIRTIO_MMIO_CMDLINE_DEVICES` to
      `KERNEL_OPTIONS` in `scripts/build-test-kernel-x86_64.sh`, and to the list
      of options explained in `DEVELOPMENT.md`. CI rebuilds the kernel once.
- [x] Guard the memory map: assert or reject a `--mem` whose RAM top would reach
      the virtio window base (or the TSS at `0xFFFB_D000`) so guest RAM cannot
      collide with the MMIO window. `memory::build` rejects more than 3328 MiB.
- [x] In `vmm::Vmm::new`, after the IRQ-chip/PIT/memory steps, construct each
      transport, register its eventfds, insert it into the `MmioBus`, and subscribe
      it to the event loop; do none of this when no device is configured.
      `Vmm::new` takes the devices as a `Vec<Box<dyn VirtioDevice>>`, and
      `attach_devices` does the work.
- [x] Write tests: the token renders exactly (`0x1000@0xd0000000:5` shape); the
      cmdline adds rather than replaces; the RAM-versus-window guard rejects an
      over-large `--mem`.

Notes from this phase:

- **Three slots, on interrupts 5, 6 and 7.** A naos guest runs on the two 8259
  PICs, not the IOAPIC: naos writes no MP table and no ACPI tables, so Linux
  does not find the IOAPIC (`/proc/interrupts` in a guest shows `XT-PIC`).
  That leaves 16 lines, and 5 to 7 are the ones on the first PIC with no
  fixed use. The design's "GSIs from 5" assumed the IOAPIC's 24. A fourth
  device needs an MP table first. This is a limit the owner should know about
  before IMPL-0004 and IMPL-0005.
- **The tokens go first, not last.** A command line may end with
  `-- <arguments for init>`, and the kernel stops reading its own parameters
  at the `--`. A token appended after it would go to init and the device would
  never be found. The e2e tests pass a script that way. The user's text is
  kept exactly, after the tokens.
- With the new kernel and no device at the address, a guest given the token
  by hand logs `virtio-mmio: Registering device virtio-mmio.0 at
  0xd0000000-0xd0000fff, IRQ 5` and then `Wrong magic value 0x00000000!`,
  which shows the token format is right and that the read reaches the bus.
- `main` passes no devices until Phase 5 adds a way to ask for one, so a boot
  is still unchanged. The four boot e2e tests pass on the rebuilt kernel.

#### Success Criteria

- The generated token matches the format Linux `virtio_mmio.c` parses.
- With no device configured, `Vmm::new` produces a byte-for-byte unchanged boot
  path; with one configured, the slot/GSI/token triple agree.

### Phase 5: Null test device and end-to-end wiring

Add a trivial device to drive the whole substrate and prove the guest discovers
it.

#### Tasks

- [x] Add `src/virtio/test_device.rs`: a minimal loopback/echo `VirtioDevice`
      with one queue and empty config space that, on `process_queue`, copies each
      readable buffer into the chain's writable buffer, `add_used`s it, and signals
      the `Interrupt`. Its device type is `0xffff`, which no guest driver
      claims.
- [x] Wire an opt-in path (a hidden flag or test-only constructor) to instantiate
      the test device so the transport runs end to end without a real backend:
      `--virtio-test-device`, hidden from `--help`.
- [x] Add a virtqueue round-trip test that notifies the queue and asserts the used
      ring and the loopback buffer contents. There are two: one through the
      transport without KVM, and one with a guest (see the notes).
- [x] Add a KVM-gated integration test (extend `tests/boot_e2e.rs`) asserting the
      guest probes the virtio-mmio device (its banner appears in kernel output)
      without crashing. A second test asserts that a guest without the flag
      has no device.
- [x] Confirm `cargo clippy`, `cargo fmt --check`, and the full suite pass; the
      KVM-gated and e2e tests skip cleanly without `/dev/kvm`.

Notes from this phase:

- **What the Linux guest proves.** Linux has no driver for the test device.
  The e2e test boots the busybox image with the flag and reads the guest's
  own sysfs: the kernel registered the device at `0xd0000000`, interrupt 5,
  read device type `0xffff` and vendor `0x736f616e` ("naos"), reset the
  device and set `ACKNOWLEDGE`. That is discovery and the register path, with
  a real kernel on the other end. It is not the data path.
- **What proves the data path.** `a_guest_kick_is_served_and_the_interrupt_
  reaches_the_guest` in `vmm.rs` runs a hand-written guest of about 60 bytes
  under KVM. The host brings the device up and queues one request. The guest
  programs its interrupt controller, writes `QueueNotify`, and halts. Its
  interrupt handler reads `InterruptStatus` from the device, stores it, and
  resets. The test then finds the stored value is "used buffer", the used
  ring holds the request, and the answer buffer holds the input. If the
  interrupt never arrives the guest halts forever and the test fails after
  five seconds.
- **What nothing proves yet.** A Linux virtio driver completing the handshake
  and doing I/O against this transport. That needs a device Linux drives, and
  virtio-blk (IMPL-0004) is the first.
- The plan names no performance checkpoint, so no profiling was done. The
  data path has no real device to measure until IMPL-0004.

#### Success Criteria

- A guest QueueNotify wakes `process_queue`, the loopback completes, and the
  injected interrupt reaches the guest.
- The guest kernel logs the probed device under the KVM-gated e2e test; the build
  stays green without KVM.

## Open Questions

### 1. Confirm the MMIO window base, stride, and GSI against the memory map

- **a** (recommended) — Keep base `0xd0000000`, `0x1000` stride, and GSIs from 5
  (design Q1=a, Firecracker-aligned), and add an explicit guard so guest RAM can
  never reach the window: reject or clamp a `--mem` whose RAM top exceeds the
  window base. Today `memory.rs` builds one contiguous region from `0` with no
  hole and nothing bounds `--mem`, so a `--mem` above roughly 3.25 GiB would
  overrun `0xd0000000` (and eventually the TSS near 4 GiB). GSI 5 clears the
  legacy ISA lines (PIT 0, COM1 4) and sits within the IOAPIC's 24 inputs.
- **b** — Add a real MMIO hole in the RAM region (split the memory slot around the
  window) so large `--mem` relocates RAM above the window, as production VMMs do.
- **other** — *(write-in)*

**Decision:** a — keep base `0xd0000000`, `0x1000` stride, and GSIs from 5, and add a guard that rejects or clamps a `--mem` whose RAM top would reach the window.

### 2. Whether to depend on the unpublished virtio-device crate or define the trait in-crate

- **a** (recommended) — Define `VirtioDevice` and `Interrupt` in-crate (mirroring
  the rust-vmm trait's shape) and depend only on `virtio-queue` 0.17.0 and
  `virtio-bindings` 0.2.7. The singular `virtio-device` crate is not on crates.io
  (only `virtio-devices` plural at 0.1.0 and `dbs-virtio-devices` exist), and the
  trait is this substrate's one product, so owning it fits the crate's
  minimal-dependency, add-it-when-code-uses-it stance.
- **b** — Pull `virtio-device` as a pinned git dependency from `rust-vmm/vm-virtio`
  to reuse its status/feature helpers verbatim, accepting a git dependency.
- **other** — *(write-in)*

**Decision:** a — define `VirtioDevice` and `Interrupt` in-crate and depend only on `virtio-queue` 0.17.0 and `virtio-bindings` 0.2.7; the singular `virtio-device` crate is unpublished.

### 3. How the vCPU-thread MMIO dispatch coordinates with the coarse device mutex

- **a** (recommended) — Config-plane register access on the vCPU thread takes the
  device `Mutex` briefly (per MMIO exit) and the I/O thread takes it for
  `process_queue`; `InterruptStatus` stays an `AtomicU32` so the guest ISR read
  and the completion set never contend on the lock. Data-plane rate never touches
  the mutex except inside `process_queue`, so contention is low (design Q3=a).
- **b** — Use `try_lock` on the vCPU side and defer/retry to guarantee the vCPU
  thread never blocks on the I/O thread, at the cost of more complex register
  handling.
- **other** — *(write-in)*

**Decision:** a — config-plane register access on the vCPU thread takes the device `Mutex` briefly per MMIO exit, the I/O thread takes it for `process_queue`, and `InterruptStatus` stays an `AtomicU32`.

### 4. Whether guest memory moves from GuestMemoryMmap to GuestMemoryAtomic

- **a** (recommended) — Share guest memory with the backend as
  `GuestMemoryAtomic<GuestMemoryMmap>` (the type `virtio-queue` and the design
  expect), changing `memory::build`/`Vmm` to hold the atomic wrapper and cloning a
  handle to the I/O thread. Confirm this composes with the existing single-region
  build and does not disturb `kernel::load`/`boot`, which take `&GuestMemoryMmap`.
- **b** — Keep `GuestMemoryMmap` and share it behind a separate `Arc`, converting
  only where `virtio-queue` demands the atomic wrapper, to minimize churn in
  `memory.rs`.
- **other** — *(write-in)*

**Decision:** a — share guest memory with the backend as `GuestMemoryAtomic<GuestMemoryMmap>`, confirming it composes with the single-region build and leaves `kernel::load`/`boot` (which take `&GuestMemoryMmap`) undisturbed.

**Note, 2026-12-20:** IMPL-0001 already shares the memory with the vCPU thread
as `Arc<GuestMemoryMmap>`, which is option b's shape. Phase 2 confirmed that
`virtio-queue` 0.17 does not need the atomic wrapper: `pop_descriptor_chain`
and `add_used` take `&GuestMemoryMmap`. The wrapper exists so that a VMM can
swap the memory map while devices run, which naos does not do. Phases 2 and 3
therefore use `Arc<GuestMemoryMmap>`, and **this decision was not
implemented**. It is the owner's to confirm or reverse.

### 5. What the minimal test device should be

- **a** (recommended) — A loopback/echo device with a single queue and empty
  config space that copies readable buffers into writable buffers on
  `process_queue`. It exercises the full data plane (avail ring, chain walk, used
  ring, interrupt) with no host resource and no device-class semantics.
- **b** — A minimal virtio-blk-shaped stub (one queue, a fixed-size in-memory
  backing, a capacity config field) so the test doubles as an early block smoke
  test ahead of [[0004-block-storage-via-virtio-blk]].
- **other** — *(write-in)*

**Decision:** a — a loopback/echo device with a single queue and empty config space that copies readable buffers into writable buffers on `process_queue`.

## File Changes

| File | Action | Description |
|------|--------|-------------|
| `crates/naos-linux/src/mmio.rs` | Create | `MmioBus`: `[base, len)` to device routing; `read`/`write` with offset translation and unmapped no-op. |
| `crates/naos-linux/src/virtio/mod.rs` | Create | virtio module root; re-exports the transport, trait, and interrupt. |
| `crates/naos-linux/src/virtio/transport.rs` | Create | Modern virtio-mmio register file: identity, windowed features, queue config, status handshake, config-space delegation. |
| `crates/naos-linux/src/virtio/device.rs` | Create | `VirtioDevice` trait and `Interrupt` handle (irqfd `EventFd` plus `Arc<AtomicU32>` `InterruptStatus`). |
| `crates/naos-linux/src/virtio/queue.rs` | Create | Glue over `virtio-queue`: descriptor-chain walk honoring `NEXT`/`WRITE`, `add_used`. |
| `crates/naos-linux/src/virtio/notify.rs` | Create | `QueueNotifier`: the QueueNotify ioeventfds, the irqfd, and the event-loop subscriber that serves a kicked queue. |
| `crates/naos-linux/src/virtio/slot.rs` | Create | The fixed device slots and the `virtio_mmio.device=` kernel parameter. |
| `crates/naos-linux/src/virtio/test_device.rs` | Create | Null/loopback `VirtioDevice` to drive the transport end to end. |
| `crates/naos-linux/src/vcpu.rs` | Modify | Add `MmioRead`/`MmioWrite` arms routing to `MmioBus`; thread the bus handle in; retarget the two tests that rely on the MMIO error. |
| `crates/naos-linux/src/vmm.rs` | Modify | Construct transports, register ioeventfd/irqfd, insert into the bus, subscribe to the event loop, append the discovery token. |
| `crates/naos-linux/src/memory.rs` | Modify | Guard `--mem` against the MMIO window. The `GuestMemoryAtomic` change was not made: see Open Question 4. |
| `crates/naos-linux/src/main.rs` | Modify | Declare the `mmio` and `virtio` modules; add the hidden `--virtio-test-device` flag. |
| `crates/naos-linux/tests/boot_e2e.rs` | Modify | Add a KVM-gated assertion that the guest probes the virtio-mmio device. |
| `crates/naos-linux/Cargo.toml` | Modify | Add `virtio-queue` 0.17.0 and `virtio-bindings` 0.2.7 with rationale comments. |
| `scripts/build-test-kernel-x86_64.sh` | Modify | Add `VIRTIO_MENU`, `VIRTIO_MMIO` and `VIRTIO_MMIO_CMDLINE_DEVICES` to `KERNEL_OPTIONS`. |
| `DEVELOPMENT.md` | Modify | Explain the three new kernel options. |

## Testing Plan

- [x] `MmioBus` routing: adjacent-range dispatch, unmapped-address no-op, edge
      offset translation (no KVM).
- [x] Transport registers: MagicValue/Version/DeviceID constants, full 64-bit
      feature windowing, legal-only `Status` sequence, `activate` once on
      `DRIVER_OK`, reset on `0` (no KVM).
- [x] Virtqueue plumbing: hand-built descriptor chains honor `NEXT`/`WRITE`,
      correct `(head, len)` in the used ring, malformed chains rejected (no KVM).
- [x] Cmdline token render and add-not-override; RAM-versus-window guard
      rejects an over-large `--mem` (no KVM).
- [x] KVM-gated: `register_ioevent` and `register_irqfd` succeed against a real
      `VmFd`; skips cleanly without `/dev/kvm`.
- [x] Virtqueue round-trip through the loopback device: notify, then assert used
      ring plus buffer contents (no KVM for the ring logic).
- [x] KVM-gated e2e (`tests/boot_e2e.rs`): the guest kernel probes the device in
      its boot log without crashing; skips without `/dev/kvm` or a test kernel.

## References

- [[0003-virtio-mmio-device-model]] — source design (Detailed Design, Testing
  Strategy, decided Open Questions Q1–Q4)
- [[0001-event-loop-and-concurrency-model]] — hard dependency: event-loop thread,
  ioeventfd, irqfd
- [[0004-block-storage-via-virtio-blk]], [[0005-guest-networking-and-ssh]] —
  downstream consumers of the `VirtioDevice` trait
- ADRs: [[0004-virtio-over-mmio-device-transport]] (transport choice),
  [[0003-event-driven-epoll-concurrency-model]] (concurrency model),
  [[0002-microvm-first-incremental-milestone-ladder]] (milestone ladder),
  [[0005-root-filesystem-initramfs-then-virtio-blk]]
- Code: `crates/naos-linux/src/vcpu.rs` (exit dispatch), `vmm.rs` (init order,
  IRQ chip plus PIT), `memory.rs` (guest memory), `boot.rs` (cmdline, e820,
  identity map), `main.rs` (CLI), `event_loop.rs` (subscribers), `serial.rs`
  (the irqfd and shared-device precedent), `tests/boot_e2e.rs`
- Crates: `virtio-queue` 0.17.0 (`QueueT`/`QueueOwnedT`, `DescriptorChain`),
  `virtio-bindings` 0.2.7 (constants), `vm-memory` 0.17.1
  (`GuestMemoryAtomic`), `kvm-ioctls` 0.25 (`register_ioevent`/`register_irqfd`)
- Virtio 1.2 spec: §2.1 (device status), §2.2 (feature bits), §2.6/§2.7 (split
  virtqueues), §4.2.2 (virtio-mmio register layout)
