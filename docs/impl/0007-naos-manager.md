---
id: IMPL-0007
title: "naos manager"
status: Completed
author: Donald Gifford
created: 2026-12-29
---

<!-- markdownlint-disable-file MD024 MD025 MD041 -->

# IMPL-0007: naos manager

<!--toc:start-->
<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
- [Objective](#objective)
- [Scope](#scope)
  - [In Scope](#in-scope)
  - [Out of Scope](#out-of-scope)
- [Implementation Phases](#implementation-phases)
  - [Phase 0: A spike, thrown away](#phase-0-a-spike-thrown-away)
  - [Phase 1: The shared crate](#phase-1-the-shared-crate)
  - [Phase 2: What the VMM gains](#phase-2-what-the-vmm-gains)
  - [Phase 3: The manager, without networks](#phase-3-the-manager-without-networks)
  - [Phase 4: Surviving the manager](#phase-4-surviving-the-manager)
  - [Phase 5: Networks](#phase-5-networks)
  - [Phase 6: Console, events, and the documents](#phase-6-console-events-and-the-documents)
- [File Changes](#file-changes)
- [Testing Plan](#testing-plan)
- [Dependencies](#dependencies)
- [Open Questions](#open-questions)
- [References](#references)
<!-- markdownlint-restore -->
<!--toc:end-->

<!--docz:objective:start-->
## Objective

Build `naosd`, the manager that runs many VMs on one Linux host, and
`naos`, its command-line client, as DESIGN-0007 sets them out. Along the
way, move the types the manager shares with the VMM into a crate of their
own, and give the VMM the three things the manager needs from it: an id,
a protocol version, and a way to be told of a change without asking.

When this plan is done, a person can create, start, stop and delete VMs by
name through one API, several VMs with network cards run at once without
anyone choosing a tap or an address, and killing the manager stops no
guest.

**Implements:** DESIGN-0007 (`docs/design/0007-naos-manager.md`), under
[[0007-management-and-control-api]]

<!--docz:objective:end-->

<!--docz:scope:start-->
## Scope

<!--docz:in-scope:start-->
### In Scope

- A new library crate, `naos-api`: the VM definition, the VMM's line
  protocol, the manager's API types, and the OpenAPI document made from
  them.
- A new crate, `naos-manager`, with two binaries: `naosd` and `naos`.
- In `naos-linux`: `--id`, the id, pid and a protocol version in `info`,
  and a `watch` request.
- The manager's HTTP and JSON API on a Unix socket, as the design lists
  it, with `openapi/naosd.json` kept in the repository and checked.
- Starting a VMM so that it outlives the manager, finding it again, and
  ending it.
- State as files in a directory for each VM.
- One network of the kind `bridge`: a tap for each VM, attached to a
  bridge the host made, and an address from its subnet.
- A VM's console as a file, read and followed through the API.
- An example systemd unit, the guide, and `CLAUDE.md`.

<!--docz:in-scope:end-->

<!--docz:out-of-scope:start-->
### Out of Scope

Each of these is a decision of DESIGN-0007 or of an ADR, and not an
omission of this plan.

- **The TCP listener**, its token and TLS. The design's question 14 puts
  it after the socket. The server is written so that a second listener
  serves the same routes.
- **Joining hosts**: gossip, certificates, passing requests on, choosing a
  host ([[0012-federated-hosts-before-a-replicated-cluster]], Proposed).
  What a single host leaves room for is in scope: the host's id, its
  capacity, and a host's name on every VM.
- **Generated clients** in Go or TypeScript. The document they would be
  made from is in scope.
- **The jailer** ([[0010-guest-isolation-jailer]]): a user for each VM, a
  root directory, a system-call filter. VMMs run as the manager's user.
- **Metrics** ([[0008-observability-and-metrics-via-rondo]]).
- **A second kind of network** (a routed tap with a `/30`), and making
  bridges, routes or NAT.
- **An interactive console**, `autostart`, and restarting a VM whose VMM
  died.
- **A control group for each VMM.** They share the manager's.
- **Rotating** `console.log` and `vmm.log`.
- **macOS.**

<!--docz:out-of-scope:end-->
<!--docz:scope:end-->

## Implementation Phases

Each phase builds on the previous one. A phase is complete when all its tasks
are checked off and its success criteria are met.

Three rules hold in every phase and are not repeated in each:

- A phase is one pull request (open question 7), or two for Phases 3 and
  4 if they grow past what can be read in a sitting. `just ci` passes
  before it is opened.
- The guest tests are read in the CI log as run, and not skipped.
- The new code is deliberately broken, one change at a time, and each
  breakage is seen to fail a test. What is not caught is written in the
  phase's notes.

A task that only a person can do is marked **human required**.

---

<!--docz:phase:start-->
### Phase 0: A spike, thrown away

DESIGN-0007 rests on a stack nobody here has run. This phase runs it, in
a branch that is not merged, and writes down what it found. Nothing in a
later phase is started until this one's findings are in, because three of
them can change the plan.

<!--docz:tasks:start-->
#### Tasks

- [x] Serve two routes with `axum` on a Unix socket and on a TCP port at
      the same time, from one router
- [x] Read the peer's uid on the Unix socket (`SO_PEERCRED`) and make it
      available to a handler
- [x] Generate an OpenAPI document from `VmConfig` **as it is today**,
      with its `serde` attributes: `deny_unknown_fields`, the defaults,
      the skipped `Option`s, and `ConsoleConfig`, which is a string or an
      object. Try `utoipa` first. Record what had to change in the types,
      if anything
- [x] Check that the document is the same on every run, so that a test
      can compare it with a file
- [x] Call a route from Rust over the Unix socket, and follow a response
      that is streamed (server-sent events, and a body that grows)
- [x] Call the same routes with `curl --unix-socket`
- [x] Generate a Go client and a TypeScript client from the document with
      a stock generator, and call one route with each. This is the only
      time the plan does so: it shows the document is good enough
- [x] Measure what the stack costs: the number of crates added to the
      lock file, the build time from clean, the size of the binary
- [x] Run `cargo deny check` on the spike's lock file, and note any
      licence or advisory that the policy refuses
- [x] Check that every new dependency builds on the minimum Rust version
- [x] Write the findings as a docz investigation, and bring this plan and
      DESIGN-0007 into line with them

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- An investigation document records, for each task, what was run and
  what happened
- Each of these has an answer of yes, or a named replacement:
  - one router on a Unix socket and a TCP port at once
  - an OpenAPI document from the existing types, stable between runs
  - a streamed response followed over the Unix socket from Rust
- The dependencies pass `cargo deny check` and build on Rust 1.92, or the
  plan says what is done about the ones that do not
- No code from the spike is merged

<!--docz:criteria:end-->

#### Notes

Done on 2026-12-29. The findings are INV-0002
(`docs/investigation/0002-the-managers-stack-axum-utoipa-and-a-unix-socket.md`),
and the code is on the branch `spike/impl-0007-stack`, which is not to be
merged.

Every question was answered yes, and nothing is replaced. What changed
in this plan because of it:

- The OpenAPI document needed seven attributes on fields and no change
  to a type or to the definition file's format. Phase 1's task says how.
- `CacheMode` and `EngineKind` derive `clap::ValueEnum`. Phase 1 has a
  task for it.
- The document is put together in `naos-manager`, because the paths are
  attributes on the handlers. Phase 3 says so.
- `axum` answers a body it cannot parse with `422` and plain text. Phase
  3 has a task to make that `400` with the error body.
- The client needs `hyper` and no HTTP client crate.
- The stack adds twelve crates to the fifty-two naos has, not several
  times as many. The two risks this answered are struck from
  "Dependencies".

Not measured cleanly: the build from clean on the development toolchain,
because a build cache on this machine served it. The figure in INV-0002
is from Rust 1.92, which the cache did not have.

<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 1: The shared crate

`config.rs` and `protocol.rs` leave `naos-linux` for a library crate that
the manager can use. Nothing behaves differently when this phase is done:
it is a move, and its test is that every existing test still passes
untouched.

The move is not a plain one. `config.rs` today both describes a VM and
builds its devices: it uses `crate::virtio` for `Block`, `Net`, `Tap`,
`Mac`, `CacheMode` and `EngineKind`. The description moves. The building
stays.

<!--docz:tasks:start-->
#### Tasks

- [x] Create `crates/naos-api`, a library, with `[lints] workspace =
      true`, and add it to the workspace
- [x] Move the definition's types to it: `VmConfig`, `DriveConfig`,
      `NetConfig`, `ConsoleConfig`, `Cidr`, and with them `Mac`,
      `CacheMode` and `EngineKind`, which the device code then takes from
      `naos-api`
- [x] Move what belongs to the description: parsing, defaults,
      `validate`, reading a definition file, and the command line a
      definition produces
- [x] Keep in `naos-linux` what builds a VM from a description (opening
      the disk, attaching to the tap, making the devices), as functions
      that take a `&VmConfig`
- [x] Move `protocol.rs` whole: `Request`, `Response`, `Info`, `State`,
      `Status`, `Rule`, `State::after`, and the parsing of a line
- [x] Move the tests with the code they test
- [x] Declare `serde`, `serde_json` and `anyhow` in
      `[workspace.dependencies]`, now that two crates use them
- [x] Put the OpenAPI derives behind a feature, `openapi`, that
      `naos-linux` does not turn on, and check with `cargo tree` that the
      VMM gained no dependency. As INV-0002 found: `PathBuf`, `Ipv4Addr`,
      `Cidr` and `Mac` are described by a `cfg_attr` on each field that
      holds one, and `Cidr` and `Mac` derive no schema themselves
- [x] `CacheMode` and `EngineKind` are also flags, and derive
      `clap::ValueEnum`. Put that derive behind a feature, `clap`, that
      only `naos-linux` turns on, so that `naos-api` does not bring
      `clap` to the manager
- [x] Make the `just` recipes and CI act on every crate of the host, and
      not on one (open question 6)
- [x] Update `CLAUDE.md`'s architecture section

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- `naos-linux` has no `config.rs` types or protocol types of its own
- No test was changed except for its `use` lines, and all of them pass:
  the count in the CI log is the count on `main`, with none skipped
- `cargo tree -p naos-linux` lists no crate that it did not list before,
  other than `naos-api`
- `just ci` covers `naos-api`

<!--docz:criteria:end-->

#### Notes

What was built, where it is not what a task says word for word:

- `naos-api` has four files: `config.rs` and `protocol.rs`, as in
  `naos-linux`, and `mac.rs` and `disk.rs` for `Mac` and for `CacheMode`
  and `EngineKind`, which came out of the device code.
- What stays in `naos-linux`'s `config.rs` is two functions,
  `devices(&VmConfig)` and `open_console(&ConsoleConfig)`. They were
  methods, and a crate cannot add methods to another crate's type.
- `Mac`'s six bytes are no longer reachable from the device code, so it
  has `bytes()` and `from_bytes()`.
- `naos-api` is a library, so clippy asks more of it than of a binary:
  `#[must_use]` and an `# Errors` section on what is public. Those were
  added. Its errors are still `anyhow`, as they were in `naos-linux`:
  every one is text for a person, and nothing matches on them.
- `Request` derives `clap::ValueEnum` too, for `ctl`, and so that derive
  is behind the `clap` feature with the two the task names. It was first
  left as it was, and `naos-api` then did not build with no feature on.
  Nothing showed it, because every check turned every feature on. `just
  clippy` now also builds `naos-api` with none, and was seen to fail with
  the derive put back.
- `cargo deny` refused a path dependency with no version. `deny.toml` now
  allows one between crates that are not published.

Against the success criteria:

- Three kinds of test line changed that are not `use` lines, each because
  of a note above: the two tests of the functions call
  `devices(&config)` and `open_console(&console)`, and two lines of the
  network card's tests read `MAC.bytes()` where they read `MAC.0`. No
  assertion changed.
- 409 tests run and pass, none skipped, with one tap and with two: the 408
  of `main`, and one new one, of the OpenAPI schema.
- `cargo tree -p naos-linux` lists 43 crates. The only one `main` did not
  have is `naos-api`. `naos-api` without features brings `anyhow`,
  `serde` and `serde_json`, which the VMM had.
- `just ci`, and CI's own jobs, act on `naos-api` and `naos-linux` with
  every feature on, so the `openapi` feature is built and tested though
  nothing uses it yet. The check of the minimum Rust version does the
  same.

Broken on purpose, and each seen to fail a test: unknown fields let
through (6 tests), a multicast address accepted (3), the `ipv4` format
left out of the schema (1), the console file made readable by others (1),
and the `clap` feature's derive removed, which stops `naos-linux` from
compiling.
<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 2: What the VMM gains

Four additions to `naos-linux`, each small, each tested in the VMM's own
tests before any manager exists. This phase changes DESIGN-0006's
protocol, and that design gets a dated note.

<!--docz:tasks:start-->
#### Tasks

- [x] `--id <TEXT>`: a string the VMM is given and repeats. Refuse an
      empty one and one with a control character
- [x] `info` gains `id` (absent without `--id`), `pid`, and
      `protocol`, an integer that starts at 1
- [x] A `watch` request. The connection that sends it is answered with
      what `info` says, and then with one line for each change of state,
      status or error, until it closes
- [x] In `api.rs`: a list of watching connections, written to when the
      control thread publishes. A watcher that does not read is dropped
      when its buffer is full, and the VM is not held up by it
- [x] A watcher sends nothing more: a line from it after `watch` closes
      the connection with an error
- [x] `ctl watch`, which prints each line until interrupted
- [x] Unit tests: the request parses; a watcher gets the first line and
      each change in order; two watchers both get them; a slow watcher is
      dropped and the others are not; `info` still answers at once while
      a watcher is attached
- [x] Guest tests: a watcher sees `running`, then `paused`, `running`,
      and, when the guest halts, `stopped`; under `--reusable` a guest
      that resets is seen to stop and start
- [x] A dated note in DESIGN-0006, and the new request and fields in
      `DEVELOPMENT.md`

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- `naos-linux ctl <socket> watch` on a running VM prints its state, and a
  new line within a tenth of a second of each change
- A guest that lives for two seconds has `starting`, `running` and
  `stopped` all seen by a watcher attached before it started
- A watcher that never reads does not delay `stop`, and does not delay
  another watcher
- `info` from a VMM started with `--id web` says `"id": "web"`, its own
  pid, and `"protocol": 1`
- Everything that passed before this phase passes unchanged: the
  additions break no client of the socket as it was

<!--docz:criteria:end-->

#### Notes

What was built, where a task leaves it open:

- A change is whatever makes `info` say something else. The control
  thread reports after everything it does, and reporting the same thing
  again is not a change, so a watcher gets no line twice.
- The changes are kept in the report, numbered, until the API thread
  takes them. A watcher remembers the number it was last told, which is
  what keeps a watcher that has just come from being told of a change
  twice, or of one older than its first line. Without a socket nothing is
  kept.
- A watcher's buffer is its socket's. The write that does not fit fails,
  and that watcher is dropped.
- `id`, `pid` and `protocol` come last in `info`, so that a line starts
  as it did. `protocol::VERSION` is the number, and `protocol::check_id`
  the rule for an id, both in `naos-api` for the manager to use.
- `ctl watch` prints each line as it comes, not indented, so that a line
  is a change. It ends with status 0 when naos closes the connection.
- When naos ends, the API thread writes what is left to the watchers
  before it goes, so that the last line of a one-shot VMM's watcher is
  `stopped`.

Against the success criteria:

- A watcher's line came within a tenth of a second of the request being
  answered, for `start`, `pause`, `resume` and a guest's halt, in every
  one of 30 runs of the guest tests one after another and in each run of
  the whole suite. The tests fail if one does not.
- A guest that lives for two seconds: its watcher saw `creating`,
  `created`, `starting`, `running`, `stopping`, `stopped` and then the end
  of the connection, with nothing else between.
- A watcher that reads nothing: 400 changes of 32 KiB each reached
  another watcher in order, the slowest in well under a second, and
  `pause` and `info` were answered meanwhile. The one that did not read
  had been dropped.
- `info` from a VMM started with `--id "web 1"` says that id, the pid of
  the process, and `"protocol": 1`. Without `--id` there is no `id`.
- 421 tests run and pass, none skipped: the 409 of Phase 1 and 12 new
  ones. Existing tests changed only where they build an `Info` by hand,
  which has three more fields, where they list every request, which has
  one more, and in one line that compares a whole `info` as text.

Broken on purpose, and seen to fail a test: the same report told twice
(2 tests), a watcher that does not read kept (1), more lines from a
watcher let through (1), control characters allowed in an id (1), the id
left out of `info` (2), and only the last change kept (2).

One was not caught: with the API thread's last write to its watchers
taken out, every test still passes. The write is for a wake-up that
brings the end of the thread before the change that came first, and
`epoll` has not been seen to do that. It stays, because nothing promises
that order, and it has no test.
<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 3: The manager, without networks

`naosd` and `naos` exist and run VMs that have no network card. The
manager in this phase is the simple case: it starts VMMs and stops them,
and it is not yet expected to survive being killed. That is Phase 4, and
keeping it apart keeps this phase to one hard thing, the API.

<!--docz:tasks:start-->
#### Tasks

The crate and its types:

- [x] Create `crates/naos-manager` with the binaries `naosd` and `naos`
- [x] In `naos-api`: `Vm`, `VmSpec`, `Host`, and the error body, with the
      OpenAPI derives. A spec is a definition without a tap, an address
      or a console
- [x] The spec-to-definition mapping, as a function with no I/O in it

The store:

- [x] The directories of the design's data model, under `/var/lib/naos`
      and `/run/naos`, or under `$XDG_STATE_HOME` and `$XDG_RUNTIME_DIR`
      for an ordinary user
- [x] A write is: a temporary file beside the target, `fsync`, `rename`,
      `fsync` of the directory
- [x] `vm.json` with a `version`, and a refusal to read a version it does
      not know
- [x] At startup, a directory whose record is missing or does not parse
      is reported and left alone, and a leftover temporary file is
      removed
- [x] `host.json`: an id made once
- [x] `naosd.lock`, so that a second `naosd` on the same state refuses to
      start

Running a VMM:

- [x] A client for the VMM's socket: one request and its answer with a
      time limit, and a `watch` connection
- [x] `start`: write `starting`, write `definition.json`, spawn
      `naos-linux --reusable --id … --config … --api-socket …` in a new
      session with stdin from `/dev/null` and stdout and stderr appended
      to `vmm.log`, wait for the socket to answer with the right id,
      write `running`
- [x] A start that fails leaves no process, and the VM as it was with
      status `error` and the reason
- [x] `stop`, in this phase: `shutdown` on the socket, and wait for the
      process to end
- [x] `pause`, `resume`, `reboot`, passed on
- [x] A task for each VM that owns its record and does one request at a
      time
- [x] The state table, shared with nothing: which request is allowed in
      which state, as data that a test walks

The API:

- [x] The routes of the design under `/v1`, but the console and the
      events, on the Unix socket `naosd.sock`, mode `0660`
- [x] `404`, `409` and `400` with the error body, for no such VM, a wrong
      state or a taken name, and a spec that is not valid
- [x] `GET /v1/host`: id, name, version, memory, memory given to VMs,
      CPUs, number of VMs
- [x] The peer's uid in the log line of each request that changes
      something
- [x] `naosd openapi` prints the document, which is put together in
      `naos-manager` from the handlers' paths and `naos-api`'s schemas.
      It is OpenAPI 3.1. `openapi/naosd.json` is committed, and a test
      fails when the two differ
- [x] A body that does not parse is answered `400` with the error body,
      and not with `axum`'s own `422` and plain text
- [x] `SIGTERM` and `SIGINT` close the socket and end `naosd`. In this
      phase its VMMs are stopped first, and Phase 4 changes that

The client:

- [x] `naos create|start|stop|reboot|pause|resume|rm|ls|info|host`, with
      `--socket` and a default. The connection is `hyper` over a
      `UnixStream`, as in the spike
- [x] `naos ls` as a table, and `--json` on every command that prints
- [x] An error from the API is printed as its message, with a non-zero
      exit

Tests:

- [x] Unit: the state table, the mapping, the store (a write is whole or
      absent; what is reported and what is removed at startup)
- [x] A stand-in VMM that answers the line protocol from a script, for
      the client and for a start that never answers (open question 4)
- [x] End to end with real guests: create, start, list, pause, resume,
      reboot, stop, delete; two VMs at once; every refusal of the state
      table that a guest can reach
- [x] How the manager's tests find `naos-linux` (open question 3)

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- From a clean state: `naos create a --kernel …`, `naos start a`, `naos
  ls` shows it `running`, the guest's output is in its `console.log`,
  `naos stop a` and `naos rm a` leave no file of it and no process
- Two VMs run at once and each is stopped without touching the other
- Every request is refused in every state the design refuses it in, with
  the status and the body the design gives
- `curl --unix-socket … http://localhost/v1/vms` returns the list
- A change to an API type that is not also made to `openapi/naosd.json`
  fails `just ci`
- A second `naosd` on the same state directory refuses to start
- A record written while the process is killed is, on the next start,
  either the old one or the new one

<!--docz:criteria:end-->

#### Notes

What was built, where a task leaves it open:

- The files are not the first cut of the table below. `paths.rs` is where
  things are kept and `store.rs` the records, `states.rs` is the state
  table, `vm.rs` one VM's task, `manager.rs` every VM by name, `api.rs`
  the routes and the document, `daemon.rs` is `naosd` around them, and
  `client.rs` and `cli.rs` are `naos`. The binaries are two lines each,
  so that everything is in the library, where the tests reach it.
- A VM's task owns its record and is the only writer of it. It waits on
  two things at once: a request, and what its VMM does by itself, which
  is a line on the `watch` connection or the process ending. A request
  that a client stops waiting for is finished all the same.
- How long a VMM is waited for is a value, `Limits`: 30 seconds for a
  start, 10 for an answer and for a process to end. The tests shorten
  them. A VMM that does not end when asked is killed.
- A start that fails takes its reason from the VMM: what it said on the
  socket, or else the last `Error:` it printed to `vmm.log` in this run,
  with its causes, on one line. A VMM that is failing closes its socket
  before it prints, so it is given two seconds to finish.
- A guest that has already halted when the VMM first answers is a start
  that worked: the VM is `stopped` with status `none`.
- A VM whose VMM ends by itself is `stopped` with status `error` and how
  the process ended. A `watch` connection that is lost while the process
  lives is made again, and its first line is what is so now.
- At startup a record that says the VM had a process is settled as
  `stopped` with status `error` and "naosd ended while the VM was …".
  Its VMM, if `naosd` was killed, is still running and is not taken up.
  That is Phase 4.
- `spec.network` is refused with `400` until Phase 5.
- A refusal that is none of the design's three is `500` with the code
  `failed`: the request was allowed and tried, and the VMM or the host
  did not do it. A route that does not exist and a method a route does
  not have are both `404` with the error body.
- A created VM is answered `201`. A deleted one is answered `200` with
  the VM in the state `deleted`, so that every request that changes a VM
  answers with it.
- `naos create` makes its paths absolute before it sends them, and the
  API refuses a relative one: `naosd` does not know where the client
  was run.
- `naosd --vmm`, then `$NAOS_VMM`, then the `naos-linux` beside `naosd`,
  then the one on the `PATH`.
- The lock is taken on `naosd.lock` in the runtime directory and on the
  state directory itself, so that two managers with the same state and
  different runtime directories are also refused.
- Errors are `anyhow`, as in the rest of the repository, and a refusal
  that a client sees is the type `ApiError` of `naos-api`.

What was found on the way:

- The VMM reported `stopped` for a moment while a guest reset, which a
  manager takes for a halt. It now goes `stopping`, `starting`,
  `running`, and a reset that fails is one `stopped` line with the
  reason. This is a change to Phase 2's work, in a commit of its own.
- `each_rebuilt_vm_finds_what_the_last_one_wrote_to_the_disk`, a test of
  the VMM from IMPL-0006, failed `just ci` here and then every time it
  was run alone. It counted a line the guest was still printing. It now
  reads whole lines only, and passed 40 runs in a row. The VMM was not
  wrong.

What the tests are:

- 39 tests in `naos-manager`. Of those, 10 run the manager against a
  stand-in VMM and need no KVM, and 6 run `naosd` and `naos` as
  processes, 2 of them with real guests.
- Broken on purpose, one at a time, and caught: no check of the id, no
  new session, no lock, `start` allowed when running, a record written
  in place, any version read, a temporary file kept, a failed start that
  keeps its process, a halt that keeps its process, no kill when a VMM
  will not end, no `404` body for a missing route or a wrong method, the
  socket's mode, the socket left behind, VMs left running when `naosd`
  ends, a changed API type without a changed document, `200` for a
  create, and a changed refusal message.
- The tasks are not one commit each. The crate's parts were written
  together and are committed as the store, the manager, the API and the
  client, and the tests.

<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 4: Surviving the manager

The property the manager is built around: a VM does not depend on it.
After this phase the manager can be killed at any moment, and what it
finds when it comes back is right.

<!--docz:tasks:start-->
#### Tasks

- [x] `SIGTERM` and `SIGINT` to `naosd` end it and stop **no** VMM
- [x] `naos stop --all`
- [x] `vmm.pid`, written when a VMM is started: its pid and its start
      time from `/proc/<pid>/stat`, read from after the last `)`
- [x] A pidfd for each VMM, which is what the manager watches and signals
- [x] Adoption at startup, as the design's diagram has it: a VMM that
      answers with the VM's id is adopted; one that answers with another
      id is left alone and reported; one that is silent and alive is
      reported; one that is gone leaves a `stopped` VM with status
      `error`
- [x] A VMM whose `protocol` the manager does not know is adopted for
      `info` and `stop` only, and reported
- [x] The `watch` connection for each running VMM. On `stopped`: record
      the VMM's status and reason, send `shutdown`
- [x] A lost `watch` connection is made again, and the first line is
      taken as the state
- [x] The process ending: the exit status if it is the manager's child,
      and only "gone" if it was adopted
- [x] The stop ladder, each step with a time limit: `shutdown` on the
      socket, `SIGTERM`, a second `SIGTERM`, `SIGKILL`
- [x] An example unit, `dist/naosd.service`, with `KillMode=process`,
      the user, `AmbientCapabilities`, and the state and runtime
      directories
- [x] Tests against the stand-in VMM: each rung of the ladder, with a VMM
      that ignores the rungs below it; a silent VMM; a wrong id; a lost
      `watch`
- [x] End to end, with a guest that prints a counter:
  - [x] `naosd` is killed with `SIGKILL`. The counter goes on. `naosd`
        starts again, lists the VM as `running`, and stops it
  - [x] The same with `SIGTERM`, and with two VMs
  - [x] `naosd` is killed in the middle of a `start`. On return the VM
        is `running` or is not, and there is no process that no record
        knows
  - [x] A VMM is killed behind the manager's back: `stopped`, status
        `error`
  - [x] The runtime directory is emptied with `naosd` down, as a reboot
        would: every VM is `stopped`
  - [x] The guest halts by itself: `stopped`, and the process ends
- [x] Each kill-and-adopt test repeated a hundred times
- [x] Try the unit in CI: run `naosd` from it with `systemd-run --user`
      on the runner, start a VM, restart the unit, and see the guest keep
      running and be listed (open question 5). If the runner allows it,
      keep the test and drop the next task
- [x] ~~**Human required**, unless the task above made it a test: install
      the unit on a host with systemd, start a VM, run `systemctl restart
      naosd`, and see the guest keep running and be listed. Then
      `systemctl stop naosd`, and the same~~ Dropped: the task above made
      it a test. The runner allows it, and the Test job of the Phase 4
      pull request ran it: "the guest ran through a restart and a stop of
      the unit"

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- A guest's counter does not miss a beat across a `SIGKILL` of `naosd`,
  and the restarted `naosd` lists it `running` and can stop it
- After any kill of `naosd`, at any point of any request, there is no
  running `naos-linux` that `naos ls` does not show, and no VM shown
  `running` that has no process
- A guest that halts is shown `stopped` within a second, with no request
  from anyone, and its process is gone
- A VMM that ignores `shutdown` and `SIGTERM` is gone when `naos stop`
  returns
- The kill-and-adopt tests pass a hundred times in a row
- A restart of the systemd unit is shown to leave guests running, by a
  test in CI or, failing that, by a person, and which of the two is
  written in this plan

<!--docz:criteria:end-->

#### Notes

What was built, where a task leaves it open:

- A VMM's process is a pidfd, and with it the child if this manager
  started it. Waiting is the pidfd becoming readable, and a signal is
  `pidfd_send_signal`: a pid is not used to signal anything.
- `vmm.pid` is two numbers on a line, the pid and the start time, in the
  VM's runtime directory. It is written straight after the process is
  started, with nothing waited for in between.
- That still leaves a moment in which a killed manager has started a VMM
  and written nothing. The next manager closes it: a VM whose record says
  it had a process, whose socket is silent and which has no pid file, is
  looked for among the running processes by what its VMM was started
  with, `--id` and `--api-socket`.
- A VMM that is running and does not answer is asked again until the time
  for an answer is up, 10 seconds, before it is called silent. One that
  was started a moment before the last manager was killed has not made
  its socket yet, and is adopted when it has.
- Every VM is settled before the API's socket is made, each by itself, so
  a client never sees a VM that is still being found. A silent VMM costs
  the start of `naosd` those 10 seconds, once.
- A silent VMM's VM keeps the state its record had, with status `error`
  and "the VMM is not answering". `stop` ends it by signal. Nothing else
  can be asked of it, and it is not asked to tell again.
- What answers with another id leaves the VM `stopped` with status
  `error`, and nothing of it is removed.
- A VMM of another protocol is asked `info` once and never `watch`. Its
  VM has status `error` and says which protocol, and `pause`, `resume`
  and `reboot` are refused with `409`.
- A VM whose record said `stopping` and whose VMM is gone is `stopped`
  with status `none`: it was being stopped, and is.
- The ladder gives each rung the same time, 10 seconds. A VMM that did
  not take `shutdown` is not waited for to obey it: the first `SIGTERM`
  follows at once.
- `naos stop --all` is the client asking for each VM in turn. It tries
  them all, and ends with an error if any could not be stopped.
- `RuntimeDirectoryPreserve=yes` is in the unit beside `KillMode=process`.
  Without it systemd removes `/run/naos` when the unit stops, and every
  VMM's socket with it. The plan did not have it. The unit's test found
  it.

What the tests are:

- `tests/survive.rs`, with real guests. Three of its tests kill `naosd`
  a hundred times each inside one test: with `SIGKILL` under one guest,
  with `SIGTERM` and `SIGINT` under two, and with `SIGKILL` in the middle
  of a start, a little later each time. A guest's clock is read from its
  console, so that a guest that was started again, or held up, shows.
- "Within a second" for a guest that halts is counted from when its VMM
  says the VM has stopped. A guest takes longer than that to halt after
  it says it will, and that time is not the manager's.
- Against the stand-in: the second, third and fourth rungs of the ladder
  with a process that ignores the ones below, a silent VMM found by its
  pid file and one found by its arguments, another id, another protocol,
  a pid that is now another process, a guest that halted with no
  manager.
- Broken on purpose, one at a time, and caught: a VMM killed when its
  handle is dropped, no pid file, any id adopted, any start time
  believed, no search by arguments, a silent VMM not waited for, one
  `SIGTERM`, no `SIGKILL`, no `shutdown`, waiting after a `shutdown` that
  was not taken, `pause` allowed on another protocol, another protocol
  watched, a gone VMM's files kept, an adopted VMM's end called known,
  the stat line read from its first bracket, a zombie called alive, a
  `stopping` VM with no VMM called an error, a paused VMM adopted as
  running, another VM's VMM's files removed. And in the unit:
  `KillMode=control-group`, and `RuntimeDirectoryPreserve=no`.
- CI found two assertions in the adoption tests that looked for a
  request before the stand-in had read it, on runners with few
  processors. The manager does not wait for an answer to `watch` when it
  adopts. The tests now wait for the request. One upper bound on a time
  was 250 ms from what it must exceed, and is now seconds from it.
- CI's Coverage job also found a fault in the manager. A VMM that ends
  at once can be gone before its start time is read for the pid file,
  and the start then failed with "The VMM ended as it was started" in
  place of what the VMM had said. A VMM with no start time is now left
  to the next step, which finds that it has ended and gives its reason.
  No test can make that happen every time. It was checked once by making
  the manager wait 50 ms before the read: the test of a VMM that ends at
  once then fails without the change and passes with it.
- Two races were found in Phase 3's stand-in tests and fixed there. The
  stand-in made its socket again whenever it was missing, and could make
  one in a directory the manager was removing. And a test passed only if
  one thread was faster than another, which CI's Coverage job showed.

<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 5: Networks

A VM that asks for a card gets one, with nobody naming a tap or an
address.

<!--docz:tasks:start-->
#### Tasks

- [x] `naosd.toml`: `vmm`, and `[network]` with `kind = "bridge"`,
      `bridge`, `subnet` and `gateway`. An unknown key is an error that
      names it
- [x] At startup: the bridge exists, the gateway is in the subnet. With
      no `[network]`, a spec that asks for a card is refused with the
      reason
- [x] Make a tap: persistent, owned by the manager's user, named `naos-`
      and a number, and attached to the bridge (open question 2)
- [x] Remove a tap
- [x] The allocator: the lowest free address of the subnet, never the
      network's, the broadcast's or the gateway's, and a refusal when
      none is left
- [x] An address is kept from `create` to `rm`, across stops and starts.
      The allocator is rebuilt from the records at startup
- [x] A MAC derived from the VM's id, or the one in the spec
- [x] A tap is made at `start` and removed when the VM stops, however it
      stops. At startup, a tap of a VM that is not running is removed
- [x] `CAP_NET_ADMIN` is taken out of what a child inherits before a VMM
      is started, and a test reads a running VMM's capabilities and finds
      none
- [x] Without `CAP_NET_ADMIN`, `naosd` starts, and refuses a spec that
      asks for a card
- [x] `scripts/naos-net.sh bridge`, and `just net-bridge`
- [x] `naos create --net`, and the address in `naos ls` and `naos info`
- [x] Unit: the allocator (lowest free, exhausted, rebuilt, nothing given
      twice, a subnet with no room)
- [x] End to end, in a user namespace with a bridge made there, so that
      no `sudo` is needed: two VMs reach each other and the host; a VM
      keeps its address across a stop and a start; a deleted VM's address
      is given to the next; no tap is left after a stop, a kill of the
      VMM, or a kill of `naosd` followed by its return
- [x] CI runs these, and the log shows them run

<!--docz:tasks:end-->

<!--docz:criteria:start-->
#### Success Criteria

- `naos create a --net …` and `naos create b --net …`, both started: each
  guest pings the other and the gateway, and `naos ls` shows the two
  addresses
- No tap named `naos-*` exists that does not belong to a running VM,
  after every test, including the ones that kill things
- A VMM started by a manager that holds `CAP_NET_ADMIN` holds none
- The same VM has the same address after `naos stop` and `naos start`
- The network tests run in CI without `sudo` and are not skipped

<!--docz:criteria:end-->

#### Notes

What was built, where a task leaves it open:

- `naosd --config` names the file. Without it `/etc/naos/naosd.toml` is
  read if it is there. The VMM is the flag's, then `$NAOS_VMM`, then the
  file's, then as before. `dist/naosd.toml` is an example, and a test reads it.
- A tap's number is its address's place in the subnet: `naos-2` for
  `10.0.16.2`. So it is one no other VM has, with nothing more to give
  out, and it says which VM a tap is. The plan had only "a number".
- What a VM was given is `network` in its record: the tap, the address
  and the MAC. It is given at `create`, under the lock that the list of
  VMs is behind, and which addresses are taken is read from that list.
  Nothing else is kept, so there is nothing to rebuild at startup but the
  list itself.
- A tap is made with five ioctls: `TUNSETIFF`, `TUNSETOWNER` and
  `TUNSETPERSIST` on `/dev/net/tun`, and `SIOCBRADDIF` and `SIOCSIFFLAGS`
  on a socket. It is removed by attaching to it and making it not
  persistent.
- The tap is removed wherever the runtime directory is: after a stop, a
  failed start, a VMM that ended by itself, and at startup for a VMM that
  is gone. A manager that starts also removes the tap of a VM that has no
  VMM, and a start removes one that is in its way. Both are for a tap
  whose removal failed once.
- A VMM is started with an empty inheritable set, which also empties the
  ambient set, and with `CAP_NET_ADMIN` out of its bounding set where the
  manager may take it out. Under the unit it may not, and need not: the
  VMM is not root. The first version emptied the ambient set too. Taking
  that out broke no test, because the kernel does it, so it is not there.
- At startup only the bridge's name is looked for. `/sys/class/net` would
  say whether it is a bridge, and shows the interfaces of another network
  namespace when `naosd` is in one. What is no bridge is found at the
  first start, with the reason.
- A VM whose address is not on the network any more, because the
  configuration changed, is refused a start with that reason. Its address
  is not changed for it.
- `naos-net.sh` runs without `sudo` when it already holds
  `CAP_NET_ADMIN`. `nat` and `down` take a bridge's name too, and `down`
  leaves a bridge that has interfaces attached.
- `naos ls` has an `ADDRESS` column, and `naos info` an `address` and a
  `mac` line. The API already had both fields.

What the tests are:

- `tests/network.rs`. Each test runs itself again under `unshare`, as its
  own user with every capability ambient, in a network namespace where
  `naos-net.sh bridge` has made the bridge. Two guests ping each other and
  the host, and the host pings both. A VMM's five capability sets are
  read from `/proc`. A VM keeps its address across a stop, a start and a
  new manager, and a deleted VM's goes to the next. No tap is left after
  a stop, a guest that halts, a killed VMM, and a killed manager with a
  killed VMM.
- Against the stand-in, with no namespace: five VMs created at once get
  five addresses, a sixth is refused, an address that is given back is
  given next, and the next manager gives the same answers.
- CI turns off Ubuntu's restriction on user namespaces for the two jobs
  that run tests. With `CI` set these tests fail where no namespace can
  be made.
- Broken on purpose, one at a time, and caught: the gateway given out, an
  address given twice, the network's own address given, a deleted VM's
  address kept, the address and the MAC not shown, a tap not removed, a
  stopped VM's tap kept at startup, a tap in the way of a start, no
  capability shed, the inheritable set kept, the bounding set kept, a tap
  that is not persistent, has no owner, is not on the bridge, or is not
  up, no check for the capability, for the bridge, for the gateway, or of
  a changed network, unknown keys taken, one MAC for all, the MAC that
  was asked for ignored, one tap name for all, `--net` ignored, `vmm` in
  the file ignored, a named file that is missing allowed, a card started
  with no network.

<!--docz:phase:end-->

---

<!--docz:phase:start-->
### Phase 6: Console, events, and the documents

The two routes that follow something, and the writing.

<!--docz:tasks:start-->
#### Tasks

- [x] `GET /v1/vms/{name}/console`: the file, and with `?follow=true`
      what is added to it, until the client goes away
- [x] `GET /v1/events`: each change of a VM's state or status, as
      server-sent events. A client that connects gets no history
- [x] A slow reader of either is dropped and holds nothing up
- [x] `naos logs [-f] <NAME>`
- [x] Both routes in the OpenAPI document, as far as it can say them
- [x] Tests: the console of a guest that prints is read whole and
      followed; a follower sees what a restarted guest prints; events
      arrive in order for two VMs; a follower that stops reading is
      dropped
- [x] `DEVELOPMENT.md`: a section for the manager, with the commands, the
      states, the files, how to run it as an ordinary user, and what a
      person in the `naos` group can do
- [x] `CLAUDE.md`: the crates, and how the tests are run
- [x] `ARCHITECTURE.md`: the manager among the crates
- [x] DESIGN-0007 marked Implemented, with a dated note of everything
      that was built differently from what it says
- [x] This plan's notes: what the breakages did not catch, and what is
      left unverified

<!--docz:tasks:end-->

#### Notes

What was built, where a task leaves it open:

- A console that is followed is read again every 50 milliseconds, from
  where the last read ended. A follower may be there before the file is.
  Without `follow` the answer is the file as long as it was when it was
  asked for. `follow` is `true` or `false`, and anything else is `400`.
- An event is `event: vm` and the whole VM, as `GET /v1/vms/{name}` gives
  it. Each VM's task sends on one channel that keeps 256, and each client
  has a receiver. One that falls that far behind is dropped.
- Each follower has a task that fills a queue of eight pieces, and the
  answer's body empties it. A piece that is not taken within `Limits`'s
  `reader`, 30 seconds, ends the task and with it the answer.
- A follower ends when its client goes, when the VM is deleted, or one
  of the same name is made in its place, and when `naosd` is told to end.
  `naosd` does not wait for followers.
- `naos logs` writes what it is sent as it comes, and a pipe that is
  closed is an end and no error.
- The OpenAPI document says both routes, the query, and that the answers
  are `text/plain` and `text/event-stream`. It cannot say that an answer
  does not end, or what an event holds, other than in words.
- A reboot is no event. The manager's state is `running` before and
  after, and a test says so.

What the tests are:

- Against the stand-in, with the API served on a socket of the test's: a
  console read whole and followed, by a follower that was there before
  the file; the `404` and the `400`; a follower that leaves, after which
  `naosd` has the file open no more; a VM that is deleted; a manager that
  ends. Thirteen events of two VMs in the order they were made, none from
  before the client connected, and the same two events to two clients.
  A client that reads nothing, of the console and of the events, beside
  one that reads all of it.
- With a guest: `naos logs`, and `naos logs -f` from before the start,
  through a reboot and a stop and a start, and through the end of
  `naosd`; and the four events of a start and a stop.
- Broken on purpose, one at a time, and caught: no change told, a delete
  not told, a slow reader waited for, a deleted VM still followed, the
  console and the events not ended with the manager, a follower that
  came early not fed, `follow` ignored, a follower that left still fed,
  `naos logs -f` not following, the whole console cut short, any query
  taken, `naosd` waiting for its followers.
- One break was caught by nothing: telling of every write of a record,
  changed or not. No write is made without a change, so the check that
  kept such a write quiet could not be reached, and it is not there.

After the review of Phase 5's modules, which is on that phase's branch:

- A `naosd` that is root and may not take `CAP_NET_ADMIN` out of a VMM's
  bounding set starts no VMM. A deleted VM takes a tap that was left. A
  VM that could not be recorded as `created` leaves no directory. A VM
  whose address is not the network's removes no tap. `naos-net.sh` gives
  the bridge an address of its own. `$NAOS_VMM` is before the
  configuration's `vmm`.

What is left unverified:

- A `naosd` that is root. No test runs one outside a namespace, where
  root has every capability, so the refusal to start a VMM is read and
  not run.
- A record that cannot be written at `create`. Nothing makes a write
  fail, so that its directory is removed is read and not run.
- The steps of `DEVELOPMENT.md` for installing the unit were not run as
  written on a clean host. `just test-unit` runs the unit's settings as
  a user's unit, and `tests/network.rs` the bridge and two guests.
- A console that is followed for days. The file is not rotated, and a
  follower that connects sends all of it first.
- More than a few followers at once. Each is a task that wakes twenty
  times a second.

<!--docz:criteria:start-->
#### Success Criteria

- `naos logs -f a` prints a guest's boot as it happens, and goes on
  across a `naos reboot a`
- A client of `/v1/events` sees `starting`, `running`, `stopping` and
  `stopped` for a VM that is started and stopped, in that order
- A person who has read only `DEVELOPMENT.md` can install the unit, make
  a bridge, and run two VMs that reach each other
- DESIGN-0007 says Implemented, and every place the code differs from it
  is noted in it

<!--docz:criteria:end-->
<!--docz:phase:end-->

---

<!--docz:file-changes:start-->
## File Changes

| File | Action | Description |
| ---- | ------ | ----------- |
| `Cargo.toml` | Modify | Two new members, and `[workspace.dependencies]` for what two crates share |
| `crates/naos-api/` | Create | The definition, the line protocol, the manager's API types, the OpenAPI document |
| `crates/naos-linux/src/config.rs` | Modify | Keeps what builds devices from a definition; the types leave |
| `crates/naos-linux/src/protocol.rs` | Delete | Moved to `naos-api` |
| `crates/naos-linux/src/api.rs` | Modify | Watching connections |
| `crates/naos-linux/src/control.rs` | Modify | The id and pid in what is published |
| `crates/naos-linux/src/main.rs` | Modify | `--id`, `ctl watch` |
| `crates/naos-linux/tests/control_e2e.rs` | Modify | Tests of `watch` and of the new fields |
| `crates/naos-manager/src/bin/naosd.rs` | Create | The daemon's entry |
| `crates/naos-manager/src/bin/naos.rs` | Create | The client |
| `crates/naos-manager/src/store.rs` | Create | The state directory, and the only code that writes it |
| `crates/naos-manager/src/vm.rs` | Create | A VM's task, and the state table |
| `crates/naos-manager/src/vmm.rs` | Create | Starting a VMM, the client for its socket, the stop ladder |
| `crates/naos-manager/src/adopt.rs` | Create | What is done with each VM at startup |
| `crates/naos-manager/src/net.rs` | Create | Taps and the allocator |
| `crates/naos-manager/src/http.rs` | Create | The routes |
| `crates/naos-manager/tests/` | Create | The stand-in VMM, and the end-to-end tests |
| `openapi/naosd.json` | Create | The API's document, generated and checked |
| `dist/naosd.service` | Create | An example unit |
| `scripts/naos-net.sh` | Modify | A `bridge` command |
| `justfile` | Modify | Recipes for every crate of the host; `net-bridge` |
| `.github/workflows/ci.yml` | Modify | The new crates, and a bridge for the network tests |
| `.config/nextest.toml` | Modify | Time limits for the manager's guest tests |
| `deny.toml` | Modify | Only if a new dependency's licence asks for it |
| `DEVELOPMENT.md`, `CLAUDE.md`, `ARCHITECTURE.md` | Modify | The manager |
| `docs/design/0006-…md`, `docs/design/0007-…md` | Modify | Dated notes |

The files of `naos-manager` are a first cut, and are split or joined as
the code shows what belongs together.

<!--docz:file-changes:end-->

<!--docz:testing:start-->
## Testing Plan

- [x] **Unit tests with no VMM and no KVM**: the state table walked in
      full, the spec-to-definition mapping, the allocator, the store.
      These run everywhere, CI's MSRV job included
- [x] **A stand-in VMM**: a listener that answers the line protocol from
      a script. Used for everything about a VMM that a real one will not
      do on request: answering slowly, never answering, ignoring
      `shutdown`, giving a wrong id, dropping a `watch`
- [x] **End to end with real guests**, in the manner of the existing
      `*_e2e.rs` tests: the three binaries built and run, with state in a
      temporary directory, skipping themselves without `/dev/kvm` or the
      test kernel
- [x] **Kill tests**: `naosd` killed at chosen points and at random
      points of a request, repeated, with the two invariants checked each
      time: no process without a record, no `running` record without a
      process
- [x] **Network tests in a user namespace**, where the test has
      `CAP_NET_ADMIN` over a network of its own, so that nothing needs
      `sudo`
- [x] **The OpenAPI document** compared with the committed file
- [x] **Deliberate breakages** of each phase's code, each applied alone,
      and the ones not caught written down
- [x] **Repeated runs** of every test that has a wait in it, before a
      phase is called done
- [x] **The systemd unit** (Phase 4): in CI if the runner allows it, and
      by hand, once, if it does not

<!--docz:testing:end-->

<!--docz:dependencies:start-->
## Dependencies

**New crates**, all for `naos-manager` unless said. The versions are
what crates.io had on 2026-12-29. Phase 0 built all of them but `toml`
and `uuid`, on Rust 1.92 and with `cargo deny check` passing.

| Crate | Version | For |
| --- | --- | --- |
| `tokio` | 1.55 | The runtime |
| `axum` | 0.8 | The routes, on a Unix socket and later a port |
| `utoipa` | 6.0 | The OpenAPI document, in `naos-api` behind a feature. Confirmed by Phase 0 |
| `hyper`, `hyper-util`, `http-body-util` | 1.13, 0.1, 0.1 | The client's connection to a Unix socket |
| `toml` | 1.2 | `naosd.toml` |
| `uuid` | 1.30 | Ids for hosts and VMs |
| `libc` | 0.2 | Taps, pidfds, capabilities |

`naos-linux` gains `naos-api` and nothing else.

Before this plan starts:

- DESIGN-0007 is Approved, and [[0007-management-and-control-api]] is
  Accepted (both on 2026-12-29).
- IMPL-0006 is complete: the per-VM socket, `--reusable`, and a VM that
  fails leaving a stopped VM are all on `main`.

On the host:

- Linux 5.3 or later, for pidfds.
- For Phase 5: `CAP_NET_ADMIN` for the manager, and a bridge.
- For the human check of Phase 4: a host with systemd.

Risks:

- ~~The OpenAPI document from the existing types.~~ Answered by
  INV-0002: it is made with attributes and no change of type.
- ~~The size of the dependency tree.~~ Answered by INV-0002: twelve
  crates more than naos has today.
- **Tests that kill processes are the kind that fail one time in fifty.**
  The repeated runs are in the plan for that reason and are not to be
  cut.

<!--docz:dependencies:end-->

## Open Questions

Each question has lettered options. **a** is the recommendation, the
others are alternatives, and **other** is for an answer not listed.
All eight were answered on 2026-12-29.
Under each is what Firecracker and Cloud Hypervisor do, where they do
anything comparable. What is said of them here is from knowledge and was
not read again for this plan, except where a file is named.

### 1. What becomes of the spike

- **a.** Its findings are a docz investigation, and its code stays on a
  branch that is never merged. The plan and the design are corrected from
  the investigation before Phase 1.
- **b.** Its findings are notes in this plan, under Phase 0.
- **c.** Its code is kept, as an `examples/` program.
- **other:**

**Firecracker and Cloud Hypervisor:** does not apply.

**Decision:** a, on 2026-12-29.

### 2. How taps are made and attached

- **a.** The ioctls, through `libc`, in the manager's own code: on
  `/dev/net/tun` to make the tap, persist it and set its owner, and on a
  socket to bring it up and add it to the bridge. A few dozen lines, the
  same way `naos-linux` attaches to a tap today, and no dependency.
- **b.** Netlink, through a crate (`rtnetlink`). The modern interface,
  and it can do everything a network will ever need. A large dependency,
  and asynchronous.
- **c.** Run `ip`. Nothing to write, a program that must be installed,
  and errors that are text.
- **other:**

**Firecracker and Cloud Hypervisor:** a is Cloud Hypervisor's way: it
makes and configures its own tap with ioctls, in its `net_util` crate.
Firecracker opens a tap that something else made and makes none.

**Decision:** a, on 2026-12-29.

### 3. How the manager's tests find `naos-linux`

Cargo gives a test the path of its own package's binaries and of no
other's.

- **a.** They look beside their own binary in the target directory, and
  `NAOS_VMM` overrides it. `just test` builds the whole workspace first.
  A test that does not find it fails with what to run, and does not skip.
- **b.** `NAOS_VMM` is required, and the tests skip without it.
- **c.** The end-to-end tests go in a crate of their own that depends on
  both.
- **other:**

**Firecracker and Cloud Hypervisor:** a is Cloud Hypervisor's: its
integration tests run the binary from a path in the target directory.
Firecracker's are in Python and are given the built binaries.

**Decision:** a, on 2026-12-29.

### 4. Where the stand-in VMM lives

- **a.** In `naos-manager`'s tests, written with `naos-api`'s types. It
  is a test's tool and ships in nothing.
- **b.** A hidden mode of `naos-linux`, as `--virtio-test-device` is.
  One protocol implementation, and test code in the VMM's binary.
- **other:**

**Firecracker and Cloud Hypervisor:** neither has a stand-in for itself.
Kata's tests of its hypervisor layer use a mock hypervisor in the test
code, which is a.

**Decision:** a, on 2026-12-29.

### 5. How the systemd unit is tested

`KillMode=process` is what keeps guests alive across a restart of the
unit, and the automated tests kill `naosd` directly, which does not
exercise it.

- **a.** By a person, once, as Phase 4 lists, and the result written
  down. The unit is an example and small.
- **b.** In CI, with `systemd-run --user` on the runner. It tests the
  thing itself, and depends on what the runner's user session allows.
- **c.** Not tested. The unit is documentation.
- **other:**

**Firecracker and Cloud Hypervisor:** neither ships a unit.

**Decision:** a for this plan, on 2026-12-29, with b as what is wanted.
Phase 4 tries the unit in CI. If the runner allows it, that test is kept
and the check by a person is dropped. If it does not, the check by a
person stands and the reason is written down.

### 6. What `just` and CI act on

`CLAUDE.md` says the recipes act on the crate for the current host. On
Linux there will be three.

- **a.** On every crate of the host: `naos-api`, `naos-linux` and
  `naos-manager` on Linux, `naos-macos` on macOS. One `just ci`, and
  `just crate=<name> test` still narrows it.
- **b.** The whole workspace, always. `naos-macos` is a placeholder that
  builds anywhere today, and that will stop being true.
- **c.** One crate at a time, as now, with CI running each.
- **other:**

**Firecracker and Cloud Hypervisor:** both test the whole workspace at
once, which is b. Neither has a crate for another host.

**Decision:** a, on 2026-12-29.

### 7. One pull request for each phase

- **a.** Yes, as IMPL-0006 did, each on a branch from `main` with the
  `dont-release` label. Phases 3 and 4 may each be two if they grow past
  what can be read in a sitting.
- **b.** One for each task group.
- **other:**

**Firecracker and Cloud Hypervisor:** does not apply.

**Decision:** a, on 2026-12-29: one pull request for each phase, so that
there are fewer of them. (b was recorded first, by mistake about which
of the two meant fewer, and corrected the same day.)

### 8. Whether a release is made along the way

Every pull request so far has carried `dont-release`.

- **a.** No release until Phase 6 is done. The manager is not usable
  before then.
- **b.** A release after Phase 2, of the VMM with `watch` and `--id`.
- **other:**

**Firecracker and Cloud Hypervisor:** does not apply.

**Decision:** a, on 2026-12-29.

<!--docz:references:start-->
## References

- DESIGN-0007, `docs/design/0007-naos-manager.md`: what is built
- [[0007-management-and-control-api]]: the layers
- [[0011-one-process-per-vm]]: one VM for each VMM process
- [[0012-federated-hosts-before-a-replicated-cluster]]: what is left room
  for
- [[0010-guest-isolation-jailer]], [[0008-observability-and-metrics-via-rondo]]:
  what is left out
- DESIGN-0006 and IMPL-0006, `0006-vm-definition-and-control-socket.md`:
  the VMM's definition and socket, and how the last plan was run
- `crates/naos-linux/src/config.rs`, `protocol.rs`, `api.rs`,
  `control.rs`: what moves and what changes

<!--docz:references:end-->
