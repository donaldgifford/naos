---
id: ADR-0007
title: "Management and control API"
status: Accepted
author: Donald Gifford
created: 2026-07-05
---
<!-- markdownlint-disable-file MD025 MD041 -->

# 0007. Management and control API

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Status](#status)
- [Context](#context)
- [Decision](#decision)
- [Consequences](#consequences)
  - [Positive](#positive)
  - [Negative](#negative)
  - [Neutral](#neutral)
- [Alternatives Considered](#alternatives-considered)
- [Open Questions](#open-questions)
  - [1. What to do with this record](#1-what-to-do-with-this-record)
  - [2. The manager's API protocol](#2-the-managers-api-protocol)
  - [3. What the manager speaks to a VMM](#3-what-the-manager-speaks-to-a-vmm)
  - [4. The manager's language](#4-the-managers-language)
  - [5. How VMMs outlive the manager](#5-how-vmms-outlive-the-manager)
  - [6. Crate names](#6-crate-names)
  - [7. When the manager is designed](#7-when-the-manager-is-designed)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

## Status

Accepted (2026-12-29)

> **Reviewed on 2026-12-24.** This record was written on 2026-07-05 to keep
> a known need from being forgotten, and was not to be accepted until a VM
> booted through M4 and the process model was decided. Both are now true
> (IMPL-0005 is complete; [[0011-one-process-per-vm]] is accepted). The
> text below is the proposal as it stands after that review. It stayed
> Proposed, by choice, until the manager was designed.
>
> **Changed on 2026-12-27**, while the manager was being designed
> (DESIGN-0007, `docs/design/0007-naos-manager.md`). The manager's API is
> HTTP and JSON and not ConnectRPC, there is a third layer, and the text
> below was rewritten to say so. Question 2 keeps both answers.
>
> **Accepted on 2026-12-29**, with DESIGN-0007.

## Context

A stated naos goal is running purpose-fit microVMs "at scale, automatable
and manageable." Until now naos has been one process, one VM, started from
command-line arguments, with nothing that can be asked of it while it
runs.

Since this record was first written:

- [[0011-one-process-per-vm]] decided that a VMM process holds one VM,
  that each VMM has a control surface for that VM, and that managing many
  VMs is the job of a separate naos program built on top.
- DESIGN-0006 and IMPL-0006 (`docs/design/` and `docs/impl/`,
  `0006-vm-definition-and-control-socket.md`) designed and planned that
  per-VM control surface: a JSON definition file, and a Unix socket
  speaking one JSON object per line.
- The author set out where the project is going: naos is the project, made
  of several crates. The VMMs are `naos-linux` and `naos-macos`, one for
  each host. A **manager** runs and supervises the
  VMM processes and offers an API. A command-line client talks to the
  manager directly, and later other services and a web interface do. The
  API was to be ConnectRPC, and on 2026-12-27 became HTTP and JSON
  (question 2).
- On 2026-12-27 the author added a third layer: hosts joined together, so
  that any host's API shows every host. It is a mode of the same manager,
  and services built on the API are separate programs above it.

So the need this record tracks has split into two layers, and only the
first is designed.

> **Layer 1 is built** (IMPL-0006, completed 2026-12-24). What that
> answers for this record:
>
> - **There is a control surface to design the manager against.** A VMM
>   takes `info`, `pause`, `resume`, `stop`, `create`, `boot`, `reboot`,
>   `delete` and `shutdown` on a Unix socket, one JSON object per line, and
>   `naos-linux ctl` is its client. `DEVELOPMENT.md` describes it.
> - **A VMM can be started before its VM.** Started with a socket and no
>   definition it waits to be given one, so a manager can start the process,
>   then describe the VM to it.
> - **Both lifetimes exist.** One-shot, the default: one VM, and the process
>   ends with it, so the process's end is the VM's end. Reusable
>   (`--reusable`): the process outlives its VMs. Which of the two a manager
>   starts is the manager's design to decide, and nothing here decides it.
> - **A VMM does not need the manager to keep running.** It has no parent
>   it talks to: it serves whoever connects to its socket, and ends on a
>   request, a signal, or (one-shot) its guest's end.
>
> Still open, and the manager's design to answer: how a manager finds the
> VMMs that were running before it started (the socket has no fixed place
> and `info` carries no name), whether the line protocol is kept or
> replaced between manager and VMM (question 3), and everything about the
> manager's own API. The line protocol is not stable and has no version.

```mermaid
flowchart TB
    cli["CLI client"] --> mgr
    api["other services, web UI<br/>(later)"] --> mgr
    peers["managers on other hosts<br/>(later, ADR-0012)"] <--> mgr
    mgr["naos manager, one for each host<br/>HTTP and JSON API"]
    mgr -- "per-VM socket<br/>(DESIGN-0006)" --> vmm1["VMM process<br/>one VM"]
    mgr -- "per-VM socket" --> vmm2["VMM process<br/>one VM"]
    mgr -- "per-VM socket" --> vmm3["VMM process<br/>one VM"]
```

## Decision

naos is controlled in layers. Two are decided here, and a third is named.

1. **Each VMM is controlled through its own definition and socket.** This
   is DESIGN-0006, and it is decided.

2. **Many VMMs are run by a naos manager**, a separate program in its own
   crate. It starts and stops VMM processes, gives each its definition,
   tap, address and disk, knows what is running, and offers an API that
   clients use. It talks to each VMM through the socket of layer 1 and by
   no other way.

3. **Hosts can be joined together**, so that one host's API answers for
   all of them. This is a mode of the manager and not another program.
   How is [[0012-federated-hosts-before-a-replicated-cluster]], which is
   a proposal.

The manager's API is HTTP and JSON. Its types are written once, in Rust.
An OpenAPI document is generated from them, and clients in other
languages are generated from the document.

The VMM does not need the manager. It stays a program that runs and
controls one VM by itself.

Three properties of the manager are part of this decision, because they
shape what is built under it:

- **A VM does not depend on the manager staying up.** Stopping,
  restarting or upgrading the manager leaves the VMMs and their guests
  running. The manager finds them again when it comes back.
- **The manager holds no VM.** It never has a guest's memory or a KVM
  descriptor. A fault in the manager cannot corrupt a guest.
- **Clients talk to the manager, not to VMMs.** The per-VM socket is the
  manager's tool, and a person's tool for one VM by hand.

The manager's own design (its API, what it stores, how it finds VMMs
again, how it sets up networks) is a design document of its own, written
after the per-VM socket exists.

## Consequences

### Positive

- The foundation was built without an API or a daemon designed too early,
  and what is designed now rests on a VM that works end to end.
- The two layers can be built, tested and replaced apart. The VMM never
  learns that a manager exists.
- A manager that can be restarted without touching guests can be changed
  often.

### Negative

- Until the manager exists, running several VMs is done by hand: a tap, an
  address, a definition and a command for each.
- Two protocols: lines of JSON to a VMM, HTTP and JSON to the manager.
  The manager translates.
- The manager needs privilege, or a helper that has it, to make taps. The
  VMM does not.

### Neutral

- Metrics ([[0008-observability-and-metrics-via-rondo]]) were waiting for
  a control plane to be shown through. The manager is that place.
- The jailer ([[0010-guest-isolation-jailer]]) confines a VMM, and the
  manager is what would start a VMM inside it.

## Alternatives Considered

- **A daemon that holds every VM in its own process.** Rejected in
  [[0011-one-process-per-vm]].
- **No manager: the host's service manager, a unit file per VM.** Enough
  for a handful of long-lived guests, and it works today with the per-VM
  socket. Rejected as the end state: it cannot allocate addresses or taps,
  has no API for a client or a web interface, and running many VMs
  manageably is a goal of naos.
- **One protocol, with VMMs speaking the manager's protocol too.** See
  open question 3.
- **ConnectRPC for the manager's API.** The first choice, with a protobuf
  schema that generates the server and its clients. Set aside on
  2026-12-27: its Rust crate is pre-1.0 and changes often, the build
  would need `protoc`, and a VM's definition, already a Rust type, would
  be written again as a protobuf message.
- **HTTP with JSON and no schema.** Simple to call by hand, and every
  client written by hand. Rejected in favour of an OpenAPI document
  generated from the Rust types.
- **One binary for the VMM and the manager**, with a role chosen when it
  starts. Considered on 2026-12-27 and rejected: the VMM is to stay small
  and usable alone, as Firecracker and Cloud Hypervisor are.

## Open Questions

Each question has lettered options. **a** is the recommendation, the
others are alternatives, and **other** is for an answer not listed.
The answers below were given on 2026-12-24, and changed where a later
date says so. They became final when this record was accepted, on
2026-12-29.

### 1. What to do with this record

- **a.** Accept it as rewritten: the two layers and the manager's three
  properties are the decision, and the manager's details go in a design
  document later.
- **b.** Accept it for layer 1 only, and write a new ADR for the manager
  when its design starts.
- **c.** Leave it Proposed until the manager is designed.
- **other:**

**Decision:** c, on 2026-12-24. It stays Proposed until we are ready to accept it.

**Accepted on 2026-12-29**, when the manager's design was.

### 2. The manager's API protocol

The author's stated choice is ConnectRPC. Checked on 2026-12-24: there is
an official Rust implementation, `connectrpc` (the `connectrpc/connect-rust`
repository), at version 0.10.0. It calls itself pre-1.0 with an API that
"may shift", passes the ConnectRPC conformance suite, is built on Tower
and Tokio, needs Rust 1.88 (naos's minimum is 1.92), and generates code
from protobuf with a `protoc` plugin. It also serves gRPC and gRPC-Web
from the same handlers.

- **a.** ConnectRPC, with the `connectrpc` crate. One protobuf schema
  gives the server, the CLI's client and a browser's client, and a browser
  can call it with no proxy. The cost is a pre-1.0 dependency whose API
  may change, and an async runtime in the manager.
- **b.** gRPC with `tonic`. Older and stable. A browser needs gRPC-Web and
  a proxy or an extra layer.
- **c.** HTTP and JSON, written by hand. No schema, no generated clients.
- **other:**

**Decision:** a for now, on 2026-12-24. Not final: this record is not accepted.

**Changed on 2026-12-27:** other. HTTP and JSON, with the types written in
Rust, an OpenAPI document generated from them, and clients generated from
the document. The reasons and the options weighed are in DESIGN-0007,
question 18.

### 3. What the manager speaks to a VMM

- **a.** The per-VM socket as DESIGN-0006 defines it: one JSON object per
  line. The VMM stays small, synchronous, and free of protobuf, an HTTP
  stack and an async runtime.
- **b.** The manager's protocol on the per-VM socket too, so there is one
  protocol and one schema. This would reopen DESIGN-0006's question 2 and put an HTTP
  stack and an async runtime in the VMM.
- **other:**

**Decision:** a for now, on 2026-12-24, noting that it needs more investigation and research before the manager is designed.

### 4. The manager's language

- **a.** Rust, as a crate in this workspace. One language, one toolchain,
  and the VMM's definition types are shared and not written twice.
- **b.** Go. ConnectRPC began there and its Go library is 1.x. The
  definition types would be written in both languages, or generated from
  a schema that the VMM then also has to read.
- **other:**

**Decision:** a, on 2026-12-24. Rust by preference. If ConnectRPC turns out not to suit Rust, the protocol is what gets looked at again, later.

**On 2026-12-27:** still Rust, confirmed when the protocol changed
(question 2). Programs above the API can be in any language, through a
generated client.

### 5. How VMMs outlive the manager

- **a.** The manager starts each VMM as a process that does not depend on
  it (its own session, and under systemd its own scope), keeps every
  VMM's socket in one directory, and on starting again reads that
  directory and asks each socket what it holds.
- **b.** Each VMM is a unit of the host's service manager, which the
  manager creates and removes. The host supervises and restarts; the
  manager asks the host what is running.
- **c.** VMMs are the manager's children and stop with it. Simplest, and
  it gives up the first of the manager's three properties.
- **other:**

**Decision:** a, on 2026-12-24.

### 6. Crate names

When this question was asked the author's picture had `naos-vmm` as the
VMM. Today the VMM is `naos-linux`, and [[0009-naos-vmm-hypervisor-abstraction-layer]] uses the
name `naos-vmm` for something else: the hypervisor trait to be extracted
once a macOS backend exists.

- **a.** Record the intent now and rename nothing yet: `naos-vmm` will be
  the VMM, `naos-manager` the manager, and ADR-0009's trait crate takes
  another name (say `naos-hypervisor`) when it is written. ADR-0009 gets a
  dated note. `naos-linux` is renamed when the manager's design is done,
  so the rename happens once.
- **b.** Rename `naos-linux` to `naos-vmm` now, before IMPL-0006 touches
  most of its files.
- **c.** Keep ADR-0009's meaning of `naos-vmm`, and find another name for
  the VMM binary.
- **other:**

**Decision:** other, on 2026-12-24. `naos-vmm` is left alone and keeps the meaning ADR-0009 gives it. The VMMs are `naos-linux` and `naos-macos`, one for each host, and are not renamed.

### 7. When the manager is designed

- **a.** After IMPL-0006's Phase 2, when a real per-VM socket exists to
  design against. Phases 3 and 4 can go on beside it.
- **b.** After all of IMPL-0006.
- **c.** Now, beside IMPL-0006's Phase 1.
- **other:**

**Decision:** other, on 2026-12-24. Before or after IMPL-0006 by preference; in the middle of it if it has to be.

## References

- [[0011-one-process-per-vm]]: the process model, and the manager as a
  separate program
- DESIGN-0006 and IMPL-0006, `0006-vm-definition-and-control-socket.md`
  under `docs/design/` and `docs/impl/`: layer 1
- [[0002-microvm-first-incremental-milestone-ladder]]
- [[0008-observability-and-metrics-via-rondo]]
- [[0009-naos-vmm-hypervisor-abstraction-layer]]
- [[0010-guest-isolation-jailer]]
- DESIGN-0007, `docs/design/0007-naos-manager.md`: the manager
- [[0012-federated-hosts-before-a-replicated-cluster]]: hosts joined
- `connectrpc/connect-rust`, the Rust implementation of ConnectRPC, for
  the protocol not taken
- `ARCHITECTURE.md` — "Open architectural questions" (process model, API
  surface)
