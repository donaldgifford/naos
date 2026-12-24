---
id: IMPL-0006
title: "VM definition and control socket"
status: Draft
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
  - [Phase 2: The control thread and the socket](#phase-2-the-control-thread-and-the-socket)
  - [Phase 3: Taking a VM apart without exiting](#phase-3-taking-a-vm-apart-without-exiting)
  - [Phase 4: The reusable rule](#phase-4-the-reusable-rule)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [Dependencies](#dependencies)
- [Open Questions](#open-questions)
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
  `boot`, `reboot` and `delete`, and the `ctl` client for them.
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
- More than one vCPU, more than one disk or network card.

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

- [ ] Add `serde` (with `derive`) and `serde_json` to `naos-linux`, with a
  comment saying what needs them. Check that both build with the minimum
  Rust version in the root `Cargo.toml` (1.92).
- [ ] Add `config.rs` with `VmConfig`, `DriveConfig`, `NetConfig` and
  `ConsoleConfig`. Every struct refuses unknown fields, and a field the
  file leaves out takes the default its flag has now.
- [ ] Read and write `Mac`, `EngineKind` and `CacheMode` as the same text
  the flags take.
- [ ] Move the rules from `Args` to `VmConfig::validate`: a MAC, an address
  or a gateway needs a tap; the address must be inside its own network and
  not be the gateway. Errors name the field.
- [ ] Move `cmdline()` to `VmConfig`, and build the `ip=` parameter from
  the address, prefix length and gateway (the prefix becomes a dotted
  netmask). Defaults give exactly today's string.
- [ ] Move device construction from `main.rs` to a function of
  `VmConfig`, disk first as now. The hidden `--virtio-test-device` stays a
  flag (open question 9).
- [ ] `Vmm::new` takes `&VmConfig`.
- [ ] Add `--config <FILE>`. Make every flag that defines a VM optional in
  `Args`, so that "not given" can be told from "given the default", and
  lay the given flags over the file's values.
- [ ] Add `--ip <ADDRESS/PREFIX>` and `--gateway <ADDRESS>`, both requiring
  `--tap`.
- [ ] Make the serial port's output a parameter: `Serial<_, _, Box<dyn
  Write + Send>>`, flushed through the device and not through
  `io::stdout()` (open question 4).
- [ ] Add `--console <stdio|file:PATH>`. With a file: output is appended,
  the file is made with mode `0600` if it is new, no stdin subscriber is
  added, and `RawTermGuard` is not made.
- [ ] Give `scripts/naos-net.sh` a tap name and a host address as optional
  arguments (open question 8), keeping today's as the defaults. `nat` and
  `down` take the name too. Update the `just` recipes.
- [ ] CI: make a second tap, `naos-tap1` at `10.0.15.5/30`, beside the
  first, in the Test and Coverage jobs.
- [ ] Unit tests: flags and a file that say the same thing give equal
  `VmConfig`s; a flag overrides the file; every rule holds for a file;
  unknown fields, a missing file, bad JSON and bad values are errors that
  name the field or the line; the `ip=` parameter for prefixes 8, 24, 30
  and 31.
- [ ] Guest tests: boot from a file alone; boot from a file with one flag
  overriding it; with a file console, the file holds the boot log and the
  terminal's settings (on a pty) never change; two guests on two taps,
  each reached by SSH while the other runs.
- [ ] Deliberately break each new rule and each field's wiring, and check
  that a test catches it.
- [ ] `DEVELOPMENT.md`: the definition file with an example, the console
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

- [ ] Rename for what the things are (open question 2): today's `Vmm`
  becomes `Vm` in `vm.rs`, and the process-level code goes in `control.rs`.
- [ ] `vcpu::run` returns why it ended: the guest reset, the guest halted
  for good, or the host asked. Its callers and tests follow.
- [ ] Split `Vm::run` into `start`, which returns a handle holding both
  threads, the stop flag and an eventfd written when the VM has stopped,
  and `join`, which does what `supervise` does now and returns the reason.
- [ ] Add the pause flag: the vCPU thread checks it where it checks the
  stop flag, and waits on a condition variable while it is set. `pause`
  returns only when the thread is waiting. `stop` wakes a paused thread.
- [ ] `protocol.rs`: the request and response types, and line framing over
  a stream: partial reads, several requests in one read, a limit of 64 KiB
  a line, and a client that goes away.
- [ ] The state machine as a pure function of state, request and rule,
  giving the next state or an error. No I/O in it.
- [ ] Bind the socket (`--api-socket <PATH>`): refuse if something is
  listening there, replace a dead file, mode `0600` with no moment at
  which it is wider (open question 4), and remove the file on every
  way out that runs destructors.
- [ ] The control loop (open question 3): the listener, the connections,
  and the VM's stopped eventfd. Requests one at a time. With no
  `--api-socket` the loop has only the eventfd, and naos behaves as now.
- [ ] `info` returns the state and the definition. `shutdown` stops the VM
  if there is one and ends the process with status 0.
- [ ] Handle `SIGTERM` as `shutdown` (open question 5).
- [ ] The `ctl` subcommand: one request, the answer printed, a non-zero
  status for an error or a socket that cannot be reached.
- [ ] Unit tests: the state machine as a table of every request in every
  state; the framing cases above; two clients at once; a request cut off
  by a client that leaves.
- [ ] Guest tests: `info` says running; a guest printing ten lines a
  second prints none for two seconds after `pause` and goes on after
  `resume`; `stop` while paused; `stop` and `shutdown` end naos with
  status 0 and remove the socket; a second naos on the same socket path is
  refused; Ctrl-a x and the guest's own `reboot -f` still end naos with a
  socket present; `SIGTERM` restores the terminal and removes the socket.
- [ ] Run the pause and stop tests two hundred times each, looking for a
  request that hangs.
- [ ] Deliberate breakages of the state machine, the framing and the pause
  flag, each caught.
- [ ] An independent review of the threads' interplay before the pull
  request, as for the tap.
- [ ] `DEVELOPMENT.md`: the socket, the requests, `ctl`. `CLAUDE.md`:
  `vm.rs`, `control.rs`, `protocol.rs`.

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- `just ci` passes. Without `--api-socket`, behaviour is unchanged.
- From a second terminal, `ctl` reports a running guest's state, pauses
  it, resumes it and stops it.
- No request hangs in two hundred runs of the pause and stop tests.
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

- [ ] Write down, as a table in this plan's notes, everything a VM owns
  and what gives it back: guest memory and each holder of a reference to
  it, the KVM VM and vCPU descriptors, the eventfds registered with KVM,
  the tap, the disk image, the `io_uring` and its buffers, the direct-I/O
  buffers, the serial port's eventfds, the halt-check timer, both threads,
  the event loop's epoll descriptor, and the console file.
- [ ] Make `Vm` the owner of all of it, so that dropping a joined `Vm` is
  the whole teardown. Fix the order of the fields where it matters, and
  say why in a comment, as `Vmm` does now.
- [ ] Check that `UringEngine`'s drain on drop cannot wait for ever on a
  request the guest will never complete, with a test.
- [ ] Check that closing the VM descriptor releases KVM's hold on the
  irqfds and ioeventfds, and that nothing needs undoing by hand.
- [ ] Keep outside the VM what must survive it: the control socket, the
  terminal's saved settings, the signal handlers.
- [ ] Add a hidden flag, `--test-rebuilds <N>` (open question 7): when the
  guest resets, build the VM again from the same definition, up to N
  times. It is the only way to reach the new path in this phase.
- [ ] A leak test: a guest that reboots itself runs under
  `--test-rebuilds 20`, and the test reads `/proc/<pid>/fd`,
  `/proc/<pid>/task` and the mapped size from `/proc/<pid>/statm` after
  the first boot and after the twentieth. They must be equal.
- [ ] Run the leak test with a disk on each engine and cache mode, with a
  network card, and with both.
- [ ] A guest that writes a file to its disk before each reboot finds it
  after: the rebuilt VM is a working one.
- [ ] Deliberately leak one of each kind (a descriptor, a thread, a
  mapping) and check that the leak test fails.
- [ ] Record in the notes what had to change, and anything that could not
  be given back.

<!--docz:tasks:end-->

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

- [ ] One function creates a VM, and it alone checks the rule: a one-shot
  VMM that has been given a VM refuses another.
- [ ] `--kernel` stops being required. Starting with neither a definition
  nor `--api-socket` is an error that says so.
- [ ] `--reusable`. It requires `--api-socket`: a reusable VMM with no
  socket could never be told to end.
- [ ] `create` (the definition in the request), `boot`, `reboot` and
  `delete`, each allowed only in the states and under the rule the design
  gives.
- [ ] When the guest stops in a reusable VMM: a reset builds and boots it
  again; a halt leaves it stopped, with the process running.
- [ ] `ctl create <FILE>` and the other three.
- [ ] Remove `--test-rebuilds`. Move the leak test to `--reusable` and
  `reboot`.
- [ ] Unit tests: the state machine's table gains the four requests and
  both rules.
- [ ] Guest tests, reusable: `reboot -f` in the guest comes back in the
  same process with its disk's contents; `reboot` from the socket does the
  same; `poweroff -f` leaves a stopped VM and a living process; `delete`
  then `create` with a different definition boots the second VM; start
  empty, `create`, `boot`.
- [ ] Guest tests, one-shot: a second `create`, `reboot` and `delete` are
  refused and change nothing; the guest's reset ends the process; start
  empty takes exactly one VM.
- [ ] The terminal: a reusable VMM on a terminal leaves it as it found it
  between VMs and at the end.
- [ ] Deliberate breakages of the rule's check and of each request's state
  check, each caught.
- [ ] An independent review of the whole change before the pull request.
- [ ] `DEVELOPMENT.md`: the two rules and when to use which. `CLAUDE.md`.
  Mark this plan Completed and DESIGN-0006 Implemented, and note in
  ADR-0007 what is now answered.

<!--docz:tasks:end-->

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
| `crates/naos-linux/src/control.rs` | Create | The control loop, the socket, the state machine |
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
- **Risk:** Phase 3. If a resource cannot be given back, the reusable rule
  waits and ADR-0011 says so; phases 1 and 2 are useful without it.

<!--docz:dependencies:end-->

## Open Questions

Each question has lettered options. **a** is the recommendation, the
others are alternatives, and **other** is for an answer not listed.
Nothing here is decided.

### 1. Pull requests

- **a.** One pull request per phase, four in all, each reviewed and merged
  before the next starts.
- **b.** One pull request for the whole plan, with a commit per phase.
- **c.** Split Phase 1 in two: the definition and `--config` first, then
  the console file, the address and the second tap.
- **other:**

**Decision:**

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

**Decision:**

### 3. The control loop

- **a.** `event-manager`, as the VM's event loop uses. One way of
  writing a loop in the codebase, and the subscriber tests carry over.
- **b.** `poll(2)` directly. A few dozen lines, no trait, and nothing
  shared with the VM's loop.
- **other:**

**Decision:**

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

**Decision:**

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

**Decision:**

### 6. A paused guest's clock

While a guest is paused its clock goes on, because the clock is the host's
counter. The guest sees time jump, and a kernel with a watchdog may report
a stall. The test kernel is built with `KVM_GUEST`, so KVM can be asked to
tell the guest it was paused (`KVM_KVMCLOCK_CTRL`).

- **a.** Wait only, and document that a paused guest's clock runs on.
  Nothing naos runs today minds, and hiding time properly belongs with
  snapshots.
- **b.** Call `KVM_KVMCLOCK_CTRL` on resume. One ioctl, quietens the
  guest's watchdog, does not hide the jump.
- **other:**

**Decision:**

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

**Decision:**

### 8. How `naos-net.sh` learns a second tap

- **a.** Optional arguments: `naos-net.sh up [TAP] [HOST-ADDRESS]`, with
  today's values when they are left out. `just net-up` is unchanged.
- **b.** Environment variables (`NAOS_TAP`, `NAOS_HOST_ADDRESS`).
- **c.** A number: `naos-net.sh up 1` makes `naos-tap1` on the next /30.
  Less to type, and an address scheme the manager may not want to inherit.
- **other:**

**Decision:**

### 9. The hidden test device in a definition

- **a.** `--virtio-test-device` stays a flag only. A definition file
  cannot ask for it.
- **b.** A hidden field in `VmConfig` as well, so that tests can use a
  file for everything.
- **other:**

**Decision:**

<!--docz:references:start-->
## References

- [[0006-vm-definition-and-control-socket]]: the design this implements
- [[0011-one-process-per-vm]]: the decision behind it
- [[0007-management-and-control-api]]: the need it answers in part
- [[0001-event-loop-and-concurrency-model]]: the threads it adds to
- IMPL-0005, `docs/impl/0005-guest-networking-and-ssh.md`: the tap tests
  and the host script this extends

<!--docz:references:end-->
