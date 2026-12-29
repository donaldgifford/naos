---
id: DESIGN-0006
title: "VM definition and control socket"
status: Implemented
author: Donald Gifford
created: 2026-12-24
---

<!-- markdownlint-disable-file MD025 MD041 -->

# DESIGN-0006: VM definition and control socket

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Overview](#overview)
- [Goals and Non-Goals](#goals-and-non-goals)
  - [Goals](#goals)
  - [Non-Goals](#non-goals)
- [Background](#background)
- [Detailed Design](#detailed-design)
  - [One description of a VM](#one-description-of-a-vm)
  - [Threads: a control thread and a VM](#threads-a-control-thread-and-a-vm)
  - [The control socket](#the-control-socket)
  - [Requests and states](#requests-and-states)
  - [One-shot and reusable](#one-shot-and-reusable)
  - [Taking a VM apart without exiting](#taking-a-vm-apart-without-exiting)
  - [The console of an unattended VM](#the-console-of-an-unattended-vm)
  - [The guest's address](#the-guests-address)
- [API / Interface Changes](#api--interface-changes)
- [Data Model](#data-model)
- [Testing Strategy](#testing-strategy)
- [Migration / Rollout Plan](#migration--rollout-plan)
- [Open Questions](#open-questions)
  - [1. The definition's format](#1-the-definitions-format)
  - [2. The socket's protocol](#2-the-sockets-protocol)
  - [3. Where the client lives](#3-where-the-client-lives)
  - [4. The unattended console](#4-the-unattended-console)
  - [5. Pause and resume in the first version](#5-pause-and-resume-in-the-first-version)
  - [6. What a guest's reset means in one-shot mode](#6-what-a-guests-reset-means-in-one-shot-mode)
  - [7. How --config and flags combine](#7-how---config-and-flags-combine)
  - [8. Whether ADR-0011 is accepted first](#8-whether-adr-0011-is-accepted-first)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:overview:start-->
## Overview

Today a naos VM is a command line, and once it is running nothing can be
asked of it. This design gives each VMM process two things: a **definition
file** that says what VM to run, and a **control socket** on which the
running VMM answers requests about its one VM. It also makes the VM a thing
that can be taken apart and built again inside a process that keeps
running, which is what the reusable rule of [[0011-one-process-per-vm]]
needs.

It succeeds when a VM started from a file with no terminal can be asked
what state it is in, paused, resumed and stopped over its socket, and when
a reusable VMM can reboot its guest and be given a second VM without the
process ending.

This is the layer a later manager is built on. The manager is not part of
it.

<!--docz:overview:end-->

## Goals and Non-Goals

<!--docz:goals:start-->
### Goals

- One description of a VM, reached two ways: from the command line's
  flags, as now, and from a file.
- A Unix socket per VMM, with requests to inspect, pause, resume and stop
  the VM.
- The two rules of [[0011-one-process-per-vm]]: one-shot by default,
  enforced by the VMM, and reusable by choice.
- In a reusable VMM: reboot the guest in place, delete the VM, and create
  another, with nothing of the first left behind.
- A VM that runs with no terminal: its console goes somewhere, and naos
  does not touch the terminal's mode.
- A guest address that is part of the definition, so that two guests with
  network cards can run at once.
- Everything that works now keeps working with the same flags.

<!--docz:goals:end-->

<!--docz:non-goals:start-->
### Non-Goals

- **The manager.** Nothing here knows about a second VM, makes a tap, or
  chooses an address. See [[0011-one-process-per-vm]], point 4.
- **Snapshot, restore and migration.** The reusable rule makes room for
  them. They are not designed here.
- **Hotplug.** A VM's devices are fixed when it is created.
- **Access over a network.** The socket is a Unix socket with file
  permissions. There are no users, tokens or TLS.
- **A stable API.** The requests may change until something outside this
  repository depends on them.
- **Metrics.** [[0008-observability-and-metrics-via-rondo]] follows this.
- **The jailer.** [[0010-guest-isolation-jailer]].

<!--docz:non-goals:end-->

<!--docz:background:start-->
## Background

`main.rs` parses the flags into `Args`, builds the devices, calls
`Vmm::new`, then `Vmm::run`, and returns. `Vmm::run` takes `self`: "a VM
runs once". It starts an event-loop thread (stdin, Ctrl-a x, the virtio
queues) and a vCPU thread, and the calling thread does nothing but wait for
both in `supervise`. The terminal is put into raw mode for the length of
the run. A guest that resets or halts for good ends the vCPU thread, which
ends the event loop, and the process exits 0.

Three facts about that shape matter here:

- **The main thread is idle while the VM runs.** There is already a thread
  with nothing to do but wait, which is where control belongs.
- **Exit is the only teardown.** Guest memory, the KVM VM, the tap, the
  disk and the `io_uring` are given back by the process ending. Nothing
  has been checked for what it leaves behind otherwise.
- **The guest's address is a constant** (`IP_ON_TAP` in `main.rs`), and
  the console is always the terminal.

What Firecracker and Cloud Hypervisor do is recorded in
[[0011-one-process-per-vm]]. Both use HTTP on a Unix socket with JSON
bodies, and both accept a JSON file in place of the calls that define a VM.
Cloud Hypervisor turns its command line, its file and its API into the same
internal requests; this design copies that. For a guest with no terminal,
Firecracker can send serial output to a file or a named pipe
(`serial_out_path`), and Cloud Hypervisor's serial port has several modes,
a file among them.

<!--docz:background:end-->

<!--docz:detailed-design:start-->
## Detailed Design

### One description of a VM

A `VmConfig` holds everything that defines a VM: kernel, initramfs, command
line, memory, the disk and how it is served, the network card, and the
console. It is plain data, and it can be read from a file and written back.

The flags become one way to make a `VmConfig`, and the file another:

```mermaid
flowchart LR
    flags["Command-line flags"] --> config["VmConfig"]
    file["Definition file<br/>(--config)"] --> config
    create["create request<br/>(control socket)"] --> config
    config --> new["Vm::new"]
    new --> vm["A VM"]
```

`--config <FILE>` reads the definition. A flag given with it overrides the
file's value (open question 7). The rules the flags enforce now (a MAC needs a tap; the
disk's parameters go in front of the command line) move from `Args` to
`VmConfig`, so that they hold whichever way the definition arrived.

### Threads: a control thread and a VM

```mermaid
flowchart TB
    subgraph process["naos VMM process"]
        control["Control thread (main)<br/>owns the socket and the VM's life"]
        subgraph vm["VM, while there is one"]
            vcpu["vCPU thread<br/>KVM_RUN"]
            loop["Event-loop thread<br/>devices and console"]
        end
    end
    client["Client<br/>(naos-linux ctl)"] -- "Unix socket" --> control
    control -- "create, destroy" --> vm
    control -- "stop flag, pause flag,<br/>kick signal" --> vcpu
    vcpu -- "stopped (eventfd)" --> control
    vcpu -- "exit eventfd" --> loop
```

The control thread replaces `supervise`'s wait. It runs a small epoll loop
of its own over three things: the socket's listener, the connections on it,
and an eventfd that the VM writes when it stops. It is the only thread that
creates or destroys a VM, so those never race with each other.

Requests that touch a running guest (pause, resume, stop) use what exists:
the stop flag and the signal that kicks the vCPU thread out of `KVM_RUN`.
Pausing adds a second flag, checked in the same place, on which the vCPU
thread waits instead of returning.

The VM's own event loop stays separate from the control loop. A slow disk
request cannot delay an answer on the socket, and a VM's subscribers all go
away together when it does.

### The control socket

`--api-socket <PATH>` makes a Unix stream socket at that path. Without the
flag there is no socket and naos behaves as it does today.

- The file is created with mode `0600`. Who may control the VM is who may
  open the file.
- naos refuses to start if the path exists and something is listening on
  it, and replaces it if nothing is. It removes the file on exit.
- Several clients may connect. Requests are handled one at a time, in the
  order they arrive.

The protocol is one JSON object per line in each direction (open
question 2):

```mermaid
sequenceDiagram
    participant C as Client
    participant T as Control thread
    participant V as vCPU thread
    C->>T: {"request": "info"}
    T-->>C: {"ok": {"state": "running", "config": {...}}}
    C->>T: {"request": "pause"}
    T->>V: set pause flag, kick
    V-->>T: parked
    T-->>C: {"ok": null}
    C->>T: {"request": "start"}
    T-->>C: {"error": "the VM is already running"}
```

> **Added on 2026-12-29, for the manager (DESIGN-0007, IMPL-0007 Phase
> 2).** The protocol gained one request and three fields. Nothing it had
> was changed, and a client written before them is not wrong about
> anything.
>
> - `watch` is answered as `info` is, and then again, with a line of the
>   same shape, at every change of what `info` says, for as long as the
>   connection is open. It is the one request that is answered more than
>   once, so a connection that has sent it may send nothing more. A
>   watcher that does not read is dropped when its socket's buffer is
>   full. The API thread serves watchers, as it answers `info`: the
>   control thread leaves each change for it and waits for nobody.
> - `info` says who is answering, after what it says of the VM: `id`,
>   which is the text naos was started with as `--id` and is absent
>   without it, `pid`, and `protocol`, an integer that is `1`. The number
>   goes up when a client written for the one before would be wrong about
>   what a VMM says or does. A request or a field that is only new, like
>   these, does not raise it.

### Requests and states

```mermaid
stateDiagram-v2
    [*] --> Empty: started with only a socket
    [*] --> Running: started with a definition
    Empty --> Created: create
    Deleted --> Created: create
    Created --> Running: start
    Running --> Paused: pause
    Paused --> Running: resume
    Running --> Stopped: stop, or the guest stops
    Paused --> Stopped: stop
    Running --> Running: reboot (reusable)
    Created --> Deleted: delete (reusable)
    Stopped --> Deleted: delete (reusable)
    Stopped --> [*]: one-shot exits
    Empty --> [*]: shutdown
    Stopped --> [*]: shutdown
```

> **Changed on 2026-12-24, while Phase 4 was built**, at the author's
> direction. The four requests that act on a VM are named for what they
> do, and each has a state for while it is under way and a state for when
> it is done:
>
> | Request | Under way | Done |
> | --- | --- | --- |
> | `create` | `creating` | `created` |
> | `start` (was `boot`) | `starting` | `running` |
> | `stop` | `stopping` | `stopped` |
> | `delete` | `deleting` | `deleted` |
>
> - `delete` is allowed on a created VM as well as a stopped one. Without
>   that, a reusable VMM given a definition that could not be started had
>   no way on but to end.
> - `deleted` is a state: no VM, and there was one. `empty` is kept for a
>   VMM that has never had one. Both take `create`.
> - `info` gains a `status`, `none` or `error`, and the error's text. A VM
>   that could not be started is `created` with status `error`. The status
>   returns to `none` when something asked of the VM succeeds.
> - `info` is answered by the API thread from what the control thread last
>   reported, and not by the control thread. The control thread does one
>   thing at a time, so that is the only way the states under way can be
>   seen. Every other request still waits its turn. The API thread does
>   not wait for the control thread's answers, or it could not answer
>   `info` during the requests that have a state under way.
> - `pause` and `resume` have no state of their own under way, and
>   `reboot` shows as `stopping` and then `starting`.

| Request | Does | Allowed when |
| --- | --- | --- |
| `info` | State and the VM's definition | always |
| `pause` | Stop the vCPU where it is | running |
| `resume` | Let it go on | paused |
| `stop` | End the VM, as Ctrl-a x does | running, paused |
| `create` | Give the VMM a definition | empty, deleted |
| `start` | Start the created VM | created |
| `reboot` | Stop the guest and start it from its definition | reusable; running, paused |
| `delete` | Forget the VM | reusable; created, stopped |
| `shutdown` | End the process, stopping the VM first | always |

A request made in the wrong state is an error and changes nothing.

`stop` is not a request to the guest. naos has no way to ask a guest to
shut down (no ACPI), so `stop` is the pulled plug. A clean stop is the
guest's own `reboot -f` or `poweroff -f`.

### One-shot and reusable

A VMM is one-shot unless it is started with `--reusable`. The rule belongs
to the process and not to the definition: a definition can be replaced, and
the rule is about what replacing is allowed.

| | One-shot | Reusable |
| --- | --- | --- |
| Started with a definition | boots it | boots it |
| Started with only a socket | waits, empty, for one `create` | waits, empty |
| The guest stops | process exits | VM is stopped; process stays |
| A thread of the VM fails | process exits with the error | VM is stopped, status `error`; process stays |
| The guest resets itself | process exits (open question 6) | guest boots again |
| A second `create` | refused | allowed after `delete` |
| `reboot`, `delete` | refused | allowed |

A one-shot VMM counts the VMs it has been given. The count is checked in
the one function that creates a VM, so that no request added later can get
round it.

### Taking a VM apart without exiting

This is the part with no code behind it today, and the most work.

`Vm::run` stops consuming the VM. Stopping a VM joins both threads, as now,
and then drops what the VM owned: the device backends (the tap's and the
disk's descriptors, the `io_uring` and its worker), the KVM registrations
of the eventfds, the vCPU and VM descriptors, and the guest's memory. A
reboot is a stop followed by a `Vm::new` from the same `VmConfig`: new
memory, a newly loaded kernel, new devices. Nothing is reset in place.

Two things make it checkable:

- **Everything a VM owns is owned by `Vm`.** Dropping it is the teardown.
  There is no separate list of things to close that could fall behind.
- **A test counts.** Open descriptors, threads and mapped memory are read
  from `/proc/self` before a VM and after it is gone, and must match.

What does not belong to the VM, and so survives it: the control socket, the
terminal's saved mode, and the process's signal handlers.

### The console of an unattended VM

`console` in the definition says where the serial port goes:

| Console | Output | Input | Terminal |
| --- | --- | --- | --- |
| `stdio` (default) | the terminal | reaches the guest; Ctrl-a x stops it | raw mode for the run |
| `file`, with a path | appended to the file | none | untouched |

With `file`, naos can run from a service manager or in the background.
Getting into such a guest is by SSH.

### The guest's address

`IP_ON_TAP` becomes part of the network card's definition: the guest's
address with its prefix length, and the gateway. naos builds the `ip=`
parameter from them. `--tap` alone keeps today's `10.0.15.2/30` by way of
`10.0.15.1`, so nothing that works now changes.

`scripts/naos-net.sh` learns to make a tap with a given name and address,
so that a second guest can have its own. Choosing the names and addresses
stays with whoever runs it.

<!--docz:detailed-design:end-->

<!--docz:api-changes:start-->
## API / Interface Changes

New flags:

```text
--config <FILE>        read the VM's definition from a file
--api-socket <PATH>    answer requests on a Unix socket
--reusable             keep running when the guest stops
--console <stdio|file:PATH>
--ip <ADDRESS/PREFIX>  the guest's address (requires --tap)
--gateway <ADDRESS>    the guest's gateway (requires --tap)
```

`--kernel` stops being required: a VMM may start with only `--api-socket`.
Starting with neither a definition nor a socket is an error.

A client, so that nobody has to write JSON to a socket by hand:

```text
naos-linux ctl --api-socket <PATH> info|pause|resume|stop|start|reboot|delete|shutdown
naos-linux ctl --api-socket <PATH> create <FILE>
```

Exit status: 0 when the guest stopped or `shutdown` was asked for, non-zero
on an error, as now.

<!--docz:api-changes:end-->

<!--docz:data-model:start-->
## Data Model

```rust
struct VmConfig {
    kernel: PathBuf,
    initramfs: Option<PathBuf>,
    cmdline: Option<String>,
    memory_mib: u64,
    drive: Option<DriveConfig>,
    net: Option<NetConfig>,
    console: ConsoleConfig,
}

struct DriveConfig { path: PathBuf, engine: EngineKind, cache: CacheMode }

struct NetConfig {
    tap: String,
    mac: Option<Mac>,
    address: Ipv4Addr,  // 10.0.15.2 unless given
    prefix: u8,         // 30 unless given
    gateway: Ipv4Addr,  // 10.0.15.1 unless given
}

enum ConsoleConfig { Stdio, File(PathBuf) }

enum VmState {
    Empty,
    Creating, Created,
    Starting, Running, Paused,
    Stopping, Stopped,
    Deleting, Deleted,
}
```

The same definition as a file:

```json
{
  "kernel": "testdata/vmlinux",
  "memory_mib": 256,
  "drive": { "path": "testdata/rootfs.ext4" },
  "net": { "tap": "naos-tap0", "address": "10.0.15.2/30", "gateway": "10.0.15.1" },
  "console": { "file": "/var/log/naos/web.log" }
}
```

A field the file does not name takes the default its flag has now. A field
naos does not know is an error, so that a misspelt name is not silently
ignored.

New dependencies: `serde` and `serde_json`. They are the first that are not
about virtualization or the command line, and both the file and the socket
need them.

<!--docz:data-model:end-->

<!--docz:testing:start-->
## Testing Strategy

- **Unit: the definition.** Flags and a file that say the same thing give
  equal `VmConfig`s. Every rule the flags enforce now is tested against a
  file too. Unknown fields, missing files and bad values are errors that
  name the field.
- **Unit: the state machine.** Every request in every state, as a table:
  allowed or refused, and the state afterwards. One-shot refuses a second
  `create`, `reboot` and `delete`.
- **Unit: the protocol.** Requests cut in the middle, lines that are not
  JSON, a line of many megabytes, a client that goes away half-way, and two
  clients at once.
- **Guest: the socket.** Start from a file with a file console. `info`
  says running. `pause`: the guest's clock, read over SSH before and
  after, shows the gap; `resume`: it goes on. `stop`: naos exits 0 and
  removes its socket.
- **Guest: reusable.** The guest writes a file to its disk and runs
  `reboot`: the VM comes back in the same process and the file is there.
  `reboot` from the socket does the same. `delete` then `create` with a
  different definition boots the second VM.
- **Leaks.** Descriptors, threads and mapped memory in `/proc/self` after
  twenty reboots equal those after one.
- **The terminal.** With a file console the terminal's settings are never
  changed, checked on a pty as the console tests do now.
- **Two guests.** Two VMMs on two taps with two addresses, each reached by
  SSH while the other runs.
- **Deliberate breakages**, each caught by a test, as for the devices.

<!--docz:testing:end-->

<!--docz:rollout:start-->
## Migration / Rollout Plan

Four phases, each a pull request, each leaving `just ci` green and every
existing flag working.

1. **`VmConfig`.** The flags build it and `Vm::new` takes it. `--config`.
   The guest's address and the console's destination become fields. No
   socket yet. Two guests at once works after this phase.
2. **The control thread and the socket**, one-shot only: `info`, `pause`,
   `resume`, `stop`, `shutdown`, and the `ctl` client.
3. **Teardown.** `Vm` can be dropped and built again in one process. The
   leak test. Nothing a user can see changes.
4. **Reusable.** `--reusable`, `create`, `start`, `reboot`, `delete`,
   starting empty, and a guest's reset that boots it again.

Phase 3 is the one whose size is least known. If it turns out that some
resource cannot be given back cleanly, phases 1 and 2 still stand, and
[[0011-one-process-per-vm]] would need to say that the reusable rule
waits.

<!--docz:rollout:end-->

<!--docz:open-questions:start-->
## Open Questions

Each question has lettered options. **a** is the recommendation, the
others are alternatives, and **other** is for an answer not listed.
All eight were decided on 2026-12-24, each with option a.

### 1. The definition's format

JSON is what the socket would speak, so one format and one dependency
serve both, and it is what Firecracker and Cloud Hypervisor use. TOML is
kinder to write by hand and allows comments.

- **a.** JSON. The file is mostly written by a manager later, and one
  format is less to learn.
- **b.** TOML for the file, JSON on the socket. Two formats and a second
  dependency (`toml`).
- **c.** Both accepted for the file, chosen by its extension.
- **other:**

**Decision:** a, on 2026-12-24. JSON, for the file and the socket.

### 2. The socket's protocol

Both reference VMMs use HTTP with JSON bodies, through `micro_http`, which
they take from its git repository and not from crates.io.

- **a.** One JSON object per line. Needs only the JSON parser. `curl` does
  not work; the `ctl` client replaces it. HTTP can be put in front of the
  same requests later.
- **b.** HTTP with JSON bodies, depending on `micro_http` from git. `curl
  --unix-socket` works. A git dependency is new for naos.
- **c.** HTTP with JSON bodies, with a small parser of our own. No new
  dependency, several hundred lines for a protocol whose features go
  unused.
- **other:**

**Decision:** a, on 2026-12-24. One JSON object per line.

### 3. Where the client lives

- **a.** A `ctl` subcommand of `naos-linux`. One binary to build and
  install. It moves to a crate of its own when the manager is built.
- **b.** A second binary in this crate, as Cloud Hypervisor has
  `ch-remote`.
- **c.** No client. Document the protocol and use `socat` or `nc`.
- **other:**

**Decision:** a, on 2026-12-24. A `ctl` subcommand of `naos-linux`.

### 4. The unattended console

- **a.** A file only, for now. An attachable console is real work (what
  happens to output with nobody attached, and with two) and is better
  designed when it is missed.
- **b.** A file, and also a Unix socket that a terminal can attach to and
  detach from. Gives an interactive console on a background VM, which SSH
  cannot give when the guest's network is what broke.
- **c.** A pty that naos opens and names, as QEMU and Cloud Hypervisor can.
- **other:**

**Decision:** a, on 2026-12-24. A file only, for now.

### 5. Pause and resume in the first version

They are the smallest requests that change a running guest, and snapshots
will need them. They are not needed to run VMs on a homelab.

- **a.** Include them. They prove the control thread can reach the vCPU
  thread safely, which every later request depends on.
- **b.** Leave them out until snapshots are designed. Phase 2 is then
  `info`, `stop` and `shutdown` only.
- **other:**

**Decision:** a, on 2026-12-24. Include pause and resume in the first version.

### 6. What a guest's reset means in one-shot mode

Today a guest's `reboot` ends naos, because naos cannot reboot it. Once it
can, a one-shot VMM has a choice.

- **a.** Exit, as now. One-shot then means exactly what it does today, the
  process never holds a second set of guest state, and the tests that end
  a guest with `reboot -f` keep their meaning. Booting again is what
  `--reusable` is for.
- **b.** Boot the guest again in the same process. It is the same
  definition, and the user asked for a reboot. Weakens "never reused".
- **c.** Exit with a status that says "the guest asked to reboot", so that
  whoever started it can start a fresh process.
- **other:**

**Decision:** a, on 2026-12-24. A one-shot VMM exits when its guest resets, as now.

### 7. How `--config` and flags combine

- **a.** A flag overrides the file's value. Useful for trying a variation
  of a saved definition.
- **b.** `--config` excludes every flag that defines a VM. One source of
  truth, nothing to explain about precedence.
- **other:**

**Decision:** a, on 2026-12-24. A flag overrides the file's value.

### 8. Whether ADR-0011 is accepted first

This design implements [[0011-one-process-per-vm]], which was Proposed
when the question was asked.

- **a.** Accept ADR-0011 before implementation starts, and mark
  [[0007-management-and-control-api]] as answered in part by this design.
- **b.** Implement phases 1 and 2, which do not depend on the reusable
  rule, and decide after.
- **other:**

**Decision:** a, on 2026-12-24. ADR-0011 was accepted on 2026-12-24, before implementation.

<!--docz:open-questions:end-->

<!--docz:references:start-->
## References

- [[0011-one-process-per-vm]]: the decision this implements
- [[0007-management-and-control-api]]: the need this answers
- [[0001-event-loop-and-concurrency-model]]: the threads this adds to
- [[0002-interactive-serial-console]]: the console this gives a second
  destination
- [[0005-guest-networking-and-ssh]]: the address this makes configurable
- Firecracker `docs/getting-started.md` (`--config-file`, `--no-api`) and
  Cloud Hypervisor `docs/api.md`

<!--docz:references:end-->
