---
id: ADR-0011
title: "One VM per VMM process"
status: Proposed
author: Donald Gifford
created: 2026-12-24
---
<!-- markdownlint-disable-file MD025 MD041 -->

# 0011. One VM per VMM process

<!--toc:start-->
- [Status](#status)
- [Context](#context)
- [Decision](#decision)
- [Consequences](#consequences)
  - [Positive](#positive)
  - [Negative](#negative)
  - [Neutral](#neutral)
- [Alternatives Considered](#alternatives-considered)
- [References](#references)
<!--toc:end-->

## Status

Proposed

## Context

`ARCHITECTURE.md` lists the process model as an open question: is naos one
process per VM, or a long-running daemon that holds many VMs? It said the
question could wait. It no longer can. The milestone ladder
([[0002-microvm-first-incremental-milestone-ladder]]) is finished: a guest
boots from a disk, has a network card, and can be reached by SSH. The next
work, a way to define and control VMs
([[0007-management-and-control-api]]), names this decision as the thing it
waits for, and the jailer ([[0010-guest-isolation-jailer]]) and metrics
([[0008-observability-and-metrics-via-rondo]]) are shaped by it too.

What naos is today: `naos-linux` takes one VM's settings as arguments, runs
that VM in the foreground with the terminal as its console, and exits when
the guest stops. Nothing can be asked of it while it runs. Two guests with
network cards cannot run at once, because the tap's name and the guest's
address are fixed.

What naos is for ([[0001-naos-is-one-platform-learning-and-homelab]]):
microVMs on a homelab, many of them, automatable and manageable, in code
that stays readable.

What the two VMMs naos learns most from do, read from their documentation
on 2026-12-24:

- **Firecracker.** "Each Firecracker process encapsulates one and only one
  microVM", and "each microVM exposes a host-facing API via an in-process
  HTTP server" on a Unix socket. A JSON file can stand in for the API. The
  process ends with its microVM. A separate `jailer` program confines it.
  Taps are made by the host, one per microVM. Running many is left to
  other projects (Kata Containers, firecracker-containerd).
- **Cloud Hypervisor.** Also one VM per process: its API (`vm.create`,
  `vm.boot`, `vm.delete`) names no VM, because there is only one. The
  difference is that the process and the VM have separate lives. The VMM
  can start with no VM, be given one over its socket, delete it, and be
  given another. Arguments can only launch; everything after that goes
  through the socket.

Neither holds several VMs in one process, and neither contains the program
that manages a fleet.

## Decision

1. **One VM per VMM process.** A naos VMM process holds at most one VM at a
   time. Many VMs are many processes, and nothing in naos limits how many
   run at once.

2. **The VMM may outlive its VM.** The VM is a thing inside the process
   with a life of its own, as in Cloud Hypervisor: the process can exist
   with no VM yet, and can be given another when one has stopped. Started
   from arguments alone, as now, naos still exits when the guest stops;
   that is the case with nobody to give it another.

3. **Each VMM has a control surface for its one VM**: a definition file to
   start from and a socket to be asked things on. This is the next
   milestone, designed in [[0007-management-and-control-api]]. Point 2 has
   no meaning until it exists.

4. **The manager is a separate program, and comes later.** Knowing every
   VM, giving each its tap, address and disk, and starting and stopping VMM
   processes is the work of a naos crate above the VMM (`ARCHITECTURE.md`
   foresees `naos-cli` and `naos-api`). It uses the control surface of
   point 3, so it cannot come first. It is part of naos, not left to the
   host's service manager.

5. **Host setup stays outside the VMM.** What needs privilege or is shared
   between VMs, such as making a tap, is done before the VMM starts: by
   `scripts/naos-net.sh` now, by the manager later. The VMM attaches to
   what it is given.

## Consequences

### Positive

- **A fault is one VM's fault.** A bug or a panic in the VMM takes down one
  guest. In a shared process it would take down all of them.
- **Confinement has an obvious unit.** A jailer
  ([[0010-guest-isolation-jailer]]) confines a process, so each guest gets
  its own sandbox, user and resource limits.
- **The host's tools already work.** `ps`, `kill`, cgroups and exit
  statuses each describe one VM.
- **A VM can be replaced without replacing its process.** A guest's reboot
  can become a real reboot, where today naos exits. A VM can be stopped and
  defined again over the same socket. A VMM can wait, empty, for a VM that
  arrives later: restored from a snapshot, or one day moved from another
  host, which needs a process already listening.
- **No shared state between VMs** in the VMM: no table of VMs to lock.

### Negative

- **More states to get right.** "A VMM with no VM" and "a VM that has
  stopped, in a VMM that has not" do not exist today. Everything a VM owns
  (memory, vCPU thread, devices, file descriptors, the terminal's mode)
  must be given back when the VM goes, not when the process does. Today
  the process exiting does that for free.
- **Reuse weakens confinement.** A process that has run one guest and then
  runs another carries whatever the first did to it. Firecracker ends the
  process with the microVM for this reason. Where guests are not trusted,
  the manager should start a new process for each.
- **Until the manager exists, running many VMs is manual**: one tap, one
  address and one command per guest, by hand.
- **A control surface per VM** means one socket per guest to name and find.

### Neutral

- Snapshot and restore do not depend on point 2. Firecracker restores a
  snapshot into a new process. Point 2 makes restoring into a running VMM
  possible; it is not what makes snapshots possible. naos has no snapshot
  design yet.
- Memory and start-up cost per process are small beside a guest's memory.
- The terminal-as-console suits one foreground VM. An unattended VMM needs
  the console to go elsewhere, which [[0007-management-and-control-api]]
  must settle.

## Alternatives Considered

- **One daemon holding many VMs in its own process.** One program to talk
  to, and one place that knows every VM. Rejected: a fault in any device
  model stops every guest, a jailer can no longer separate guests from each
  other, and the VMM gains shared state and locking. Neither Firecracker
  nor Cloud Hypervisor works this way.
- **The process ends with its VM, always (Firecracker's rule).** Simpler:
  no empty VMM, and exit cleans everything up. Rejected as the rule, kept
  as the behaviour when naos is started from arguments. Making the VM's
  life separable later, after a control surface and a manager had been
  built on the other assumption, would cost more than doing it now.
- **Leave many VMs to the host's service manager.** An earlier draft of
  this record said so. Rejected: running many VMs manageably is a goal of
  naos, not something to hand to another tool.
- **Build the manager first.** Rejected: it would have nothing to talk to.
  The per-VM control surface is what a manager is made of.

## References

- `ARCHITECTURE.md` — "Open architectural questions" (process model)
- Firecracker: `docs/design.md`, `docs/getting-started.md`,
  `docs/network-setup.md`, `FAQ.md` in `firecracker-microvm/firecracker`
- Cloud Hypervisor: `docs/api.md` and
  `vmm/src/api/openapi/cloud-hypervisor.yaml` in
  `cloud-hypervisor/cloud-hypervisor`
- [[0001-naos-is-one-platform-learning-and-homelab]]
- [[0002-microvm-first-incremental-milestone-ladder]]
- [[0007-management-and-control-api]]
- [[0008-observability-and-metrics-via-rondo]]
- [[0010-guest-isolation-jailer]]
