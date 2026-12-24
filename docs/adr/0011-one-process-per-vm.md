---
id: ADR-0011
title: "One process per VM"
status: Proposed
author: Donald Gifford
created: 2026-12-24
---
<!-- markdownlint-disable-file MD025 MD041 -->

# 0011. One process per VM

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

What naos is today: `naos-linux` is a program that takes one VM's settings
as arguments, runs that VM in the foreground with the terminal as its
console, and exits when the guest stops. It has one vCPU thread and one
event-loop thread. Nothing in it is shared between VMs, because there is
never more than one.

What naos is for ([[0001-naos-is-one-platform-learning-and-homelab]]): one
operator running their own workloads on a homelab, in code that stays
readable.

## Decision

**A naos process runs exactly one VM, for that VM's whole life.** When the
guest stops, the process exits, and its exit status says how. This is what
naos does now; the decision is to keep it and to build on it.

What follows from it:

- **Many VMs are many processes.** Starting, stopping, restarting and
  listing them is the job of something outside the VMM. On a homelab host
  that something already exists: the service manager (systemd). naos does
  not grow a supervisor of its own until a need appears that a service
  manager cannot meet.
- **Control is per VM.** Whatever control surface
  [[0007-management-and-control-api]] settles on (a definition file, a
  socket) belongs to one process and speaks about one VM.
- **Host setup stays outside.** Anything that needs privilege or is shared
  between VMs, such as making a tap, is done before naos starts, as
  `scripts/naos-net.sh` does now. naos attaches to what it is given.
- **A daemon is not ruled out, only kept out of the VMM.** If one is ever
  wanted, it is a separate program that starts naos processes. It would not
  move VMs into its own address space.

## Consequences

### Positive

- **A fault is one VM's fault.** A bug or a panic in the VMM takes down one
  guest. In a shared process it would take down all of them.
- **Confinement has an obvious unit.** A jailer
  ([[0010-guest-isolation-jailer]]) confines a process. With one VM per
  process, each guest gets its own sandbox, its own user and its own
  resource limits, with the kernel's ordinary tools.
- **The host's tools already work.** `ps`, `kill`, cgroups, the journal and
  exit statuses each describe one VM, with nothing to build.
- **No shared state in the VMM.** There is no table of VMs to lock, no
  lifetime longer than a guest's, and no upgrade that must keep guests
  alive. The code stays as small as it is.
- **Upgrades are per VM.** A new naos binary is used by the next VM that
  starts. Running guests are untouched.

### Negative

- **No single place knows every VM.** "What is running?" is answered by the
  service manager or by looking at processes, not by naos.
- **Shared resources need an outside hand.** Address allocation, taps and
  bridges for many guests, and disk images have to be arranged by scripts
  or a later tool. Today the guest's address is fixed and one tap carries
  one guest.
- **Nothing outlives the process.** A VM that should come back after a host
  reboot needs a unit file or similar, written by the operator.
- **A control surface per VM** means one socket or file per guest to find
  and name.

### Neutral

- Memory and start-up cost per process are small beside a guest's own
  memory, and matter only at a scale naos does not aim for.
- The terminal-as-console behaviour suits one foreground VM. Running
  unattended under a service manager will need the console to go somewhere
  else, which is work for [[0007-management-and-control-api]] and not
  decided here.

## Alternatives Considered

- **One daemon holding many VMs in its own process.** One program to talk
  to, and one place that knows every VM. Rejected: a fault in any device
  model stops every guest, a jailer can no longer separate guests from each
  other, and the VMM gains shared state, locking and a lifetime to manage.
  None of the VMMs naos learns from (Firecracker, Cloud Hypervisor, crosvm,
  QEMU) works this way.
- **A daemon that supervises one naos process per VM, now.** This is how
  libvirt runs QEMU, and it is compatible with this decision. Rejected for
  now as premature: a service manager already supervises processes, and
  there is not yet a need it fails to meet. Building the daemon first would
  mean designing its API before knowing what one VM's control surface is.
- **Leave it open.** Rejected: [[0007-management-and-control-api]] cannot
  be designed without it, and every month of work on the present shape
  makes the first option more expensive.

## References

- `ARCHITECTURE.md` — "Open architectural questions" (process model)
- [[0001-naos-is-one-platform-learning-and-homelab]]
- [[0002-microvm-first-incremental-milestone-ladder]]
- [[0007-management-and-control-api]]
- [[0008-observability-and-metrics-via-rondo]]
- [[0010-guest-isolation-jailer]]
