---
id: IMPL-0005
title: "Guest networking and SSH"
status: Completed
author: Donald Gifford
created: 2026-07-06
---
<!-- markdownlint-disable-file MD025 MD041 -->

# IMPL 0005: Guest networking and SSH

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
  - [Phase 1: The virtio-net device, against a fake tap](#phase-1-the-virtio-net-device-against-a-fake-tap)
    - [Tasks](#tasks)
    - [Notes](#notes)
    - [Success Criteria](#success-criteria)
  - [Phase 2: The tap and the data path](#phase-2-the-tap-and-the-data-path)
    - [Tasks](#tasks-1)
    - [Notes](#notes-1)
    - [Success Criteria](#success-criteria-1)
  - [Phase 3: Host setup and guest addressing](#phase-3-host-setup-and-guest-addressing)
    - [Tasks](#tasks-2)
    - [Notes](#notes-2)
    - [Success Criteria](#success-criteria-2)
  - [Phase 4: A guest image with an SSH server](#phase-4-a-guest-image-with-an-ssh-server)
    - [Tasks](#tasks-3)
    - [Notes](#notes-3)
    - [Success Criteria](#success-criteria-3)
  - [Phase 5: The SSH test and the documentation](#phase-5-the-ssh-test-and-the-documentation)
    - [Tasks](#tasks-4)
    - [Notes](#notes-4)
    - [Success Criteria](#success-criteria-4)
- [Open Questions](#open-questions)
  - [1. Tap open and attach semantics](#1-tap-open-and-attach-semantics)
  - [2. Defer and re-arm against the event loop](#2-defer-and-re-arm-against-the-event-loop)
  - [3. The MAC derivation function](#3-the-mac-derivation-function)
  - [4. Where the network tests run](#4-where-the-network-tests-run)
  - [5. One flag or two](#5-one-flag-or-two)
  - [6. How the tests log in](#6-how-the-tests-log-in)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

## Objective

This implementation gives the guest a network interface and delivers SSH access
into the VM. It adds a virtio-net device on the existing virtio-mmio transport:
a receive queue and a transmit queue, with the 12-byte virtio-net header on
every frame. A host tap device carries the Ethernet frames, and the event loop
drives its file descriptor. With a static `/30` point-to-point link set up by a
`just` recipe, and a guest image running an SSH server, the milestone is met
when `ssh root@10.0.15.2` works from the host.

**Implements:** [[0005-guest-networking-and-ssh]]

## Scope

### In Scope

- A virtio-net device: a receive queue (queue 0), a transmit queue (queue 1),
  the 12-byte `virtio_net_hdr_v1` on every frame, a 6-byte MAC in config
  space, and one feature bit, `VIRTIO_NET_F_MAC`.
- A tap backend: attach to a tap that already exists, through `/dev/net/tun`
  with `IFF_TAP | IFF_NO_PI`, non-blocking. Receive holds a frame back when
  the guest has posted no buffer, and loses none.
- A change to the device trait, so that the event loop can watch a file
  descriptor that is not an eventfd.
- CLI: `--tap <NAME>`, which names the tap and adds the device, and `--mac`.
- A MAC address derived from the tap name, overridable with `--mac`.
- An `ip=` kernel parameter, put in front of the command line when the
  device is present, so the guest has its address before init runs.
- Host setup outside naos: a script and `just` recipes that create the tap,
  give it its address, and optionally let the guest out through NAT.
- A guest image with an SSH server and a way for the tests to log in.
- Tests of the frame path without a tap, and guest tests with one.

### Out of Scope

- More than one network card, multiqueue, and `vhost-net`.
- The control queue. `VIRTIO_NET_F_CTRL_VQ` is not offered, so the guest
  never creates it.
- Checksum and segmentation offloads, mergeable receive buffers, and
  multicast filtering. None is offered.
- A link status the guest can read. Without `VIRTIO_NET_F_STATUS` the driver
  takes the link to be up.
- A DHCP server, address management, overlays, and the bridge layout. The
  bridge is documented, not built.
- The jailer ([[0010-guest-isolation-jailer]], deferred).
- User-mode networking (passt, slirp), recorded in the ADR as the rootless
  alternative.
- More than three virtio devices. A disk and a network card use two of the
  three slots.

## Current State

Refreshed on 2026-12-21, after [[0004-block-storage-via-virtio-blk]] was
completed. The plan was first written before any of the virtio work, and
described a crate with no event loop and no MMIO bus. This section replaces
that description.

The crate boots a `vmlinux` ELF to an interactive serial console, and from an
initramfs or from a virtio disk. It has no network device.

- **CLI.** `main.rs` parses `--kernel`, `--mem`, `--initramfs`, `--cmdline`,
  `--drive` (alias `--rootfs`), `--drive-engine`, `--drive-cache` and the
  hidden `--virtio-test-device`. `Args::cmdline` returns the user's
  `--cmdline` or one of two defaults, and puts `root=/dev/vda rw` in front
  when there is a disk. Parameters go in front because the kernel hands
  whatever follows a `--` to init.
- **Devices.** `main` builds a `Vec<Box<dyn VirtioDevice>>` and hands it to
  `Vmm::new`, which gives each device a slot, a transport, its KVM eventfds,
  a place on the `MmioBus` and a `virtio_mmio.device=` parameter. A new
  device needs no change to `vmm.rs`. The disk is pushed first, so it is
  always slot 0 and `/dev/vda`.
- **Slots.** Three, at `0xd0000000`, `0xd0001000` and `0xd0002000`, on
  interrupts 5, 6 and 7. `virtio/slot.rs` says why only three.
- **The device trait** (`virtio/device.rs`). Besides identity, features,
  config space, `activate` and `reset`, it has `process_queue(index) ->
  Result<bool>`, where `true` means "call me again", and a pair added for
  the disk's `io_uring` engine: `event() -> Option<&EventFd>` and
  `process_event() -> Result<bool>`. The event loop reads the eventfd to
  clear it, then calls `process_event`.
- **That pair does not fit a tap as it stands.** It returns an `EventFd`,
  and the notifier clears it by reading eight bytes. A tap is a different
  kind of file: reading it takes a frame. Phase 2 changes the trait.
- **The event loop registers every fd level-triggered** (`EventSet::IN` in
  `virtio/notify.rs`). That matters for receive: see open question 2.
- **Queues** (`virtio/queue.rs`). `serve_requests` serves a queue's worth
  of requests through a `Reader` and a `Writer`, which suits transmit.
  `take_requests(queue, mem, limit, ...)` takes at most `limit` chains and
  hands over their buffers, which suits receive: one chain per frame, taken
  only once there is a frame to put in it.
- **Bindings.** `virtio-bindings` 0.2.7 is already a dependency and has
  `virtio_net::virtio_net_hdr_v1` (12 bytes), `VIRTIO_NET_F_MAC` (bit 5)
  and `VIRTIO_ID_NET` (1). `libc` is already a dependency.
- **Test kernel.** `tinyconfig` plus the `KERNEL_OPTIONS` list in
  `scripts/build-test-kernel-x86_64.sh`. It has no networking at all:
  `CONFIG_NET` is off.
- **Guest images.** `just initramfs` builds a static busybox tree with a
  short applet list, and `just rootfs` packs the same tree into a 16 MiB
  ext4 image. Both builds are reproducible and need no root access. Neither
  has a network applet or an SSH server.
- **How a guest stops naos.** `reboot -f`, `poweroff -f`, `halt -f`, and a
  panic with the default command lines all end naos with exit 0.
- **Tests in CI.** GitHub's hosted runners boot real guests under KVM in
  the Test and Coverage jobs, and fail if a test artifact is missing. The
  runners have `sudo`. The design assumed the SSH test could not run in CI;
  open question 4 asks whether that still holds.

## Dependencies

- **[[0003-virtio-mmio-device-model]]** and
  **[[0004-block-storage-via-virtio-blk]]**: completed. The network card
  implements the same `VirtioDevice` trait as the disk and is passed to
  `Vmm::new` after it.
- **[[0001-event-loop-and-concurrency-model]]**: completed. The tap's fd
  joins the device's queue eventfds in `QueueNotifier`.
- **No new crate.** The tap needs `open`, one `ioctl` (`TUNSETIFF` over an
  `ifreq`), `read` and `write`, all through `libc`. The header and feature
  constants come from `virtio-bindings`.
- **Guest kernel.** Added to `KERNEL_OPTIONS`: `NET`, `INET`, `NETDEVICES`,
  `VIRTIO_NET`, and `IP_PNP` for the `ip=` parameter. An SSH session with a
  terminal also needs `UNIX98_PTYS`. The script already fails if an option
  is dropped for a missing dependency, so the exact list is settled by
  building it. This changes the kernel cache key in CI.
- **Guest image.** busybox gains the applets the tests and the init script
  need (`ip` or `ifconfig`, `ping`). An SSH server is built the way busybox
  is: a pinned source archive, checked by hash, linked statically.
- **Host setup.** Creating a tap and giving it an address needs
  `CAP_NET_ADMIN`. That stays in a script. A tap created with
  `ip tuntap add ... user <name>` can then be attached by that user with no
  privilege, which is what naos does.
- **Host tools for the tests.** `ip` (iproute2), `ping`, and an `ssh`
  client. `nft` only for the optional NAT step.

## Implementation Phases

Five phases, one PR each. Each keeps `just ci` green. The device and its frame
handling come first, tested against a fake tap; then the real tap; then the
host and guest configuration; then SSH.

### Phase 1: The virtio-net device, against a fake tap

The device as a `VirtioDevice`, with frames going to and from something that
is not yet a tap. This is also where a Linux `virtio_net` driver first meets
the transport, so the kernel options come in here.

#### Tasks

- [x] Add `NET`, `INET`, `NETDEVICES` and `VIRTIO_NET` to `KERNEL_OPTIONS`
  and rebuild the test kernel.
- [x] Add `crates/naos-linux/src/virtio/net.rs`: `device_type` 1, two
  queues, `VIRTIO_NET_F_MAC` offered, the MAC served from config offset 0.
- [x] Transmit (`process_queue(1)`): for each request, skip the 12-byte
  header and hand the rest to the backend as one frame. A request shorter
  than the header is returned and nothing is sent.
- [x] Receive: given a frame, take one chain from queue 0, write a zeroed
  header with `num_buffers` 1 and then the frame, and return it with the
  length written. A frame larger than the chain is dropped and counted.
- [x] Put the backend behind the smallest thing that lets a test stand in
  for the tap: reading a frame and writing a frame. In this phase the only
  implementation is the test's.
- [x] Add `--tap <NAME>` and `--mac`, and push the device after the disk.
  Without `--tap` nothing changes.
- [x] Unit tests: the header length; the feature bits; the MAC in config
  space; a transmitted frame reaches the backend without its header; a
  received frame arrives with a header in front; a frame too large for the
  buffer is dropped; a transmit request with no room for a header.
- [x] Guest test: boot with the device and a backend that discards, and
  find `eth0` with the expected MAC in `/sys/class/net`.

#### Notes

Done on 2026-12-23.

- `--tap` and `--mac` are hidden from `--help` until Phase 2 connects the
  tap. Until then the card's backend discards what is sent and receives
  nothing, and the tap's name only decides the MAC.
- The MAC derivation was brought forward from Phase 3, since the card
  needs an address from the start. `naos-tap0` gives `02:df:d4:ac:ae:26`.
- Dropped frames are not counted. Nothing would read the count yet, and
  the lints refuse a field that is only written.
- Enabling `INET` brought IPv6 in with it, so a guest also has a `sit0`
  interface. The kernel grew from 12.7 MB to 13.1 MB.
- A guest with a disk and a card has both, on slots 0 and 1, checked by
  hand. The guest never brings `eth0` up in this phase, so the Linux
  driver has done the handshake but sent no frame: Phase 2 is where the
  data path first meets a real driver.

#### Success Criteria

- `just ci` passes, and CI runs the guest test.
- A guest booted with the device has an `eth0` whose MAC is the one naos
  chose.
- Invocations without the new flags behave exactly as before.

### Phase 2: The tap and the data path

The real tap, its fd in the event loop, and receive that loses nothing when
the guest is slow.

#### Tasks

- [x] Change the device trait so a device can ask the event loop to watch
  any readable fd, and clears it itself. The disk's `io_uring` engine then
  reads its own eventfd in `process_event`.
- [x] Add `crates/naos-linux/src/virtio/net/tap.rs`: open `/dev/net/tun`,
  `TUNSETIFF` with `IFF_TAP | IFF_NO_PI` and the tap's name, set the fd
  non-blocking. A tap that does not exist, or that the user may not attach,
  is an error that names the tap and the `just` recipe that creates it.
- [x] Receive, driven by the tap becoming readable: read one frame into
  the device's buffer, then deliver it. If the guest has posted no buffer,
  keep the frame and stop reading. Resume when the guest kicks queue 0.
  The tap is registered edge-triggered, so a waiting frame does not keep
  waking the event loop (open question 2).
- [x] Transmit writes each frame to the tap. If the tap will not take it
  (`EAGAIN`), the frame is dropped and counted: a real network drops too,
  and the guest must not be stalled by the host.
- [x] Bound the work per wake to a queue's worth and return `true`, so
  neither direction starves the other or the disk.
- [x] One interrupt per pass, not per frame.
- [x] Add `ip` or `ifconfig`, and `ping`, to the busybox applets.
- [x] Unit tests with a tap, skipped where one cannot be made: a frame
  written to the host side arrives in the receive queue; a transmitted
  frame can be read from the host side; frames arriving with no buffer
  posted are all delivered once buffers are.
- [x] Guest test, skipped without the tap: the guest gives `eth0` an
  address by hand and pings the host.

#### Notes

Done on 2026-12-23.

- The trait's `event` now returns a raw descriptor that the event loop
  watches edge-triggered, and the device reads it itself. A device can no
  longer be called again by writing to its own descriptor, so the notifier
  has an eventfd of its own for that.
- An independent review of this design, before it was built, found no lost
  wake-up, stall or spin. It asked for a retry on an interrupted read and
  for two tests, all added. It also pointed out one case left alone: a
  driver that kicked before `DRIVER_OK` with the tap already full would
  never be restarted. The pinned kernel does not do that.
- A dropped transmit frame is not counted, as in Phase 1. The task said
  "dropped and counted".
- The test kernel needed three more options than planned, each found by a
  guest that misbehaved: `UNIX` (the C library looks an interface up
  through a Unix socket, so `ip addr add` could not find `eth0`),
  `POSIX_TIMERS` (`ping -c 2` sent one ping and waited for ever), and
  later `MULTIUSER` (the SSH server could not change user).
- The tap is looked for in the current network namespace
  (`if_nametoindex`), not under `/sys/class/net`, which shows the
  namespace that mounted it.
- There is no test in which the host pings the guest: an unprivileged
  host cannot always send a ping. The SSH tests of Phase 5 open the
  connection from the host.
- The unit tests that use the tap's host side need a raw socket
  (`CAP_NET_RAW`) and skip without it, which includes CI. They ran here
  in a user namespace. The guest tests need only the tap.
- The thousand-ping guest test failed once in about 165 runs, on the run
  right after a rebuild, and its output was not kept. It then passed 120
  runs in a row. Unexplained.

#### Success Criteria

- A guest pings the host's end of the tap, and the host pings the guest.
- A burst of frames larger than the receive queue arrives complete.
- The disk tests still pass on both engines after the trait change.

### Phase 3: Host setup and guest addressing

The privileged part, kept out of naos, and the address the guest boots with.

#### Tasks

- [x] Add `scripts/naos-net.sh` with `up` and `down`. `up` creates
  `naos-tap0` owned by the calling user and gives the host side
  `10.0.15.1/30`. `down` removes it. Both are safe to run twice.
- [x] A separate `nat` step that turns on forwarding and adds an `nftables`
  masquerade rule, and is undone by `down`. The SSH milestone does not need
  it; a guest that wants the internet does.
- [x] `just net-up`, `just net-down`.
- [x] Derive the MAC from the tap name (open question 3). `--mac`
  overrides.
- [x] Add `IP_PNP` to the kernel, and put
  `ip=10.0.15.2::10.0.15.1:255.255.255.252::eth0:off` in front of the
  command line when the device is present.
- [x] Document the bridge layout in `DEVELOPMENT.md` without building it.
- [x] Unit tests: the derived MAC is stable, unicast and locally
  administered; the command line carries the `ip=` parameter in front, and
  not when the device is absent.
- [x] Guest test, skipped without the tap: the guest boots with no network
  commands in its script and answers the host's ping.

#### Notes

Done on 2026-12-23.

- The recipes are `just net-up`, `just net-nat` and `just net-down`. The
  script calls `sudo` itself and makes the tap the property of whoever ran
  it.
- `up` and `down` were run, twice each, in a user namespace. `nat` was
  not run before this plan was closed. It was on 2026-12-24, in a
  namespace with a second one as the network beyond the host: a guest
  reached an address there with the rule, and not without it, nor with
  forwarding on and no rule. `down` now turns forwarding off again if
  `nat` turned it on. It has not been run on a real host.
- The MAC derivation was already done in Phase 1.
- The address is fixed: every guest is `10.0.15.2`. One guest at a time
  is what a single tap gives anyway.
- The bridge layout is described in outline in `DEVELOPMENT.md`. Nobody
  has set one up with naos.

#### Success Criteria

- After `just net-up`, a guest booted with the device answers at
  `10.0.15.2` with nothing configured inside it.
- naos itself runs with no capability.

### Phase 4: A guest image with an SSH server

#### Tasks

- [x] Build `dropbear` statically in the image build, from a pinned and
  checked source archive, as busybox is built.
- [x] Add `UNIX98_PTYS` to the kernel and mount `devpts` in `/init`, so a
  session can have a terminal.
- [x] Start the server from `/init` when `eth0` exists. Host keys are made
  on first connection (`dropbear -R`), so none is baked into the image.
- [x] Make a test key pair in `testdata/` if there is none, and put the
  public half in the image as root's authorized key (open question 6).
- [x] Keep the image builds reproducible, or say exactly what no longer is.
- [x] Update CI's image job and its cache key.

#### Notes

Done on 2026-12-23.

- dropbear 2026.95, checked against the hash its author publishes. It is
  built as one program with `dropbearkey`, key login only.
- The key pair is `testdata/ssh-test-key`, made with `ssh-keygen`, which
  the image build now needs. The image is the same from build to build
  for a given key, and differs between machines.
- On a disk image the files belong to whoever built it, and dropbear
  refuses a key file that is not root's. `/init` runs `chown -R 0:0 /root`
  before starting the server.
- The server's log goes to `/var/log/dropbear.log` in the guest.
- The initramfs grew from about 120 KB to about 370 KB.
- With the host's C library on Debian or Ubuntu the build is a static
  glibc one. That is what CI builds. Here it was built with musl.
  The glibc build aborted at start in CI until the kernel had `FUTEX`,
  which musl had not needed.

#### Success Criteria

- A guest booted from the image with the device listens on port 22.
- `just initramfs` and `just rootfs` still build with no root access.

### Phase 5: The SSH test and the documentation

#### Tasks

- [x] Add `crates/naos-linux/tests/net_e2e.rs`: boot with the device, wait
  for port 22, run `ssh root@10.0.15.2 uname -a`, and check the output and
  the exit status. A second test copies data both ways and compares it.
  Both skip without the tap, as the other guest tests skip without KVM.
- [x] CI creates the tap with `sudo scripts/naos-net.sh up` before the
  tests, and fails if a network test was skipped (open question 4).
- [x] `DEVELOPMENT.md`: a "Networking and SSH" section with the three
  commands from a clean checkout to a shell in the guest.
- [x] Update `CLAUDE.md`, and mark this plan and the design completed.

#### Notes

Done on 2026-12-23.

- The tests boot the image from the initramfs and from a disk, run a
  command, check an exit status, and copy 4 MiB into the guest and back.
- They need the tap, the key and an `ssh` client, and skip without any of
  them.
- A review of the whole change by a second reader found nothing wrong in
  the device, the tap or the event loop, and seven things around them,
  all fixed: coverage ran the tap tests in parallel (it now runs through
  nextest), a failed SSH test left its guest holding the tap, an SSH
  command had no time limit once connected, `net-up` kept a tap that
  belonged to someone else, and `--mac` took the all-zero address.

#### Success Criteria

- `ssh root@10.0.15.2` from the host runs a command in the guest and
  returns its exit status. This is the milestone.
- `just ci` passes with and without the tap present.

## Open Questions

All six are decided. Questions 1 and 3 were decided when the plan was
written and still stand. Question 2 was decided then, and decided again on
2026-12-22 after the refresh found a problem with the first answer.
Questions 4 to 6 are new.

### 1. Tap open and attach semantics

**Decision:** a. `TUNSETIFF` with `IFF_TAP | IFF_NO_PI`, multiqueue off, and
attach only to a tap the setup script created. naos never holds
`CAP_NET_ADMIN`.

### 2. Defer and re-arm against the event loop

The earlier decision was to keep the tap registered level-triggered, and on
an empty receive ring to stop reading and set a flag. With level-triggered
readiness that does not work: while a frame waits in the tap and naos is not
reading it, epoll reports the fd readable on every pass, and the event-loop
thread spins at full CPU until the guest posts a buffer.

- **a** (recommended): register the tap edge-triggered. Read until the tap
  is empty or the ring is; on an empty ring, keep the one frame already
  read and stop. A kick on the receive queue resumes reading. No change to
  what is registered, and no spinning. The cost is the usual one for edge
  triggering: every path that stops early must be resumed by something,
  which the tests for a full ring cover.
- **b**: stay level-triggered, and take the tap out of epoll while a frame
  is held, putting it back on the kick. Simple to reason about, at two
  `epoll_ctl` calls per stall, and the notifier has to let a device ask
  for it.
- **c**: stay level-triggered and drop frames when the ring is empty, as a
  network card with a full buffer does. Simplest, and it reverses design
  decision 1.

**Decision:** a, on 2026-12-22, replacing the earlier choice. The tap is
registered edge-triggered; one frame is held when the receive ring is empty,
and a kick on the receive queue resumes reading.

### 3. The MAC derivation function

**Decision:** a. Hash the tap name into the low five octets and fix the
first to `0x02`. The hash is written out in the crate (FNV-1a is a few
lines), because the standard library does not promise that its hasher gives
the same value in the next release.

### 4. Where the network tests run

The design made the SSH test a manual gate, on the grounds that CI could not
run it. Since then CI boots real guests on every push, and the hosted
runners have `sudo`.

- **a** (recommended): the tests skip when `naos-tap0` does not exist. CI
  runs `sudo scripts/naos-net.sh up` before the tests, and fails if a
  network test was skipped, as it does for a missing kernel. Locally,
  `just net-up` once makes `just test` run them. No separate gate recipe.
- **b**: as designed: a `just ssh-gate` recipe and a manual run, CI
  untouched. Nothing new can break in CI, and nothing checks SSH on a pull
  request.
- **c**: run the tests inside a user namespace that owns a network
  namespace, so no `sudo` is needed anywhere. Attractive, but some
  distributions restrict unprivileged user namespaces, and it is more
  machinery than a.

**Decision:** a, on 2026-12-22. The tests skip without `naos-tap0`, and CI
creates it with `sudo` before they run. This replaces design decision 7. If
the hosted runners turn out not to allow a tap, fall back to b and say so
here.

### 5. One flag or two

The design has `--net` to enable the device and `--tap <name>` to name the
tap, defaulting to `naos-tap0` and implying `--net`.

- **a** (recommended): one flag, `--tap <NAME>`, which adds the device, as
  `--drive <PATH>` adds the disk. No default name: the tap is something the
  user made, and naming it is not a burden. `--mac` stays.
- **b**: as designed, both flags.

**Decision:** a, on 2026-12-22. `--tap <NAME>` adds the device, and there is
no `--net` and no default name. This replaces the flags in the design.

### 6. How the tests log in

The server needs to know who may log in, and a test image should not carry
a secret.

- **a** (recommended): the image build makes a key pair for tests if
  `testdata/` has none, keeps both halves there (it is ignored by git),
  and puts the public half in the image as root's authorized key. The
  image is then reproducible for a given key, not across machines. CI
  caches the key with the image.
- **b**: a key pair committed to the repository, marked as for tests only.
  Fully reproducible, and a private key in a public repository invites
  misuse and scanner noise.
- **c**: root with an empty password over SSH. No key handling, and an
  image that is unsafe on any network but the `/30`.

**Decision:** a, on 2026-12-22. The image build makes a test key pair in
`testdata/` if there is none, and the image carries the public half.

## File Changes

| File | Action | Description |
|------|--------|-------------|
| `crates/naos-linux/src/virtio/net.rs` | Create | The virtio-net device: queues, header, feature bit, MAC, transmit and receive. |
| `crates/naos-linux/src/virtio/net/tap.rs` | Create | Attach to a tap through `/dev/net/tun`; non-blocking frame read and write. |
| `crates/naos-linux/src/virtio/device.rs` | Modify | Let a device have the event loop watch an fd that is not an eventfd. |
| `crates/naos-linux/src/virtio/notify.rs` | Modify | Register that fd, edge-triggered for the tap; stop clearing it for the device. |
| `crates/naos-linux/src/virtio/block.rs`, `block/uring.rs` | Modify | Clear the completion eventfd in the device. |
| `crates/naos-linux/src/main.rs` | Modify | The tap flag and `--mac`; the `ip=` parameter; push the device after the disk. |
| `scripts/build-test-kernel-x86_64.sh` | Modify | Networking, `VIRTIO_NET`, `IP_PNP`, `UNIX98_PTYS`. |
| `scripts/build-initramfs.sh` | Modify | Network applets, dropbear, `devpts`, start the server. |
| `scripts/naos-net.sh` | Create | `up`, `down` and `nat` for the tap. |
| `justfile` | Modify | `net-up`, `net-down`. |
| `crates/naos-linux/tests/net_e2e.rs` | Create | Ping and SSH against a real guest. |
| `.github/workflows/ci.yml` | Modify | New cache keys; create the tap before the tests. |
| `DEVELOPMENT.md`, `CLAUDE.md` | Modify | Networking and SSH; the new modules. |

## Testing Plan

- [x] Unit: header length, feature bits, MAC in config space.
- [x] Unit: transmit strips the header; receive adds it; oversized and
  undersized requests.
- [x] Unit: frames held back on an empty receive ring are all delivered,
  in order, once buffers are posted.
- [x] Unit: the derived MAC, and the `ip=` parameter's place on the command
  line.
- [x] Unit: CLI parsing with and without the flags.
- [x] With a tap: frames cross in both directions between the host side
  and the queues. Needs a raw socket as well, so it does not run in CI.
- [x] Guest, with a tap: `eth0` appears with the right MAC.
- [x] Guest, with a tap: the guest pings the host; a boot that takes its
  address from `ip=`. The host does not ping the guest: see Phase 2.
- [x] Guest, with a tap: `ssh root@10.0.15.2`, an exit status, and data
  copied both ways and compared.
- [x] The disk tests on every engine and cache mode, after the trait
  change.
- [x] Deliberate breakages of the new code, each caught by a test, as for
  the disk: 14 of the device, 10 of the tap, the event loop and the
  command line.
- [x] `just net-nat`, in a network namespace. Not on a real host.

## References

- [[0005-guest-networking-and-ssh]]: the design this implements
- [[0003-virtio-mmio-device-model]]: the transport and the device trait
- [[0004-block-storage-via-virtio-blk]]: the first device, and the
  per-device event this builds on
- [[0001-event-loop-and-concurrency-model]]: the event loop
- [[0006-guest-networking-via-virtio-net-and-tap]]: the ADR
- [[0010-guest-isolation-jailer]]: the deferred jailer
- virtio 1.2 specification, section 5.1 (Network Device):
  <https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html>
- Linux TUN/TAP: <https://docs.kernel.org/networking/tuntap.html>
- Kernel `ip=` parameter:
  <https://docs.kernel.org/admin-guide/nfs/nfsroot.html>
- Code: `crates/naos-linux/src/virtio/{device,notify,queue,slot,block}.rs`,
  `crates/naos-linux/src/main.rs`, `scripts/`, `justfile`
