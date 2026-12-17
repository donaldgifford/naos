---
id: INV-0001
title: "What can naos learn from virtax's VMM"
status: In Progress
author: Donald Gifford
created: 2026-12-17
---

<!-- markdownlint-disable-file MD025 MD041 -->

# INV-0001: What can naos learn from virtax's VMM

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->

- [Question](#question)
- [Hypothesis](#hypothesis)
- [Context](#context)
- [Approach](#approach)
- [Environment](#environment)
- [Findings](#findings)
  - [1. The licence rules out copying code](#1-the-licence-rules-out-copying-code)
  - [2. The VMM is close enough to naos to compare directly](#2-the-vmm-is-close-enough-to-naos-to-compare-directly)
  - [3. Our vCPU wakeup decision has a gap](#3-our-vcpu-wakeup-decision-has-a-gap)
  - [4. PCI buys features naos has not asked for](#4-pci-buys-features-naos-has-not-asked-for)
  - [5. Threads per queue instead of one loop](#5-threads-per-queue-instead-of-one-loop)
  - [6. A broken guest ring needs a defined outcome](#6-a-broken-guest-ring-needs-a-defined-outcome)
  - [7. Smaller points](#7-smaller-points)
  - [8. Running virtax itself has a high entry cost](#8-running-virtax-itself-has-a-high-entry-cost)
- [Conclusion](#conclusion)
- [Recommendation](#recommendation)
- [References](#references)
  <!-- markdownlint-restore -->
  <!--toc:end-->

<!--docz:question:start-->

## Question

Should naos use, depend on, or borrow from
[virtax](https://github.com/boxd-sh/virtax), and does its VMM contradict any
decision already made for M2 to M4?

<!--docz:question:end-->

<!--docz:hypothesis:start-->

## Hypothesis

virtax is a full platform and naos is a learning VMM, so adopting it wholesale
would defeat the purpose of naos. Its VMM is written in Rust on the same
rust-vmm crates, so it should still be a useful second reference next to
Firecracker and Cloud Hypervisor, particularly for the event loop and virtio
work that naos has designed but not built.

<!--docz:hypothesis:end-->

<!--docz:context:start-->

## Context

The M2 to M4 designs are written and their open questions are settled, but no
code for them exists yet. This is the cheapest point to check them against
another working VMM.

virtax is made by Boxd. Its repository was created on 2026-11-24, and v0.1.12
was released on 2026-12-16. It covers the VMM plus a replicated control plane,
shared copy-on-write storage, eBPF networking, ingress, a console, and SDKs.

**Triggered by:** request to evaluate <https://github.com/boxd-sh/virtax>; bears
on [[0001-event-loop-and-concurrency-model]], [[0003-virtio-mmio-device-model]],
[[0004-block-storage-via-virtio-blk]] and [[0005-guest-networking-and-ssh]].

<!--docz:context:end-->

<!--docz:approach:start-->

## Approach

1. Read the README, licence files, and workspace manifest.
2. Read the VMM (`worker/vmm/src`): boot, vCPU threads, memory, interrupts,
   virtio transport, block, net, tap, and serial.
3. Compare each area with the matching naos ADR and design decision.
4. Read the published docs for host requirements and how the performance figures
   were measured.

This was a source and documentation review. virtax was not built or run, so
nothing here confirms its performance claims.

<!--docz:approach:end-->

<!--docz:environment:start-->

## Environment

| Component         | Version / Value                                                                   |
| ----------------- | --------------------------------------------------------------------------------- |
| virtax            | commit `e1af23f` (2026-12-17), latest release v0.1.12                             |
| naos              | commit `df77567`                                                                  |
| virtax VMM crates | kvm-ioctls 0.25, linux-loader 0.14, vm-memory 0.18, virtio-queue 0.18, vhost 0.18 |
| naos crates       | kvm-ioctls 0.25, linux-loader 0.13.2, vm-memory 0.17.1                            |

<!--docz:environment:end-->

<!--docz:findings:start-->

## Findings

Paths below are relative to `worker/vmm/src` in the virtax repository unless
they say otherwise.

### 1. The licence rules out copying code

| Part                                 | Licence                                                     |
| ------------------------------------ | ----------------------------------------------------------- |
| SDKs, `vx` CLI, API, protocol crates | Apache-2.0                                                  |
| Core, including the VMM              | PolyForm Noncommercial 1.0.0 plus a small-company exception |
| Kernel modules, eBPF, kernel configs | GPL-2.0-only                                                |

naos is Apache-2.0. Code from the VMM or the kernel parts cannot be copied into
it. Running virtax in a homelab is allowed, as is reading it to learn how
something is done.

### 2. The VMM is close enough to naos to compare directly

`worker/vmm/src` is about 17,000 lines excluding test files. It shares
kvm-ioctls, linux-loader, vm-memory, and vm-superio with naos, and boots the
same way: load the kernel with linux-loader, write `boot_params`, set long-mode
registers, and run.

| Area          | naos (decided)                            | virtax                                                               |
| ------------- | ----------------------------------------- | -------------------------------------------------------------------- |
| Transport     | virtio-mmio, no PCI                       | virtio-pci with MSI-X (`vm/virtio/mod.rs`, `vm/pci.rs`)              |
| Device I/O    | One event-loop thread (`event-manager`)   | One thread per block queue; vhost-net for network; Tokio for the API |
| vCPU wakeup   | `immediate_exit` plus a no-op `SIGUSR1`   | Signal handler that sets `immediate_exit` itself                     |
| Guest memory  | Anonymous mmap                            | memfd, or a custom kernel module for copy-on-write                   |
| Kernel format | vmlinux ELF                               | vmlinux ELF or bzImage, chosen by magic number                       |
| Root disk     | initramfs, then virtio-blk on a raw image | virtio-blk, vhost-user-blk, or EROFS over virtio-pmem                |
| Process model | Undecided (ADR-0007)                      | One VMM process per VM, controlled over gRPC                         |
| Isolation     | Deferred (ADR-0010)                       | None found; listed as future work in the README                      |

### 3. Our vCPU wakeup decision has a gap

This is the most useful finding. DESIGN-0001 question 2 settled on calling
`set_kvm_immediate_exit(1)` from the stopping thread and then sending a no-op
`SIGUSR1`. There are two problems with that as written:

- `VcpuFd::run` and `set_kvm_immediate_exit` both take `&mut self`, and the vCPU
  thread owns the `VcpuFd` while it is inside `KVM_RUN`. The stopping thread
  cannot call the setter without a lock the vCPU thread is already holding.
- If the flag is dropped to work around that, a signal that lands after the stop
  flag is checked but before `KVM_RUN` starts does nothing, and the vCPU then
  blocks with no further wakeup.

virtax avoids both (`vm/vcpu.rs:114-143`). Each vCPU thread stores a pointer to
its own `kvm_run` in a thread-local, and the signal handler writes
`immediate_exit = 1` through it. The write happens on the thread that owns the
mapping, and a signal that arrives early still makes the next `KVM_RUN` return
`EINTR`. The loop clears the flag on `EINTR` and checks the wanted state again.
Its shutdown path also re-sends the signal every 5 ms until the thread ends.

We tested both handlers on 2026-12-17 with a throwaway program: a guest spinning
on `jmp $`, stopped by one signal, on an AMD Ryzen 7 6800H host running Linux
6.18. A trial counts as hung if the vCPU thread is still running 300 ms later.

| Case                                                              | Trials | Hung |
| ----------------------------------------------------------------- | ------ | ---- |
| Handler sets `immediate_exit`; signal sent at 0 to 149 µs         | 3000   | 0    |
| Handler sets `immediate_exit`; signal aimed just before `KVM_RUN` | 300    | 0    |
| Handler sets `immediate_exit`; five stray signals, then a stop    | 50     | 0    |
| No-op handler, no flag; signal aimed just before `KVM_RUN`        | 20     | 20   |

The slowest stop in the first case took 0.8 ms. One signal was always enough, so
naos does not need to re-send it. The program is not in this repository;
IMPL-0001 Phase 3 includes tests for the same cases.

### 4. PCI buys features naos has not asked for

virtax uses PCI for hotplug of disks and nets and for per-queue MSI-X vectors,
and it supports full VMs that boot through UEFI. ADR-0004 already lists hotplug
and stock distro kernels as the known costs of virtio-mmio. None of M2 to M4
needs them, so this does not contradict the ADR.

virtax's device trait (`Backend` in `vm/virtio/mod.rs:138`) is separate from its
PCI transport. DESIGN-0003 has the same split, which is what would keep a later
move to PCI contained.

### 5. Threads per queue instead of one loop

virtax has no central epoll loop for devices. Each block queue gets a thread
that polls two eventfds, the guest's kick and a stop signal
(`vm/virtio/block.rs:184`), and does synchronous I/O. Network queues are handed
to the host kernel through vhost-net, so the VMM never copies a frame
(`vm/virtio/net.rs:81`).

This is the trade-off in DESIGN-0004 question 4. naos chose one I/O thread with
io_uring later, for density and simplicity. virtax shows the alternative is
small, but it is not evidence that our choice is wrong.

### 6. A broken guest ring needs a defined outcome

A guest can write an available index that claims more requests than the ring
holds. virtax checks for this before draining a queue, logs it once, and marks
the queue not ready until the driver resets the device (`vm/virtio/ring.rs`), so
a guest cannot make the VMM spin. It also requires each part of a ring to sit
inside a single memory region before activation (`vm/virtio/mod.rs:277`).

IMPL-0003 says malformed chains are rejected. It does not say what state the
queue is left in, or cover a bad index.

### 7. Smaller points

- **Crate versions.** naos pins vm-memory to 0.17.1 because linux-loader 0.13.2
  needs it. virtax runs linux-loader 0.14 with vm-memory 0.18 and virtio-queue
  0.18, so a newer matching set exists. M3 adds virtio-queue, which has to agree
  with vm-memory too.
- **Tap header.** virtax opens the tap with `IFF_VNET_HDR` and sets a 12-byte
  header with `TUNSETVNETHDRSZ`, so the host kernel fills in and reads the
  virtio-net header (`vm/virtio/tap.rs`). DESIGN-0005 has naos add and strip a
  zeroed header itself. That works without offloads; the virtax approach is what
  checksum or segmentation offload would need later.
- **bzImage.** Supporting it takes a magic-number check and a 0x200 entry offset
  (`vm/arch/x86_64/boot.rs`). ADR-0002 leaves it off the ladder; it would be
  cheap to add if distro kernels are wanted.
- **Guest kernel.** `guest/linux/build` pins a kernel version and checksum, then
  merges a config fragment. Our script builds whatever is in `~/src/linux`, so
  its result depends on the machine.

### 8. Running virtax itself has a high entry cost

From the [install guide](https://docs.virtax.dev/setup/install): workers need
Ubuntu 24.04 on x86-64, kernel 6.17 or newer, and virtax's own host kernel
module. Shared storage is NVMe over TCP, although a cluster with one worker can
use a local file. NixOS and Talos are not listed as supported hosts.

The project's [performance page](https://docs.virtax.dev/internals/performance)
reports 0.69 s from create to first command for an OCI image and 0.09 s from a
snapshot. Those are its own measurements, on EPYC 9354 servers with 100 GbE.

<!--docz:findings:end-->

<!--docz:conclusion:start-->

## Conclusion

**Answer:** No. naos should not adopt, depend on, or copy from virtax. It is
useful as a reference to read.

The hypothesis held. The licence prevents reuse of VMM code, and its scale and
host requirements do not fit naos. None of the accepted ADRs is contradicted:
where virtax differs, it is serving goals that naos has deferred, such as
hotplug, live migration, and snapshots.

One settled decision does need to change. The vCPU wakeup in DESIGN-0001 cannot
be built as written. The test in finding 3 confirms that the no-op handler loses
signals and that the replacement does not. DESIGN-0001 and IMPL-0001 were
revised on 2026-12-17.

<!--docz:conclusion:end-->

<!--docz:recommendation:start-->

## Recommendation

1. **Done 2026-12-17, before M2:** revise DESIGN-0001 question 2 and IMPL-0001
   so the signal handler sets `immediate_exit` through a thread-local pointer.
   Add a test that sends the signal before `KVM_RUN` starts.
2. **Before starting M3:** state in IMPL-0003 that an invalid available index
   stops the queue until the driver resets it, and test that case.
3. **Before starting M3:** move linux-loader, vm-memory, and virtio-queue to a
   matching set together.
4. **Done 2026-12-17:** pin the test kernel's version and checksum in
   `scripts/build-test-kernel-x86_64.sh`.
5. **Later:** reread virtax when ADR-0007 (process model) or snapshots come up.
   Its one-process-per-VM layout and memfd-backed memory are relevant to both.

Write any of this from the specifications and crate docs, not by adapting virtax
source.

<!--docz:recommendation:end-->

<!--docz:references:start-->

## References

- [virtax repository](https://github.com/boxd-sh/virtax) at
  [`e1af23f`](https://github.com/boxd-sh/virtax/tree/e1af23fef3e258afa95890674c89570df1b45d33),
  and its
  [licence](https://github.com/boxd-sh/virtax/blob/e1af23fef3e258afa95890674c89570df1b45d33/LICENSE)
- virtax docs: [install](https://docs.virtax.dev/setup/install),
  [performance](https://docs.virtax.dev/internals/performance),
  [host module](https://docs.virtax.dev/internals/host-module.md)
- [KVM API](https://docs.kernel.org/virt/kvm/api.html): `KVM_RUN` and
  `immediate_exit`
- ADRs: [[0002-microvm-first-incremental-milestone-ladder]],
  [[0004-virtio-over-mmio-device-transport]],
  [[0007-management-and-control-api]], [[0010-guest-isolation-jailer]]
- Designs: [[0001-event-loop-and-concurrency-model]],
  [[0003-virtio-mmio-device-model]], [[0004-block-storage-via-virtio-blk]],
  [[0005-guest-networking-and-ssh]]

<!--docz:references:end-->
