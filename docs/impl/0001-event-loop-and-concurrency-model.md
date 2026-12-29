---
id: IMPL-0001
title: "Event loop and concurrency model"
status: Completed
author: Donald Gifford
created: 2026-07-06
---
<!-- markdownlint-disable-file MD025 MD041 -->

# IMPL 0001: Event loop and concurrency model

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
  - [Phase 1: Behavior-preserving threading](#phase-1-behavior-preserving-threading)
    - [Tasks](#tasks)
    - [Success Criteria](#success-criteria)
  - [Phase 2: The event loop thread](#phase-2-the-event-loop-thread)
    - [Tasks](#tasks-1)
    - [Success Criteria](#success-criteria-1)
  - [Phase 3: Shutdown and wakeup protocol](#phase-3-shutdown-and-wakeup-protocol)
    - [Tasks](#tasks-2)
    - [Success Criteria](#success-criteria-2)
  - [Phase 4: Device-facing primitives](#phase-4-device-facing-primitives)
  - [Phase 5: Testing corner cases and docs](#phase-5-testing-corner-cases-and-docs)
    - [Tasks](#tasks-3)
    - [Success Criteria](#success-criteria-3)
- [Open Questions](#open-questions)
  - [1. Event manager subscriber container and version pin](#1-event-manager-subscriber-container-and-version-pin)
  - [2. SIGUSR1 handler placement and vCPU thread wakeup](#2-sigusr1-handler-placement-and-vcpu-thread-wakeup)
  - [3. Serial path placement in this milestone](#3-serial-path-placement-in-this-milestone)
  - [4. Surfacing vCPU thread errors to the supervisor](#4-surfacing-vcpu-thread-errors-to-the-supervisor)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

## Objective

Replace naos-linux's single blocking `KVM_RUN` loop with the threaded
concurrency substrate every later milestone stands on: a supervisor `main`
thread, a dedicated `event-manager` epoll loop on its own thread, and a vCPU
thread that still blocks in `KVM_RUN`. This milestone lands the shutdown and
wakeup protocol (`exit_evt` + a `SIGUSR1` handler that sets `immediate_exit`),
the clean three-way join and teardown ordering, and the device-facing irqfd /
ioeventfd primitives plus the coarse `Arc<Mutex<dyn VirtioDevice>>` shared-state
model — all with no new device and no user-visible change: the VM still boots to
the init panic and exits 0.

**Implements:** [[0001-event-loop-and-concurrency-model]]

## Scope

### In Scope

- Move the vCPU loop (`vcpu::run`) onto a dedicated thread; `main` becomes the
  supervisor that spawns, joins, and owns process lifecycle.
- Stand up a dedicated event-loop thread on rust-vmm's `event-manager`
  (`EventManager`), with the shutdown `exit_evt` as its only subscriber this
  milestone.
- The shutdown and coordination protocol: `exit_evt: EventFd`, an
  `Arc<AtomicBool>` stop flag, a `SIGUSR1` handler that sets `immediate_exit`
  to break an in-flight `KVM_RUN`, idempotent signalling, and a clean
  join of both threads before `Vmm` drops.
- The shared-state model: `Arc<GuestMemoryMmap>` guest memory. The device model
  (`Arc<Mutex<dyn VirtioDevice>>`, `InterruptStatus`) moved to IMPL-0003, and
  the first teardown guard arrives with the terminal in IMPL-0002.
- ~~Device-facing KVM primitives with no consumer yet.~~ Moved to their first
  users on 2026-12-19; see Phase 4.
- Error and panic propagation from the vCPU thread into a non-zero supervisor
  exit, with teardown guards still run.

### Out of Scope

- Any concrete device. The UART stays output-only; serial input is
  [[0002-interactive-serial-console]]. No virtio device implementation
  ([[0003-virtio-mmio-device-model]] onward) — only the trait shape and the
  eventfd primitives it will use.
- MMIO-bus dispatch and the virtio-mmio transport register model
  ([[0003-virtio-mmio-device-model]]); the vCPU loop keeps its defensive `bail!`
  arm for unhandled exits.
- Multiple vCPUs (SMP). One vCPU thread; the protocol stays vCPU-count-agnostic
  so SMP is additive later, but it is not built here.
- Any CLI, cmdline, initramfs, or output change. This milestone is
  behavior-preserving.

## Current State

Today `vmm::Vmm::run` calls `vcpu::run(&mut self.vcpu, &mut self.serial)` — a
single synchronous thread that loops on `VcpuFd::run` (blocking `KVM_RUN`) and
dispatches `VcpuExit::IoOut` / `IoIn` (serial via `serial::handle_write` /
`serial::handle_read`, reset via `is_reset_request`), `Hlt` / `Shutdown`, and
`bail!`s on anything else. `serial.rs` is the vm-superio 16550 UART wired to
`Stdout` (output-only; `EventFdTrigger` exists but is never pulsed). `Vmm` owns
`_kvm`, `_vm`, `_guest_mem: GuestMemoryMmap`, `vcpu: VcpuFd`, and `serial`, and
relies on struct field drop order to satisfy KVM's `VmFd`-outlives-`VcpuFd` and
memory-outlives-`VmFd` invariants. There is exactly one I/O source and nothing
needs to run while the vCPU is blocked inside `KVM_RUN`, so a single blocking
loop suffices — which is exactly what breaks the moment a second I/O source
(serial input, a virtio backend) exists.

## Dependencies

- **New crate:** `event-manager` (rust-vmm), the epoll event loop and its
  `MutEventSubscriber` / `EventManager` shapes (Q1=a, decided). Latest is the
  `~0.4` line; exact pin and subscriber container type are an Open Question.
- **Already present:** `vmm-sys-util` supplies `EventFd` and epoll; `kvm-ioctls`
  supplies `VmFd::register_irqfd`, `VmFd::register_ioevent`, and
  `VcpuFd::get_kvm_run` / `VcpuFd::set_kvm_immediate_exit`; `vmm-sys-util` also
  supplies `register_signal_handler` and `Killable` for the wakeup signal.
- **Nothing blocks this** — it is the substrate. IMPL-0002
  ([[0002-interactive-serial-console]]), IMPL-0003
  ([[0003-virtio-mmio-device-model]]), IMPL-0004
  ([[0004-block-storage-via-virtio-blk]]), and IMPL-0005
  ([[0005-guest-networking-and-ssh]]) all depend on **this** milestone: the
  threading model, the shutdown protocol, and the irqfd / ioeventfd primitives.

## Implementation Phases

Each phase is a shippable increment that keeps the build green. The arc goes
from behavior-preserving threading, through the event loop and the shutdown
protocol, to the device-facing primitives, then hardening and tests.

```text
 main thread (supervisor)
   Vmm::new()  (KVM/VM/mem/vCPU setup, install SIGUSR1 handler)
   build event loop + exit_evt; register irqfd/ioeventfd for future devices
   spawn vCPU thread ─────────┐        spawn event-loop thread ─────────┐
   join loop, stop+join vCPU  │                                         │
   return exit status         ▼                                         ▼
                        vCPU thread                             event-loop thread
                        loop KVM_RUN:                           EventManager::run:
                          PIO/MMIO  -> dispatch (lock device)     subscriber fd -> callback
                          Hlt/reset -> break                      exit_evt      -> stop
                          other     -> fatal; break
                          on break: signal exit_evt              on stop: return
```

### Phase 1: Behavior-preserving threading

Move the blocking loop off the main thread with no other change: the vCPU runs
on a spawned thread, `main` supervises, and shared state moves behind `Arc`. The
VM still boots to the init panic and exits 0.

#### Tasks

- [x] Change `Vmm::_guest_mem` to `Arc<GuestMemoryMmap>`; clone the `Arc` into
  the vCPU thread while `memory::register`, `kernel::load`, and `boot::*` keep
  taking `&GuestMemoryMmap` via `Arc` deref.
- [x] Refactor `Vmm::run` to spawn a `std::thread` that owns the moved-in
  `VcpuFd` (and, for now, the `serial` device) and calls the `vcpu::run`-shaped
  loop, returning its `Result` through the `JoinHandle`.
- [x] Guarantee the supervisor joins the vCPU thread before `Vmm`'s `VmFd` and
  `Arc<GuestMemoryMmap>` drop, preserving KVM's fd drop-order invariant across
  the thread boundary; document the ordering.
- [x] Convert a vCPU-thread panic into an `anyhow` error return (match on
  `JoinHandle::join`'s `Err`), never a naked `unwrap` of the handle.
- [x] Keep `main` unchanged in behavior: `Vmm::new` then `Vmm::run`, same exit
  codes.
- [x] Write tests: a KVM-gated test that a spawned vCPU thread whose guest
  immediately `hlt`s joins with `Ok`; a non-KVM test that a panicking vCPU
  closure surfaces as an error from the supervisor rather than aborting.

#### Success Criteria

- `cargo build -p naos-linux` and `cargo clippy` pass.
- `boot_e2e.rs` still reaches the init panic and exits 0 under the threaded loop.
- The panic-to-error test passes without deadlocking the join.

### Phase 2: The event loop thread

Stand up the `event-manager` epoll loop on its own thread and introduce the
shutdown `exit_evt`. This milestone registers only `exit_evt` as a subscriber;
serial stays inline on the vCPU thread (output-only).

#### Tasks

- [x] Add `event-manager` to `crates/naos-linux/Cargo.toml`.
- [x] Create a new module (`event_loop`) holding the `EventManager` setup and the
  `MutEventSubscriber` wrapper the loop dispatches.
- [x] Define an exit subscriber implementing `MutEventSubscriber` whose `init`
  registers `exit_evt` with `EventOps` and whose `process` flips the loop's stop
  flag so the event-loop thread returns from its `EventManager::run` drive loop.
- [x] Spawn the event-loop thread from the supervisor; add the exit subscriber
  via `EventManager::add_subscriber`.
- [x] Wire the vCPU thread's loop break to write `exit_evt` so the event-loop
  thread wakes and exits; have the supervisor join both threads. The write
  comes from a drop guard (`ExitNotifier`), so it also covers an error or a panic
  on the vCPU thread. This was planned for Phase 3 and brought forward, because
  without it a vCPU panic would leave the supervisor waiting forever.
- [x] Write non-KVM unit tests for the loop core: a subscriber registered on an
  `EventFd` has its `process` invoked when the fd is signalled, and signalling
  `exit_evt` makes the event-loop thread return.

#### Success Criteria

- The event-loop thread starts, blocks in `epoll_wait`, and returns when
  `exit_evt` is signalled.
- `boot_e2e.rs` still exits 0 with both threads joined.
- The loop-core unit tests pass without `/dev/kvm`.

### Phase 3: Shutdown and wakeup protocol

Make shutdown fire cleanly from either side. The host side breaks an in-flight
`KVM_RUN` with a `SIGUSR1` whose handler sets `immediate_exit`; guest halt,
shutdown, and reset all land on a clean exit 0.

#### Tasks

- [x] Add an `Arc<AtomicBool>` stop flag shared by the vCPU thread and the
  supervisor; make `exit_evt` writes and the flag idempotent. The event loop
  does not need the flag: it reports to the supervisor by returning.
- [x] Add a thread-local `Cell<*mut kvm_run>`, const-initialized to null. The vCPU
  thread sets it from `VcpuFd::get_kvm_run` before its first stop-flag check; a
  drop guard clears it before the `VcpuFd` drops.
- [x] Install a `SIGUSR1` handler. It does one thing: if the thread-local is
  non-null, a volatile write of `immediate_exit = 1` through it. `vcpu::spawn`
  installs it before creating the thread, not `main`, so that no caller can
  send the signal while it still has its default action of killing the process.
- [x] Make the vCPU loop check the stop flag before every `KVM_RUN`. On `EINTR`,
  call `set_kvm_immediate_exit(0)` and go back to that check. Today `EINTR` is a
  fatal "KVM_RUN failed" error.
- [x] Implement host-initiated stop on the supervisor: join the event-loop thread,
  set the stop flag, send `SIGUSR1` through the vCPU thread's `JoinHandle`, then
  join it. Set the flag before sending the signal, and never signal after the join.
- [x] On any vCPU break (Hlt, Shutdown, `is_reset_request`, or a fatal exit)
  write `exit_evt`, from a drop guard so that a panic writes it too. The
  supervisor joins the event-loop thread first, so a missed write would hang it.
  (The drop guard landed in Phase 2. What remains here is the other direction:
  an event loop that fails on its own must stop the vCPU.)
- [x] Preserve behavior: Hlt / Shutdown / reset yield exit 0; an unexpected exit
  or failed ioctl yields a non-zero exit with the `anyhow` chain intact.
- [x] Ensure the join happens exactly once on the supervisor. There are no
  teardown guards to run yet: the first one is the terminal guard in IMPL-0002.
- [x] Write KVM-gated tests: a guest that `hlt`s takes the guest-initiated path
  and `run` yields `Ok`; a guest that spins is stopped by the host-initiated path
  (stop flag + `SIGUSR1`); double-signalling `exit_evt` is harmless.
- [x] Write KVM-gated tests for the wakeup edge cases: a signal sent after the
  stop-flag check but before `KVM_RUN` still stops a spinning guest, and a signal
  without the stop flag leaves the guest running.

#### Success Criteria

- A spinning guest is stopped promptly by the host-initiated path in the gated
  test (no hang, no timeout).
- Guest-initiated shutdown still exits 0; unexpected exits still exit non-zero.
- `boot_e2e.rs` remains the passing regression gate.

### Phase 4: Device-facing primitives

**Moved, 2026-12-19.** This phase was to add the irqfd and ioeventfd helpers, a
registration table, and a placeholder `VirtioDevice` trait, with no device
behind them. None of it is built here, for two reasons:

- naos-linux is a binary crate, so code that nothing calls is a compiler
  warning, and warnings fail the build.
- `ARCHITECTURE.md` asks for concrete before abstract. A device trait is easier
  to get right once a device exists.

Each piece now lands with its first user. Both plans already listed the work:

| Piece | Lands in |
| ----- | -------- |
| irqfd registration | IMPL-0002 Phase 2, for the serial interrupt on GSI 4 |
| Subscriber registration entry point | IMPL-0002 Phase 2, for the stdin subscriber |
| ioeventfd registration, GSI and address bookkeeping | IMPL-0003 Phase 3 |
| `VirtioDevice` trait, `InterruptStatus` | IMPL-0003 Phase 3 |

### Phase 5: Testing corner cases and docs

Harden the protocol, cover the failure paths, and lock in the behavior-preserving
regression. Each item was met by the tests written in Phases 1 to 3; the test
that covers it is named.

#### Tasks

- [x] Corner-case tests (KVM-gated where needed): vCPU-thread panic makes `run`
  return an error and the join does not deadlock
  (`a_thread_panic_becomes_an_error`, `a_panicking_thread_still_stops_the_loop`);
  an unexpected vCPU exit tears down the loop
  (`vcpu_thread_error_reaches_the_supervisor`); a failed event loop stops the
  vCPU (`supervisor_stops_the_guest_when_the_event_loop_fails`). A subscriber
  cannot return an error through `event-manager`, so the loop failing stands in
  for "a fatal subscriber error".
- [x] Error-propagation test: a vCPU-thread error surfaces as the supervisor's
  return with its message intact (`vcpu_thread_error_reaches_the_supervisor`,
  `a_thread_result_passes_through`). The error tested is an unexpected exit, not
  a failed ioctl: there is no way to make `KVM_RUN` fail on demand.
- [x] Migrate the existing `vcpu.rs` tests (`run_returns_when_the_guest_halts`,
  `run_errors_on_an_unhandled_exit`) to the threaded shape.
- [x] Run `boot_e2e.rs` as the regression gate; confirm exit 0 and the
  `Linux version` / `No working init found` assertions still hold. It runs on
  every pull request.
- [x] Add module and doc comments covering the threading model, the shutdown and
  wakeup protocol, and the drop-order invariants.
- [x] Confirm `cargo test`, `cargo clippy`, and the crate's coverage target all
  pass. Line coverage on 2026-12-19: `event_loop.rs` 97%, `vcpu.rs` 91%,
  `vmm.rs` 97%.

#### Success Criteria

- All unit, gated, and e2e tests pass; the pure loop logic is near-fully covered.
- No markdownlint or clippy regressions; doc comments explain the concurrency
  model.

## Open Questions

Implementation-level uncertainties not settled by the design decisions, the code,
or the crate docs. The design's Open Questions (Q1–Q6) are already decided and
are honored above; these are narrower.

### 1. Event manager subscriber container and version pin

- **a** (recommended) — Parameterize `EventManager` over
  `Arc<Mutex<dyn MutEventSubscriber + Send>>` and pin `event-manager` to the
  `~0.4` line; this matches the Firecracker / Cloud Hypervisor shape and lets the
  supervisor share a subscriber's lock with a device backend. Confirm whether the
  `remote_endpoint` feature is needed (see Q2) before enabling it.
- **b** — Use `Box<dyn MutEventSubscriber>` when a subscriber need not be shared
  outside the loop thread; simpler, but forces a container change the moment a
  device is shared with the vCPU thread.
- **other** — *(write-in)*

**Decision:** a — parameterize `EventManager` over `Arc<Mutex<dyn MutEventSubscriber + Send>>` and pin `event-manager` to the `~0.4` line. The `remote_endpoint` feature is not needed: the revised wakeup in OQ2 goes through the supervisor and a signal, not through the event loop.

### 2. SIGUSR1 handler placement and vCPU thread wakeup

- **a** (recommended) — Install the no-op `SIGUSR1` handler process-wide with
  `libc::sigaction` in `main` before spawning any thread, capture the vCPU
  thread's `pthread_t` (via `pthread_self` inside the thread, published back
  through a `channel`), and have the host side `pthread_kill(tid, SIGUSR1)` after
  `set_kvm_immediate_exit`. Directly targets the blocking thread and matches
  rust-vmm practice.
- **b** — Skip the signal and rely on `event-manager`'s `remote_endpoint` to
  request the stop, pairing `set_kvm_immediate_exit` with a spin/flag check;
  avoids signal plumbing but leaves a window where an already-entered `KVM_RUN`
  is not interrupted until the next natural exit.
- **other** — *(write-in)*

**Decision:** a, revised 2026-12-17 — install the `SIGUSR1` handler process-wide in
`main` before spawning, but the handler sets `immediate_exit` itself through a
thread-local `kvm_run` pointer. The stopping thread cannot call
`set_kvm_immediate_exit`, because the vCPU thread owns the `VcpuFd`. The supervisor
sends the signal through the `JoinHandle`, so no `pthread_t` is published. See
DESIGN-0001 §5.

### 3. Serial path placement in this milestone

- **a** (recommended) — Keep serial PIO handling inline on the vCPU thread
  (output-only, no subscriber) for this milestone; the host stdin subscriber and
  the shared `Arc<Mutex<Serial>>` arrive with IMPL-0002
  ([[0002-interactive-serial-console]]). Behavior-preserving and the smallest
  diff.
- **b** — Move stdout flushing into an `event-manager` subscriber now to exercise
  the subscriber path end-to-end before a real device exists; more coverage, but
  adds a subscriber the design's migration says this milestone should not need.
- **other** — *(write-in)*

**Decision:** a — keep serial PIO inline on the vCPU thread (output-only) this milestone; the stdin subscriber and shared `Arc<Mutex<Serial>>` arrive with IMPL-0002.

### 4. Surfacing vCPU thread errors to the supervisor

- **a** (recommended) — Carry the run outcome as the vCPU thread's
  `JoinHandle<Result<()>>` payload, using `exit_evt` only as the cross-thread
  wakeup; this decouples "why we stopped" from "wake the other thread" and keeps
  the error's `anyhow` chain intact through the join.
- **b** — Store the result in a shared `Arc<Mutex<Option<Result<()>>>>` (or a
  `channel`) that the supervisor reads after joining; more flexible for multiple
  vCPUs later, but adds a lock and a second place the outcome can live.
- **other** — *(write-in)*

**Decision:** a — carry the run outcome as the vCPU thread's `JoinHandle<Result<()>>` payload, using `exit_evt` only as the cross-thread wakeup.

## File Changes

| File | Action | Description |
|------|--------|-------------|
| crates/naos-linux/Cargo.toml | Modify | Add the `event-manager` dependency (pin per Open Question 1). |
| crates/naos-linux/src/event_loop.rs | Create | `EventManager` wiring, the `MutEventSubscriber` wrapper and exit subscriber, `register_irqfd` / `register_ioevent` helpers, the `VirtioDevice` trait plus `Arc<Mutex<_>>` / `Arc<AtomicU32>` `InterruptStatus` shared-state types, and the subscriber-registration entry point. |
| crates/naos-linux/src/vmm.rs | Modify | `_guest_mem` becomes `Arc<GuestMemoryMmap>`; `run` spawns and joins the vCPU and event-loop threads, owns `exit_evt`, the `Arc<AtomicBool>` stop flag, and RAII teardown guards, and records irqfd / ioeventfd registrations. |
| crates/naos-linux/src/vcpu.rs | Modify | The loop runs on the vCPU thread, gains the stop-flag check before `KVM_RUN`, `EINTR` handling, the `SIGUSR1` handler with its thread-local `kvm_run` pointer, and the `exit_evt` signal on break; signature takes the shared handles; keeps the reset / Hlt / Shutdown semantics and the defensive `bail!`. |
| crates/naos-linux/src/main.rs | Modify | Add `mod event_loop`; keep the `Vmm::new` then `Vmm::run` supervisor flow. |
| crates/naos-linux/src/serial.rs | Modify | Keep the UART output-only; make it shareable (`Arc<Mutex<Serial>>`) only if Open Question 3 resolves to a subscriber this milestone. |
| crates/naos-linux/tests/boot_e2e.rs | Modify | Unchanged in intent; runs as the behavior-preserving regression gate for the threaded loop. |

## Testing Plan

- [x] Unit — loop core (no KVM): a subscriber on an `EventFd` has `process`
  invoked on readiness; `exit_evt` returns the event-loop thread. Removing a
  subscriber is not tested, because nothing removes one yet.
- [x] Unit — supervisor (no KVM): a panicking vCPU closure surfaces as an error
  from the join, guards still run, no deadlock.
- [x] Unit — shutdown protocol (KVM-gated): guest `hlt` takes the
  guest-initiated path and `run` is `Ok`; a spinning guest is stopped by the stop
  flag + `SIGUSR1`, including when the signal lands just before `KVM_RUN`; a stray
  `SIGUSR1` does not end the VM; double-signalling `exit_evt` is idempotent.
- Unit — device primitives: moved with Phase 4 to IMPL-0002 and IMPL-0003.
- [x] Corner cases (KVM-gated): unexpected vCPU exit tears down the loop; a fatal
  subscriber error stops the vCPU; a failed ioctl surfaces non-zero with the
  `anyhow` chain.
- [x] Integration / e2e (KVM-gated): `boot_e2e.rs` boots to the init panic and
  exits 0 under the threaded loop — the behavior-preserving regression gate.

## References

- [[0001-event-loop-and-concurrency-model]] — source design (Detailed Design,
  Testing Strategy, decided Open Questions Q1–Q6).
- [[0003-event-driven-epoll-concurrency-model]] — the ADR this design implements.
- [[0002-microvm-first-incremental-milestone-ladder]] — milestone context.
- [[0002-interactive-serial-console]] — first consumer and functional acceptance
  test.
- [[0003-virtio-mmio-device-model]] — uses the irqfd / ioeventfd primitives and
  the coarse `Arc<Mutex<dyn VirtioDevice>>` shared-state model landed here.
- Crate docs: `event-manager` (`EventManager`, `MutEventSubscriber`, `EventOps`,
  `Events`, `EventSet`), `vmm-sys-util` (`EventFd`, epoll), `kvm-ioctls`
  (`VmFd::register_irqfd`, `VmFd::register_ioevent`,
  `VcpuFd::get_kvm_run`, `VcpuFd::set_kvm_immediate_exit`).
- Code: `crates/naos-linux/src/{main,vmm,vcpu,serial,memory}.rs`,
  `crates/naos-linux/tests/boot_e2e.rs`, `crates/naos-linux/Cargo.toml`.
