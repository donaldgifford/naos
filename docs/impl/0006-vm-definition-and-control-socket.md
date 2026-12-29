---
id: IMPL-0006
title: "VM definition and control socket"
status: Completed
author: Donald Gifford
created: 2026-12-24
---

<!-- markdownlint-disable-file MD024 MD025 MD041 -->

# IMPL-0006: VM definition and control socket

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Objective](#objective)
- [Scope](#scope)
  - [In Scope](#in-scope)
  - [Out of Scope](#out-of-scope)
- [Implementation Phases](#implementation-phases)
  - [Phase 1: One definition of a VM](#phase-1-one-definition-of-a-vm)
    - [Tasks](#tasks)
    - [Success Criteria](#success-criteria)
  - [Phase 2: The control thread and the socket](#phase-2-the-control-thread-and-the-socket)
    - [Tasks](#tasks-1)
    - [Success Criteria](#success-criteria-1)
  - [Phase 3: Taking a VM apart without exiting](#phase-3-taking-a-vm-apart-without-exiting)
    - [Tasks](#tasks-2)
    - [Notes: what a VM owns, and what gives it back](#notes-what-a-vm-owns-and-what-gives-it-back)
    - [Success Criteria](#success-criteria-2)
  - [Phase 4: The reusable rule](#phase-4-the-reusable-rule)
    - [Tasks](#tasks-3)
    - [Notes: what changed from the design, and what the checks found](#notes-what-changed-from-the-design-and-what-the-checks-found)
    - [Success Criteria](#success-criteria-3)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [Dependencies](#dependencies)
- [Open Questions](#open-questions)
  - [1. Pull requests](#1-pull-requests)
  - [2. Names](#2-names)
  - [3. The control loop](#3-the-control-loop)
  - [4. The serial port's output, and the socket's permissions](#4-the-serial-ports-output-and-the-sockets-permissions)
  - [5. SIGTERM](#5-sigterm)
  - [6. A paused guest's clock](#6-a-paused-guests-clock)
  - [7. Reaching Phase 3's code before Phase 4](#7-reaching-phase-3s-code-before-phase-4)
  - [8. How naos-net.sh learns a second tap](#8-how-naos-netsh-learns-a-second-tap)
  - [9. The hidden test device in a definition](#9-the-hidden-test-device-in-a-definition)
  - [10. What pause stops](#10-what-pause-stops)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:objective:start-->
## Objective

Give each naos VMM process a definition file to start from and a Unix
socket to be controlled through, and make a VM something that can be taken
apart and built again inside a process that keeps running.

**Implements:** DESIGN-0006
([[0006-vm-definition-and-control-socket]]), under the decision in ADR-0011
([[0011-one-process-per-vm]]).

The design's eight open questions were all answered with option a on
2026-12-24: JSON for the file, one JSON object per line on the socket, a
`ctl` subcommand, a file as the only unattended console, pause and resume
in the first version, a one-shot VMM exits when its guest resets, a flag
overrides the file, and ADR-0011 accepted first.

<!--docz:objective:end-->

<!--docz:scope:start-->
## Scope

<!--docz:in-scope:start-->
### In Scope

- `VmConfig`: one description of a VM, built from the flags or read from a
  JSON file with `--config`.
- The guest's address and gateway, and the console's destination, as parts
  of the definition.
- A control thread that owns a Unix socket and the VM's life.
- The requests `info`, `pause`, `resume`, `stop`, `shutdown`, `create`,
  `start`, `reboot` and `delete`, and the `ctl` client for them.
- Teardown of a VM without the process exiting, with a test that counts
  what is left.
- The one-shot rule, enforced, and `--reusable`.
- `scripts/naos-net.sh` able to make a second tap, so that two guests can
  be tested together.
- Tests, `DEVELOPMENT.md`, `CLAUDE.md`, and the statuses of the design and
  of ADR-0007.

<!--docz:in-scope:end-->

<!--docz:out-of-scope:start-->
### Out of Scope

- The manager: anything that knows about more than one VM.
- Snapshot, restore, migration and hotplug.
- An attachable console (a socket or a pty).
- HTTP, access over a network, authentication.
- Metrics and the jailer.
- More than one disk or network card.
- **More than one vCPU, and a thread for each device.** Both are left, on
  purpose, for designs of their own. Neither is needed here, and neither
  decides the other: a guest can have many vCPUs with one device thread.
  Phase 2 is written so as not to stand in the way of either: see its
  tasks on a list of vCPU threads and on the order of pausing.
- **What happens to VMs when something above them stops.** In this plan a
  VM lives exactly as long as its VMM process: `SIGTERM` to that process
  is a request to stop that one VM. Keeping VMs running while the thing
  that manages them is stopped, restarted or upgraded is the manager's
  design, which follows this plan. Nothing here ties a VMM's life to
  another process.

<!--docz:out-of-scope:end-->
<!--docz:scope:end-->

## Implementation Phases

Each phase builds on the previous one. A phase is complete when all its tasks
are checked off and its success criteria are met.

What the code looks like today, read on 2026-12-24, and what that means for
the work:

| Today | Consequence |
| --- | --- |
| `Vmm::new(kernel, initramfs, mem, cmdline, devices)` takes loose arguments; `main.rs` builds the devices and the command line from `Args` | Phase 1 moves both behind `VmConfig` |
| `IP_ON_TAP` is a constant in `main.rs` | Phase 1 builds the `ip=` parameter from the definition |
| `SerialDevice` is `Serial<_, _, Stdout>`, and `serial::handle_write` flushes `io::stdout()` itself | Phase 1 makes the output a parameter |
| `Vmm::run(self)` puts the terminal in raw mode, starts both threads and blocks in `supervise` | Phase 2 splits it into start and join, with the control loop between |
| `vcpu::run` returns `Ok(())` for a reset, a halt and a host stop alike | Phase 2 makes it say which |
| Nothing handles `SIGTERM`: naos dies, the terminal stays raw | Open question 5 |
| `UringEngine` drains its requests on drop; KVM's eventfd registrations are never undone by hand | Phase 3 checks that dropping is enough |
| The kick signal's handler is installed process-wide, once per vCPU thread, harmlessly | Nothing to do for a second VM |
| `scripts/naos-net.sh` has one tap name and one address | Phase 1 gives it arguments |

What the reference VMMs do, read from their source on 2026-12-24. naos
shares no code with either: it is built on the rust-vmm crates
(`kvm-ioctls`, `vm-memory`, `virtio-queue`, `vm-superio`, `event-manager`,
`vmm-sys-util`), which both of them also use. The question was which of
the two to be shaped like, and the answer, decided on 2026-12-24, is
**Cloud Hypervisor**, because its shape is the one that leads to pause,
snapshot and reboot in place.

| | Firecracker | Cloud Hypervisor | This plan |
| --- | --- | --- | --- |
| Threads | API, VMM, one per vCPU | HTTP, VMM, signals, one per vCPU, one or more per device | Control (main), API, signals, event loop, vCPU |
| Who owns the VM's life | The VMM thread, in the same loop as the devices | The VMM thread, in a loop of its own: `epoll` and a `match` on an event number | As Cloud Hypervisor: the control thread, `epoll` and a `match` |
| How a request arrives | The API thread parses it, sends it down a channel and writes an eventfd; the VMM thread handles it and answers on a channel | The same: a channel and `api_evt` | As both: an API thread, a channel and an eventfd |
| The guest stops | The vCPU writes one eventfd | Three eventfds: exit, reset, guest exit | As Cloud Hypervisor: three eventfds |
| The guest resets | The process exits | Configurable: reboot in place, shut the VM down, or exit. A reboot drops the VM and builds a new one from its definition | One-shot exits; reusable drops the VM and builds a new one |
| Pause | A message to each vCPU and a kick; the device loop is not run while paused; `KVM_KVMCLOCK_CTRL` | vCPUs first, then the guest's clock is saved, then the devices; the clock is put back on resume | As Cloud Hypervisor (open questions 6 and 10) |
| `SIGTERM` | Not handled: it kills the process | A thread turns `SIGTERM` and `SIGINT` into the exit event, and the terminal is restored | As Cloud Hypervisor |
| Device emulation | One `event-manager` loop | A thread and an epoll loop for each device | **Unchanged:** the one `event-manager` loop naos has |

What follows for this plan:

- **The control loop is our own**, in Cloud Hypervisor's shape: an `epoll`
  set (through `vmm-sys-util`, which naos already uses) and a `match` on
  what woke it: exit, reset, guest exit, or a request.
- **Requests are parsed off the control thread.** An API thread owns the
  socket and its connections. It sends each request down a channel with a
  channel to answer on, and writes an eventfd. The control thread can then
  never be made to wait by a client.
- **Three events, three meanings.** Exit: the process is to end. Reset:
  the guest asked to reboot. Guest exit: the guest halted for good. What
  the control thread does with each depends on the rule.
- **A reboot is a new VM from the same definition**, as Cloud Hypervisor's
  `vm_reboot` does. Phase 3 does the same.
- **Signals are turned into the exit event by a thread of their own.**
- **The device loop is left alone.** naos serves all its devices from one
  `event-manager` loop on one thread, decided in
  [[0001-event-loop-and-concurrency-model]]. Cloud Hypervisor gives each
  device its own thread. That difference is not touched by this plan, and
  pausing one loop is simpler than pausing many.

Whether one device thread stands in the way of anything later was asked
on 2026-12-24. It does not:

| Later feature | Needs a thread per device? | Why |
| --- | --- | --- |
| Snapshot | No | It needs the devices to be still, which is one thread to stop here and many there. Firecracker snapshots with a single device loop |
| Stop a VM, change its definition, start it | No | That is `delete` and `create`: a new VM with new devices |
| Add a device to a running guest | No | `event-manager` takes and drops subscribers while it runs. What limits naos is elsewhere: three fixed device slots, and a guest with no way to be told of a new device |
| Throughput on many cores | Yes | One thread serves every device, so a busy disk and a busy card share one core. This is what a thread per device buys, with isolation between devices' faults and a seccomp filter for each |

So the device loop stays as it is. If throughput ever asks for more
threads, that is a change to the device model with its own design, and
nothing in this plan makes it harder.

One correction to the design. Its test for `pause` was "the guest's clock,
read before and after, shows the gap". It does not: the guest's clock is
the host's time-stamp counter, which goes on counting while the vCPU is
stopped, so the guest's clock stays in step with the host's. The plan's
test watches the guest's console instead: a guest that prints a line ten
times a second prints none while it is paused.

---

<!--docz:phase:start-->
### Phase 1: One definition of a VM

The flags and a file both produce a `VmConfig`, and a VM is built from
nothing else. The definition gains the guest's address and the console's
destination. No socket yet. One pull request.

<!--docz:tasks:start-->
#### Tasks

- [x] Add `serde` (with `derive`) and `serde_json` to `naos-linux`, with a
  comment saying what needs them. Check that both build with the minimum
  Rust version in the root `Cargo.toml` (1.92).
- [x] Add `config.rs` with `VmConfig`, `DriveConfig`, `NetConfig` and
  `ConsoleConfig`. Every struct refuses unknown fields, and a field the
  file leaves out takes the default its flag has now.
- [x] Read and write `Mac`, `EngineKind` and `CacheMode` as the same text
  the flags take.
- [x] Move the rules from `Args` to `VmConfig::validate`: a MAC, an address
  or a gateway needs a tap; the address must be inside its own network and
  not be the gateway. Errors name the field.
- [x] Move `cmdline()` to `VmConfig`, and build the `ip=` parameter from
  the address, prefix length and gateway (the prefix becomes a dotted
  netmask). Defaults give exactly today's string.
- [x] Move device construction from `main.rs` to a function of
  `VmConfig`, disk first as now. The hidden `--virtio-test-device` stays a
  flag (open question 9).
- [x] `Vmm::new` takes `&VmConfig`.
- [x] Add `--config <FILE>`. Make every flag that defines a VM optional in
  `Args`, so that "not given" can be told from "given the default", and
  lay the given flags over the file's values.
- [x] Add `--ip <ADDRESS/PREFIX>` and `--gateway <ADDRESS>`, both requiring
  `--tap`.
- [x] Make the serial port's output a parameter: `Serial<_, _, Box<dyn
  Write + Send>>`, flushed through the device and not through
  `io::stdout()` (open question 4).
- [x] Add `--console <stdio|file:PATH>`. With a file: output is appended,
  the file is made with mode `0600` if it is new, no stdin subscriber is
  added, and `RawTermGuard` is not made.
- [x] Give `scripts/naos-net.sh` a tap name and a host address as optional
  arguments (open question 8), keeping today's as the defaults. `nat` and
  `down` take the name too. Update the `just` recipes.
- [x] CI: make a second tap, `naos-tap1` at `10.0.15.5/30`, beside the
  first, in the Test and Coverage jobs.
- [x] Unit tests: flags and a file that say the same thing give equal
  `VmConfig`s; a flag overrides the file; every rule holds for a file;
  unknown fields, a missing file, bad JSON and bad values are errors that
  name the field or the line; the `ip=` parameter for prefixes 8, 24, 30
  and 31.
- [x] Guest tests: boot from a file alone; boot from a file with one flag
  overriding it; with a file console, the file holds the boot log and the
  terminal's settings (on a pty) never change; two guests on two taps,
  each reached by SSH while the other runs.
- [x] Deliberately break each new rule and each field's wiring, and check
  that a test catches it.
- [x] `DEVELOPMENT.md`: the definition file with an example, the console
  file, running two guests. `CLAUDE.md`: `config.rs`.

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- `just ci` passes, and every test that passed before still does with no
  change to its flags.
- A guest boots from `--config` with no other flag, and behaves as it
  does from the equal flags.
- Two guests with network cards run at once and each answers SSH.
- A guest runs with stdin and stdout closed and its console in a file.
- CI ran the two-guest test and did not skip it.

<!--docz:criteria:end-->
<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 2: The control thread and the socket

The main thread stops being a waiter and becomes the control thread. A
one-shot VMM answers `info`, `pause`, `resume`, `stop` and `shutdown` on
its socket. One pull request.

<!--docz:tasks:start-->
#### Tasks

- [x] Rename for what the things are (open question 2): today's `Vmm`
  becomes `Vm` in `vm.rs`, and the process-level code goes in `control.rs`.
- [x] `vcpu::run` returns why it ended: the guest reset, the guest halted
  for good, or the host asked. The vCPU thread then writes the eventfd for
  that reason: reset or guest exit. Its callers and tests follow.
- [x] Split `Vm::run` into `start`, which returns a handle holding both
  threads, the stop flag and the reset and guest-exit eventfds,
  and `join`, which does what `supervise` does now and returns the reason.
- [x] Add the pause flag: the vCPU thread checks it where it checks the
  stop flag, and waits on a condition variable while it is set. `pause`
  returns only when the thread is waiting. `stop` wakes a paused thread.
- [x] Keep the vCPU threads in a list, though it has one entry. `pause`,
  `resume`, `stop` and `join` each act on every entry, and `pause` returns
  when all of them are waiting. No other part of the code is made general
  for this.
- [x] Define pausing as an order over kinds of thread and not over
  particular threads: every vCPU, then the clock, then every device
  thread; and the reverse on resume. Write it in one function, with the
  order and its reason in a comment, so that a second device thread or a
  second vCPU changes a list and not the order.
- [x] Pause the VM's event loop too (open question 10): after the vCPU
  has stopped, the loop's thread is woken by an eventfd and waits. `pause`
  returns when both are waiting. `resume` starts the loop, then the vCPU.
  A frame that arrives meanwhile stays in the tap.
- [x] The guest's clock (open question 6): as the vCPU pauses, call
  `KVM_KVMCLOCK_CTRL` and ignore a failure; once it has paused, read the
  clock with `KVM_GET_CLOCK`; before it resumes, write it back with
  `KVM_SET_CLOCK`. Order on pause: vCPU, clock, devices. On resume:
  clock, devices, vCPU.
  *As built:* that is not enough. A Linux guest on a processor whose TSC
  never stops takes the TSC for its clock and not KVM's, and the TSC counts
  through a pause. So each vCPU thread also reads its TSC as it stops and
  sets it back before it runs again (`KVM_VCPU_TSC_OFFSET`, or a write of
  the MSR on a kernel before 5.16), and `KVM_KVMCLOCK_CTRL` is called then
  and not as the vCPU pauses, because it also makes KVM write the vCPU's
  copy of its clock again after the TSC has changed.
- [x] `protocol.rs`: the request and response types, and line framing over
  a stream: partial reads, several requests in one read, a limit of 64 KiB
  a line, and a client that goes away.
- [x] The state machine as a pure function of state, request and rule,
  giving the next state or an error. No I/O in it.
  *As built:* a function of state and request. There is one rule until
  Phase 4 adds `--reusable`, and the parameter comes with it.
- [x] Bind the socket (`--api-socket <PATH>`): refuse if something is
  listening there, replace a dead file, mode `0600` with no moment at
  which it is wider (open question 4), and remove the file on every
  way out that runs destructors.
- [x] The control loop (open question 3), in `control.rs`: an `epoll` set
  from `vmm-sys-util` over the exit, reset, guest-exit and request
  eventfds, and a `match` on which fired. With no `--api-socket` there is
  no request eventfd, and naos behaves as now.
- [x] The API thread, in `api.rs`: it owns the listener and the
  connections, reads and frames requests, sends each to the control thread
  down a channel together with a channel for the answer, writes the
  request eventfd, and writes the answer back to the client. The control
  thread handles one request at a time.
- [x] `info` returns the state and the definition. `shutdown` stops the VM
  if there is one and ends the process with status 0.
- [x] Signals (open question 5): block `SIGTERM` and `SIGINT` in every
  thread, and wait for them on a thread of their own, which writes the
  exit eventfd. The control loop then ends the VM, restores the terminal
  and removes the socket, as for `shutdown`.
- [x] The `ctl` subcommand: one request, the answer printed, a non-zero
  status for an error or a socket that cannot be reached.
- [x] Unit tests: the state machine as a table of every request in every
  state; the framing cases above; two clients at once; a request cut off
  by a client that leaves; a client that connects and sends nothing does
  not delay a guest's exit.
- [x] Guest tests: `info` says running; a guest printing ten lines a
  second (*as built:* hundreds; the image has no `sleep`) prints none for
  two seconds after `pause` and goes on after
  `resume`; across a three-second pause the guest's own clock moves by
  far less than three seconds, and its disk and card work afterwards; a
  disk write in flight when `pause` arrives is complete after `resume`;
  `stop` while paused; `stop` and `shutdown` end naos with
  status 0 and remove the socket; a second naos on the same socket path is
  refused; Ctrl-a x and the guest's own `reboot -f` still end naos with a
  socket present; `SIGTERM`, and `SIGINT` with a file console, each end
  naos with status 0, the terminal restored and the socket removed.
- [x] Run the pause and stop tests two hundred times each, looking for a
  request that hangs.
  *As run:* eleven tests of pause, stop and the signals, two hundred times
  each, 2,200 passes and no hang.
- [x] Deliberate breakages of the state machine, the framing, the pause
  flag, the order of pausing and the clock's restore, each caught.
  *As run:* forty-two, and forty-one caught once four tests were tightened
  and one added. The one that is not: leaving out `KVM_KVMCLOCK_CTRL`
  changes nothing on the host this was run on, where KVM writes the vCPU's
  copy of its clock again anyway.
- [x] An independent review of the threads' interplay before the pull
  request, as for the tap.
  *What it found:* no deadlock or lost wake-up. Fixed: a new socket could
  be connected to before it had its mode, a race could make naos remove
  another naos's socket, a failing `accept` spun, and a naos whose vCPU
  thread is stuck writing the guest's output could only be ended with
  `SIGKILL`, so a second signal now kills. Left, and written down in
  `DEVELOPMENT.md`: Ctrl-a x waits while the guest is paused, because the
  thread that reads the terminal is the one that serves the devices.
- [x] `DEVELOPMENT.md`: the socket, the requests, `ctl`. `CLAUDE.md`:
  `vm.rs`, `control.rs`, `api.rs`, `signals.rs`, `protocol.rs`.

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- `just ci` passes. Without `--api-socket`, behaviour is unchanged.
- From a second terminal, `ctl` reports a running guest's state, pauses
  it, resumes it and stops it.
- No request hangs in two hundred runs of the pause and stop tests.
- While a VM is paused nothing writes to its memory, and its clock does
  not move.
- Nothing outside one function knows how many vCPU threads or device
  threads a VM has.
- naos never leaves its socket file behind, except when killed with
  `SIGKILL`.
- The socket file's mode is `0600` from the moment it exists.

<!--docz:criteria:end-->
<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 3: Taking a VM apart without exiting

A VM can be dropped and built again in one process, and nothing of it
is left. Nothing a user can see changes. This is the phase whose size is
least known. One pull request.

<!--docz:tasks:start-->
#### Tasks

- [x] Write down, as a table in this plan's notes, everything a VM owns
  and what gives it back: guest memory and each holder of a reference to
  it, the KVM VM and vCPU descriptors, the eventfds registered with KVM,
  the tap, the disk image, the `io_uring` and its buffers, the direct-I/O
  buffers, the serial port's eventfds, the halt-check timer, both threads,
  the event loop's epoll descriptor, and the console file.
- [x] Make `Vm` the owner of all of it, so that dropping a joined `Vm` is
  the whole teardown. Fix the order of the fields where it matters, and
  say why in a comment, as `Vmm` does now.
- [x] Check that `UringEngine`'s drain on drop cannot wait for ever on a
  request the guest will never complete, with a test.
- [x] Check that closing the VM descriptor releases KVM's hold on the
  irqfds and ioeventfds, and that nothing needs undoing by hand.
- [x] Keep outside the VM what must survive it: the control socket, the
  terminal's saved settings, the signal handlers.
- [x] Add a hidden flag, `--test-rebuilds <N>` (open question 7): when the
  guest resets, build the VM again from the same definition, up to N
  times. It is the only way to reach the new path in this phase.
- [x] A leak test: a guest that reboots itself runs under
  `--test-rebuilds 20`, and the test reads `/proc/<pid>/fd`,
  `/proc/<pid>/task` and the mapped size from `/proc/<pid>/statm` after
  the first boot and after the twentieth. They must be equal.
  *As built:* after the second and after the twentieth, each measured
  while the VM is paused, which is the only moment at which a process is
  known to hold exactly one whole VM. See the notes below for why the
  second.
- [x] Run the leak test with a disk on each engine and cache mode, with a
  network card, and with both.
- [x] A guest that writes a file to its disk before each reboot finds it
  after: the rebuilt VM is a working one.
- [x] Deliberately leak one of each kind (a descriptor, a thread, a
  mapping) and check that the leak test fails.
- [x] Record in the notes what had to change, and anything that could not
  be given back.

<!--docz:tasks:end-->

#### Notes: what a VM owns, and what gives it back

Nothing had to change in how a VM is taken apart. `RunningVm` already
joined its threads before its fields dropped, for Phase 2, and every
resource below was already owned by something that a joined VM drops.
What changed is in `control.rs`: the VM is built inside a loop, and what
must outlive it is made before the loop.

| Resource | Owner | What gives it back |
| --- | --- | --- |
| Guest memory (one mapping) | An `Arc`: `RunningVm`, the vCPU thread, and each device's queues | The last holder dropping: the vCPU thread when it ends, the devices with their transports, `RunningVm` last |
| KVM VM descriptor | `RunningVm` | Dropped after `Drop` has joined both threads |
| KVM vCPU descriptor and its `kvm_run` mapping | The vCPU thread | The thread ending |
| `/dev/kvm` descriptor | `RunningVm` | Dropped after the VM descriptor |
| Eventfds registered with KVM (a kick for each queue, an interrupt for each device) | Each device's `QueueNotifier`, on the event-loop thread | The thread ending. KVM's own hold on them goes when the VM descriptor closes: nothing is deregistered by hand |
| Serial port's interrupt eventfd | The serial device, an `Arc` held by the vCPU thread and the stdin subscriber | Both threads ending |
| Console file | The serial device | With the serial device |
| Tap descriptor | The network device, in its transport | The last `Arc` of the transport: the bus (vCPU thread), the notifier (event-loop thread), `RunningVm` |
| Disk image descriptor | The disk device, in its transport | As the tap |
| `io_uring`, its eventfd and its buffers | The disk's engine | `UringEngine`'s `Drop`, which waits for the kernel to finish what is in flight first. That is the kernel finishing a read or a write of a file, and never the guest collecting it |
| Direct-I/O bounce buffers | The disk's engine | With the engine |
| Halt-check timer | The vCPU thread | `HaltCheck`'s `Drop`, as the thread ends |
| vCPU thread | `RunningVm` | Stopped and joined by `join`, or by `Drop` |
| Event-loop thread and its epoll descriptor | `RunningVm` | Told to stop and joined, after the vCPUs |
| The stop, pause, reset and guest-exit eventfds | `RunningVm` and the threads | With them |

Outside the VM, made once and kept across VMs: the signal thread, the
control socket and its thread, the exit eventfd, and the terminal's saved
mode. The handler for the vCPU's kick signal is process-wide, and
installing it again for each VM changes nothing.

What the leak test showed:

- For every combination of devices, the process holds after twenty VMs
  the same descriptors (by kind), the same threads (by name) and the same
  mapped size as after two.
- After one VM and after two the mapped size differs, by about ninety
  pages, once: the second VM's threads get their stacks and the allocator
  settles. So the test compares the second with the twentieth.
- The kernel's own `io_uring` workers (`iou-wrk-…`) show up as threads of
  the process. The kernel starts one when a request would block and ends
  it when the ring's thread ends or after a few idle seconds. They are
  left out of the count.
- `kvm-nx-lpage-re`, a kernel thread KVM makes for each VM, is counted,
  and there is one however many VMs there have been: the VM itself goes.
- Nothing could not be given back.

What the test cannot see: a leak of less than a page for each VM. A leaked
descriptor, thread, megabyte and guest memory are each caught; sixteen
bytes for each VM are not, in twenty VMs.

<!--docz:criteria:start-->
#### Success Criteria

- `just ci` passes, and no existing test changed.
- After twenty rebuilds a naos process has the same number of open
  descriptors and threads, and the same mapped size, as after one, for
  every combination of devices.
- The plan's notes list every resource and what releases it.
- If something cannot be released, it is written down, and Phase 4 and
  ADR-0011 are revisited before going on.

<!--docz:criteria:end-->
<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 4: The reusable rule

`--reusable`, the requests that need it, and starting with no VM. The
one-shot rule becomes something the VMM enforces. One pull request.

<!--docz:tasks:start-->
#### Tasks

- [x] One function creates a VM, and it alone checks the rule: a one-shot
  VMM that has been given a VM refuses another.
  *As built:* `Control::create` keeps a count. No request can reach the
  count's check in a one-shot VMM, since `delete` is refused there first:
  it is the second of two defences, and a unit test empties the slot by
  hand to show that it holds alone.
- [x] `--kernel` stops being required. Starting with neither a definition
  nor `--api-socket` is an error that says so.
  *As built:* a flag that describes a VM (`--mem`, `--tap` and the rest)
  given with neither `--kernel` nor `--config` is also an error, which
  names the flag, and is not dropped without a word.
- [x] `--reusable`. It requires `--api-socket`: a reusable VMM with no
  socket could never be told to end.
- [x] `create` (the definition in the request), `start`, `reboot` and
  `delete`, each allowed only in the states and under the rule the design
  gives.
  *As built:* `boot` became `start`, and `delete` is allowed on a created
  VM too. See the notes below.
- [x] When the guest stops in a reusable VMM: a reset builds and starts it
  again; a halt leaves it stopped, with the process running.
- [x] `ctl create <FILE>` and the other three.
- [x] Remove `--test-rebuilds`. Move the leak test to `--reusable` and
  `reboot`.
  *As built:* the nine leak tests of Phase 3 run on `--reusable` with a
  guest that resets itself, and a tenth uses `reboot` from the socket,
  half of them on a paused guest.
- [x] Unit tests: the state machine's table gains the four requests and
  both rules.
- [x] Guest tests, reusable: `reboot -f` in the guest comes back in the
  same process with its disk's contents; `reboot` from the socket does the
  same; `poweroff -f` leaves a stopped VM and a living process; `delete`
  then `create` with a different definition starts the second VM; start
  empty, `create`, `start`.
- [x] Guest tests, one-shot: a second `create`, `reboot` and `delete` are
  refused and change nothing; the guest's reset ends the process; start
  empty takes exactly one VM.
- [x] The terminal: a reusable VMM on a terminal leaves it as it found it
  between VMs and at the end.
  *As built:* checked after a guest's halt, `delete`, `create`, `stop`
  and Ctrl-a x, and raw again in each new guest, across `reboot` and the
  guest's own reset too.
- [x] Deliberate breakages of the rule's check and of each request's state
  check, each caught.
  *As run:* see the notes below for the count and for what was not caught.
- [x] An independent review of the whole change before the pull request.
- [x] `DEVELOPMENT.md`: the two rules and when to use which. `CLAUDE.md`.
  Mark this plan Completed and DESIGN-0006 Implemented, and note in
  ADR-0007 what is now answered.

<!--docz:tasks:end-->

#### Notes: what changed from the design, and what the checks found

**The vocabulary changed while this phase was built**, at the author's
direction, and DESIGN-0006 carries a dated note of it:

- The requests that act on a VM are `create`, `start`, `stop` and
  `delete`. `boot` was renamed.
- Each has a state under way and a state done: `creating`/`created`,
  `starting`/`running`, `stopping`/`stopped`, `deleting`/`deleted`.
- `info` has a `status`, `none` or `error`, with the error's text.
- `delete` is allowed on a created VM. The review found that a reusable
  VMM whose VM could not be started was otherwise stuck with it.
- The API thread answers `info`, from a report the control thread writes
  at every change, and does not wait for the control thread to answer
  the requests it passes on. That is what lets a client see `starting`:
  the control thread cannot answer while it is the one starting.

**What the independent review found.** No sequence of requests, guest
events and signals that gives a wrong state, a hang, a leak, a terminal
left raw, or a second VM in a one-shot process. It did find:

- A `reboot` whose start fails leaves the VM stopped, and its error did
  not say so. It does now, and `info` reports it as status `error`.
- Tests that were missing, each since added: a signal to a reusable VMM
  in each of its states, `stop` of a guest that keeps resetting, a start
  that fails after a stop, and the terminal across `reboot` and a reset.
- The leak tests' measurement could fail when one of the kernel's
  `io_uring` workers ended between being listed and being looked at, and
  their `pause` could arrive at a guest that had just reset. Both are
  tolerated now. The first failed once here before it was.

**Found while reading the code again before the review:** the control
loop took several events from one wait. Acting on the first can stop a
VM and start another, and a reset that was collected with it would then
have been taken for the new VM's. The loop takes one event at a time.
No test reproduces that race.

**Three behaviours that are choices, and could be made the other way:**

- A VM thread that fails (a vCPU exit naos does not handle, or the event
  loop failing) ended a reusable VMM with an error, as it ends a one-shot
  one. *Changed on 2026-12-26, after the phase was merged:* a reusable VMM
  is left with a stopped VM, status `error` and the reason, and goes on. A
  `stop` or `reboot` that finds the VM failed is answered with the error,
  and the `reboot` does not start it again. `shutdown`, and anything in a
  one-shot VMM, still ends the process with the error.
- Ctrl-a x ends a reusable VMM, and not only its guest. It is the way out
  for whoever is at the terminal. The design's table says `stop` ends the
  VM "as Ctrl-a x does", which for a reusable VMM is no longer true.
- A one-shot VMM refuses `delete` of a VM it has not started. With that VM
  gone it could take no other, so the request would only be a slower
  `shutdown`.

**What the tests do not catch.** Fifty-nine deliberate
breakages of this phase's code were each applied alone and the whole
suite run: the rule's checks, every arm of the state table, what each
request does, the status and the report, the API thread, and starting
with no VM. Fifty-five were caught. The four that were not:

- *Several events taken from one wait*, and *a stopped VM's events left
  in the epoll set*. Each is a defence against the same thing, an event
  of a VM that has gone reaching the one after it, and the other covers
  for it. Removing both needs a reset and a request in the same instant
  to show.
- *`stop` honouring a reset the guest had asked for.* The test stops a
  guest that resets over and over, five times, and passes unless the stop
  lands in the moment between the vCPU's reset and the control loop
  hearing of it. It did not in these runs.
- *`stop` not saying `stopping`.* Nothing looked at `info` while a VM's
  threads were being joined. *Closed on 2026-12-26:* a test sends the
  guest's output to a pipe that it does not read, so that the vCPU thread
  is stuck and the join waits for as long as the test likes, and reads
  `stopping` meanwhile.

An earlier run found one more, since closed: `ctl create` checked the
definition's rules itself, and nothing noticed when it did not, because
naos checks them when it takes the definition. The client's check is
gone, and a test shows that naos refuses.

**What repeating a test found.** The first version of the report was
answered by an API thread that waited for the control thread's answer to
each request it passed on. So it could not answer `info` during the very
requests that have a state under way, and the test of it failed in 36 of
500 runs, whenever the request it was waiting behind got there first. The
API thread no longer waits: a client whose request is with the control
thread is left unread until the answer comes back, which keeps one
client's answers in the order of its requests, and the others are served
meanwhile. The API tests then passed 150 times over, and the control and
rebuild guest tests twelve.

**Limits.**

- `creating` and `deleting` are over within microseconds here: storing a
  definition and forgetting one. They are in the protocol so that the four
  requests are alike, and a test that reads the report from another thread
  sees `starting`; nothing sees the other two outside a unit test.
- The line protocol is still not stable and has no version.
- `ctl` waits thirty seconds for an answer. A start that took longer
  would go on, with `ctl` saying it had no answer.

<!--docz:criteria:start-->
#### Success Criteria

- `just ci` passes.
- A reusable VMM reboots its guest twenty times with no growth in
  descriptors, threads or mapped memory.
- A reusable VMM runs two different VMs one after the other.
- A one-shot VMM cannot be made to hold a second VM by any request.
- With no new flags, naos behaves exactly as it did before this plan.

<!--docz:criteria:end-->
<!--docz:phase:end-->

---

<!--docz:file-changes:start-->
## File Changes

| File | Action | Description |
| ---- | ------ | ----------- |
| `crates/naos-linux/Cargo.toml` | Modify | `serde`, `serde_json` |
| `crates/naos-linux/src/config.rs` | Create | `VmConfig` and its rules, the command line, the devices |
| `crates/naos-linux/src/main.rs` | Modify | Flags become optional; `--config`, `--api-socket`, `--reusable`, `--console`, `--ip`, `--gateway`; the `ctl` subcommand |
| `crates/naos-linux/src/vmm.rs` | Rename | Becomes `vm.rs`; `Vm::new(&VmConfig)`, `start`, `join` |
| `crates/naos-linux/src/control.rs` | Create | The control loop and the state machine |
| `crates/naos-linux/src/api.rs` | Create | The API thread: the socket and its connections |
| `crates/naos-linux/src/signals.rs` | Create | The thread that turns signals into the exit event |
| `crates/naos-linux/src/protocol.rs` | Create | Requests, responses, line framing |
| `crates/naos-linux/src/vcpu.rs` | Modify | Why the vCPU ended; the pause flag |
| `crates/naos-linux/src/serial.rs` | Modify | The output is a parameter |
| `crates/naos-linux/src/virtio/net.rs` | Modify | `Mac` as text in a definition |
| `crates/naos-linux/src/virtio/block.rs` | Modify | `EngineKind`, `CacheMode` as text; teardown fixes if any |
| `crates/naos-linux/tests/config_e2e.rs` | Create | Boot from a file; the file console; two guests |
| `crates/naos-linux/tests/control_e2e.rs` | Create | The socket, pause, stop, the leak test, the two rules |
| `crates/naos-linux/tests/common/mod.rs` | Modify | A helper that starts naos with a socket and talks to it |
| `scripts/naos-net.sh`, `justfile` | Modify | A tap name and address as arguments |
| `.github/workflows/ci.yml` | Modify | The second tap |
| `DEVELOPMENT.md`, `CLAUDE.md` | Modify | The definition, the socket, the two rules, the new modules |
| `docs/design/0006-*.md`, `docs/adr/0007-*.md` | Modify | Statuses, at the end |

<!--docz:file-changes:end-->

<!--docz:testing:start-->
## Testing Plan

- [ ] Unit: flags and file give equal definitions; every rule; every error
  names its field.
- [ ] Unit: the `ip=` parameter for several prefix lengths.
- [ ] Unit: the state machine, every request in every state under both
  rules.
- [ ] Unit: line framing, including the hostile cases.
- [ ] Guest: boot from a file; file console; terminal untouched.
- [ ] Guest: two guests at once, each reached by SSH.
- [ ] Guest: `info`, `pause`, `resume`, `stop`, `shutdown`, `SIGTERM`.
- [ ] Guest: twenty rebuilds leave nothing behind, for every combination
  of devices.
- [ ] Guest: `reboot`, `delete`, `create` in a reusable VMM; each refused
  in a one-shot one.
- [ ] Repetition: two hundred runs of the pause and stop tests.
- [ ] Deliberate breakages of the new code in every phase, each caught.
- [ ] Every test that exists today, unchanged, in every phase.
- [ ] CI runs all of the above and skips none of the guest tests.

<!--docz:testing:end-->

<!--docz:dependencies:start-->
## Dependencies

- **Decisions:** ADR-0011 is Accepted. DESIGN-0006's questions are
  answered.
- **New crates:** `serde` and `serde_json`. No others are planned.
- **Host, for the tests:** a second tap in CI and locally. The local
  namespace wrapper used for the tap tests makes both.
- **Nothing blocks Phase 1.** Each later phase needs the one before it.
- **Risk:** the guest's clock in Phase 2. Saving and restoring it works
  for a guest whose clock is KVM's, which the test kernel's should be. If
  the test shows the guest's clock still moving, the cause is found before
  the phase is called done, not worked around.
- **Risk:** Phase 3. If a resource cannot be given back, the reusable rule
  waits and ADR-0011 says so; phases 1 and 2 are useful without it.

<!--docz:dependencies:end-->

## Open Questions

Each question has lettered options. **a** is the recommendation, the
others are alternatives, and **other** is for an answer not listed.
All ten were decided on 2026-12-24, with 3 and 5 revised the same day to
follow Cloud Hypervisor.

### 1. Pull requests

- **a.** One pull request per phase, four in all, each reviewed and merged
  before the next starts.
- **b.** One pull request for the whole plan, with a commit per phase.
- **c.** Split Phase 1 in two: the definition and `--config` first, then
  the console file, the address and the second tap.
- **other:**

**Decision:** a, on 2026-12-24. One pull request per phase.

### 2. Names

Today `Vmm` in `vmm.rs` is one VM. After this plan there is a VM and, above
it, the process that holds one.

- **a.** Rename: `Vm` in `vm.rs` is the VM, and `control.rs` is the
  process-level code. The names then say what ADR-0011 says.
- **b.** Keep `Vmm` for the VM and add `control.rs`. No rename in the
  diff, and a name that no longer fits.
- **c.** `Vm` in `vm.rs`, and `Vmm` in `vmm.rs` becomes the process-level
  thing.
- **other:**

**Decision:** a, on 2026-12-24. `Vm` in `vm.rs`, and `control.rs` for the process-level code.

### 3. The control loop

- **a.** `event-manager`, as the VM's event loop uses. One way of
  writing a loop in the codebase, and the subscriber tests carry over.
- **b.** A loop of our own. A few dozen lines, no trait, and nothing
  shared with the VM's loop.
- **other:** A loop of our own in Cloud Hypervisor's shape: `epoll` and a
  `match` on an event, with requests handed over from an API thread by a
  channel and an eventfd.

**Decision:** other, on 2026-12-24, replacing a first answer of a. The
control loop is shaped like Cloud Hypervisor's, as is the rest of the
control path: see "What the reference VMMs do" above.

### 4. The serial port's output, and the socket's permissions

Two small mechanisms.

- **a.** The output is `Box<dyn Write + Send>`. The socket is bound under
  a temporary name in the same directory, given mode `0600`, and renamed
  into place.
- **b.** The output is an enum of the two destinations. The socket as in
  a.
- **c.** The output as in a. The socket is bound with the process's umask
  set to `077` for that one call, which is simpler and touches a
  process-wide setting.
- **other:**

**Decision:** a, on 2026-12-24. `Box<dyn Write + Send>` for the output; the socket bound under a temporary name, given its mode, and renamed.

### 5. `SIGTERM`

Today `SIGTERM` kills naos where it stands: a terminal stays raw, and from
Phase 2 a socket file would stay too. A service manager stops things with
`SIGTERM`.

- **a.** Handle it as `shutdown`, in Phase 2. An unattended VMM is the
  point of this plan, and this is how one is stopped.
- **b.** Leave it. `ctl shutdown` is the way to stop naos, and signal
  handling comes with the manager.
- **c.** Handle `SIGTERM` and `SIGINT` both. `SIGINT` only matters with a
  file console, since a raw terminal sends Ctrl-C to the guest.
- **other:**

**Decision:** c, on 2026-12-24, replacing a first answer of a, to match
Cloud Hypervisor: `SIGTERM` and `SIGINT` both end the VMM in an orderly
way, through a thread that writes the exit event. (Firecracker handles
neither; `SIGTERM` kills it.) What stopping the manager means for running
VMs is a question for the manager's design: see Out of Scope.

### 6. A paused guest's clock

While a guest is paused its clock goes on, because the clock is the host's
counter. The guest sees time jump, and a kernel with a watchdog may report
a stall. The test kernel is built with `KVM_GUEST`, so it uses KVM's clock.

Both reference VMMs act on this. Firecracker calls `KVM_KVMCLOCK_CTRL` on
each vCPU as it pauses, "to avoid guest soft lockup watchdog panics on
resume", and ignores a failure. Cloud Hypervisor does the same and also
reads the guest's clock at pause and writes it back at resume, so that the
guest's time does not move across the pause.

With Cloud Hypervisor as the shape to follow, the recommendation is c.
The letters are kept as they were when the question was first asked.

- **a.** Wait only, and document that a paused guest's clock runs on.
- **b.** Call `KVM_KVMCLOCK_CTRL` when the vCPU pauses, ignoring a failure,
  as Firecracker does. One ioctl, which `kvm-ioctls`
  already has. Its limits: it stops the watchdog's false alarm and nothing
  else, so the guest's clock still jumps and every timer that came due
  fires at once on resume; it fails, harmlessly, for a guest that does not
  use KVM's clock; it is x86 only; and the test kernel has no watchdog, so
  a test can show that the call is made and not that it helps.
- **c.** **Recommended.** b, and also save and restore the guest's clock (`KVM_GET_CLOCK`,
  `KVM_SET_CLOCK`), as Cloud Hypervisor does. The guest then does not see
  the pause at all. It is what a snapshot needs, and it can be tested (the
  guest's clock does not move). More to get right, and it makes the
  guest's clock fall behind the host's by the length of every pause.
- **other:**

**Decision:** c, on 2026-12-24. Tell the guest it was paused, and save
and restore its clock, as Cloud Hypervisor does.

### 7. Reaching Phase 3's code before Phase 4

Teardown has nothing to call it until the reusable rule exists.

- **a.** A hidden `--test-rebuilds <N>` in Phase 3, removed in Phase 4, as
  `--virtio-test-device` is a hidden flag for tests now. Phase 3 can then
  be reviewed and proved by itself.
- **b.** Merge Phases 3 and 4 into one pull request. No hidden flag, and
  the riskiest phase is reviewed together with the most visible one.
- **c.** Test teardown in-process, in unit tests that build and drop a
  `Vm` twenty times. No flag, and no real guest or device in the test.
- **other:**

**Decision:** a, on 2026-12-24. A hidden `--test-rebuilds <N>` in Phase 3, removed in Phase 4.

### 8. How `naos-net.sh` learns a second tap

- **a.** Optional arguments: `naos-net.sh up [TAP] [HOST-ADDRESS]`, with
  today's values when they are left out. `just net-up` is unchanged.
- **b.** Environment variables (`NAOS_TAP`, `NAOS_HOST_ADDRESS`).
- **c.** A number: `naos-net.sh up 1` makes `naos-tap1` on the next /30.
  Less to type, and an address scheme the manager may not want to inherit.
- **other:**

**Decision:** a, on 2026-12-24. Optional arguments, with today's values as the defaults.

### 9. The hidden test device in a definition

- **a.** `--virtio-test-device` stays a flag only. A definition file
  cannot ask for it.
- **b.** A hidden field in `VmConfig` as well, so that tests can use a
  file for everything.
- **other:**

**Decision:** a, on 2026-12-24. A flag only.

### 10. What `pause` stops

The plan as written stops the vCPU and leaves the VM's event loop running.
A paused guest's devices would still finish disk requests and take frames
from the tap into buffers the guest had posted, so guest memory can change
while the VM is paused.

Neither reference VMM allows that. Firecracker does not run its device
event loop while the microVM is paused; Cloud Hypervisor pauses its
device threads after its vCPUs. A snapshot needs it: memory must not move
while it is copied.

- **a.** As Cloud Hypervisor: `pause` stops the VM's event loop too, after
  the vCPU, in Phase 2: the loop's
  thread waits, as the vCPU thread does, and `pause` returns when both are
  waiting. "Paused" then means what a snapshot will need it to mean, and
  that meaning does not change later. Frames that arrive wait in the tap,
  and the tap drops what does not fit, as a busy card would.
- **b.** `pause` stops the vCPU only, as planned, and the plan records
  that devices go on. Smaller now. The meaning of `pause` changes when
  snapshots are designed.
- **other:**

**Decision:** a, on 2026-12-24. `pause` stops the vCPU and then the VM's
event loop.

<!--docz:references:start-->
## References

- [[0006-vm-definition-and-control-socket]]: the design this implements
- [[0011-one-process-per-vm]]: the decision behind it
- [[0007-management-and-control-api]]: the need it answers in part
- [[0001-event-loop-and-concurrency-model]]: the threads it adds to
- IMPL-0005, `docs/impl/0005-guest-networking-and-ssh.md`: the tap tests
  and the host script this extends

<!--docz:references:end-->
