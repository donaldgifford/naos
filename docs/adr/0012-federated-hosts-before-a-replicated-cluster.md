---
id: ADR-0012
title: "Federated hosts before a replicated cluster"
status: Proposed
author: Donald Gifford
created: 2026-12-27
---

<!-- markdownlint-disable-file MD025 MD041 -->

# ADR-0012: Federated hosts before a replicated cluster

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Summary](#summary)
- [Context](#context)
- [Decision](#decision)
  - [Supporting Data](#supporting-data)
- [Consequences](#consequences)
  - [Positive](#positive)
  - [Negative](#negative)
  - [Neutral](#neutral)
- [Alternatives Considered](#alternatives-considered)
- [Open Questions](#open-questions)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:summary:start-->
## Summary

When naos hosts are joined together, each host goes on owning its own VMs
and nothing is replicated between them. Joining adds three things to a
host's manager: it knows the other hosts, it passes a request on to the
host that owns the VM, and it merges every host's answer into one. A
store shared by all hosts, with a quorum, is left until moving a VM
between hosts asks for it.

<!--docz:summary:end-->

<!--docz:context:start-->
## Context

naos has three layers (DESIGN-0007, `docs/design/0007-naos-manager.md`):
a VMM process for each VM, a manager (`naosd`) for each host, and hosts
joined together. The first is built and the second is designed. This
record is about the third, and is written now because the second has to
leave room for it.

What the author wants from it, said on 2026-12-27:

- A host is a simple thing that makes VMs and has an API. It runs the
  same way alone as it does joined to others.
- Joined, any host's API shows every host, as Proxmox VE does.
- It is the same program in Rust, configured to join, and not a second
  product.
- Later, perhaps, VMs that move between hosts. And short-lived VMs, CI
  jobs for instance, put on whichever host has room, which needs each
  host to say how much it has.
- Things like a service that scales groups of VMs are not the manager's
  job. They are separate programs that sign in to the API and build on
  what it offers.

The question that shapes everything else is whether hosts share state.

```mermaid
flowchart TB
    asg["a scaling service, a web UI<br/>(separate programs)"] -- "HTTP, JSON, a token" --> a
    subgraph joined["hosts, joined"]
        a["naosd on node1<br/>owns its VMs"]
        b["naosd on node2<br/>owns its VMs"]
        c["naosd on node3<br/>owns its VMs"]
        a <-- "passes requests on,<br/>merges lists" --> b
        a <--> c
        b <--> c
    end
```

<!--docz:context:end-->

<!--docz:decision:start-->
## Decision

1. **Hosts are federated first.** A host is the only place its VMs'
   records are kept, joined or not. Nothing about a VM is copied to
   another host.
2. **Joining is a mode of `naosd`.** The same binary, told about other
   hosts. A host that is not joined behaves exactly as DESIGN-0007 says,
   and a host that is joined runs its own VMs in exactly the same way.
   Hosts learn of each other, and notice one that has gone, by SWIM
   gossip.
3. **Any host answers for all of them.** A request about a VM on another
   host is passed on to that host. A list is every host's list, merged.
   The API is the single host's API, with the host's name on each VM.
4. **A host that cannot be reached is shown as such.** Its VMs are listed
   as unknown, from what was last seen, and cannot be changed until it
   answers again. Its guests keep running: nothing on another host can
   stop them, and nothing tries to start them elsewhere.
5. **A host says how much room it has**, and choosing where a VM goes is
   reading that from every host and picking one. Policy beyond that (a
   group of VMs kept at a size, scaling on load) belongs to programs
   above the API.
6. **A replicated store is a later decision**, taken when moving a VM
   between hosts, or starting a dead host's VMs elsewhere, is wanted.
   Both need every host to agree on who owns a VM, which federation does
   not give. When it comes, the agreement is by Raft among three or five
   hosts, beside the gossip and not in place of it.
7. **Hosts prove who they are to each other.** Joining is done with a
   token, and from then on hosts talk over TLS with certificates on both
   sides. Clients on the network use a token, as they do with one host.

8. **All of this is in `naosd`, and none of it is in the VMM.**
   `naos-linux` runs one VM and is spoken to on a Unix socket on its own
   host, by its own host's manager. It never listens on a network, holds
   no certificate, and does not know that other hosts exist. "A host", to
   the others, is that host's `naosd`. Members, certificates, passing
   requests on, choosing a host, and any store shared later are the
   manager's.

### Supporting Data

- **Proxmox VE replicates.** As understood, and not read again for this
  record: every node holds a copy of the cluster's configuration in a
  shared file system, kept the same by a membership and quorum layer.
  That is what lets a VM move and lets high availability work. Its costs
  are a quorum (a cluster that loses it can no longer be changed), an odd
  number of nodes or a tie-breaker, and fencing before a VM is started
  elsewhere.
- **What the first uses need.** Seeing every host from one place, and
  putting a new VM where there is room, need no agreement between hosts:
  each answers for itself. Only moving a VM, or taking one over, needs
  two hosts to agree that one has let go before the other takes hold.
- **What others use when they do share state.** From the author's
  assistant's knowledge on 2026-12-27, and not read again for this
  record:

  | System | Shared state | Who votes |
  | --- | --- | --- |
  | Proxmox VE | A replicated configuration file system on corosync | Every node |
  | Kubernetes, k3s | etcd (Raft) | 3 or 5 control nodes |
  | Nomad, Consul | Raft, with gossip (SWIM) for membership | 3 or 5 servers |
  | Incus | SQLite replicated with Raft | 3 voters, the rest standing by |
  | Ceph | Paxos | 3 or 5 monitors |

  Raft is what new systems choose. Only a few nodes vote, and the hosts
  that run workloads report to them. Who is alive is often found by a
  separate and cheaper means, gossip, which needs no quorum and can
  decide nothing. Nobody writes consensus themselves.
- **The stages for naos.** One host needs neither gossip nor Raft.
  Hosts joined need gossip (SWIM) and no Raft. VMs that move need both:
  Raft among three or five voting hosts, from an existing library, beside
  the gossip.
- **naos-linux cannot move a VM yet.** There is no snapshot and no
  migration. Until there is, a replicated store would have nothing to
  do.

<!--docz:decision:end-->

<!--docz:consequences:start-->
## Consequences

<!-- What becomes easier or more difficult to do because of this change? -->

<!--docz:positive:start-->
### Positive

- No consensus, no quorum, and no way for two hosts to disagree about a
  VM, because only one of them has it.
- A host is never made unusable by another host being down.
- The single-host manager is built first and is not changed by joining.
- One host is the whole system for someone with one host.

<!--docz:positive:end-->

<!--docz:negative:start-->
### Negative

- A host that is down takes the knowledge of its VMs with it. What the
  others show is a memory.
- No VM moves between hosts, and none is started elsewhere when its host
  dies.
- A list costs a request to every host, and is as slow as the slowest
  one that still answers.
- Moving to a replicated store later is real work, and the records each
  host keeps will have to be brought into it.

<!--docz:negative:end-->

<!--docz:neutral:start-->
### Neutral

- How much of a host is in use over time is metrics
  ([[0008-observability-and-metrics-via-rondo]]). What a host says about
  its room here is only what its manager already knows: memory, memory
  given out, CPUs, VMs.
- The network between VMs on different hosts is not decided here.

<!--docz:neutral:end-->
<!--docz:consequences:end-->

<!--docz:alternatives:start-->
## Alternatives Considered

- **A replicated store from the start**, as Proxmox VE has. Rejected for
  now: it pays for moving VMs before a VM can be moved.
- **A separate control-plane program** that the hosts report to.
  Rejected: it is one more thing to run and to keep alive, and with it a
  single host is no longer the whole system. Programs above the API are
  still welcome, and are not what holds the hosts together.
- **No joining at all**, with a client that is given a list of hosts.
  Enough for a few hosts, and it puts the list, the tokens and the
  merging in every client.

## Open Questions

Each question has lettered options. **a** is the recommendation, the
others are alternatives, and **other** is for an answer not listed.

Under each question is whether Firecracker or Cloud Hypervisor does what
is recommended. They are VMMs for one VM on one host, so here they mostly
have nothing to say, and the systems to compare with are those in
"Supporting Data".

### 1. Whether hosts share state

- **a.** Federate first, as above. Replicate when moving a VM asks for
  it.
- **b.** Replicate from the start.
- **other:**

**Firecracker and Cloud Hypervisor:** neither knows of any other host. No
comparison applies.

**Decision:** a, on 2026-12-29.

### 2. How a host knows the others

The recommendation was changed on 2026-12-29 from a list that hosts hand
to each other to the protocol others use for it.

Two jobs are easily taken for one. Membership is who is in and who is
alive, and gossip does it with no quorum. Consensus is one agreed answer,
such as who owns a VM, and needs a quorum. Raft and Paxos are consensus,
and are not ways to gossip.

- **a.** SWIM gossip, started by a `join` call that carries a token. It
  gives the member list and notices a host that has gone, and what a host
  has room for can travel with it. Which library, or whether something
  smaller will do for a few hosts, is for the design.
- **b.** A list in each host's configuration file, kept the same by
  whatever configures the hosts.
- **c.** The member list kept in a store that every host agrees on by
  consensus. This is option b of question 1.
- **other:**

**Firecracker and Cloud Hypervisor:** neither has members. Does not
apply. Of the systems that do: a is Consul's and Nomad's (Serf, which is
SWIM), where every agent gossips and only a few servers run Raft. c is
Vault's and OpenBao's, which have no gossip because every node holds a
copy of everything. (From knowledge, not read again.) Rust libraries for
SWIM exist (`foca`, `memberlist`), seen on crates.io on 2026-12-29 and
not tried.

**Decision:** a, on 2026-12-29. SWIM for membership. If a shared store is
ever added (decision 6), its consensus is Raft, among a few hosts and
from a library (`openraft` is one), and not Paxos.

### 3. How hosts trust each other

- **a.** The first host makes a certificate authority. A join token lets
  a new host have a certificate signed. Hosts then talk over TLS with
  certificates on both sides.
- **b.** One secret shared by all hosts, sent over TLS.
- **c.** Nothing in naos: the hosts are on a private network or a
  WireGuard mesh that is trusted.
- **other:**

**Firecracker and Cloud Hypervisor:** neither talks to another host,
except Cloud Hypervisor during a live migration, where the two ends are
told about each other by whoever runs them. Does not apply.

**Decision:** a, on 2026-12-29: certificates on both sides, between managers.

### 4. Where a VM's host is chosen

- **a.** In `naosd`, and only simply: a create that names no host goes to
  the one with the most free memory. Every host's room is in the API for
  anything that wants to choose better. Groups and scaling are programs
  above.
- **b.** Never in `naosd`: a create always names a host, and choosing is
  entirely the caller's.
- **c.** A scheduler in `naosd`, with policies.
- **other:**

**Firecracker and Cloud Hypervisor:** neither chooses. A microVM starts on
the host its VMM was started on.

**Decision:** a, on 2026-12-29.

### 5. What a VM is called across hosts

- **a.** `host/name`. A name is unique on its host, as DESIGN-0007 has
  it, and nothing needs agreeing.
- **b.** A name is unique across all hosts. Friendlier, and it needs
  every host to agree before a create, which is the consensus this
  record puts off.
- **other:**

**Firecracker and Cloud Hypervisor:** Firecracker's `--id` is unique on
its host and nothing more, which is a's rule.

**Decision:** a, on 2026-12-28, with question 15 of DESIGN-0007.

### 6. When this is designed

- **a.** After the single-host manager runs VMs. This record is accepted
  or changed then, and a design follows.
- **b.** Now, alongside DESIGN-0007.
- **other:**

**Firecracker and Cloud Hypervisor:** does not apply.

**Decision:** a, on 2026-12-29.

<!--docz:alternatives:end-->

<!--docz:references:start-->
## References

- DESIGN-0007, `docs/design/0007-naos-manager.md`: the manager on one
  host, and what it leaves room for
- [[0007-management-and-control-api]]: the layers
- [[0011-one-process-per-vm]]: one VM for each VMM process
- [[0008-observability-and-metrics-via-rondo]]: use over time

<!--docz:references:end-->
