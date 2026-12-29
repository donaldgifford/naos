---
id: DESIGN-0007
title: "naos manager"
status: Implemented
author: Donald Gifford
created: 2026-12-26
---

<!-- markdownlint-disable-file MD025 MD041 -->

# DESIGN-0007: naos manager

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Overview](#overview)
- [Goals and Non-Goals](#goals-and-non-goals)
  - [Goals](#goals)
  - [Non-Goals](#non-goals)
- [Background](#background)
  - [What exists](#what-exists)
  - [What others do](#what-others-do)
  - [The API's style](#the-apis-style)
- [Detailed Design](#detailed-design)
  - [The pieces](#the-pieces)
  - [A VM, to the manager](#a-vm-to-the-manager)
  - [States](#states)
  - [Starting a VMM so that it outlives the manager](#starting-a-vmm-so-that-it-outlives-the-manager)
  - [Finding VMMs again](#finding-vmms-again)
  - [Watching a VMM](#watching-a-vmm)
  - [Stopping](#stopping)
  - [Networks](#networks)
  - [The console](#the-console)
  - [Privilege](#privilege)
  - [Inside the manager](#inside-the-manager)
  - [What changes in the VMM](#what-changes-in-the-vmm)
  - [Room for a cluster](#room-for-a-cluster)
- [API / Interface Changes](#api--interface-changes)
  - [The API](#the-api)
  - [The command line](#the-command-line)
  - [The manager's own configuration](#the-managers-own-configuration)
- [Data Model](#data-model)
- [Testing Strategy](#testing-strategy)
- [Migration / Rollout Plan](#migration--rollout-plan)
  - [As built](#as-built)
- [Open Questions](#open-questions)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:overview:start-->
## Overview

The naos manager is a daemon that runs many VMs on one Linux host. It
starts a VMM process (`naos-linux`) for each VM, gives each its definition,
tap, address and console file, knows what is running, and offers an API
in HTTP and JSON that a command-line client uses. It is layer 2 of
[[0007-management-and-control-api]].

naos has three layers, and this is the middle one:

| Layer | What | Speaks |
| --- | --- | --- |
| 1 | `naos-linux`, one process for each VM | JSON lines on its own Unix socket (built) |
| 2 | `naosd`, one for each host (this design) | HTTP and JSON |
| 3 | Hosts joined together: the same `naosd`, configured to know others ([[0012-federated-hosts-before-a-replicated-cluster]]) | The same API, showing every host |

A host runs the same way alone as it does joined to others. Things built
on the API (a service that scales groups of VMs, a web interface) are
separate programs and clients of it.

The property that shapes it: a VM does not depend on the manager. The
manager can stop, crash or be upgraded, and the VMMs and their guests keep
running. When it starts again it finds them.

<!--docz:overview:end-->

## Goals and Non-Goals

<!--docz:goals:start-->
### Goals

- Create, start, stop, reboot, pause, resume, delete, list and inspect VMs
  on one host, by name, through one API.
- A VM survives the manager. Stopping, killing or upgrading the manager
  leaves every VMM running, and the manager adopts them when it returns.
- The manager holds no VM: no guest memory, no KVM descriptor. A fault in
  it cannot corrupt a guest.
- The VMM does not need the manager. `naos-linux` stays a program of its
  own that runs and controls one VM by itself, as Firecracker and Cloud
  Hypervisor do, and the manager is a separate binary built on top of it.
  Decided on 2026-12-27, after one binary with several roles was
  considered.
- Several VMs with network cards run at once without anyone choosing tap
  names or addresses by hand.
- The API's types are written once, in Rust. An OpenAPI document is
  generated from them, and clients in other languages are generated from
  the document.
- A person can still see and repair the manager's state with `ls`, `cat`
  and `rm`.

<!--docz:goals:end-->

<!--docz:non-goals:start-->
### Non-Goals

- **More than one host.** No joining, no scheduling, no migration. That is
  [[0012-federated-hosts-before-a-replicated-cluster]] and a design of its
  own. What this design must leave room for is in "Room for a cluster".
- **Services built on the API, and a web interface.** They come later and
  are clients of this API.
- **The TCP listener.** The first version listens on a Unix socket. The
  port, its token and TLS are a later step (open question 14).
- **Generating SDKs.** The OpenAPI document is produced and kept in the
  repository. Go and TypeScript clients are generated from it when there
  is something to use them.
- **Managing images.** A kernel, an initramfs and a disk are paths that the
  client gives. The manager does not build, copy, snapshot or fetch them.
- **Making bridges, routes or NAT.** The manager makes taps and hands out
  addresses on a network the host already has (open question 10).
- **Confining a VMM.** That is the jailer ([[0010-guest-isolation-jailer]]).
  The manager is what will start a VMM inside it, and this design leaves
  the place for that.
- **Metrics.** [[0008-observability-and-metrics-via-rondo]] is its own
  work. The manager is where they will be shown.
- **macOS.** The manager is for Linux and `naos-linux` first.
- **An interactive console through the API.** A managed VM's console is a
  file, which has no input. Getting in is SSH.
- **Asking a guest to shut down.** naos has no ACPI, so `stop` is the
  pulled plug, as it is on the VMM's socket.
- **Restart policies.** What happens to a VM whose VMM died is reported,
  not acted on (open question 12).

<!--docz:non-goals:end-->

<!--docz:background:start-->
## Background

### What exists

DESIGN-0006 is built (IMPL-0006). One `naos-linux` process holds at most
one VM and:

- is defined by a JSON file (`--config`) or flags, with the same
  `VmConfig` behind both;
- takes requests on a Unix socket (`--api-socket`), one JSON object per
  line: `info`, `create`, `start`, `stop`, `delete`, `pause`, `resume`,
  `reboot`, `shutdown`;
- reports a state (`created`, `starting`, `running`, `paused`, `stopping`,
  `stopped`, `deleted`, and so on) and a status (`none` or `error` with the
  reason), and answers `info` at once even while it is busy;
- ends in good order on `SIGTERM`, and is killed by a second one if it
  cannot;
- under `--reusable` outlives its VM: a guest that resets is started again
  in the same process, one that halts leaves a stopped VM;
- can put the guest's console in a file (`--console file:<path>`);
- attaches to a tap that already exists and belongs to its user. Making
  the tap needs privilege and is done by `scripts/naos-net.sh` today, one
  `/30` network for each tap.

What it does not do, and the manager needs: `info` names no VM and carries
no protocol version, and nothing tells a client that a guest has stopped
except asking.

[[0007-management-and-control-api]] recorded, on 2026-12-24, where the
author stands. None of it is final, since that record is still Proposed:
the manager is in Rust, its API is ConnectRPC, it talks to a VMM over the
line protocol, and VMMs are started as processes that do not depend on it
and are found again through their sockets. On 2026-12-27 the API's style
was changed to HTTP and JSON (below).

### What others do

Read on 2026-12-26. How each keeps a VMM alive when its manager goes, and
finds it again:

| Project | How the VMM is detached | State kept | Finding it again |
| --- | --- | --- | --- |
| Firecracker's jailer | `--daemonize`: `setsid`, stdio to `/dev/null` | A directory for each VM id, a pid file, the API socket | Left to the caller |
| flintlock | `setsid` and nothing else | `<state>/<vmid>/` with pid, logs, config | Pid file, `kill(pid, 0)`, then the API socket |
| containerd shim v2, Kata, firecracker-containerd | A small shim process for each VM owns the VMM and outlives the daemon | A directory for each VM | Reconnect to the shim's socket; if that fails, clean up |
| libvirt | The daemon's unit has `KillMode=process`; each guest is in its own systemd scope | A status file and pid file for each guest | Pid alive and `/proc/<pid>/exe` is the expected binary, then reconnect to QEMU's monitor. If the monitor cannot be had, the guest is killed |
| Incus | Guests keep running when the daemon is signalled to stop | An SQLite database | Compares what it stored with what it finds |

What that teaches:

- **Nobody keeps VMs alive with anything clever.** A new session, a
  directory for each VM, and a socket to ask.
- **Under systemd, a daemon's children die with it by default.** A unit's
  `KillMode` is `control-group` unless it says otherwise. containerd,
  dockerd and libvirtd all ship `KillMode=process`.
- **A process that is not your child has no exit status for you.**
  `waitpid` does not work on it. Projects either put a small parent beside
  each workload (the shim), let systemd be the parent, or accept that a VMM
  which ended while the manager was away is only known to be gone.
- **A stored pid can be somebody else's by the time it is read.** libvirt
  checks the executable. flintlock checks nothing. The strongest check is
  the socket: a VMM that answers on the path made for one VM is that VM's.
- **State is files in a directory for each VM** wherever the daemon is the
  only writer. The cases for a database (podman, Incus) rest on several
  writers or on queries across objects.

### The API's style

Decided on 2026-12-27 (open question 18): HTTP and JSON, with the schema
in the Rust types.

ConnectRPC was the first choice and was looked at on 2026-12-26. Its
official Rust crate, `connectrpc` 0.10.0, serves and calls and passes the
conformance suite. Against it here: it is pre-1.0 with a breaking release
every month or two, its built-in listeners are TCP only, the build needs
`protoc` and a newer protobuf library (`buffa`), and a VM's definition,
which is already a `serde` type, would be written a second time as a
protobuf message and mapped by hand.

The other style was read from Oxide's control plane, as an example and
not as code to use. It has no protobuf. An API is Rust types and
functions, an OpenAPI document is generated from them and kept in the
repository, a check fails when the two disagree, and clients are
generated from the document.

For naos that means: one language, the definition types used as they
are, nothing but cargo in the build, an API that `curl` can call, and Go
or TypeScript clients from a generator when they are wanted. What is
given up is typed streaming. The two calls that follow something use
plain HTTP streaming instead.

<!--docz:background:end-->

<!--docz:detailed-design:start-->
## Detailed Design

### The pieces

```mermaid
flowchart TB
    cli["naos (CLI)"] -- "HTTP, JSON<br/>Unix socket" --> mgr
    later["other hosts, services, web UI<br/>(later)"] -. "HTTP, JSON<br/>TCP, with a token" .-> mgr
    subgraph host["one Linux host"]
        mgr["naosd (the manager)"]
        store[("state directory<br/>one directory per VM")]
        mgr --- store
        mgr -- "JSON lines<br/>vmm.sock" --> v1["naos-linux<br/>VM web"]
        mgr -- "JSON lines<br/>vmm.sock" --> v2["naos-linux<br/>VM db"]
        v1 --- t1["tap"]
        v2 --- t2["tap"]
        t1 --- br["bridge<br/>(made by the host)"]
        t2 --- br
    end
```

Three programs, two of them new:

- **`naosd`**, the manager. One process for the host. It owns the state
  directory, the taps, and the API socket.
- **`naos`**, the command-line client. It speaks only to `naosd`.
- **`naos-linux`**, the VMM, as it is today with two small additions
  (below). One process for each running VM. It never learns that a manager
  exists.

### A VM, to the manager

A VM has a **name**, which is what people and the API call it:
lower-case letters, digits and hyphens, forty characters at most, unique
on the host, and fixed (open question 15). The name is the directory its
state lives in and what every API call takes.

It also has an **id**, which the manager makes when the VM is created.
The id is given to the VMM and is how the manager knows a VMM is this
VM's (open question 6). It is shown, and nothing is asked for by it.

A client describes a VM with a **spec**: kernel, initramfs, command line,
memory, a disk, and whether it has a network card. The manager turns a
spec into the VMM's definition (`VmConfig`) by adding what a client should
not have to choose:

| In the definition | Where it comes from |
| --- | --- |
| kernel, initramfs, cmdline, memory, disk | The spec, with paths made absolute |
| `net.tap` | Made by the manager for this VM |
| `net.address`, `net.gateway` | Allocated from the host's network |
| `net.mac` | Derived from the name, or given in the spec |
| `console` | A file in the VM's directory |

### States

The manager's states are the VMM's, in the same words, with one
difference in meaning: to the manager a VM that is `created` or `stopped`
has **no process**. A VMM process exists from `starting` to `stopping`.

```mermaid
stateDiagram-v2
    [*] --> creating: create
    creating --> created
    created --> starting: start
    stopped --> starting: start
    starting --> running
    starting --> created: failed (status error)
    running --> paused: pause
    paused --> running: resume
    running --> running: reboot, or the guest resets
    running --> stopping: stop, or the guest halts
    paused --> stopping: stop
    stopping --> stopped
    created --> deleting: delete
    stopped --> deleting: delete
    deleting --> deleted
    deleted --> [*]
```

- **Status** goes with the state, as on the VMM's socket: `none`, or
  `error` with a message. A VM whose start failed is `created` with status
  `error`. A VM whose VMM vanished is `stopped` with status `error`.
- `stopped` can be started again. On the VMM's socket it cannot, but
  there a stopped VM still has a process. Here a start is always a new
  process, so nothing of the old run is left to get in the way.
- `deleted` is what a delete returns. A deleted VM is not listed.
- A call that the state does not allow is refused with the reason and
  changes nothing.

### Starting a VMM so that it outlives the manager

A start does this, in order:

```mermaid
sequenceDiagram
    participant C as naos (CLI)
    participant M as naosd
    participant S as state directory
    participant V as naos-linux
    C->>M: start web
    M->>S: state = starting
    M->>M: make the tap, attach it to the bridge
    M->>S: write definition.json
    M->>V: spawn in a new session
    Note over V: naos-linux --reusable --id ...<br/>--config definition.json<br/>--api-socket vmm.sock
    M->>V: connect to vmm.sock, info
    V-->>M: running
    M->>S: state = running
    M-->>C: the VM, running
```

- The VMM is started **with its definition and `--reusable`** (open
  question 4). It boots at once, with no conversation needed. A guest
  that resets is started again by the VMM itself, whether or not the
  manager is there.
- It is started in **a new session** (`setsid`), with stdin from
  `/dev/null`, stdout and stderr appended to a file in the VM's directory,
  and its working directory there. It holds no descriptor of the
  manager's.
- The manager's systemd unit says **`KillMode=process`**, so that stopping
  or restarting the unit signals `naosd` alone (open question 5).
- While the manager lives, the VMM is its child, so the manager reaps it
  and has its exit status. If the manager dies, the VMM is reparented to
  `init` and goes on.

If any step fails, what was made is taken away again (the tap, a process
that started and did not answer), and the VM is `created` or `stopped` as
it was, with status `error`.

### Finding VMMs again

When `naosd` starts it reads the state directory and settles each VM:

```mermaid
flowchart TD
    A["for each VM directory"] --> B{"vmm.sock answers info,<br/>and says this VM's id?"}
    B -- yes --> C["adopt: take the pid from info,<br/>open a pidfd, take the state from info"]
    B -- "answers with another id" --> X["leave it alone,<br/>status error: not this VM's VMM"]
    B -- "no answer" --> P{"pid file names a live process<br/>with the recorded start time?"}
    P -- yes --> Q["status error: the VMM is not answering.<br/>A stop can still signal it"]
    P -- no --> D{"recorded state<br/>had a process?"}
    D -- no --> E["created or stopped:<br/>nothing to do"]
    D -- yes --> F["the VMM is gone:<br/>stopped, status error,<br/>remove its tap, socket and pid file"]
```

- **A VMM is known by its id** (open question 6). Each VM has an id that
  the manager makes when the VM is created and never changes. The VMM is
  started with `--id` and says it, and its pid, in `info`. This is what
  Firecracker does.
- **A VMM is adopted when two things agree**: it answers on the socket in
  that VM's directory, which only the manager's user can enter, and the
  id it says is that VM's. The manager then opens a pidfd for the pid and
  uses only that to watch and to signal.
- **A pid file is for the VMM that does not answer.** The manager writes
  it when it starts a VMM: the pid, and the process's start time, which
  tells a process from a later one that was given the same number. It is
  used only to find a VMM whose socket is silent, so that it can be
  reported and signalled.
- **The runtime directory is on a tmpfs** (`/run`). After a host reboot it
  is empty, which says, correctly, that no VMM survived.

### Watching a VMM

Two things change without the manager asking, and it has to notice both.

- **The process ends.** The pidfd becomes readable. If the VMM is still
  the manager's child, its exit status is read and recorded. If it was
  adopted, it is only known to be gone. Either way the VM becomes
  `stopped`, with status `error` unless the manager had asked for the
  stop, and its tap is removed.
- **The guest halts, or the VM fails.** The process is still there, with
  a stopped VM in it. **The VMM tells the manager** (open question 7).
  The manager keeps one connection to each VMM on which it has sent
  `watch`. The VMM answers with what `info` would say, and then sends
  that again, one line each time the state or the status changes. On
  `stopped` the manager records the VMM's status and reason, sends
  `shutdown`, and the process ends.

  Nothing is asked on a timer. A VM that lives for five seconds has every
  one of its changes seen, which a question asked once a second cannot
  promise. If the connection is lost while the process lives, the manager
  connects again, and the first line it gets is the state as it now is,
  so nothing that happened in between is needed.

  This is for a VM's state, with its reason, as it changes. Numbers over
  time (CPU, I/O) are a different thing and go another way: a store
  inside the VMM that is read from its files
  ([[0008-observability-and-metrics-via-rondo]]). The two rest on the
  same idea, that the VMM records what happens as it happens and nobody
  has to catch it by asking.

### Stopping

A stop ends the process, in steps, each with a time limit:

1. `shutdown` on the socket. The VMM stops the VM and exits 0.
2. `SIGTERM` through the pidfd, if the socket did not answer.
3. A second `SIGTERM`, which naos-linux takes as "die where you stand".
4. `SIGKILL`.

Then the tap is removed and the runtime files are cleared.

**Stopping the manager stops no VM.** `SIGTERM` and `SIGINT` to `naosd`
close its API socket and end it, leaving every VMM as it is. Stopping
everything is a thing to ask for: `naos stop --all`. At host shutdown
systemd signals what is left in the unit's control group, and each VMM
ends in good order on its `SIGTERM`.

### Networks

The first version has one network, which the host makes and the manager
is told about (open question 10):

```toml
[network]
kind = "bridge"
bridge = "naos0"
subnet = "10.0.16.0/24"
gateway = "10.0.16.1"
```

- A network has a `kind`, and `bridge` is the only one yet. It is written
  down so that another can be added without changing what is there.
- The manager makes a tap for each VM that wants a card, owned by the
  manager's user, and attaches it to the bridge. Tap names are short and
  not derived from the VM's name (an interface name holds fifteen bytes):
  `naos-` and a number, recorded with the VM.
- It gives the VM the lowest free address of the subnet, and keeps it for
  the VM's life: across stops and starts, until the VM is deleted.
- The guest learns its address as it does today, from the kernel's `ip=`
  parameter, which the VMM puts on the command line.
- The bridge, its address, forwarding and NAT are the host's:
  `scripts/naos-net.sh` grows a `bridge` command, and a NixOS host
  declares them. The manager touches none of it, and checks at startup
  that the bridge exists.

Making a tap and attaching it are two ioctls on `/dev/net/tun` and a
socket. They need `CAP_NET_ADMIN`, and nothing else in the manager does.

### The console

A managed VM's console is a file, `console.log`, in the VM's directory
(open question 13). `naos-linux` appends to it, so it holds every run. The
API can return it and follow it. It has no input: the way into a guest is
SSH.

The file grows without limit. That is a known gap, and Firecracker's
production notes warn about the same thing. Rotation is left until it
hurts.

### Privilege

`naosd` runs as its own user, `naos`, not as root (open question 9):

- `CAP_NET_ADMIN`, given by its unit, for taps;
- membership of the group that owns `/dev/kvm`;
- its state under `/var/lib/naos` and `/run/naos`.

VMMs run as the same user, **without the capability**: the manager
takes `CAP_NET_ADMIN` out of what a child inherits before it starts one,
so a VMM cannot change the host's network. A VMM therefore reads kernels
and disks as
`naos`, and a client cannot use the manager to read a file that `naos`
cannot.

The API socket is `/run/naos/naosd.sock`, mode `0660`, group `naos`. Who
may use the manager is who is in that group, and that is close to being
`naos` on this host: say so plainly in the guide. The peer's uid is read
with `SO_PEERCRED` and logged with each call that changes something.

What this does not give: a guest that breaks out of its VMM is then the
user `naos`. It can call the manager, talk to every other VMM's socket,
and read every VM's disk. Keeping one VMM from the others is the
jailer's work ([[0010-guest-isolation-jailer]]): a user for each VM, a
root directory with only that VM's files, and a filter on system calls.
That needs the manager, or a helper, to have more privilege than this
design gives it, and is decided there.

For development the same binary runs as an ordinary user, with its state
under `$XDG_STATE_HOME/naos` and `$XDG_RUNTIME_DIR/naos`. Without
`CAP_NET_ADMIN` it cannot make taps, and refuses a spec that asks for a
network card.

### Inside the manager

- **Tokio and `axum`.** The manager is I/O and waiting, which is what an
  async runtime is for, and `axum` serves the same routes on a Unix
  socket and on a TCP port. The VMM stays synchronous.
- **One task for each VM** owns that VM's record, its pidfd and its
  connection to the VMM. API calls for a VM are messages to its task and
  are done one at a time, so two clients cannot start the same VM twice.
- **The store** is the only code that writes the state directory. Every
  write is: a temporary file beside the target, `fsync`, `rename`,
  `fsync` of the directory.
- **The network** is one allocator, for tap numbers and addresses, built
  at startup from the VM records.
- **The VMM client** is the line protocol over a `UnixStream`, with a
  time limit on every request.

### What changes in the VMM

Four things (open questions 3, 6, 7 and 16):

1. **`config.rs` and `protocol.rs` move to a library crate** that
   `naos-linux` and the manager both use, so that a definition and the
   line protocol are written once. `naos-linux` is a binary crate today.
   The manager's own API types live in the same crate.
2. **`info` reports a protocol version**, an integer. A manager that has
   been upgraded talks to VMMs started by the old one, so it has to know
   what they speak.
3. **`--id`, and the id and pid in `info`.** An id is a string that the
   VMM is given and repeats. Without `--id`, `info` has none.
4. **A `watch` request.** The connection that sends it is answered with
   the VM's `info`, and then with a line for each change, until it
   closes. The API thread already holds what `info` says, and the control
   thread already tells it of each change; what is new is a list of
   connections to write to. Requests other than `watch` go on other
   connections, as now. This is an addition to DESIGN-0006's protocol,
   and that design gets a dated note.

### Room for a cluster

Joining hosts is not designed here. Four things are done now so that it
can be added without changing what a single host does:

- **A host has an identity.** An id made once and kept in the state
  directory, and a name, which is the hostname unless configured.
  `GET /v1/host` returns them.
- **A host says what it has.** The same call returns the host's memory,
  the memory its VMs have been given, its CPU count and its number of
  VMs. Something choosing where to put a VM needs this from every host.
  Use over time is metrics
  ([[0008-observability-and-metrics-via-rondo]]) and is not here.
- **Every VM names its host.** A `Vm` carries the host's name. Alone,
  that is always this host. Joined, a list holds VMs from several.
- **A VM's name is unique on its host**, and a VM is `host/name` across
  hosts. Nothing has to be renamed when hosts are joined.

A host owns its VMs and is the only place their records are kept. That
does not change when it is joined to others.

What joining will use is decided in
[[0012-federated-hosts-before-a-replicated-cluster]] and built later.
None of it is in this design's code, and all of it will be in `naosd`:

| Stage | Adds | Mechanism |
| --- | --- | --- |
| One host (this design) | Nothing | Neither |
| Hosts joined | Who is in, and who is alive | SWIM gossip, begun by a `join` with a token. Managers talk over TLS with certificates on both sides |
| VMs that move (perhaps) | One agreed record of who owns each VM | Raft among three or five hosts, beside the gossip |

What that asks of this design is small. The manager's parts are kept
apart (the store, the VMM client, the API) so that a membership part can
be added beside them. And nothing here assumes that the VMs a manager
lists are all its own.

<!--docz:detailed-design:end-->

<!--docz:api-changes:start-->
## API / Interface Changes

### The API

HTTP and JSON under `/v1`. The types are in the shared crate, and
`openapi/naosd.json` is generated from them.

| Request | Does | Allowed when |
| --- | --- | --- |
| `GET /v1/host` | This host: id, name, version, capacity | always |
| `POST /v1/vms` | Records a VM, from a name and a spec | No VM has the name |
| `GET /v1/vms` | Every VM | always |
| `GET /v1/vms/{name}` | The VM: spec, state, status, addresses | always |
| `DELETE /v1/vms/{name}` | Forgets it, and frees its address | created, stopped |
| `POST /v1/vms/{name}/start` | Starts a VMM for it | created, stopped |
| `POST /v1/vms/{name}/stop` | Ends its VMM | running, paused |
| `POST /v1/vms/{name}/reboot` | Stops the guest and starts it again, in the same VMM | running, paused |
| `POST /v1/vms/{name}/pause` | Stops the guest where it is | running |
| `POST /v1/vms/{name}/resume` | Lets it go on | paused |
| `GET /v1/vms/{name}/console` | The console file; with `?follow=true`, what is added to it | always |
| `GET /v1/events` | Each change of a VM's state or status, as server-sent events | always |

```json
{
  "id": "0b9f6c1e-5d1c-4c5e-9d57-2f1f0a6f3c11",
  "name": "web",
  "host": "node1",
  "spec": {
    "kernel": "/srv/vmlinux",
    "memory_mib": 256,
    "drive": { "path": "/srv/web.ext4" },
    "network": {}
  },
  "state": "running",
  "status": "none",
  "status_message": "",
  "address": "10.0.16.4/24",
  "mac": "02:00:00:00:00:04",
  "created": "2026-12-26T12:00:00Z",
  "state_changed": "2026-12-26T12:00:02Z"
}
```

- A `spec` is a VM's definition without what the manager chooses: no tap,
  no address, no console. `"network": {}` asks for a card.
- States and status are the words of the VMM's socket, in lower case.
- Calls are **synchronous**: `start` returns when the guest is running or
  the start has failed (open question 11). Another client sees
  `starting` meanwhile.
- A refused call has a status a client can test and a body that says why:
  `404` for no such VM, `409` for a name that is taken or a state that
  does not allow the request, `400` for a spec that is not valid.

  ```json
  { "code": "wrong_state", "message": "the VM is running" }
  ```

- **Listeners** (open question 14). The Unix socket,
  `/run/naos/naosd.sock`, is always there and asks for no credentials:
  the group that may open it is the gate. A TCP port is a later step:
  off unless configured, every request carrying a token, and TLS when the
  address is not loopback.
- It can be called by hand:

  ```bash
  curl --unix-socket /run/naos/naosd.sock http://localhost/v1/vms
  ```

### The command line

```text
naos create <NAME> --kernel <PATH> [--initramfs <PATH>] [--cmdline <TEXT>]
                   [--mem <MIB>] [--drive <PATH>] [--net]
naos start|stop|reboot|pause|resume|rm <NAME>
naos ls
naos info <NAME>
naos logs [-f] <NAME>
naos host
naos stop --all
```

`naos create` takes the same flags as `naos-linux` where they mean the
same thing. `--tap`, `--ip` and `--gateway` are gone: `--net` asks for a
card and the manager does the rest.

### The manager's own configuration

One TOML file, `/etc/naos/naosd.toml`, read at startup. Everything in it
has a default but the network, and with no network the manager runs VMs
that have no cards.

```toml
vmm = "/usr/bin/naos-linux"

[network]
kind = "bridge"
bridge = "naos0"
subnet = "10.0.16.0/24"
gateway = "10.0.16.1"
```

<!--docz:api-changes:end-->

<!--docz:data-model:start-->
## Data Model

Files, in a directory for each VM (open question 8). What must survive a
host reboot is under `/var/lib`, and what must not is under `/run`.

```text
/var/lib/naos/
  host.json              this host's id, made once
  vms/
    web/
      vm.json            the record: spec, state, status, tap, address, mac
      definition.json    the VmConfig the VMM was last started with
      console.log        the guest's console, every run
      vmm.log            the VMM's own stdout and stderr
/run/naos/
  naosd.sock             the API
  naosd.lock             held by the one naosd that may run
  vms/
    web/
      vmm.sock           the VMM's control socket
      vmm.pid            its pid and start time, written by the manager
```

```json
{
  "version": 1,
  "id": "0b9f6c1e-5d1c-4c5e-9d57-2f1f0a6f3c11",
  "name": "web",
  "spec": { "kernel": "/srv/vmlinux", "memory_mib": 256, "network": {} },
  "state": "running",
  "status": "none",
  "status_message": "",
  "network": { "tap": "naos-3", "address": "10.0.16.4/24", "mac": "02:..." },
  "created": "2026-12-26T12:00:00Z",
  "state_changed": "2026-12-26T12:00:02Z"
}
```

- `vm.json` is the truth about what the manager intends and last knew.
  What a VMM is doing now is asked of the VMM.
- The state is written **before** the step it names is taken: `starting`
  is on disk before a process is spawned. A manager that dies in the
  middle finds, on return, a record that says a process may exist, and
  looks.
- The pid is not in the record. It is in a pid file under `/run`, which
  a reboot clears, and a running VMM says its own.
- A VM's allocation is in its own record, and the allocator is rebuilt
  from the records. There is no separate table to disagree with them.
- Deleting a VM removes its directory. A directory with no `vm.json`, or
  one that does not parse, is reported at startup and left alone.
- `version` is there so that a later manager can read an earlier one's
  records.

<!--docz:data-model:end-->

<!--docz:testing:start-->
## Testing Strategy

- **Unit tests, no VMM.** The state table (every call in every state).
  The allocator: lowest free address, exhaustion, rebuilt from records,
  nothing given twice. The store: a write is whole or absent, a leftover
  temporary file is ignored, a record that does not parse is reported.
  The spec-to-definition mapping.
- **The OpenAPI document.** A test generates it and compares it with
  `openapi/naosd.json`. A change to the API that was not written down
  fails the build.
- **A stand-in VMM.** A test helper that listens on a socket and answers
  the line protocol from a script: slow to answer, never answers, says
  `stopped`, closes. The manager's VMM client, its `watch` connection and what it does when
  that is lost, the
  stop ladder and adoption are tested against it without KVM.
- **End to end, with real guests.** `naosd`, `naos` and `naos-linux`
  built and run, in the manner of the existing e2e tests:
  - create, start, list, pause, resume, reboot, stop, delete;
  - **the manager is killed with `SIGKILL` while a guest prints a
    counter.** The counter keeps going. The manager is started again,
    lists the VM as running, and stops it;
  - the same with the manager stopped in good order, and with two VMs;
  - a VMM is killed behind the manager's back: the VM becomes `stopped`
    with status `error`, and its tap is gone;
  - the runtime directory is emptied, as a reboot would, with the manager
    down: every VM that was running is `stopped`;
  - a guest halts by itself: the VM becomes `stopped` and the process
    ends;
  - two VMs with cards reach each other and the host.
- **Taps in tests.** A user namespace has `CAP_NET_ADMIN` over its own
  network namespace, so the network tests run under `unshare -Urn` with a
  bridge made there, with no `sudo`. CI does the same.
- **Deliberate breakages and repeated runs**, as IMPL-0006 used: break the
  adoption check, the stop ladder, the write order of the store, and see
  each caught. Run the kill-and-adopt tests many times over.

<!--docz:testing:end-->

<!--docz:rollout:start-->
## Migration / Rollout Plan

Nothing is replaced: `naos-linux` by hand, with `ctl`, goes on working as
it does. The manager is added beside it.

0. **A spike, thrown away.** What this design assumes and nobody has
   shown: `axum` serving the same routes on a Unix socket and a TCP port
   at once; an OpenAPI document generated from the types as they are,
   with `VmConfig`'s `serde` attributes (`utoipa` is the candidate, and
   its present state is to be checked); a streamed response followed by a
   client on the Unix socket; and the client side of that socket in Rust.
   *Done on 2026-12-29, and written up as INV-0002*
   (`docs/investigation/0002-the-managers-stack-axum-utoipa-and-a-unix-socket.md`).
   All of it works. The document is made from the definition types with
   attributes and no change to them, it is OpenAPI 3.1, and Go and
   TypeScript clients generated from it worked.
1. **The shared crate, and `--id`, the version in `info` and `watch`,** with the
   VMM's own tests of it. Nothing else changes in
   behaviour.
2. **The manager without networks.** The store, the state machine, start
   and stop, the API, the CLI. VMs with no cards.
3. **Surviving.** Adoption, the watch, the stop ladder, and the
   kill-and-adopt tests. A systemd unit.
4. **Networks.** Taps, the allocator, `naos-net.sh bridge`.
5. **The console and the event stream**, the guide, and
   [[0007-management-and-control-api]] accepted if it is to be (open
   question 17).

The TCP listener and joining hosts come after, each from its own plan.

Each is a pull request or a few, and an implementation plan sets them out
once this design is settled.

### As built

> **Added on 2026-12-29, when IMPL-0007 was done.** The manager is as
> this design says, in three crates: `naos-api` (the shared types),
> `naos-linux` and `naos-manager` (`naosd` and `naos`). What follows is
> every place where what was built is not what is written above. The text
> above was left as it was decided, but for the example configuration,
> which now has its `kind`.

States and requests:

- A guest that has already halted when its VMM first answers is a start
  that worked: the VM is `stopped` with status `none`.
- A VM whose record said `stopping` and whose VMM is gone when a manager
  starts is `stopped` with status `none`, and not `error`: it was being
  stopped, and is.
- There is a fourth refusal beside the three: `500` with the code
  `failed`, for a request that was allowed and tried and that the VMM or
  the host did not do. A route that does not exist, and a method a route
  does not have, are `404` with the same body.
- `POST /v1/vms` answers `201`. `DELETE` answers `200` with the VM in the
  state `deleted`.
- The API refuses a path that is not absolute, and `naos create` makes
  its paths absolute before it sends them.
- `GET /v1/host` gives the host's memory, the memory given to VMs, its
  CPUs and how many VMs there are.

Starting, finding and stopping:

- The reason of a start that failed is what the VMM said on its socket,
  or else the last error it printed to `vmm.log`.
- The pid file is not the only way to a VMM that does not answer. A
  manager that was killed between starting a VMM and writing the file
  left none, so such a VMM is looked for among the running processes by
  the `--id` and `--api-socket` it was started with.
- A VMM that runs and does not answer is asked for ten seconds before it
  is called silent, because one that was started a moment before the
  last manager died has not made its socket yet. Every VM is settled
  before the API's socket is made.
- A VMM that speaks another version of the protocol is adopted as far as
  `info` goes: its VM has status `error` and says which version, it is
  never sent `watch`, and only `stop` is allowed.
- In the stop ladder, a VMM that did not take `shutdown` is not waited
  for: the first `SIGTERM` follows at once.
- The unit has `RuntimeDirectoryPreserve=yes` beside `KillMode=process`.
  Without it systemd removes `/run/naos`, and every VMM's socket, when
  the unit stops.
- The lock is on the state directory as well as on `naosd.lock`, so that
  two managers with one state and two runtime directories are refused.
- As an ordinary user the directories are `$XDG_STATE_HOME/naos` and
  `$XDG_RUNTIME_DIR/naos`.

Networks:

- The configuration's `[network]` has a `kind`, which must be `bridge`.
- A tap is called `naos-` and the number of its address in the subnet,
  `naos-4` for `10.0.16.4`, and not a number counted up. The MAC is made
  from the VM's id, and not from the address.
- An address is given at `create` and kept until `rm`. A VM whose
  address is no longer on the configured subnet is refused a start.
- `naosd` does not start when the bridge is not there or the gateway is
  not on the subnet. Without `CAP_NET_ADMIN` it starts, says so, and
  refuses a VM that asks for a card.
- The VMM that is run is `--vmm`, then `$NAOS_VMM`, then the
  configuration's `vmm`, then the one beside `naosd`, then the `PATH`.
- A VMM is started with no capability it could inherit. A `naosd` that
  is root also takes `CAP_NET_ADMIN` out of its VMM's bounding set, and
  starts no VMM if it may not. Privilege, above, has a `naosd` that is
  not root.

The console and the events:

- A console that is followed is read again every 50 milliseconds. There
  is no inotify. A follower may connect before the file is there.
- What follows ends when the client goes, when the VM is deleted, and
  when `naosd` is told to end, which does not wait for followers.
- A client that takes nothing for thirty seconds is dropped. A client of
  the events that is 256 events behind is dropped too.
- An event is `event: vm` with the whole VM as its data. A reboot inside
  one VMM is not an event, because the manager's state does not change:
  the VM is `running` before and after.

> **Changed on 2026-12-29, for crates.io.** The client is a fourth
> crate, `naos`, so that `cargo install naos` gives the command and a
> host that only speaks to a manager does not build one. It depends on
> `naos-api` alone, and the table of which request is taken in which
> state went there with it.

Not built, as the design left them: the TCP listener with its token,
rotation of `console.log`, and anything between hosts.

<!--docz:rollout:end-->

<!--docz:open-questions:start-->
## Open Questions

Each question has lettered options. **a** is the recommendation, the
others are alternatives, and **other** is for an answer not listed.

All eighteen were answered between 2026-12-27 and 2026-12-28, and each
answer is under its question.
This design was approved on 2026-12-29.

Under each question is what Firecracker and Cloud Hypervisor do about
it, and whether the recommendation follows either. Both are VMMs with no
manager, so for many questions the nearest thing is what the programs
that run them do (the jailer, Kata, flintlock), and the note says so.
Read from their repositories on 2026-12-27 unless marked.

### 1. Names

- **a.** The crate is `naos-manager`, the daemon is `naosd`, and the
  client is `naos`. Short to type, and the pair reads as what it is.
- **b.** `naos-manager` for the daemon's binary too, and `naosctl` for
  the client.
- **other:**

**Firecracker and Cloud Hypervisor:** neither has a daemon to name. Their
binaries are `firecracker` and `jailer`, and `cloud-hypervisor` and `ch-
remote`. A client that is a binary apart from the thing it calls is Cloud
Hypervisor's shape. Nothing here follows either.

**Decision:** a, on 2026-12-28.

### 2. How many crates

- **a.** Two new crates. `naos-api`, a library: the VM definition and the
  line protocol moved out of `naos-linux`, the manager's API types, and
  the OpenAPI document made from them. `naos-manager`: two binaries,
  `naosd` and `naos`. Anything that needs the types and not the daemon
  depends on `naos-api` alone.
- **b.** Three: the client `naos` in a crate of its own, `naos-cli`.
- **c.** One: the types stay inside `naos-manager`. Nothing else in Rust
  can use them without the daemon's dependencies.
- **other:**

**Firecracker and Cloud Hypervisor:** both are workspaces with the VMM as
a library crate (`vmm`) and thin binaries. Cloud Hypervisor has a crate
for its API's client (`api_client`), which is the nearest thing to `naos-
api`. Neither has a manager crate.

**Decision:** a, on 2026-12-28.

### 3. How the manager shares the VMM's types

- **a.** `naos-linux` depends on `naos-api` for `config.rs` and
  `protocol.rs`. One definition of a VM and of the line protocol. The
  OpenAPI derives are behind a feature that `naos-linux` does not turn
  on, so the VMM gains no dependency.
- **b.** The manager has its own copies of the structs. No change to
  `naos-linux`, and two things to keep in step.
- **c.** The manager runs `naos-linux ctl` for every request. No shared
  code at all, a process for each request, and answers parsed from text.
- **other:**

**Firecracker and Cloud Hypervisor:** not as recommended. Their managers
are other people's programs in Go (Kata, flintlock), which generate a
client from each VMM's OpenAPI document. That is option b by generation.
Option a is open to naos because its manager is in the same workspace.

**Decision:** a, on 2026-12-28.

### 4. Which rule the manager starts a VMM with

- **a.** `--reusable`, with its definition, one process from `start` to
  `stop`. A guest's reboot is handled by the VMM with no manager needed.
  A guest's halt leaves an idle process until the manager notices.
- **b.** One-shot. The process ending is the only event, and no polling
  is needed. A guest's reboot ends the process, so the manager has to
  start it again, and cannot while it is down.
- **c.** `--reusable`, started empty and kept for the VM's whole life:
  `create`, `start`, `stop`, `delete` on its socket mirror the API's. A
  stopped VM keeps a process, and nothing is gained yet for it.
- **other:**

**Firecracker and Cloud Hypervisor:** a is Cloud Hypervisor's way: started
with its VM as arguments, the process and the VM have separate lives, and
a reboot happens inside the process. b is Firecracker's: it "exits when
the guest shuts down or resets" and does not support a guest's reboot. c
is how Cloud Hypervisor is started to receive a migration.

**Decision:** a, on 2026-12-27.

### 5. How a VMM is cut loose from the manager

[[0007-management-and-control-api]] question 5 was answered "its own
session, and under systemd its own scope". This asks whether the scope is
in the first version.

- **a.** A new session, and `KillMode=process` in the manager's unit.
  Works with or without systemd, rootless, with no new dependency. VMMs
  share the manager's control group, so there are no limits for each VM
  yet. A scope for each VMM comes with the jailer or with resource
  limits, whichever asks first.
- **b.** A systemd scope for each VMM from the start, by running it under
  `systemd-run --scope`. Its own control group at once. systemd becomes
  required, and an unprivileged caller needs the user manager and
  lingering.
- **c.** A transient systemd service for each VMM. systemd is the parent,
  so an exit status exists even after the manager was away. The manager
  no longer starts processes itself, and everything goes through D-Bus.
- **other:**

**Firecracker and Cloud Hypervisor:** a is what Firecracker's jailer does
with `--daemonize` (a new session, stdio to `/dev/null`). The jailer also
gives each microVM a control group of its own, which a leaves for later.
Cloud Hypervisor has nothing here and leaves it to whatever starts it.

**Decision:** a, on 2026-12-27.

### 6. How the manager knows a VMM is the one it started

The recommendation was changed on 2026-12-27 from the socket's path alone
to an id as well, which is what Firecracker does.

- **a.** Both, as Firecracker and its jailer have it. The manager keeps a
  directory for each VM, and the VMM's socket is in it. The VMM takes
  `--id`, and reports it and its pid in `info`. The manager adopts a VMM
  only if it answers on the VM's socket **and** says the VM's id. The
  manager also writes a pid file, with the process's start time, for the
  one case the socket cannot help with: a VMM that has stopped answering
  and has to be signalled.
- **b.** The socket's path alone, with the pid read from the connection
  (`SO_PEERCRED`). No change to the VMM. Whatever answers on the path is
  believed.
- **other:**

**Firecracker and Cloud Hypervisor:** a is Firecracker's. It takes `--id`
and reports it in its instance information, and the jailer keeps a
directory and a pid file for each id. Cloud Hypervisor takes no id, and
its `vmm.ping` reports its pid, as a's `info` would.

**Decision:** a, on 2026-12-27: an id that the VMM reports, beside the
socket's path, and a pid file.

### 7. How the manager learns that a guest stopped

- **a.** It asks `info` of each running VMM once a second. No change to
  the VMM. A halt is noticed up to a second late.
- **b.** The VMM's protocol gains a request that holds the connection
  open and sends each change of state. Immediate, and a real addition to
  DESIGN-0006's protocol and to the API thread.
- **c.** Start VMMs one-shot (question 4, b), so that the process ending
  is the event.
- **other:**

**Firecracker and Cloud Hypervisor:** not as recommended. Firecracker's
event is the process ending (option c). Cloud Hypervisor writes events to
a file or descriptor given with `--event-monitor`, which is a kind of
option b. Neither is asked on a timer. flintlock, which runs Firecracker,
does check on a timer.

**Decision:** b, on 2026-12-27. The VMM tells the manager, on a connection
that is held open. The pattern others settled on is taken, and not the
one that left the VMM untouched.

### 8. Where state is kept

- **a.** Files: a directory for each VM, JSON, written by rename. Seen
  and repaired by hand, one VM's damage cannot touch another's, and no
  dependency. Right while the manager is the only writer and there is
  nothing to join.
- **b.** SQLite. Transactions across VMs and networks, and queries. A C
  dependency and migrations.
- **other:**

**Firecracker and Cloud Hypervisor:** neither keeps state: a VMM is given
everything each time it starts. The jailer makes a directory for each
microVM, and the programs that run them (flintlock, Kata) keep files in a
directory for each VM, as a does.

**Decision:** a, on 2026-12-28.

### 9. Who the manager runs as

- **a.** Its own user, `naos`, with `CAP_NET_ADMIN` from its unit and
  membership of the `kvm` group. VMMs run as the same user.
- **b.** Root. Nothing to set up, and a much larger thing to trust.
- **c.** Whoever starts it, with no capability: it makes no taps, and a
  VM's card uses a tap the user made beforehand. Works today with
  `naos-net.sh`, and the user is back to naming taps.
- **other:**

**Firecracker and Cloud Hypervisor:** partly. Cloud Hypervisor's
documentation gives its binary `cap_net_admin` so that it need not run as
root, which is a's idea applied to the VMM. Firecracker's jailer starts as
root and drops each microVM to a uid and gid of its own, which is stronger
than a and belongs to [[0010-guest-isolation-jailer]].

**Decision:** a for now, on 2026-12-28. One user, with the capability
kept from the VMMs. Keeping VMMs from each other is added later, with the
jailer ([[0010-guest-isolation-jailer]]).

### 10. The first network

- **a.** One bridge that the host makes, named in the manager's
  configuration with its subnet. The manager makes a tap for each VM,
  attaches it, and allocates the address. Guests reach each other. NAT
  and forwarding stay the host's business.
- **b.** A `/30` and a routed tap for each VM, as `naos-net.sh` does
  today. No bridge, guests reach each other only through the host, and
  the manager has to add an address and a route for each tap.
- **c.** The manager makes the bridge and the NAT rule too. One command
  to a working network, and the manager then owns firewall rules on a
  host that has other uses for them.
- **other:**

**Firecracker and Cloud Hypervisor:** both leave bridges, routes and NAT
to the host, as a does. Firecracker is given a tap that something else
made, one for each microVM. Cloud Hypervisor can make its own tap when it
has `cap_net_admin`. Neither allocates addresses: with both, that is the
job of what runs them.

**Decision:** a, on 2026-12-28. A network has a kind, and the first kind
is a bridge. A second kind, a routed tap with a `/30` for each VM
(option b), may be added beside it for guests that must not reach each
other, and is not in the first version.

### 11. Whether calls wait

- **a.** They wait: a start returns when the guest runs or the start
  failed. The states under way are seen by other clients and by
  the event stream. Simple to use and to script.
- **b.** They return at once with the state under way, and the client
  watches or asks again. Nothing blocks, and every client needs a loop.
- **other:**

**Firecracker and Cloud Hypervisor:** a. Both answer a request when the
action is done: Firecracker's `InstanceStart` and Cloud Hypervisor's
`vm.boot` are plain HTTP requests with no operation to poll. (From memory,
not read again.)

**Decision:** a, on 2026-12-28.

### 12. A VM whose VMM is gone

After a host reboot, or a VMM that died.

- **a.** Report it: `stopped`, status `error`, the reason. Nothing is
  started that nobody asked for. An `autostart` setting for a VM is a
  later addition.
- **b.** The record keeps a wanted state, and the manager starts again
  whatever should be running, at startup and when a VMM dies.
- **other:**

**Firecracker and Cloud Hypervisor:** a. Neither starts anything again.
Firecracker's production notes leave watching and restarting to the
operator.

**Decision:** a, on 2026-12-28.

### 13. The console

- **a.** A file the VMM appends to, read and followed through the API.
  No input. It survives the manager because the manager is not in its
  path.
- **b.** A pty for each VM, held by the manager, for an interactive
  console. The manager is then in a VM's path, and a console's far end
  goes with it when it stops.
- **c.** A small log process beside each VMM, as libvirt's `virtlogd`,
  that rotates and can be attached to.
- **other:**

**Firecracker and Cloud Hypervisor:** a is one of Cloud Hypervisor's
settings for its serial port, a file, and b is another, a pty (from
memory, not read again). Firecracker's serial port is the process's
stdout, and its production notes say to bound it, so what runs it sends
stdout to a file.

**Decision:** a, on 2026-12-28.

### 14. Where the API listens

A Unix socket is gated by its file's group, with no code. A TCP port is
open to every process that can reach it, a page in a local browser among
them, until something is built in front of it. The single-host daemons
(Docker, containerd, libvirt, Incus) have a Unix socket by default and a
TCP port as an option. One service can be served on both.

- **a.** Both, in two steps. The Unix socket is always there, with the
  group as the gate, and is what the CLI uses on the host. A TCP listener
  is added when something off the host needs it: off unless configured,
  every request carrying a token, and TLS when it is not loopback. The
  first version has the socket only, and nothing in it stands in the way
  of the port.
- **b.** Both in the first version.
- **c.** A Unix socket only, for good. The API service, when it comes, is
  the only thing that faces a network.
- **d.** TCP only, with a token kept in a file that the group can read.
- **other:**

**Firecracker and Cloud Hypervisor:** the Unix socket is exactly theirs:
both serve HTTP on a Unix socket, with no credentials. Neither has a TCP
listener. The port is naos's addition, for a manager that other hosts talk
to.

**Decision:** a, on 2026-12-27.

### 15. What a VM is called

Rewritten on 2026-12-28, since question 6 gave every VM an id.

- **a.** The API speaks of a VM by its name: unique on its host, chosen
  by the client, fixed for the VM's life. The id is made by the manager,
  is how a VMM is recognised, and is shown and never asked for. Across
  hosts a VM is `host/name`.
- **b.** The API speaks of a VM by its id, and the name is a label that
  can change. Ids to copy around.
- **other:**

**Firecracker and Cloud Hypervisor:** a is nearest to Firecracker, whose
`--id` is chosen by the caller, fixed, and names the jailer's directory.
Cloud Hypervisor's VM has no name.

**Decision:** a, on 2026-12-28.

### 16. A protocol version in the VMM's `info`

- **a.** Add it now, before any manager has started a VMM it will later
  have to talk to after an upgrade.
- **b.** Leave it until the protocol first changes.
- **other:**

**Firecracker and Cloud Hypervisor:** a, in their own form. Firecracker
has `GET /version` and puts `vmm_version` in its instance information, and
Cloud Hypervisor's `vmm.ping` returns its version. Both report the build's
version and not a number for the protocol.

**Decision:** a, on 2026-12-28.

### 17. ADR-0007

- **a.** Accept [[0007-management-and-control-api]] when this design is
  accepted, with its answers brought into line with this document's.
- **b.** Keep it Proposed until the manager runs a VM.
- **other:**

**Firecracker and Cloud Hypervisor:** does not apply.

**Decision:** a, on 2026-12-28. Both were accepted on 2026-12-29.

### 18. The API's style, if it is not ConnectRPC

[[0007-management-and-control-api]] question 2 chose ConnectRPC "for
now". This records what stands behind it. Looked at on 2026-12-26 as an
example of the other style, and not as code to use: Oxide's control plane
has no protobuf. Its APIs are Rust traits, an OpenAPI document is
generated from them, and clients are generated from the document.

Every option below can be served on a Unix socket and on TCP, so
question 14 does not decide this.

- **a.** ConnectRPC, if the spike of phase 0 shows it serving on a Unix
  socket and streaming. The schema is a `.proto` file. Typed streaming,
  and clients for a browser. The build needs `protoc`, the definition
  types are mapped to and from protobuf by hand, and the crate is
  pre-1.0.
- **b.** HTTP and JSON with `axum`, the OpenAPI document generated from
  the Rust types (`utoipa`), clients generated from the document. The
  schema is the Rust types, so a `VmConfig` is used as it is and the
  build needs nothing but cargo. Streaming is server-sent events or a
  websocket, and is not typed. The fallback if the spike fails.
- **c.** gRPC with `tonic`. Stable and typed. A browser needs gRPC-Web,
  and nothing can be called by hand with `curl`.
- **other:**

**Firecracker and Cloud Hypervisor:** b is the nearest. Both speak HTTP
and JSON and both keep an OpenAPI document in their repository
(`firecracker.yaml`, `cloud-hypervisor.yaml`), and Kata generates its Go
clients from those. The difference: their documents are written by hand
beside the code, and b generates the document from the types. Neither uses
protobuf or gRPC.

**Decision:** b, on 2026-12-27: HTTP and JSON, with an OpenAPI document
generated from the Rust types and clients generated from the document.
The manager stays in Rust. This document was rewritten to match on the
same day.

<!--docz:open-questions:end-->

<!--docz:references:start-->
## References

- [[0007-management-and-control-api]]: the two layers, and the manager's
  three properties
- [[0011-one-process-per-vm]]: one VM for each VMM process
- [[0010-guest-isolation-jailer]], [[0008-observability-and-metrics-via-rondo]]:
  what the manager leaves room for
- DESIGN-0006 and IMPL-0006, `0006-vm-definition-and-control-socket.md`:
  the VMM's definition and socket
- [[0012-federated-hosts-before-a-replicated-cluster]]: how hosts are
  joined
- `connectrpc/connect-rust` and Connect RFC 007, for the style not taken
- `oxidecomputer/omicron`, as an example of an OpenAPI document generated
  from Rust and checked in
- libvirt: `virpidfile.c` (checking a pid against its executable),
  `qemu_process.c` (reconnecting to running guests), `libvirtd.service`
- containerd's `runtime-v2` document, and `containerd.service`
- flintlock: `infrastructure/microvm/firecracker/` and `pkg/process`
- Firecracker: `docs/jailer.md` and `docs/prod-host-setup.md`
- Incus: "Daemon behavior" and "Database" in its documentation
- systemd: `systemd.kill(5)`, `systemd.scope(5)`, `systemd-run(1)`
- `pidfd_open(2)`, `proc_pid_stat(5)`

<!--docz:references:end-->
