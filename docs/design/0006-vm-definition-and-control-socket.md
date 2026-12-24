---
id: DESIGN-0006
title: "VM definition and control socket"
status: Draft
author: Donald Gifford
created: 2026-12-24
---
<!-- markdownlint-disable-file MD025 MD041 -->

# DESIGN 0006: VM definition and control socket

**Status:** Draft
**Author:** Donald Gifford
**Date:** 2026-12-24

<!--toc:start-->
- [Overview](#overview)
- [Goals and Non-Goals](#goals-and-non-goals)
  - [Goals](#goals)
  - [Non-Goals](#non-goals)
- [Background](#background)
- [Detailed Design](#detailed-design)
  - [One description of a VM](#one-description-of-a-vm)
  - [Three threads become a control thread and a VM](#three-threads-become-a-control-thread-and-a-vm)
  - [The control socket](#the-control-socket)
  - [Requests](#requests)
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
- [References](#references)
<!--toc:end-->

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

## Goals and Non-Goals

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
internal requests; this design copies that.

## Detailed Design

### One description of a VM

A `VmConfig` holds everything that defines a VM: kernel, initramfs, command
line, memory, the disk and how it is served, the network card, and the
console. It is plain data, and it can be read from a file and written back.

The flags become one way to make a `VmConfig`, and the file another:

```text
flags ──┐
        ├──> VmConfig ──> Vm::new ──> a VM
file  ──┘
```

`--config <FILE>` reads the definition. A flag given with it overrides the
file's value. The rules the flags enforce now (a MAC needs a tap; the
disk's parameters go in front of the command line) move from `Args` to
`VmConfig`, so that they hold whichever way the definition arrived.

### Three threads become a control thread and a VM

```text
process
├── control thread (main)     owns the socket and the VM's life
└── VM, while there is one
    ├── vCPU thread           unchanged
    └── event-loop thread     devices and console, unchanged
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

The protocol is **one JSON object per line** in each direction:

```text
> {"request": "info"}
< {"ok": {"state": "running", "config": { ... }}}
> {"request": "pause"}
< {"ok": null}
> {"request": "boot"}
< {"error": "the VM is already running"}
```

See [open question 2](#2-the-sockets-protocol) for why this and not HTTP.

### Requests

| Request | Does | Allowed when |
| --- | --- | --- |
| `info` | State and the VM's definition | always |
| `pause` | Stop the vCPU where it is | running |
| `resume` | Let it go on | paused |
| `stop` | End the VM, as Ctrl-a x does | running, paused |
| `create` | Give the VMM a definition | no VM (see below) |
| `boot` | Start the created VM | created |
| `reboot` | Stop the guest and start it from its definition | reusable; running, paused |
| `delete` | Forget the stopped VM | reusable; stopped |
| `shutdown` | End the process | always |

The states are `empty`, `created`, `running`, `paused` and `stopped`. A
request made in the wrong state is an error and changes nothing.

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
| Started with only a socket | waits, `empty`, for one `create` | waits, `empty` |
| The guest stops | process exits | VM is `stopped`; process stays |
| The guest resets itself | process exits | guest boots again |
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

- `"stdio"`, the default: as now. The terminal goes into raw mode, input
  reaches the guest, Ctrl-a x stops it.
- `"file"`, with a path: output is appended to the file. The guest gets no
  input, and naos does not touch the terminal.

With `"file"`, naos can run from a service manager or in the background.
Getting into such a guest is by SSH.

### The guest's address

`IP_ON_TAP` becomes part of the network card's definition: the guest's
address with its prefix length, and the gateway. naos builds the `ip=`
parameter from them. `--tap` alone keeps today's `10.0.15.2/30` by way of
`10.0.15.1`, so nothing that works now changes.

`scripts/naos-net.sh` learns to make a tap with a given name and address,
so that a second guest can have its own. Choosing the names and addresses
stays with whoever runs it.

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
naos-linux ctl --api-socket <PATH> info|pause|resume|stop|boot|reboot|delete|shutdown
naos-linux ctl --api-socket <PATH> create <FILE>
```

Exit status: 0 when the guest stopped or `shutdown` was asked for, non-zero
on an error, as now.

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

enum VmState { Empty, Created, Running, Paused, Stopped }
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
4. **Reusable.** `--reusable`, `create`, `boot`, `reboot`, `delete`,
   starting empty, and a guest's reset that boots it again.

Phase 3 is the one whose size is least known. If it turns out that some
resource cannot be given back cleanly, phases 1 and 2 still stand, and
[[0011-one-process-per-vm]] would need to say that the reusable rule
waits.

## Open Questions

Each has a recommendation. None is decided.

### 1. The definition's format

JSON or TOML. JSON is what the socket speaks, so one format and one
dependency serve both, and it is what Firecracker and Cloud Hypervisor
use. TOML is kinder to write by hand and allows comments, at the cost of a
second format and a second dependency.

**Recommendation: JSON.** The file is mostly written by a manager later,
and one format is less to learn.

### 2. The socket's protocol

HTTP with JSON bodies, as both reference VMMs do, or one JSON object per
line.

HTTP means `curl --unix-socket` works, and tools and people already know
it. It also means an HTTP parser: either a dependency (the one both
projects use, `micro_http`, is taken from its git repository and not
from crates.io) or
several hundred lines of our own for a protocol whose features go unused.
Lines of JSON need nothing but the JSON parser, and the `ctl` client
replaces `curl`.

**Recommendation: lines of JSON.** If something outside naos ever needs to
talk to the socket, HTTP can be put in front of the same requests.

### 3. Where the client lives

A `ctl` subcommand of `naos-linux`, or a second binary (Cloud Hypervisor
has `ch-remote`).

**Recommendation: a subcommand.** One binary to build and install. It
becomes a crate of its own when the manager is built.

### 4. The unattended console

A file only, or also a Unix socket that a terminal can attach to and
detach from. The socket gives an interactive console on a background VM,
which SSH cannot give when the guest's network is what broke.

**Recommendation: a file only, for now.** The attachable console is real
work (what happens to output with nobody attached, and with two) and is
better designed when it is missed.

### 5. Pause and resume in the first version

They are the smallest requests that change a running guest, and snapshots
will need them. They are also not needed to run VMs on a homelab.

**Recommendation: include them.** They prove the control thread can reach
the vCPU thread safely, which every later request depends on, and they are
small.

### 6. What a guest's reset means in one-shot mode

Today a guest's `reboot` ends naos, because naos cannot reboot it. Once it
can, a one-shot VMM could either still exit (the rule is one VM, and a
reboot builds a new one) or boot the guest again (it is the same
definition, and the user asked for a reboot).

**Recommendation: exit, as now.** One-shot then means exactly what it does
today, the process never holds a second set of guest state, and the tests
that end a guest with `reboot -f` keep their meaning. Booting again is
what `--reusable` is for.

## References

- [[0011-one-process-per-vm]]: the decision this implements
- [[0007-management-and-control-api]]: the need this answers
- [[0001-event-loop-and-concurrency-model]]: the threads this adds to
- [[0002-interactive-serial-console]]: the console this gives a second
  destination
- [[0005-guest-networking-and-ssh]]: the address this makes configurable
- Firecracker `docs/getting-started.md` (`--config-file`, `--no-api`) and
  Cloud Hypervisor `docs/api.md`
