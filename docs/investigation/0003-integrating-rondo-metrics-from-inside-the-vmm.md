---
id: INV-0003
title: "Integrating rondo: metrics from inside the VMM"
status: Open
author: Donald Gifford
created: 2026-12-30
---

<!-- markdownlint-disable-file MD025 MD041 -->

# INV-0003: Integrating rondo: metrics from inside the VMM

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Question](#question)
- [Hypothesis](#hypothesis)
- [Context](#context)
- [Approach](#approach)
- [Environment](#environment)
- [Findings](#findings)
  - [1. The dependency is small](#1-the-dependency-is-small)
  - [2. A record is cheap, and the clock is what costs](#2-a-record-is-cheap-and-the-clock-is-what-costs)
  - [3. A record is a gauge, and the store has one writer](#3-a-record-is-a-gauge-and-the-store-has-one-writer)
  - [4. A second process can read a live store](#4-a-second-process-can-read-a-live-store)
  - [5. Pauses, restarts and versions](#5-pauses-restarts-and-versions)
  - [6. Size](#6-size)
  - [7. What rondo lacks for this](#7-what-rondo-lacks-for-this)
  - [Not checked](#not-checked)
- [Conclusion](#conclusion)
- [Recommendation](#recommendation)
- [Open Questions](#open-questions)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:question:start-->
## Question

Can naos use rondo, as it is today, to keep a time series of what a VM
does, written from inside the VMM and read by the manager? In particular:

1. Can `naos-linux` take rondo as a dependency: the minimum Rust version,
   the licence check, and how many crates it adds?
2. What does one recorded value cost, and can it be afforded on the vCPU
   and device paths?
3. rondo has one writer. `naos-linux` has three threads. How does a value
   get from a thread to the store?
4. Can a second process, `naosd`, read a store while the VMM writes it,
   as DESIGN-0007 assumes?
5. What happens to a store across a pause, a stop and a start, and a new
   version of the VMM?
6. What is missing in rondo for this, and what would naos have to work
   around?

<!--docz:question:end-->

<!--docz:hypothesis:start-->
## Hypothesis

Yes to 1 and 2: rondo was written for this use, and its own numbers say a
write is a few nanoseconds. Unsure of 3 and 4. rondo's demo VMM puts the
store behind a mutex and serves it from the same process, so nothing in
rondo has yet been read by a second process. Expected 6 to be a short list
of things a library at version 0.0.1 has not needed so far.

<!--docz:hypothesis:end-->

<!--docz:context:start-->
## Context

ADR-0008 records the intent to take metrics from rondo and waits for two
things: a manager to expose them, and something worth measuring. Both now
exist. The manager is built (DESIGN-0007, IMPL-0007), and a VM has a
disk, a network card and a life that the manager follows.

DESIGN-0007 already leans on rondo in one sentence. It says a VM's state
is told by the VMM as it changes, and that numbers over time "go another
way: a store inside the VMM that is read from its files". Nothing has
checked that a store can be read from its files while it is written.

**Triggered by:** [[0008-observability-and-metrics-via-rondo]], and the
section "Watching a VMM" of [[0007-naos-manager]].

How the pieces would sit, if the hypothesis holds:

```mermaid
flowchart LR
    subgraph vmm["naos-linux, one for each VM"]
        vcpu["vCPU thread"] -- "counters" --> cnt[("atomics")]
        dev["event loop:<br/>disk, network"] -- "counters" --> cnt
        cnt -- "once a second" --> rec["record"]
    end
    rec -- "mmap" --> files[("the VM's store<br/>meta.json, tier_N.slab")]
    files -- "mmap" --> mgr["naosd"]
    mgr -- "HTTP, JSON" --> cli["naos, or anything<br/>that speaks the API"]
    files -. "by hand" .-> rcli["rondo-cli"]
```

<!--docz:context:end-->

<!--docz:approach:start-->
## Approach

1. Read rondo: its public API, what `Store::open` and a write do, and how
   its own demo VMM embeds it.
2. Check the dependency: `cargo check` of rondo on Rust 1.92, which was
   naos's minimum then, and the crates rondo needs that `naos-linux` does not
   have already.
3. Write a spike outside the repository, three small programs against
   rondo's source:
   - a **writer** that opens a store, registers two series and records
     both once a second, with a pause of four seconds on request;
   - a **reader**, another process, that opens the same directory and
     prints what the finest tier holds for each series;
   - a **cost** program that times twenty million records, alone, behind
     a mutex, and with the clock read each time, beside an atomic add.
4. With those: read a store while it is written, read one without write
   permission, read across a pause, run the writer a second time on the
   same store, open with a schema that differs, and look at the files.
5. Run rondo's own command-line tool on the spike's store.

The spike is not in this repository. It is 150 lines and is described
closely enough here to be written again.

<!--docz:approach:end-->

<!--docz:environment:start-->
## Environment

| Component | Version / Value |
| --------- | --------------- |
| rondo | 0.0.1, the repository at `841abd7` (2026-02-08). crates.io has 0.0.1 as well |
| rondo's features | none: `prometheus-remote-write` was not turned on |
| Rust | 1.100.1 for the spike, 1.92 for the minimum-version check |
| Host | Linux 6.18, x86_64, AMD Ryzen 7 6800H |
| Schema in the spike | one schema of 30 series: 1 s for 10 min, 10 s for 6 h, 5 min for 7 d |

<!--docz:environment:end-->

<!--docz:findings:start-->
## Findings

### 1. The dependency is small

- rondo builds on Rust 1.92 (`cargo check`). Its workspace says 1.93,
  and the crate `rondo` does not take that over, so it declares no
  minimum of its own. naos's minimum has since moved to 1.100, for
  reasons of its own, and rondo's must stay at or below it (rondo
  issue 9).
- Without features rondo needs `serde`, `serde_json`, `thiserror` and
  `memmap2`. `naos-linux` has all of them in its tree already but
  **`memmap2`**, which is one crate with one dependency, `libc`.
- The licence is MIT or Apache-2.0, and `memmap2`'s is the same, so the
  licence check passes as it is.
- The feature `prometheus-remote-write` is another matter: it brings
  `reqwest`, `prost` and `snap`, an HTTP client with TLS. That does not
  belong in a VMM.
- rondo says of itself that its API is not stable. It has no release on
  GitHub and one version on crates.io.

### 2. A record is cheap, and the clock is what costs

Twenty million records each, on one core:

| What | Time for each |
| --- | --- |
| `store.record` | 7.3 ns |
| the same behind an uncontended `Mutex` | 12.9 ns |
| the same, and `SystemTime::now()` for the timestamp | 45.8 ns |
| `AtomicU64::fetch_add`, for comparison | 1.5 ns |

A record is a write of two words to mapped memory, as rondo says. Reading
the clock costs three times what the lock and the write do together. All
of it is small beside a KVM exit, which is counted in microseconds. What
matters is below.

### 3. A record is a gauge, and the store has one writer

- `record` takes `&mut Store`. Two threads cannot record without a lock
  or without handing their values to one thread.
- A slot holds one value for one series for one interval. A second
  `record` in the same second **replaces** the first. So rondo cannot be
  given "one exit happened" a thousand times a second: it must be given
  "so many exits so far" once a second. The counting is the caller's.
- rondo's demo VMM records at every exit, behind `Arc<Mutex<..>>`, with
  two readings of the clock around it. That is the durations of the last
  exit in each second, and a lock on the vCPU path.
- Lower tiers are filled only when the caller calls `consolidate`. There
  is no thread in rondo. Something in the VMM has to call it.

This points at one shape: the vCPU thread and the devices add to atomic
counters, which costs 1.5 ns and no lock, and one place records all of
them once a second and calls `consolidate`. The event loop is the natural
place. It has no timer today, and a timer is one more descriptor in its
epoll set.

### 4. A second process can read a live store

The reader was started four seconds into a run of the writer:

```text
reader: 2 series
reader: blk_bytes_written_total []: 5 points, first Some(4096.0), last Some(20480.0), gaps(s) []
reader: vcpu_exits_total [("reason", "mmio")]: 5 points, first Some(1000.0), last Some(5000.0), gaps(s) []
```

and after the writer had ended every one of its fourteen points was
there, so the reader had disturbed nothing. DESIGN-0007's sentence holds.
Three things about it are not as one would wish:

- **A reader needs write permission.** rondo maps every file read-write.
  A copy of the store with its write bits taken away would not open:
  `failed to read slab ... Permission denied`. `naosd` runs as the user
  its VMMs run as, so it can read them. Nobody else can, and a reader is
  one bug away from writing.
- **A reader must bring the schema.** `Store::open` takes the schemas and
  refuses a store whose hash differs: `existing schema hash
  c4b629db626ee655 does not match expected 129f76fb255ae786`. rondo's
  own tool gets around this by reading `meta.json` itself and building
  the schemas from it. `naosd` would do the same, or share the schema
  with the VMM through `naos-api`.
- **Nothing keeps a reader from a half-written slot.** A write sets the
  slot's timestamp and then its value, with no lock and no sequence
  number. A reader between the two sees the new timestamp with the value
  that slot held one lap of the ring ago. This was read in the source and
  not seen happen. With one record a second the window is nanoseconds
  wide.

### 5. Pauses, restarts and versions

- **A pause is a gap.** The writer slept four seconds and recorded
  nothing: the reader showed fourteen points and one gap of five seconds.
  Nothing is filled in, which is right.
- **A store outlives its writer.** The writer was run a second time on
  the same directory. The first run's points were still there and the
  second's followed: seventeen points. A VM that is stopped and started
  keeps its history, if its VMM is given the same directory.
- **A counter starts again from nothing.** The second run's values began
  at 1000 again, below the first run's last. rondo stores what it is
  given. Whoever reads has to know that a counter that falls has been
  reset, as Prometheus does.
- **A schema that changes is refused.** A VMM whose next version has one
  more tier, or room for more series, cannot open the last version's
  store. It needs a rule: a new directory, or the old one moved aside.
- **Time is the wall clock.** A slot is found from the timestamp, so a
  host whose clock steps back writes over the past.

### 6. Size

One schema of 30 series in three tiers is 1,186,323 bytes, whatever is
written:

```text
    566 meta.json
    418 series_index.bin
    339 consolidation_cursors.json
 148984 schema_0/tier_0.slab
 535864 schema_0/tier_1.slab
 500152 schema_0/tier_2.slab
```

A slab is its slots times one more than its series times eight bytes,
and a header. So a VM costs about 1.2 MB of disk for a week of history,
and a hundred VMs 120 MB. The files are mapped, so the kernel writes
their dirty pages back when it pleases: about 250 bytes a second for
each VM.

### 7. What rondo lacks for this

In the order they would be met:

1. No way to open a store **read-only**.
2. No way to open a store **as it is**, without bringing its schemas.
3. A reader can see a **half-written slot** (finding 4).
4. `record` needs `&mut`, so there is no handle a second thread can hold.
   With a sampler (finding 3) this does not matter.
5. Its workspace says Rust 1.93 and the crate declares no minimum. A
   dependency's minimum must not be above naos's, which is now 1.100
   (rondo issue 9).
6. Its demo VMM shows a pattern, a lock and a record at every exit, that
   naos should not copy.

None of these stops an integration. The first three are better mended in
rondo than worked around in naos.

### Not checked

- A series that is registered after a reader opened the store. The reader
  loads the list of series when it opens, so it probably has to open
  again.
- Whether a slot that is written for one series on a new lap of the ring
  still shows the last lap's values for the other series. If every series
  is recorded on every tick, as a sampler does, it cannot arise.
- `drain` and the remote-write client.
- rondo inside `naos-linux` itself. The spike's writer is a loop, not a
  VMM, so what a guest sees of the cost is argued here and not measured.
- The build time and the size it adds to the VMM's binary.

<!--docz:findings:end-->

<!--docz:conclusion:start-->
## Conclusion

**Answer:** Yes, with a shape that is not the one rondo's demo shows.

rondo can be a dependency of `naos-linux` today at the cost of one new
crate. A record costs 7 ns, and a second process can read a store while
it is written, which is the thing DESIGN-0007 took on trust.

The shape that fits is: counters in atomics on the hot paths, one place in
the VMM that records them all once a second and consolidates, a store in
the VM's own directory, and `naosd` reading the files. What rondo is
missing is on the reader's side, and is small.

<!--docz:conclusion:end-->

<!--docz:recommendation:start-->
## Recommendation

1. Mend rondo first, in rondo: a read-only open (rondo issue 6), an open
   that reads the schema from the store (issue 7), and a write that a
   reader cannot see half of (issue 8).
   Then release it as 0.1.0. Each is small, and each is a thing naos
   would otherwise carry a workaround for.
2. Write a design for the integration, from the open questions below.
   ADR-0008 can be accepted with it.
3. Keep `prometheus-remote-write` out of the VMM. If metrics are to leave
   the host, that is the manager's work or a program of its own.

<!--docz:recommendation:end-->

## Open Questions

For the design that follows. In each, **a** is the recommendation. Each
says what Firecracker and Cloud Hypervisor do, neither of which keeps a
time series: Firecracker writes its counters as a line of JSON to a file
or a FIFO every sixty seconds and when asked (`FlushMetrics`), and Cloud
Hypervisor answers `vm.counters` on its API with the devices' counters
as they are at that moment.

### 1. How a value gets from a thread to the store

- **a.** Atomic counters on the vCPU and device paths, and one place that
  records all of them once a second and consolidates. No lock on a hot
  path, and every series has a value in every slot.
- **b.** The store behind a mutex, and a record wherever something
  happens, as rondo's demo does.
- **c.** A thread of its own for the store, fed through a channel.
- Other.

Firecracker and Cloud Hypervisor: both keep atomic counters that the hot
paths add to and something else reads, which is a.

### 2. Which thread records

- **a.** The event loop, on a timer added to its epoll set. No new
  thread, and no lock, since it is the one that would record.
- **b.** A new thread that only samples.
- **c.** The control thread.
- Other.

Firecracker and Cloud Hypervisor: Firecracker flushes from a timer on its
event loop, which is a. Cloud Hypervisor has no timer: it reads the
counters when it is asked.

### 3. Where a VM's store is kept

- **a.** In the VM's directory under the state directory, beside
  `console.log`, and kept across stops and starts until `naos rm`. A week
  of history is of use only if it is still there.
- **b.** In the runtime directory, on a tmpfs: no disk writes, and gone
  at a reboot.
- **c.** A new store for every run.
- Other.

Firecracker and Cloud Hypervisor: neither keeps history. Firecracker's
metrics file is wherever its caller says, which is nearest to a.

### 4. Who reads a store

- **a.** `naosd`, from the files, behind a route such as
  `GET /v1/vms/{name}/metrics`. A VMM that has ended can still be read,
  and the VMM gains no code for reading.
- **b.** The VMM, through a request on its control socket.
- **c.** Nobody but `rondo-cli`, to begin with.
- Other.

Firecracker and Cloud Hypervisor: Cloud Hypervisor is b, on demand.
Firecracker leaves reading to whoever has the file, which is c.

### 5. Whether a VMM without a manager records

- **a.** Only when it is told where: a flag, `--metrics <DIR>`, and a
  field of the definition. `naosd` always gives one. A bare `naos-linux`
  writes no files it was not asked for.
- **b.** Always, to a directory it chooses.
- **c.** A cargo feature, off by default.
- Other.

Firecracker and Cloud Hypervisor: Firecracker is a, with `--metrics-path`
or `PUT /metrics`. Cloud Hypervisor always counts and never writes.

### 6. What rondo lacks

- **a.** Mend it in rondo before the integration: read-only open, open
  without schemas, a write that cannot be half seen. Release 0.1.0.
- **b.** Work around it in naos and mend rondo later.
- **c.** Take what naos needs of rondo's file format into naos.
- Other.

Firecracker and Cloud Hypervisor: not applicable. Neither uses a store.

### 7. What is measured first

- **a.** A short list that the VMM can count for nothing: vCPU exits by
  kind, time in the guest, disk requests and bytes each way, network
  frames and bytes each way, and the VMM's own memory. About fifteen
  series, in a schema with room for thirty.
- **b.** Everything rondo's demo records, with the durations of single
  exits and requests.
- **c.** One series, to prove the path, and the rest later.
- Other.

Firecracker and Cloud Hypervisor: Cloud Hypervisor's counters are a,
for each device. Firecracker has several hundred.

### 8. Counters or rates

- **a.** Store counters, so many since the VMM started, and consolidate
  with `Last`. Whoever reads works out a rate and knows that a counter
  that falls was reset. Nothing is lost when a second is missed.
- **b.** Store the change in each second, and consolidate with `Sum`.
- **c.** Store rates.
- Other.

Firecracker and Cloud Hypervisor: Cloud Hypervisor is a. Firecracker
writes the change since its last flush, which is b.

### 9. A store from another version of the VMM

- **a.** A store whose schema is not this VMM's is moved aside under a
  name with its hash, and a new one is begun. Nothing is deleted, and a
  start never fails for it.
- **b.** The start fails and says why.
- **c.** The old store is removed.
- Other.

Firecracker and Cloud Hypervisor: not applicable.

### 10. Metrics that leave the host

- **a.** Not in the first version. Later, from `naosd` or a program
  beside it, with rondo's `drain`. Never from the VMM.
- **b.** Prometheus remote write from `naosd` in the first version.
- **c.** A `/metrics` page for Prometheus to scrape.
- Other.

Firecracker and Cloud Hypervisor: neither sends metrics anywhere. Both
leave that to what runs them, which is a.

### 11. ADR-0008

- **a.** Accept it with the design, once these are answered.
- **b.** Accept it now.
- **c.** Leave it proposed until metrics are built.
- Other.

Firecracker and Cloud Hypervisor: not applicable.

<!--docz:references:start-->
## References

- [[0008-observability-and-metrics-via-rondo]]
- [[0007-naos-manager]], "Watching a VMM"
- [[0007-management-and-control-api]]
- rondo: <https://github.com/donaldgifford/rondo>, and its
  `docs/storage-format.md` and `docs/architecture.md`
- Firecracker's metrics:
  <https://github.com/firecracker-microvm/firecracker/blob/main/docs/metrics.md>
- Cloud Hypervisor's API, `vm.counters`:
  <https://github.com/cloud-hypervisor/cloud-hypervisor/blob/main/docs/api.md>

<!--docz:references:end-->
