---
id: IMPL-0002
title: "Interactive serial console"
status: Completed
author: Donald Gifford
created: 2026-07-06
---
<!-- markdownlint-disable-file MD025 MD041 -->

# IMPL 0002: Interactive serial console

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
  - [Phase 1: Raw terminal mode](#phase-1-raw-terminal-mode)
    - [Tasks](#tasks)
    - [Success Criteria](#success-criteria)
  - [Phase 2: Host stdin to UART receive](#phase-2-host-stdin-to-uart-receive)
    - [Tasks](#tasks-1)
    - [Success Criteria](#success-criteria-1)
  - [Phase 3: Interactive cmdline and initramfs load](#phase-3-interactive-cmdline-and-initramfs-load)
    - [Tasks](#tasks-2)
    - [Success Criteria](#success-criteria-2)
  - [Phase 4: Guest busybox rootfs](#phase-4-guest-busybox-rootfs)
    - [Tasks](#tasks-3)
    - [Success Criteria](#success-criteria-3)
  - [Phase 5: Tests for input and interactive boot](#phase-5-tests-for-input-and-interactive-boot)
    - [Tasks](#tasks-4)
    - [Success Criteria](#success-criteria-4)
- [Open Questions](#open-questions)
  - [1. Termios save and restore and panic safety](#1-termios-save-and-restore-and-panic-safety)
  - [2. Detecting the Ctrl-a x escape sequence](#2-detecting-the-ctrl-a-x-escape-sequence)
  - [3. Where the initramfs lands in the current memory map](#3-where-the-initramfs-lands-in-the-current-memory-map)
  - [4. Producing a statically linked busybox](#4-producing-a-statically-linked-busybox)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

## Objective

Make the emulated 16550 UART bidirectional so the guest becomes an interactive
serial console. Host stdin is routed into vm-superio's receive FIFO, the
receive interrupt is delivered to the guest via KVM `irqfd` on GSI 4, and the
host terminal runs in raw mode with a QEMU-style `Ctrl-a x` escape hatch. A
busybox initramfs gives the guest a userspace, so `just run --initramfs ...`
yields a shell prompt, runs commands, and exits 0 on `Ctrl-a x` or `reboot -f`.
`poweroff` was meant to exit too and does not: see Phase 4.

**Implements:** [[0002-interactive-serial-console]]

## Scope

### In Scope

- Raw terminal mode for host stdin with a RAII guard that restores the terminal
  on the success path, on error, and on panic (only when stdin is a TTY).
- The stdin to UART receive path: read host stdin, `Serial::enqueue_raw_bytes`
  into the 16550 RX FIFO, and raise IRQ 4 via an `EventFd` registered as a KVM
  `irqfd`, making the currently-dead `EventFdTrigger` live.
- A `Ctrl-a x` byte-level escape state machine on the host RX path that requests
  a clean shutdown.
- A `--initramfs <PATH>` CLI flag, an interactive cmdline default derived when
  an initramfs is present, and `boot_params` ramdisk wiring.
- Top-down, page-aligned initramfs placement with an overlap and oversize guard.
- A `scripts/build-initramfs.sh` that builds a static busybox from source into
  `testdata/initramfs.cpio.gz`, plus the extra guest kernel config symbols.
- pty-based unit tests and a KVM-gated interactive end-to-end test.

### Out of Scope

- The event-loop substrate itself (vCPU thread, epoll I/O thread, `exit_evt`
  shutdown protocol, the `irqfd` delivery mechanism). Owned by
  [[0001-event-loop-and-concurrency-model]]; this work consumes it.
- Any virtio device, the MMIO bus, networking, SSH, and persistence.
- SMP, bzImage, ACPI, MPTable, snapshot, jailer, and any control API.
- A second emulated device. The UART stays the only device; it gains input.

## Current State

The UART is output-only. `serial::create` in
`crates/naos-linux/src/serial.rs` builds a
`Serial<EventFdTrigger, NoEvents, Stdout>`; guest THR writes reach
`serial::handle_write` (which flushes stdout) and status reads reach
`serial::handle_read`. `EventFdTrigger` wraps a `vmm_sys_util::eventfd::EventFd`
and implements `vm_superio::Trigger`, but its own doc comment notes it "exists
only to satisfy the type bound," because no serial interrupt is ever delivered
and nothing reads stdin.

`crates/naos-linux/src/vcpu.rs` runs a single-threaded, synchronous `KVM_RUN`
loop: `IoOut`/`IoIn` in the COM1 range (0x3F8..0x3FF) dispatch to the serial
handlers, a reset request (`reboot=k` on port 0x64, or the PCI reset register)
breaks the loop, and `Hlt`/`Shutdown` exit cleanly. The receive path already
exists on the guest side — an `IoIn` at COM1 offset 0 calls `serial.read(0)`,
draining a FIFO byte — but nothing ever fills that FIFO.

`crates/naos-linux/src/vmm.rs` (`Vmm::new`) creates the in-kernel IRQ chip
(`create_irq_chip`) and PIT, builds and registers guest memory
(`memory::build` / `memory::register`, a single region at guest physical 0),
loads the kernel (`kernel::load` via linux-loader's ELF loader), writes the
cmdline and zero page (`boot::write_cmdline`, `boot::write_boot_params` — e820
plus cmdline pointer, no ramdisk fields), then creates the serial device and
vCPU. `crates/naos-linux/src/main.rs` exposes `--kernel`, `--mem`, and
`--cmdline` (default `console=ttyS0 reboot=k panic=1 pci=off`). The boot-to-panic
e2e in `crates/naos-linux/tests/boot_e2e.rs` asserts the kernel banner,
`No working init found`, and exit 0.

## Dependencies

- **[[0001-event-loop-and-concurrency-model]] (hard blocker for Phase 2).** The
  stdin to UART receive path needs the event-loop thread from IMPL 0001: host
  stdin registered as a subscriber on the `event-manager` epoll loop, so that on
  readiness a handler reads stdin and calls `enqueue_raw_bytes` while the vCPU is
  blocked in `KVM_RUN` on its own thread. The receive interrupt is delivered by
  writing the serial `EventFd`, which an `irqfd` registration turns into a guest
  IRQ. IMPL 0001 planned that registration helper and left it to this plan, its
  first user (Phase 2 below). Phase 1 (raw terminal mode), Phase 3 (cmdline and initramfs), and
  Phase 4 (guest rootfs) do not touch the event loop and can land before IMPL
  0001; Phase 2 and the interactive e2e in Phase 5 must land after it.
- **Guest kernel config.** The `tinyconfig`-derived kernel from
  `scripts/build-test-kernel-x86_64.sh` must gain `CONFIG_BLK_DEV_INITRD`,
  `CONFIG_RD_GZIP`, `CONFIG_DEVTMPFS`, `CONFIG_DEVTMPFS_MOUNT`, `CONFIG_PROC_FS`,
  and `CONFIG_SYSFS`.
- **Guest rootfs toolchain.** A busybox source tree and a C toolchain able to
  produce a static binary, plus `cpio` and `gzip`, to build
  `testdata/initramfs.cpio.gz` (a generated, not committed, artifact like
  `testdata/vmlinux`).
- **Crates.** No new runtime crate for this work: raw-mode termios uses `libc`
  (already a dependency) and pty-based tests use `libc::openpty` (also `libc`).
  `event-manager` is introduced by IMPL 0001, not here; this work only registers
  a subscriber and an `irqfd` against it. `VmFd::register_irqfd` and `EventFd`
  come from the existing `kvm-ioctls` and `vmm-sys-util` dependencies.

## Implementation Phases

Each phase keeps the build green and preserves the no-initramfs boot-to-panic
path. The phases are built in the order 3, 4, 1 and 2 together, then 5. Input
cannot be checked end to end until a guest has a shell to type into, and raw
mode by itself would take Ctrl-C away with no other way to quit. Phases 1, 3, and 4 are independent of IMPL 0001; Phase 2 (and the
interactive e2e in Phase 5) require it.

### Phase 1: Raw terminal mode

Put host stdin into raw mode so keystrokes pass through unbuffered and unechoed,
with a RAII guard that always restores the terminal. Landed together with
Phase 2.

#### Tasks

- [x] Add a `term` module (`crates/naos-linux/src/term.rs`) with a
      `RawTermGuard` that snapshots stdin's `termios` via `libc::tcgetattr`,
      builds raw attributes with `libc::cfmakeraw` (clearing `ICANON`, `ECHO`,
      `ISIG`, `IEXTEN`, `ICRNL`), and applies them with
      `libc::tcsetattr(TCSANOW)`.
- [x] Store the saved `termios` in the guard and restore it in `Drop`, so the
      terminal returns to cooked mode on success, on error return, and on panic
      unwind. It is **not** restored when a signal kills naos; `DEVELOPMENT.md`
      tells the user to run `reset`.
- [x] When stdin is a pipe or file, skip raw mode and return an inert guard so
      tests and CI can script input. The guard uses the failure of `tcgetattr`
      for this, which is the same test `isatty` makes.
- [x] Register the `term` module in `crates/naos-linux/src/main.rs` and leave
      stdout passthrough (the existing `Stdout` sink and per-write flush in
      `serial::handle_write`) unchanged.
- [x] Add unit tests (against a pty from `libc::openpty`) asserting the guard
      restores the original `termios` on drop and on a panic, and that the
      non-TTY path is a no-op.

#### Success Criteria

- `cargo build -p naos-linux` and `cargo clippy -- -D warnings` pass.
- After a run over a real TTY (or a forced panic mid-run), the terminal is left
  in cooked mode (echo and line editing restored).
- The pty unit test confirms the saved and restored `termios` match.

### Phase 2: Host stdin to UART receive

Wire host stdin into the UART receive FIFO and deliver the receive interrupt to
the guest, making `EventFdTrigger` live. This phase consumes the event-loop
substrate and the `irqfd` delivery mechanism from
[[0001-event-loop-and-concurrency-model]], so it must land after IMPL 0001.

#### Tasks

- [x] Add `SERIAL_GSI: u32 = 4` and a serial `irqfd` registration helper in
      `crates/naos-linux/src/serial.rs` that calls
      `VmFd::register_irqfd(&event_fd, SERIAL_GSI)`, so vm-superio pulsing the
      trigger injects IRQ 4. Done with Phase 3, ahead of the rest of this phase:
      output needs it too. A guest program's writes to the console stop after
      one 16-byte FIFO without the "transmitter empty" interrupt.
- [x] Add an RX entry point in `serial.rs`, `enqueue`, wrapping
      `Serial::enqueue_raw_bytes(&buf)`. The device is now an
      `Arc<Mutex<SerialDevice>>` shared by the vCPU thread and the event loop;
      `serial::lock` takes the lock and tolerates poisoning.
- [x] Implement a `Ctrl-a x` escape state machine on the host RX read path
      (`Escape` in `crates/naos-linux/src/stdin.rs`): on `Ctrl-a` (0x01) enter a
      pending state; a following `x` requests shutdown (it writes IMPL 0001's
      `exit_evt`), a following `Ctrl-a` forwards one literal 0x01 to the guest,
      and any other byte forwards both.
- [x] Register stdin as a subscriber on IMPL 0001's `event-manager` loop:
      `StdinSubscriber` in `stdin.rs`. `event_loop::spawn` now takes the
      subscribers to serve. The handler reads available bytes, feeds them
      through the escape state machine, and calls the RX entry point.
- [x] Not in the original plan: flow control. The receive FIFO holds 64 bytes,
      so a paste would be cut short. The subscriber stops watching stdin while
      the FIFO is full and starts again when the guest has emptied it, which
      vm-superio reports through `SerialEvents::in_buffer_empty`. The cost is
      that `Ctrl-a x` stops working if a guest that never reads its input is
      sent more than about 60 bytes.
- [x] Thread the stdin subscriber into `Vmm::run`
      (`crates/naos-linux/src/vmm.rs`), and install the `RawTermGuard` there
      before either thread is spawned.
- [x] Add unit tests: `enqueue` then `handle_read` at offset 0 returns the bytes
      in order; enqueuing with the RX interrupt enabled pulses the inner
      `EventFd`; the escape state machine maps `Ctrl-a x`, `Ctrl-a Ctrl-a`, and
      a plain byte correctly. The subscriber is tested on a pipe: typed keys,
      `Ctrl-a x`, a paste larger than the FIFO, end of input, and an input epoll
      cannot watch.

#### Success Criteria

- `cargo build -p naos-linux` and clippy pass; the boot-to-panic e2e still
  passes unchanged.
- With `/dev/kvm` available, typing into a running guest reaches it (the guest
  echoes input), and `Ctrl-a x` exits naos cleanly with status 0.
- The RX and escape state-machine unit tests pass.

### Phase 3: Interactive cmdline and initramfs load

Add the `--initramfs` flag, derive an interactive cmdline default, and load the
initramfs into guest RAM with `boot_params` wiring. Independent of IMPL 0001.

#### Tasks

- [x] Add `initramfs: Option<PathBuf>` to `Args` in
  `crates/naos-linux/src/main.rs` and pass it to `Vmm::new` (new
  `initramfs: Option<&Path>` parameter).
- [x] Derive the interactive cmdline default when `--initramfs` is set and
  `--cmdline` is not overridden: append `rdinit=/init`, drop `panic=1`, keep
  `reboot=k` (for example `console=ttyS0 reboot=k pci=off rdinit=/init`);
  otherwise keep the existing default so the boot-to-panic path is unchanged.
- [x] Add an initramfs loader in `crates/naos-linux/src/kernel.rs` that reads the
  `.cpio.gz` and copies it into guest RAM top-down and page-aligned, returning
  `(GuestAddress, size)`, with a guard rejecting an image that overlaps the
  kernel or exceeds guest RAM.
- [x] Add an end-to-end test that boots an initramfs. Not in the original plan,
  which left this to Phase 5 and a busybox image. `boot_e2e.rs` builds a cpio
  archive in memory holding a 70-byte static `/init` that prints a line and
  reboots, so the test needs no build tools and runs in CI.
- [x] Extend `boot::write_boot_params` in `crates/naos-linux/src/boot.rs` to take
  the optional `(addr, size)` and write `hdr.ramdisk_image` / `hdr.ramdisk_size`
  (low 32 bits) and `ext_ramdisk_image` / `ext_ramdisk_size` (high 32 bits);
  leave all four zero when no initramfs is given.
- [x] Call the loader in `Vmm::new` after `kernel::load` and pass the result into
  `write_boot_params`.
- [x] Add unit tests: with an initramfs the ramdisk fields hold the expected
  low/high split (including `ext_*` for a synthetic address above 4 GiB); with no
  initramfs all four ramdisk fields are zero (a boot-to-panic regression guard);
  the placement guard rejects an oversize or overlapping image.

#### Success Criteria

- `cargo build -p naos-linux` and clippy pass; both e2e paths compile.
- With no `--initramfs`, the cmdline, `boot_params`, and boot-to-panic behavior
  are byte-for-byte unchanged.
- The boot_params and placement-guard unit tests pass.

### Phase 4: Guest busybox rootfs

Build a static busybox initramfs from source so the kernel has a userspace to
hand control to. Independent of IMPL 0001.

#### Tasks

- [x] Add `scripts/build-initramfs.sh` (mirroring
  `scripts/build-test-kernel-x86_64.sh`) that builds a static busybox from
  source, installs its applet symlinks, and packs a cpio image into
  `testdata/initramfs.cpio.gz`. busybox is pinned to 1.38.0 with a SHA-256 and
  configured from `allnoconfig` plus a short list, the way the kernel starts
  from `tinyconfig`. The image is about 120 KB.
- [x] Include a minimal `/init` shell script that mounts `proc`, `sysfs` and
  `devtmpfs` and starts `sh` on the console. No `/dev/console` node is baked
  in: creating one needs root, and the kernel's built-in root already has it.
  `/init` runs `reboot -f` when the shell exits, since PID 1 must not exit.
- [x] Extend the kernel options in `scripts/build-test-kernel-x86_64.sh` with
  `CONFIG_DEVTMPFS`, `CONFIG_PROC_FS`, `CONFIG_SYSFS`, and
  `CONFIG_BINFMT_SCRIPT` (for the `#!/bin/sh` in `/init`).
  `CONFIG_BLK_DEV_INITRD` and `CONFIG_RD_GZIP` were added with Phase 3.
  `CONFIG_DEVTMPFS_MOUNT` is left out: it only mounts `/dev` on a real root
  device, not in an initramfs, so `/init` mounts it.
- [x] Add a `just initramfs` recipe (and document it in `DEVELOPMENT.md`
  alongside the kernel-build instructions), keeping `testdata/initramfs.cpio.gz`
  a generated, not committed, artifact.
- [x] Verify the artifact boots: `just run --initramfs
  testdata/initramfs.cpio.gz` reaches a shell prompt. Without input (Phases 1
  and 2) nothing can be typed, so commands were run by passing a script to the
  shell on the kernel command line. The same method is now an automated test,
  `busybox_initramfs_runs_commands`, and CI builds the image for it.
- `poweroff` exits 0. **Dropped: it does not.** With no ACPI or other power-off
  method, the kernel turns `poweroff` into a halt: the vCPU sits in `HLT`
  inside KVM and naos keeps waiting. `halt` and a kernel panic without
  `panic=1` end the same way. `reboot -f` works and exits 0. Fixing this needs
  either a power-off device for the guest or a way for naos to notice a halted
  guest, and is not planned here: `Ctrl-a x` (Phase 2) is the way out.

#### Success Criteria

- `just initramfs` produces `testdata/initramfs.cpio.gz` from source.
- The rebuilt kernel unpacks the initramfs and runs `/init`, giving a shell on
  `ttyS0`.
- ~~`poweroff` in that shell drives the reset path to a clean exit 0.~~
  `reboot -f` does; see the last task.

### Phase 5: Tests for input and interactive boot

Add automated coverage for the receive path, the escape handling, and the full
interactive boot. Landed with Phases 1 and 2, because the interactive e2e was
the way to check them.

#### Tasks

- [x] Add unit tests for the RX enqueue, interrupt pulse, and `Ctrl-a x` state
      machine (co-located with Phase 2 code). They use a pipe; the pty is used
      for `RawTermGuard` and the e2e.
- [x] Add an interactive e2e:
      `a_terminal_session_types_commands_and_quits_with_ctrl_a_x` in
      `boot_e2e.rs`, KVM-gated and skipping cleanly when `/dev/kvm` or
      `testdata/initramfs.cpio.gz` is absent. It has its own 30-second deadline
      and prints the console on failure.
- [x] In that test, drive a pty expect-style: wait for the shell prompt, run a
      command and check its output, interrupt `cat` with Ctrl-C, run `halt -f`,
      then send `Ctrl-a x` and assert exit 0 and a restored terminal. `poweroff`
      does not exit naos (see Phase 4), so `Ctrl-a x` is the exit under test.
- [x] Keep the existing no-initramfs boot-to-panic e2e passing unchanged as a
      regression guard.
- [x] Confirm `just test` and `just coverage` run green with the new tests,
      skipping the KVM-gated ones where KVM is unavailable.

#### Success Criteria

- `cargo test -p naos-linux` passes with KVM absent (KVM-gated tests skip).
- With `/dev/kvm` and the initramfs present, the interactive e2e types commands,
  observes output, and exits 0.
- The boot-to-panic e2e continues to pass.

## Open Questions

Design decisions (initramfs placement strategy, interactive cmdline derivation,
the `Ctrl-a x` escape, and building busybox from source) are settled by the
source design. These are implementation-level details only.

### 1. Termios save and restore and panic safety

- **a** (recommended) — A `RawTermGuard` that saves `termios` in a field and
  restores it in `Drop`. Drop runs on scope exit, on `?` error propagation, and
  on panic unwind (naos uses the default unwinding panic strategy), so the
  terminal is always restored with no extra machinery.
- **b** — Explicit save and restore at the top and bottom of `run`, plus a panic
  hook to cover unwinding. More moving parts and easy to leak on an early return.
- **other** — *write-in*

**Decision:** a — a `RawTermGuard` that saves `termios` and restores it in `Drop`, covering scope exit, `?` propagation, and panic unwind.

### 2. Detecting the Ctrl-a x escape sequence

- **a** (recommended) — A small byte-level state machine on the host RX read
  path, before `enqueue_raw_bytes`, that consumes `Ctrl-a` (0x01) and dispatches
  on the next byte (`x` quits, `Ctrl-a` forwards one literal 0x01, anything else
  forwards both). This mirrors QEMU and, because it lives on the host input path,
  never inspects guest output. With `ISIG` cleared, a lone `Ctrl-a` is otherwise
  a harmless byte to the guest.
- **b** — A dedicated hotkey outside the byte stream (for example a signal or a
  second control fd). More plumbing and no longer in-band, contradicting the
  design's QEMU-style choice.
- **other** — *write-in*

**Decision:** a — a byte-level state machine on the host RX path, before `enqueue_raw_bytes`, that consumes `Ctrl-a` and dispatches on the next byte.

### 3. Where the initramfs lands in the current memory map

- **a** (recommended) — Compute the load address top-down from the top of the
  single guest RAM region that `memory::build` allocates at guest physical 0,
  page-aligned, and reject (fail `Vmm::new`) any image that would overlap the
  kernel (loaded near 16 MiB) or run past the top of RAM. For small default RAM
  this keeps the whole image below 4 GiB, so `ext_ramdisk_*` stay zero.
- **b** — A fixed low load address just above the kernel image (Firecracker
  style). Simpler math but fragile for larger images and closer to the kernel's
  own BSS.
- **other** — *write-in*

**Decision:** a — compute the load address top-down from the top of the single guest RAM region, page-aligned, and reject an image that overlaps the kernel or runs past RAM.

### 4. Producing a statically linked busybox

- **a** (recommended) — Build busybox with the host glibc toolchain and
  `--static` linking flags (`CONFIG_STATIC=y`), which needs only the tools the
  kernel build already assumes. Falls back to a musl cross-toolchain only if
  glibc static linking proves unreliable.
- **b** — Build against a musl toolchain from the start for a cleanly static
  binary, at the cost of an extra toolchain dependency in `DEVELOPMENT.md`.
- **other** — *write-in*

**Decision:** a — build busybox with the host glibc toolchain and `--static` (`CONFIG_STATIC=y`), falling back to a musl cross-toolchain only if glibc static linking proves unreliable.

## File Changes

| File | Action | Description |
|------|--------|-------------|
| `crates/naos-linux/src/term.rs` | Create | `RawTermGuard`: TTY-gated raw-mode termios guard that restores on drop, with pty unit tests. |
| `crates/naos-linux/src/serial.rs` | Modify | `SERIAL_GSI = 4`, an `irqfd` registration helper, an `enqueue_raw_bytes` RX entry point, and the `Ctrl-a x` escape state machine, with tests. |
| `crates/naos-linux/src/vmm.rs` | Modify | `Vmm::new` gains `initramfs: Option<&Path>`; registers the serial `irqfd` on GSI 4 and the stdin subscriber; installs `RawTermGuard`; loads the initramfs and passes it to `write_boot_params`. |
| `crates/naos-linux/src/main.rs` | Modify | Add `--initramfs`, derive the interactive cmdline default, register the `term` module. |
| `crates/naos-linux/src/kernel.rs` | Modify | Initramfs loader with top-down, page-aligned placement and an overlap/oversize guard, with tests. |
| `crates/naos-linux/src/boot.rs` | Modify | `write_boot_params` writes `hdr.ramdisk_image`/`ramdisk_size` and `ext_ramdisk_image`/`ext_ramdisk_size`; zero when no initramfs. |
| `crates/naos-linux/tests/boot_e2e.rs` | Modify | KVM-gated interactive e2e on a pty: prompt, a command, Ctrl-C, `halt -f`, `Ctrl-a x`, exit 0. |
| `crates/naos-linux/tests/boot_e2e.rs` | Modify | Keep the no-initramfs boot-to-panic case as a regression guard. |
| `scripts/build-initramfs.sh` | Create | Build a static busybox from source and pack `testdata/initramfs.cpio.gz`. |
| `scripts/build-test-kernel-x86_64.sh` | Modify | Add `CONFIG_BLK_DEV_INITRD`, `CONFIG_RD_GZIP`, `CONFIG_DEVTMPFS`, `CONFIG_DEVTMPFS_MOUNT`, `CONFIG_PROC_FS`, `CONFIG_SYSFS`. |
| `Justfile` | Modify | Add a `just initramfs` recipe. |
| `DEVELOPMENT.md` | Modify | Document the initramfs build and the extra kernel config symbols. |

## Testing Plan

- [x] Unit: `RawTermGuard` restores the original `termios` on drop, and the
      non-TTY path is a no-op (pty via `libc::openpty`).
- [x] Unit: `enqueue` then `handle_read` at offset 0 returns bytes in order;
      enqueue with the RX interrupt enabled pulses the inner `EventFd`.
- [x] Unit: the `Ctrl-a x` state machine maps `Ctrl-a x` (quit), `Ctrl-a Ctrl-a`
      (one literal 0x01), and plain bytes (passthrough) correctly.
- [x] Unit: `write_boot_params` writes the correct low/high ramdisk split with
      an initramfs (including `ext_*` above 4 GiB) and all-zero ramdisk fields
      without.
- [x] Unit: the initramfs placement guard rejects oversize and
      kernel-overlapping images.
- [x] Integration (KVM-gated): serial `irqfd` registration on GSI 4 succeeds
      against a real `VmFd`.
- [x] Integration (KVM-gated): interactive e2e types commands, sees output, and
      `Ctrl-a x` exits 0. `poweroff` does not exit naos; see Phase 4.
- [x] Integration (KVM-gated): the no-initramfs boot-to-panic e2e still exits 0.

## References

- [[0002-interactive-serial-console]] — source design (Detailed Design, Testing
  Strategy, and the decided Open Questions).
- [[0001-event-loop-and-concurrency-model]] — hard dependency: vCPU thread,
  epoll I/O loop, `exit_evt` shutdown, and `irqfd` delivery.
- [[0002-microvm-first-incremental-milestone-ladder]] — the M2 milestone.
- [[0003-event-driven-epoll-concurrency-model]] — the concurrency model consumed
  here.
- [[0005-root-filesystem-initramfs-then-virtio-blk]] — initramfs-first rootfs.
- `crates/naos-linux/src/serial.rs`, `vcpu.rs`, `vmm.rs`, `boot.rs`,
  `kernel.rs`, `memory.rs`, `main.rs` — current implementation.
- `crates/naos-linux/tests/boot_e2e.rs` — existing boot-to-panic e2e.
- `scripts/build-test-kernel-x86_64.sh`, `Justfile` — build story to extend.
- vm-superio `Serial` (`enqueue_raw_bytes`, `Trigger`), kvm-ioctls
  (`VmFd::register_irqfd`), vmm-sys-util (`EventFd`), `libc` termios
  (`tcgetattr`, `cfmakeraw`, `tcsetattr`, `isatty`, `openpty`).
- Linux/x86 boot protocol `Documentation/arch/x86/boot.rst`: `ramdisk_image`,
  `ramdisk_size`, `ext_ramdisk_image`, `ext_ramdisk_size`.
