---
id: IMPL-0004
title: "Block storage via virtio-blk"
status: Completed
author: Donald Gifford
created: 2026-07-06
---
<!-- markdownlint-disable-file MD025 MD041 -->

# IMPL 0004: Block storage via virtio-blk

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
  - [Phase 1: Block device, config space, and the drive flags](#phase-1-block-device-config-space-and-the-drive-flags)
    - [Tasks](#tasks)
    - [Success Criteria](#success-criteria)
  - [Phase 2: Servicing requests with a synchronous engine](#phase-2-servicing-requests-with-a-synchronous-engine)
    - [Tasks](#tasks-1)
    - [Success Criteria](#success-criteria-1)
  - [Phase 3: The asynchronous block engine](#phase-3-the-asynchronous-block-engine)
    - [Tasks](#tasks-2)
    - [Success Criteria](#success-criteria-2)
  - [Phase 4: Booting from a virtio-blk root filesystem](#phase-4-booting-from-a-virtio-blk-root-filesystem)
    - [Tasks](#tasks-3)
    - [Success Criteria](#success-criteria-3)
  - [Phase 5: Testing and durability](#phase-5-testing-and-durability)
    - [Tasks](#tasks-4)
    - [Success Criteria](#success-criteria-4)
- [Open Questions](#open-questions)
  - [1. Block engine crate and completion signalling](#1-block-engine-crate-and-completion-signalling)
  - [2. Shipping the synchronous engine as a fallback](#2-shipping-the-synchronous-engine-as-a-fallback)
  - [3. Direct cache mode alignment with guest buffers](#3-direct-cache-mode-alignment-with-guest-buffers)
  - [4. Disk image format for tests](#4-disk-image-format-for-tests)
  - [5. What the root filesystem image is built from](#5-what-the-root-filesystem-image-is-built-from)
  - [6. When to build the asynchronous engine](#6-when-to-build-the-asynchronous-engine)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

## Objective

Give naos a persistent, disk-backed root filesystem by implementing a
**virtio-blk** device (virtio 1.2 §5.2) as the first consumer of the
virtio-mmio substrate. The device serves a block config space (capacity),
parses `virtio_blk_req` chains off one split virtqueue, and services read,
write, and flush requests against a raw host image, first with a synchronous
file engine and then with an `io_uring` asynchronous engine driven by the
event loop. The guest boots from `/dev/vda` to a shell on the serial console and its writes
survive across runs.

**Implements:** [[0004-block-storage-via-virtio-blk]]

## Scope

### In Scope

- A `Block` device implementing the substrate's `VirtioDevice` trait: device
  type 2 (`VIRTIO_ID_BLOCK`), feature bits `VIRTIO_F_VERSION_1` and
  `VIRTIO_BLK_F_FLUSH`, and a `virtio_blk_config` config space serving capacity.
- Request parsing (virtio 1.2 §5.2.6): the 16-byte `virtio_blk_req` header,
  scattered data segments, and the trailing status byte, over the `Reader`
  and `Writer` that `serve_requests` provides.
- Servicing `VIRTIO_BLK_T_IN`, `VIRTIO_BLK_T_OUT`, and `VIRTIO_BLK_T_FLUSH`
  against a raw image file opened `O_RDWR`.
- Two host I/O engines behind one interface: a synchronous `pread`/`pwrite`
  engine and an `io_uring` asynchronous engine whose completions are serviced on
  the event loop.
- A per-disk cache mode (buffered by default, `O_DIRECT` opt-in) and honoring
  guest `FLUSH` via `fsync`; no periodic host `fsync`.
- The `--drive <path>` CLI flag with a `--rootfs` alias, cmdline injection of
  `root=/dev/vda rw`, and an image-build recipe.
- Unit tests for config space and request parsing, plus a data-integrity and
  durability end-to-end test.

### Out of Scope

- The MMIO bus, virtio-mmio transport register file, split-virtqueue parsing,
  feature-negotiation windows, status handshake, ioeventfd doorbell, and irqfd
  injection — all owned by [[0003-virtio-mmio-device-model]].
- The epoll event loop, irqfd/ioeventfd primitives, and threading model, owned
  by [[0001-event-loop-and-concurrency-model]].
- Multiple queues (`VIRTIO_BLK_F_MQ`), multiple disks, hotplug, online resize,
  read-only images, and discard/TRIM.
- Rich image formats (qcow2); raw images only.
- In-place guest reboot; reboot means relaunching naos against the same image.

## Current State

Refreshed on 2026-12-20, after [[0003-virtio-mmio-device-model]] was completed.

The crate boots a `vmlinux` ELF to an interactive serial console and has a
virtio-mmio device model with one device, a loopback for tests. It has no
block device.

- **CLI.** `main.rs` parses `--kernel`, `--mem`, `--initramfs`, `--cmdline`
  and the hidden `--virtio-test-device` into `Args`; there is no drive or
  rootfs flag. `Args::cmdline` returns the user's `--cmdline`, or one of two
  defaults: `console=ttyS0 reboot=k panic=1 pci=off` without an initramfs and
  `console=ttyS0 reboot=k pci=off rdinit=/init` with one.
- **Devices.** `main` builds a `Vec<Box<dyn VirtioDevice>>` and hands it to
  `Vmm::new`. For each device `Vmm::new` takes the next slot, wraps the
  device in an `MmioTransport`, registers its eventfds with KVM, puts it on
  the `MmioBus`, and adds a `virtio_mmio.device=` parameter in front of the
  command line. A new device needs no change to `vmm.rs` for any of that.
- **Slots.** Three, at `0xd0000000`, `0xd0001000` and `0xd0002000`, on
  interrupts 5, 6 and 7 (`virtio/slot.rs` says why only three). The first
  device in the vector gets slot 0. `--mem` is capped at 3328 MiB.
- **The device trait** (`virtio/device.rs`): `device_type`,
  `device_features`, `ack_features`, `queue_max_sizes`, `read_config`,
  `write_config`, `activate`, `process_queue` and `reset`. The transport
  adds `VIRTIO_F_VERSION_1` to the features itself. `activate` hands over a
  copy of each `Queue`, an `Arc<GuestMemoryMmap>` and an `Interrupt`.
  `process_queue` returns a `Result`, and an error marks the device
  `DEVICE_NEEDS_RESET`.
- **Queues** (`virtio/queue.rs`): `serve_requests(queue, mem, |input,
  answer| ...)` takes each waiting request, hands the device a `Reader` over
  its readable buffers and a `Writer` over its writable ones, and returns
  the request through the used ring when the closure returns. It checks the
  chain, so a device never sees a malformed one.
- **Threads.** `Vmm::run` starts the `vcpu0` thread and the `event-loop`
  thread, and joins both. Register accesses run on the vCPU thread and
  `process_queue` on the event-loop thread, under one lock per device.
- **What no test has shown.** A Linux virtio driver has never completed the
  handshake against this transport or done I/O through it. The test device
  has no Linux driver. virtio-blk is the first device that does, so Phase 1
  is where a mismatch with the real driver would show.
- **Root filesystem.** `just initramfs` builds a static busybox image,
  `testdata/initramfs.cpio.gz`, with no root access and no network beyond the
  busybox source. Its unpacked tree is left in `target/initramfs/rootfs`. The
  image has few applets: no `sync`, `dd`, `head` or `wc`.
- **How a guest stops naos.** A reset does: `reboot -f` ends naos with exit 0.
  `poweroff` and `halt` do **not**. The guest has no power-off method, so the
  kernel halts the CPU and naos keeps running until `Ctrl-a x`.
- **Test kernel.** Built from `tinyconfig` plus the `KERNEL_OPTIONS` list in
  `scripts/build-test-kernel-x86_64.sh`, which now includes `VIRTIO_MMIO` and
  `VIRTIO_MMIO_CMDLINE_DEVICES`. `CONFIG_BLOCK` is off, so the kernel has no
  block layer at all today.
- **Test artifacts in CI.** The kernel and the initramfs are each built by a
  CI job and cached under a hash of their build script. The Test and Coverage
  jobs fail if either is missing.

The block device plugs into the transport and never touches a transport
register, the rings, or the irqfd ioctl directly.

## Dependencies

- **[[0003-virtio-mmio-device-model]]**
  — completed. This device implements its `VirtioDevice` trait (identity,
  feature bits, config space, `activate`, `process_queue`, `reset`) and is
  passed to `Vmm::new`. It relies on the transport for feature negotiation,
  the status handshake and the QueueNotify ioeventfd, on `serve_requests` for
  the rings, and on `Interrupt` for the used-buffer interrupt.
- **[[0001-event-loop-and-concurrency-model]]** — completed. The data
  plane runs on the epoll event loop (`event-manager` `EventManager` /
  `Subscriber`): a guest kick wakes `process_queue` through the substrate's
  ioeventfd, and the `io_uring` engine's completion eventfd is a second event-loop
  subscriber, passed to `event_loop::spawn` like the stdin subscriber.
  Completions are injected through the substrate's irqfd.
- **New crate: `io-uring`** (the tokio-rs `io-uring` crate; 0.7.17 is current
  on 2026-12-20) — the async
  block engine's submission/completion queues and eventfd completion signal (see
  Open Questions for the exact version pin and integration).
- **Already in `Cargo.toml`:** `virtio-queue` 0.17.0 (`Queue`, `Reader`,
  `Writer`) and `virtio-bindings` 0.2.7 (`virtio_blk` constants and
  `virtio_blk_config`).
- **A build tool:** `mkfs.ext4` from e2fsprogs, for the disk image. mise does
  not install it.
- **Guest kernel:** three options added to `KERNEL_OPTIONS` in
  `scripts/build-test-kernel-x86_64.sh`, on top of `VIRTIO_MENU`,
  `VIRTIO_MMIO` and `VIRTIO_MMIO_CMDLINE_DEVICES`, which are already there:
  - `BLOCK` — the block layer. It is off in `tinyconfig`, and both options
    below depend on it.
  - `VIRTIO_BLK` — the block front-end that exposes `/dev/vda`.
  - `EXT4_FS` — to mount the rootfs.

## Implementation Phases

Each phase keeps the build green (`cargo build` and `cargo test` succeed,
`cargo clippy` clean) and is independently observable, so a regression is
bisectable to one commit. Phases 1 through 3 harden the device against unit
tests without KVM; phase 4 is the first end-to-end boot; phase 5 proves
integrity and durability.

### Phase 1: Block device, config space, and the drive flags

Stand up a `Block` device that implements `VirtioDevice`, reports its identity
and features, serves capacity from the backing file, and can be selected from
the CLI — but fails every request. This mirrors the design's "config-only" first
rollout step.

#### Tasks

- [x] Add `BLOCK` and `VIRTIO_BLK` to `KERNEL_OPTIONS` in
      `scripts/build-test-kernel-x86_64.sh` and explain them in
      `DEVELOPMENT.md`. Moved here from Phase 4: without them no guest has a
      driver, and this phase's first success criterion cannot be checked.
- [x] Add a `virtio::block` module (`src/virtio/block.rs`) defining `Block`,
      owning the backing `std::fs::File` and the computed capacity.
- [x] Implement `device_type` returning `VIRTIO_ID_BLOCK` (2), and
      `device_features` returning `VIRTIO_BLK_F_FLUSH` (from
      `virtio-bindings`). The transport adds `VIRTIO_F_VERSION_1`.
- [x] Implement `read_config` over `virtio_blk_config`: serve
      `capacity = file_len / 512` little-endian at the capacity offset, truncate
      a trailing partial sector, and read every other field back as zero.
      `write_config` ignores writes: nothing in the space is writable.
- [x] Implement `queue_max_sizes` returning a single queue, `activate` and
      `reset` (keep, then drop, the queue, memory and interrupt), and a
      `process_queue` that returns every request with `VIRTIO_BLK_S_IOERR`.
      It must return them: the driver reads the partition table while it
      probes, and a request that never comes back hangs the boot.
- [x] Add `--drive <PATH>` with a `--rootfs` alias to `Args` in `main.rs`
      (optional; `clap` `visible_alias`), shaped so it can later grow into a
      repeatable spec string.
- [x] In `main.rs`, when a drive is given, open the image with
      `OpenOptions::new().read(true).write(true)` (`O_RDWR`), construct
      `Block`, and push it onto the device vector. It is pushed first, so the
      disk is always in slot 0.
- [x] Write unit tests for the config space (capacity from a temp file of known
      length, partial-sector truncation, zero for other fields) and for the CLI
      (`--drive` and `--rootfs` parse to the same field; both optional).
- [x] Add a KVM-gated e2e test: boot the busybox initramfs with `--drive` and
      assert from the guest's sysfs that `virtio_blk` bound the device (status
      `DRIVER_OK`) and that `/sys/block/vda/size` is the image's size in
      sectors. This is the first Linux driver to finish the handshake.

Notes from this phase:

- **A Linux driver runs against the transport, and it worked first time.**
  The guest's `virtio_blk` negotiates `FLUSH` and `VERSION_1`, sets up its
  queue, reaches `DRIVER_OK`, reads the capacity, and reads sector 0 to look
  for a partition table. The request comes back through the queue and
  interrupt 5 with an I/O error, which the kernel logs
  (`I/O error, dev vda, sector 0`, then `unable to read partition table`)
  before carrying on. Those two lines are expected until Phase 2.
- **`serve_requests` changed.** Its closure now returns the length to report
  in the used ring. It used to be taken from the `Writer`, which is wrong for
  a block device: the status byte is the last byte of the room whether or not
  the data before it was written. The device reports the whole room, as QEMU
  does.
- **The no-root boot ends differently.** With a block layer the kernel
  panics with `VFS: Unable to mount root fs` where it used to say
  `No working init found`. `boots_to_init_panic_and_exits_zero` accepts
  either, and `DEVELOPMENT.md` shows the new one.
- `read_config` builds the capacity by hand and does not use
  `virtio_blk_config`: one field is served, and the rest read as zero.
- `--drive` and `--rootfs` cannot both be given. One disk for now.
- Unit tests make their image in the system's temporary directory and unlink
  it at once. No `tempfile` dependency.

#### Success Criteria

- With `--drive`, a guest kernel built `CONFIG_VIRTIO_BLK=y` binds `virtio_blk`
  and shows a `/dev/vda` of the right size without crashing or hanging.
- Without `--drive`, the boot path is byte-for-byte the prior behavior.
- Config-space and CLI unit tests pass with no KVM.

### Phase 2: Servicing requests with a synchronous engine

Parse `virtio_blk_req` chains and service IN, OUT, and FLUSH against the image
with a straightforward file-backed synchronous engine, then complete each
request on the used ring and raise the interrupt. This is the readable
reference implementation the async engine is validated against.

#### Tasks

- [x] Add a `virtio::block::request` submodule that parses one request, as
      `serve_requests` presents it, into a typed request: the 16-byte header
      (`type`, reserved, `sector`) from the front of the `Reader`, the data
      from the rest of the `Reader` or from the `Writer`, and the status byte
      from the last byte of the `Writer` (`Writer::split_at`). A request with
      a short header or no room for the status byte is malformed.
- [x] Define a `BlockEngine` interface (submit an IN/OUT/FLUSH against the file,
      report completion) so the engine is swappable in phase 3.
- [x] Implement `SyncEngine`: IN via `read_exact_at(buf, sector * 512)`, OUT via
      `write_all_at(buf, sector * 512)` (`FileExt` positioned I/O), FLUSH via
      `File::sync_all`; range-check every LBA against capacity first.
- [x] Implement `process_queue` with `serve_requests`: service each request,
      write the status byte (`VIRTIO_BLK_S_OK` / `S_IOERR` / `S_UNSUPP`), then
      `interrupt.signal_used_buffer()` once per batch. `serve_requests`
      publishes the used-ring entry with the bytes written.
- [x] Bound one pass. `serve_requests` serves until the queue is empty, with
      the device's lock held on the event-loop thread, so a guest that
      refills the queue as fast as it is served delays `Ctrl-a x` (a known
      limit from IMPL-0003). Serve at most one queue's worth of requests per
      call and, if more are waiting, have the pass run again from the event
      loop. That needs a way for a device to ask for it, which the trait
      does not have yet.
- [x] Ensure a bad request is failed back to the guest, never allowed to abort
      the VM: out-of-range LBA or host I/O error yields `S_IOERR`, an unknown
      `type` yields `S_UNSUPP`.
- [x] Write request-parsing unit tests over a hand-built `GuestMemoryMmap`
      (`virtio_queue::mock::MockSplitQueue`, as `test_device.rs` uses it) and a
      temp image: assert IN/OUT/FLUSH land bytes at `sector * 512`, report the
      right used-ring length, set the right status byte, and reject malformed
      chains, unknown types, and out-of-range LBAs; assert FLUSH calls `sync_all`.

Notes from this phase:

- **A guest reads and writes the disk.** `a_guest_reads_and_writes_the_
  virtio_disk` in `tests/boot_e2e.rs`: the host puts a line at the start of
  the image, the guest reads it from `/dev/vda` and writes its own, and the
  host finds that in the image file. The partition-table errors from Phase 1
  are gone. This is a small version of Phase 5's data-integrity test, done
  now because it is what the success criteria ask for.
- **No `BlockEngine` trait yet.** `SyncEngine` in `block/engine.rs` is a
  concrete type with `read`, `write` and `flush`. An interface with one
  implementation is the abstraction `ARCHITECTURE.md` says to wait for; it
  arrives with the second engine in Phase 3, shaped by what that one needs.
- **Data is copied through a 64 KiB buffer**, a chunk at a time, not read
  into a buffer the size of the request. A guest chooses that size, up to
  4 GiB.
- **The pass bound.** `serve_requests` serves at most one queue's worth of
  requests and says whether it stopped at that limit. `process_queue` now
  returns that as a `bool`, and `QueueNotifier` writes the queue's own
  eventfd when it is `true`, so the event loop comes back to the queue after
  serving whatever else is ready. This closes the known limit from
  IMPL-0003.
- **What a bad request gets.** A header cut short, a range off the disk, a
  length that is not whole sectors, or a host I/O error: `S_IOERR`. A type
  other than read, write or flush: `S_UNSUPP`. A request with no writable
  byte for the status is returned with length zero and not acted on.
- **A flush cannot be checked from a unit test.** The test asserts that it
  is answered with OK. That the data reached the disk under the file is not
  visible to the process that wrote it; Phase 5's durability test is the
  check.
- `MockSplitQueue` puts the used ring where it overlaps the last entries of
  a full available ring. One test moves the used ring clear.

#### Success Criteria

- The guest reads the ext4 superblock and probes the filesystem from `/dev/vda`.
- Writes issued by the guest appear at the correct byte offset in the host image.
- Request-parsing unit tests pass with no KVM.

### Phase 3: The asynchronous block engine

Add an `io_uring`-backed engine behind the same `BlockEngine` interface, driven
by the event loop so a slow op never stalls the I/O thread. This is the design's
planned enhancement for high-latency, network-backed storage.

What IMPL-0003 built does not cover this phase, and three things have to be
added before the engine itself (see Open Question 6 for when):

- **A request that outlives the call.** `serve_requests` returns a request
  to the driver as soon as the closure returns. An asynchronous request has
  to be taken off the queue now and returned later, from a different call.
  `queue.rs` needs a second shape for that.
- **Guest buffers held across calls.** `Reader` and `Writer` borrow guest
  memory for the length of the closure. A submission that the kernel
  completes later needs the buffers' host addresses kept as raw pointers
  until then, which is `unsafe` and needs its own argument for why the
  memory is still mapped and the guest cannot make the host misbehave.
- **A second eventfd per device.** The transport owns the device, and the
  event loop reaches it only through `QueueNotifier`, which knows about
  kicks. The completion eventfd needs a way in: a trait method that exposes
  a device's own eventfds and one that handles them.

#### Tasks

- [x] Add the `io-uring` dependency and implement `UringEngine`: build an
      `IoUring`, and translate each request into an `opcode::Read` /
      `opcode::Write` / `opcode::Fsync` submission-queue entry, encoding the
      request head index in the SQE `user_data`.
- [x] Register a completion `EventFd` on the ring
      (`Submitter::register_eventfd`) and subscribe it to the event loop as a
      second `Subscriber`, so a batch of completions wakes the device (integration
      detail in Open Questions).
- [x] On the completion wake, drain the completion queue, map each CQE's
      `user_data` back to its pending chain, write the status byte, `add_used`,
      and `interrupt.signal_used_buffer()`.
- [x] Add a per-disk cache mode: buffered by default, `O_DIRECT`
      (`OpenOptions` `custom_flags(O_DIRECT)`) as an opt-in for block devices and
      network-backed storage; keep honoring guest FLUSH and do NOT add a periodic
      host `fsync`.
- [x] Wire the engine choice through the drive configuration (default async;
      keep the synchronous engine selectable per Open Questions).
- [x] Write unit tests exercising the async submit/complete path against a temp
      image where KVM is not required (drive the engine directly, poll the
      completion eventfd), asserting the same data-integrity invariants as the
      synchronous engine.

Notes from this phase:

- **The engine works, and is the default.** `block/uring.rs`. A guest boots
  from the disk on it, and the data-integrity and durability tests in
  `tests/block_e2e.rs` run once on each engine.
- **The direct cache mode came second**, in its own change:
  `--drive-cache direct`, in `block/direct.rs`. The default stays buffered.
  Guest flushes are honored in both and no periodic `fsync` runs.
  - The image is switched with `fcntl(F_SETFL, O_DIRECT)`, so the choice is
    the device's and not the caller's who opened the file.
  - What alignment the storage needs comes from `statx` (`STATX_DIOALIGN`).
    Where the kernel or the file system does not say, naos assumes a page
    for memory and tries a one-sector read. Storage that needs blocks
    larger than 512 bytes is refused at startup: serving it would take the
    `BLK_SIZE` feature, which this device does not offer.
  - Open Question 3, as built: a request whose buffers are all aligned
    goes to the kernel as it is. One with any unaligned buffer is copied
    through the synchronous engine's 64 KiB aligned buffer and answered on
    the spot. That is not asynchronous, but it is fixed memory: an aligned
    buffer the size of the request would be an allocation the guest sizes.
    Linux aligns its buffers, so this path is for other drivers.
  - The request tests run on both engines in both cache modes, and three
    guest tests run on direct I/O. Six deliberate breakages, each caught.
- **Engine choice:** `--drive-engine uring` (the default) or `sync`. Where
  the host does not allow `io_uring`, naos stops with an error that names
  the flag. It does not fall back by itself: which engine ran would then
  depend on the host, silently.
- **No `BlockEngine` trait.** The two engines do not have the same shape:
  one returns a status, the other returns nothing and reports later. `Block`
  holds an enum of the two and has a function for each. A trait over both
  would have to be the asynchronous shape with the synchronous engine
  pretending.
- **The three additions to the device model:**
  - `queue::take_requests` hands a request over as guest addresses and
    `queue::return_request` gives it back later. Each descriptor is read
    from guest memory once, so the guest rewriting its descriptors while a
    request is in flight changes nothing.
  - `uring::Buffers` turns those addresses into host `iovec`s and holds the
    `Arc` that keeps guest memory mapped. The kernel reads and writes guest
    memory directly: no copy, and no allocation sized by the guest. A
    request's scattered buffers are one `readv` or `writev`.
  - `VirtioDevice::event` and `process_event`: a device's own eventfd, which
    `QueueNotifier` watches next to the kicks.
- **`user_data` is a slot number, not the head index.** A misbehaving driver
  can make the same head available twice, and two operations must not share
  an entry.
- **At most 256 requests are in flight**, the size of the queue and of the
  ring. Requests beyond that wait on the queue, and each completion takes
  more of them.
- **Reset waits for the kernel.** The driver may reuse its buffers once a
  reset returns, so `reset` blocks until every operation in flight is
  finished. That is on the vCPU thread with the device locked. On a disk
  that hangs, it hangs.
- **Dropping the engine waits too.** If the ring stops answering, the
  buffers are leaked and the engine refuses new work.
- **Known limits.** A short read or write is answered as an I/O error and
  not retried; on a regular file it means the file shrank. One request over
  2 GiB, which Linux does not send, fails on this engine and works on the
  synchronous one.
- **Checks.** Fourteen deliberate breakages, each caught by a test, after
  two tests were added for one that was not (a failed operation reported as
  success). An independent review of the `unsafe` code found one real
  defect, fixed: after a failed drain, abandoned slots could be reused
  while the kernel still owned them.

#### Success Criteria

- IN/OUT/FLUSH complete correctly through the async engine with the same
  data-integrity results as `SyncEngine`.
- The I/O thread never blocks in a host read/write; completions arrive via the
  eventfd subscriber.
- FLUSH still forces data to stable storage; no periodic host `fsync` runs.

### Phase 4: Booting from a virtio-blk root filesystem

Boot a real rootfs image from the block device end to end: build a raw ext4
image, inject `root=/dev/vda rw`, and reach a shell on the disk rootfs.

#### Tasks

- [x] When a drive is present, add `root=/dev/vda rw` to the cmdline. Put it
      in front of the user's text, as `slot::cmdline` does with
      `virtio_mmio.device=`: after a `--` the kernel would hand it to init.
      In front also means that a `root=` the user gives comes later and
      wins.
- [x] Add an image-build script, a `justfile` recipe for it, and a section in
      `DEVELOPMENT.md`: make an ext4 image from the busybox tree that
      `scripts/build-initramfs.sh` leaves in `target/initramfs/rootfs`, with
      `mkfs.ext4 -d`. No mount and no root access (Open Question 5).
- [x] Make the kernel find an init on the disk. The busybox tree has `/init`,
      which is where an initramfs is looked up. For a disk root the kernel
      tries `/sbin/init`, `/etc/init`, `/bin/init` and `/bin/sh`. Either add
      `/sbin/init` to the image or inject `init=/init` with `root=/dev/vda`.
- [x] Add `EXT4_FS` to `KERNEL_OPTIONS` in
      `scripts/build-test-kernel-x86_64.sh` and explain it in `DEVELOPMENT.md`
      next to the other options. `BLOCK` and `VIRTIO_BLK` arrive in Phase 1.
- [x] Add what the tests in Phase 5 need to `BUSYBOX_OPTIONS` in
      `scripts/build-initramfs.sh`: at least `SYNC`. The image has no `sync`
      or `dd` today.
- [x] Confirm the initramfs path ([[0002-interactive-serial-console]]) still
      works and that `--drive` and an initramfs may coexist. With both, the
      default cmdline carries `rdinit=/init`, so the initramfs wins unless its
      init switches root.
- [x] Manually verify a boot: `naos-linux --kernel <vmlinux> --drive rootfs.img`
      reaches the busybox shell, running from the ext4 rootfs.

Notes from this phase:

- **It boots.** `naos-linux --kernel testdata/vmlinux --drive
  testdata/rootfs.ext4` mounts ext4 from `/dev/vda`, runs `/sbin/init` and
  reaches the busybox shell. `a_guest_boots_from_the_disk_and_keeps_what_it_
  writes` in `tests/boot_e2e.rs` does this on a terminal, writes a file,
  reboots, and reads the file back on a second boot. The manual check became
  a test because the image is cheap to build in CI.
- **`root=/dev/vda rw` is added in `main.rs`**, in `Args::cmdline`, not in
  `slot::cmdline`: it is about what the user asked to boot from, not about
  where a device sits.
- **Init on the disk is a symlink**, `/sbin/init` to `/init`, made by
  `scripts/build-initramfs.sh`. One tree serves both images, and no
  `init=` is injected.
- **`/init` reopens `/dev/console`** after mounting devtmpfs. An initramfs
  has a `/dev/console` when the kernel starts init. The ext4 image has an
  empty `/dev`, because making a device node needs root, so init starts
  with no input or output there.
- **`scripts/build-rootfs-image.sh`** writes `testdata/rootfs.ext4`, 16 MiB,
  with `mkfs.ext4 -d`. A fixed UUID, hash seed and `E2FSPROGS_FAKE_TIME`
  make two runs give the same bytes. Files in the image belong to the user
  who built it; the guest runs as root and does not care.
- **CI** builds the disk image in the initramfs job and caches the two
  together, under a hash of both scripts. This is the "disk image built and
  cached in CI" task of Phase 5, done early because the boot test needs it.
- **`--drive` with `--initramfs`** still boots the initramfs: the disk tests
  from Phases 1 and 2 run that way, now with `root=/dev/vda rw` in front,
  and pass unchanged.
- A forced reboot does not write out the guest's cache. The test runs `sync`
  first, and the second boot replays the ext4 journal.

#### Success Criteria

- The guest boots from `/dev/vda` through ext4 to the busybox shell.
- Omitting `--drive` yields the prior initramfs or bare-boot behavior unchanged.

### Phase 5: Testing and durability

Lock in the request-parsing unit coverage, prove data integrity through a real
boot, and prove that a guest flush makes writes survive a relaunch.

#### Tasks

- [x] Consolidate request-parsing and config-space unit tests (from phases 1
      and 2), including malformed-chain, unknown-type, and out-of-range cases.
- [x] Add a data-integrity end-to-end test (`tests/block_e2e.rs`, KVM-gated,
      skips cleanly without `/dev/kvm`): boot with a raw image, write and read
      back a known pattern from the guest, and assert it round-trips. Each
      test boots a private copy of the image, so that tests do not see each
      other's writes and the cached image stays as built.
- [x] Add a durability end-to-end test: boot, `echo hi > /root/persist`, `sync`,
      `reboot -f`; relaunch against the same image; assert the file persists —
      the design's success criterion. The design says `poweroff`, which does
      not stop naos; a reset does, with exit 0.
- [x] Assert at the host level that the bytes are present in the raw image file
      after the guest's FLUSH, exercising `VIRTIO_BLK_F_FLUSH` end to end.
- [x] (Done in Phase 4, in the initramfs job.) Build the disk image in CI the way the kernel and the initramfs are
      built: a job that caches it under a hash of its build script, restored
      by the Test and Coverage jobs with `fail-on-cache-miss`. Without that
      the e2e tests skip in CI and prove nothing.
- [x] Follow the conventions in `tests/boot_e2e.rs`: stop a guest after
      `GUEST_TIMEOUT_SECS`, inside nextest's limit, and print its console on
      failure. A script can be run in the guest without typing, by passing it
      to the shell after `--` on the kernel command line.
- [x] Confirm `just ci` is clean and the e2e tests skip without KVM or the
      image artifact.

Notes from this phase:

- **Unit tests needed no consolidation.** They already sit beside the code
  they test: config space and whole requests in `block.rs`, ranges and
  offsets in `block/engine.rs`. Line coverage of the three block files is
  477 of 478; the one line is the answer to a `Writer::split_at` failure
  that cannot happen, since the offset was just measured.
- **Data integrity**, `a_guest_copy_across_the_disk_arrives_intact`: the
  host fills the first 4 MiB of a raw 8 MiB disk with noise, the guest
  copies it onto the second 4 MiB with `dd conv=fsync`, and the host
  compares the two halves of the image file with the noise, sector by
  sector. One copy checks reads and writes together, with no file system in
  between and nothing to compute in the guest. `DD` joined
  `BUSYBOX_OPTIONS` for it.
- **Durability**, `a_synced_file_survives_a_relaunch`: on a copy of the ext4
  image the guest writes a marker to `/root/persist`, syncs and resets. The
  host then finds the marker in the image file, and a second boot reads the
  file.
- **What the flush check does and does not show.** The test asserts that
  the driver took `VIRTIO_BLK_F_FLUSH` (`write_cache` reads `write back`),
  and making `SyncEngine::flush` fail breaks both tests, so the guest does
  send flush requests and their answers matter. What no test can show is
  that `fsync` put the data on the disk under the image: the host reads the
  image back through the same page cache. That would take a power cut.
- **Shared test helpers** moved to `tests/common/mod.rs`: the paths of the
  guest images, the KVM check and the guest time limit.
- Five deliberate breakages were each caught by the new tests: FLUSH not
  offered, flush failing, writes dropped, reads one sector off, and writes
  past 6 MiB one sector off.
- With the images moved away, both tests print why they skip and pass.

#### Success Criteria

- Unit tests cover IN/OUT/FLUSH parsing, status codes, and rejection paths.
- The data-integrity and durability e2e tests pass on a KVM host and skip
  cleanly without one.

## Open Questions

Implementation-level decisions to settle as the code lands. Option **a** is the
recommendation; **b** onward are alternatives; **other** is a write-in. Record
the choice on the **Decision** line. Device-level policy (drive-flag naming,
reboot-by-relaunch, FLUSH-only durability, the async engine choice) is already
decided in [[0004-block-storage-via-virtio-blk]] and is not re-opened here.

### 1. Block engine crate and completion signalling

The async engine needs a submission/completion interface and a way to wake the
event loop on completion. The `io-uring` crate's ring fd is epoll-readable, but a
registered eventfd is the more common integration and matches Firecracker's
`Async` engine.

- **a** (recommended) — Use the tokio-rs `io-uring` crate pinned to a current
  `0.7.x`, register a completion `EventFd` via `Submitter::register_eventfd`, and
  subscribe that eventfd to the `event-manager` loop. Standard, decoupled from the
  ring internals, and reuses the substrate's `EventFd`/`Subscriber` machinery.
- **b** — Register the ring fd itself with epoll (readable when the completion
  queue is non-empty), avoiding the extra eventfd. Fewer fds, but a less common
  and more finicky readiness contract.
- **other** — *(write-in)*

**Decision:** a — use the tokio-rs `io-uring` crate pinned to a current `0.7.x`, register a completion `EventFd` via `Submitter::register_eventfd`, and subscribe it to the event loop.

### 2. Shipping the synchronous engine as a fallback

Phase 2 builds a synchronous engine; phase 3 adds the async one. Question is
whether the synchronous engine ships as a supported fallback or is only a
validation stepping stone.

- **a** (recommended) — Keep the synchronous engine behind the `BlockEngine`
  interface as a supported, selectable fallback (default async). It is the
  readable reference the async path is tested against, and it is the safe choice
  on hosts with an old kernel or restricted `io_uring`.
- **b** — Go straight to `io_uring` and delete the synchronous engine once the
  async path works, minimizing surface area.
- **other** — *(write-in)*

**Decision:** a — keep the synchronous engine behind the `BlockEngine` interface as a supported, selectable fallback (default async); it is the reference the async path is tested against and the safe choice on restricted hosts.

### 3. Direct cache mode alignment with guest buffers

`O_DIRECT` requires the host buffer address, length, and file offset to be
aligned to the logical block size. Guest data segments come straight from guest
RAM at arbitrary offsets, so zero-copy submission may violate alignment.

- **a** (recommended) — For a misaligned segment under `O_DIRECT`, bounce through
  an aligned host buffer (aligned allocation, copy in/out); use zero-copy directly
  when the guest segment already satisfies alignment. Correct for any guest, at a
  copy cost only on the misaligned path. Buffered mode (the default) has no such
  constraint.
- **b** — Require aligned guest buffers and fail an unaligned request with
  `S_IOERR`, pushing alignment onto the guest driver. Simpler host code, but
  fragile against real drivers.
- **other** — *(write-in)*

**Decision:** a — bounce a misaligned segment through an aligned host buffer under `O_DIRECT`, and submit zero-copy when the guest segment already satisfies alignment.

### 4. Disk image format for tests

- **a** (recommended) — Raw images only, matching the design's raw-only scope: a
  small `mkfs.ext4` raw file for e2e, and temp raw files for unit tests. No format
  layer to model.
- **b** — Add a tiny synthetic format or sparse-file handling for tests, closer to
  a production image pipeline but out of scope for this milestone.
- **other** — *(write-in)*

**Decision:** a — raw images only: a small `mkfs.ext4` raw file for e2e and temp raw files for unit tests, with no format layer.

### 5. What the root filesystem image is built from

Added on 2026-12-20. Phase 4 was written before the busybox initramfs existed.

- **a** (recommended) — Build the ext4 image from the busybox tree that
  `scripts/build-initramfs.sh` already produces, with `mkfs.ext4 -d <dir>`,
  which fills the filesystem from a directory. No root access, no mount, no
  second download, and the same script style and CI caching as the kernel and
  the initramfs. The guest gets the busybox shell that `/init` starts, not a
  login prompt.
- **b** — Keep the plan as written: an Alpine `minirootfs` tarball unpacked
  into a mounted image, with a serial getty and a login. Closer to a real
  distribution, but the mount needs root, which a CI job has and a developer
  may not want to give a build script.
- **other** — *(write-in)*

**Decision:** a — build the ext4 image from the busybox tree with `mkfs.ext4 -d`: no root access, no mount, no second download. Decided on 2026-12-20.

### 6. When to build the asynchronous engine

Added on 2026-12-20. Phase 3 sits between the synchronous engine and the first
boot from a disk, and it needs three additions to the device model that
nothing else in this plan needs (listed under Phase 3).

- **a** (recommended) — Do Phases 1, 2, 4 and 5 first, on the synchronous
  engine, and Phase 3 last. The goal of this plan, a guest that boots from
  `/dev/vda` and keeps its writes, is reached and tested before the device
  model is changed again, and the asynchronous engine is then checked against
  end-to-end tests that already pass.
- **b** — Keep the order as written. The asynchronous engine is the default
  from the first boot, at the cost of changing the trait and adding `unsafe`
  before any Linux driver has run against the transport.
- **c** — Take Phase 3 out of this plan and give it its own, once something
  shows the synchronous engine is too slow. Reverses design decision and
  Open Question 2's "default async".
- **other** — *(write-in)*

**Decision:** a — Phases 1, 2, 4 and 5 first, on the synchronous engine, and
Phase 3 last. Decided on 2026-12-20.

## File Changes

| File | Action | Description |
|------|--------|-------------|
| `crates/naos-linux/src/virtio/block.rs` | Create | The `Block` device: `VirtioDevice` impl, `virtio_blk_config` config space, capacity, `activate`/`process_queue`. |
| `crates/naos-linux/src/virtio/block/request.rs` | Create | Parse one request (a `Reader` and a `Writer`) into a typed `virtio_blk_req` (header, data, status byte); reject malformed ones. |
| `crates/naos-linux/src/virtio/block/engine.rs` | Create | `SyncEngine` (`pread`/`pwrite`/`fsync`). |
| `crates/naos-linux/src/virtio/block/uring.rs` | Create | `UringEngine` (`io_uring` submit + eventfd completion). |
| `crates/naos-linux/src/virtio/block/direct.rs` | Create | Direct I/O: the switch, the alignment query, the aligned bounce buffer. |
| `crates/naos-linux/src/main.rs` | Modify | Add `--drive <PATH>` with a `--rootfs` alias to `Args`; open the image, construct `Block`, and pass it to `Vmm::new` with the other devices. |
| `crates/naos-linux/src/vmm.rs` | Modify | Add `root=/dev/vda rw` to the cmdline when a drive is present. Registering the device needs no change. |
| `crates/naos-linux/src/virtio/queue.rs`, `device.rs`, `notify.rs` | Modify | Bound a pass over a queue (Phase 2); requests completed later and a device's own eventfds (Phase 3). |
| `scripts/build-initramfs.sh` | Modify | Add the applets the e2e tests need, `sync` at least. |
| `crates/naos-linux/Cargo.toml` | Modify | Add `io-uring`. |
| `crates/naos-linux/tests/block_e2e.rs` | Create | KVM-gated data-integrity and durability end-to-end tests; skip without `/dev/kvm` or the image artifact. |
| `scripts/build-rootfs-image.sh` | Create | Make an ext4 image from the busybox tree with `mkfs.ext4 -d`. |
| `justfile` | Modify | A recipe that runs the image-build script. |
| `scripts/build-test-kernel-x86_64.sh` | Modify | Add `BLOCK`, `VIRTIO_BLK` and `EXT4_FS` to `KERNEL_OPTIONS`. |
| `.github/workflows/ci.yml` | Modify | Build and cache the disk image for the Test and Coverage jobs. |
| `DEVELOPMENT.md` | Modify | Document the image recipe and the new kernel options. |

## Testing Plan

- [x] Config-space unit tests: capacity from a temp file of known length,
      partial-sector truncation, zero for unadvertised fields (no KVM).
- [x] CLI unit tests: `--drive` and `--rootfs` parse to the same optional field
      (no KVM).
- [x] Request-parsing unit tests: IN/OUT/FLUSH over hand-built descriptor chains
      and a temp image — correct byte offset, used-ring length, status byte, and
      rejection of malformed chains, unknown types, and out-of-range LBAs;
      FLUSH calls `sync_all` (no KVM).
- [x] Async-engine unit tests: submit/complete over the completion eventfd
      against a temp image, matching the synchronous data-integrity invariants
      (no KVM).
- [x] Data-integrity e2e (**KVM-gated**): boot from a raw image, write and read
      back a known pattern from the guest, assert it round-trips.
- [x] Durability e2e (**KVM-gated**): write, `sync`, `reboot -f`, relaunch against
      the same image, assert the file persists; confirm the bytes are present in
      the host image file after FLUSH.
- [x] Handshake e2e (**KVM-gated**): the guest's `virtio_blk` binds the device
      and reports the image's size.
- [x] Regression: with no `--drive`, the existing `boot_e2e` behavior is unchanged
      (**KVM-gated**).

## References

- [[0004-block-storage-via-virtio-blk]] — source design
- [[0003-virtio-mmio-device-model]] — the transport, `MmioBus`, `VirtioDevice`
  trait, `Interrupt`, and `virtio-queue` glue this device plugs into
- [[0001-event-loop-and-concurrency-model]] — the epoll event loop, `EventFd`,
  irqfd/ioeventfd the data plane runs on
- [[0002-interactive-serial-console]] — the initramfs path kept working
- ADRs: [[0002-microvm-first-incremental-milestone-ladder]],
  [[0004-virtio-over-mmio-device-transport]],
  [[0005-root-filesystem-initramfs-then-virtio-blk]]
- Virtio 1.2 spec: §5.2 (block device), §5.2.2 (device ID 2), §5.2.4 (config and
  `capacity`), §5.2.5 (feature bits), §5.2.6 (`virtio_blk_req` format)
- Crate docs: `io-uring` (async engine), `virtio-queue` (`Reader`, `Writer`),
  `virtio-bindings` (`virtio_blk` constants), `vm-memory` (guest buffer access)
- Current code: `crates/naos-linux/src/main.rs` (CLI and the device vector),
  `vmm.rs` (init order), `virtio/` (the device model; `test_device.rs` is the
  smallest example of a device), `virtio/slot.rs` (cmdline assembly), `boot.rs` (`write_cmdline` / `write_boot_params`),
  `tests/boot_e2e.rs` (e2e harness pattern)
- Guest kernel config: `CONFIG_VIRTIO_BLK`, `CONFIG_EXT4_FS`
