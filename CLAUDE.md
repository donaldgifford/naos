# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with
code in this repository.

## Project Overview

naos is a microVM monitor built from first principles on KVM and the rust-vmm
crates. Read `ARCHITECTURE.md` before designing anything: it sets the project's
rules (minimum viable everything, concrete before abstract, few dependencies,
opinions instead of options).

## Architecture

A Cargo workspace. The root `Cargo.toml` holds the shared package metadata and
lints; crates live under `crates/`.

- **`crates/naos-api/`**: what naos programs say to each other, a library
  crate that the VMM and the manager share. `config.rs` is a VM's definition,
  `VmConfig`: plain data, with its defaults, the rules it must keep
  (`validate`) and the kernel command line it leads to. `protocol.rs` is what
  is said on a VMM's control socket and which requests are allowed in which
  state. `manager.rs` is the types of the manager's API, and `states.rs` is
  which request the manager takes in which state, which its client goes by
  too. `mac.rs` and `disk.rs` hold the small types a definition is made of.
  Two features, both off by default: `clap` makes the disk settings parse as
  flags, and `openapi` makes the types describe themselves for an OpenAPI
  document (`utoipa`). The VMM turns on only the first, so it gains no
  dependency from the second.
- **`crates/naos-linux/`**: the KVM backend for x86_64 guests, a binary crate.
  A VM's definition comes from `naos-api`: the flags and a JSON file
  (`--config`) both produce one, a flag overrides the file, and a VM is built
  from nothing else. `config.rs` is what only a VMM does with a definition:
  it opens the disk image, the tap and the console that it names and makes
  devices of them. `vm.rs` is one VM: `Vm` sets it up in the order KVM
  requires, and `RunningVm` is its threads, with `pause`, `resume` and `join`.
  `boot.rs` writes the boot structures and registers, `vcpu.rs` runs the exit
  loop on the vCPU thread, and `event_loop.rs` runs the epoll loop that serves
  the devices on its own thread. `control.rs` is the main thread: it holds
  the VM the process has, if it has one, waits on an epoll set for the guest
  to stop, a signal or a request, and decides what the process does under its
  rule: one-shot, one VM and the process ends with it, or `--reusable`, the
  process outlives its VMs. `api.rs` is the thread that serves the
  control socket (`--api-socket`), speaking the protocol in `naos-api`: it
  answers `info` itself and tells each connection that sent `watch` of every
  change the control thread reports. `signals.rs` turns `SIGTERM` and
  `SIGINT` into an orderly end, and the `ctl` subcommand is the client.
  `stdin.rs` forwards stdin to the guest's serial port from the event loop,
  and `term.rs` puts the terminal into raw mode for the length of a run.
  `mmio.rs` routes the guest's
  MMIO accesses to devices. `virtio/` is the virtio-mmio device model: the
  register block (`transport.rs`), the trait a device implements (`device.rs`),
  virtqueue handling (`queue.rs`), the KVM eventfds for kicks and interrupts
  (`notify.rs`), and the fixed device slots (`slot.rs`). Its devices are a disk
  (`block.rs` and `block/`, `--drive`; served through `io_uring` by default, see
  `block/uring.rs`; `--drive-cache direct` for `O_DIRECT`, see
  `block/direct.rs`), a network card (`net.rs`, `--tap`; its frames go to a host
  tap device, see `net/tap.rs`), and a loopback for tests (`test_device.rs`, the
  hidden `--virtio-test-device`).
- **`crates/naos/`**: `naos`, the command-line client of the manager, a
  library and a binary. `cli.rs` is the commands, each one request, and
  `client.rs` sends a request: HTTP on a Unix socket. It depends on
  `naos-api` and not on the manager.
- **`crates/naos-manager/`**: the manager of a host's VMs, a library with a
  binary, `naosd`. The
  manager keeps a record of each VM and runs one `naos-linux --reusable` for
  each VM that is started; a VMM does not need it. It is the one crate that is
  asynchronous (`tokio`). `config.rs` is its own configuration,
  `naosd.toml`: the VMM and the host's one network. `paths.rs` is where
  everything is kept, and
  `store.rs` is the records on disk: a write is a temporary file, `fsync`,
  `rename`, and a lock keeps a second `naosd` off the same state.
  `vmm.rs` starts a
  VMM in a session of its own, holds its process by a pidfd, writes the pid
  file, and speaks to its control socket. `vm.rs` is one VM: a task that
  owns its record, does one request at a time, hears what its VMM tells on
  a `watch` connection, and ends it in steps (`shutdown`, `SIGTERM` twice,
  `SIGKILL`). A VM does not depend on the manager: `naosd` ends, or is
  killed, and stops no VMM, and `adopt.rs` is how the next one finds each
  VMM again, by the id it says in `info`. `net.rs` is the network a VM's
  card is on: the lowest free address of the subnet, a MAC from the VM's
  id, and a tap made with ioctls when the VM starts, attached to the
  host's bridge, and removed when its VMM has ended. That needs
  `CAP_NET_ADMIN`, which a VMM is started without. `manager.rs` is every
  VM by name, and gives out the addresses. `api.rs` is the HTTP API
  (`axum`) under `/v1` and the `OpenAPI` document made from it. Two of its
  routes follow something and end only when their client goes, the VM is
  deleted or `naosd` ends: a VM's console file, and `/v1/events`, every
  change of a VM as server-sent events. A client that does not read is
  dropped. `daemon.rs` is `naosd` around it (the Unix socket
  `naosd.sock`, the signals). The
  types of the API are in `naos-api` (`manager.rs`). `openapi/naosd.json` is
  the committed document: a test fails when the code makes another, and
  `just openapi` writes it again.
- **`crates/naos-macos/`**: placeholder for the Hypervisor.framework backend.

Decisions and plans live under `docs/` and are managed with `docz`: ADRs,
designs, implementation plans, and investigations.

## Build Commands

Tasks run through [just](https://just.systems/); `just` with no arguments lists
every recipe. Recipes act on the crates for the current host, not the whole
workspace: on Linux, `naos`, `naos-api`, `naos-linux` and `naos-manager`. Narrow a
recipe to one crate with `just crate=naos-api test`.

```bash
just build      # build this host's crates
just clippy     # clippy, warnings as errors
just test       # cargo nextest run
just fmt        # rustfmt and taplo, in place
just check      # pre-commit gate: fmt-check, clippy, test
just ci         # everything CI runs, plus the YAML/Markdown/workflow linters
just openapi    # write openapi/naosd.json again, after a change to the API
just run --kernel testdata/vmlinux --mem 256
```

Arguments after `just test` go to nextest, so `just test page_tables` runs the
tests whose name contains "page_tables".

Tests that need KVM skip themselves when `/dev/kvm` is not accessible. The e2e
tests (`tests/boot_e2e.rs`, `tests/block_e2e.rs`, `tests/net_e2e.rs`,
`tests/config_e2e.rs`, `tests/control_e2e.rs`, `tests/rebuild_e2e.rs`) also skip
without `testdata/vmlinux`, and some of them without
`testdata/initramfs.cpio.gz` or `testdata/rootfs.ext4`. The network tests skip
without the tap `naos-tap0`, the test of two guests without a second tap,
`naos-tap1`, and the SSH ones without `testdata/ssh-test-key`.
CI provides all of these and fails if a file is missing. Locally, run
`just kernel-linux`, `just initramfs` and `just rootfs` once, in that order, and
`just net-up` and `just net-up naos-tap1 10.0.15.5/30` (which ask for `sudo`),
so that `just test` boots real guests.
The first three need build tools that mise does not install; see
`DEVELOPMENT.md`.

The manager's tests (`crates/naos-manager/tests/`) run `naos-linux` and
`naos`: the ones built beside their own binaries, or `$NAOS_VMM` and
`$NAOS_CLI`. They fail, and do not skip, when there is none, so `just test` builds this host's crates first.
`tests/standin.rs` needs no KVM: a stand-in answers on the VMM's socket
(`tests/common/mod.rs`). Its tests of the console and the events serve the
API on a socket of their own. `tests/e2e.rs` runs `naosd` and `naos` with real
guests, and `tests/survive.rs` kills `naosd` under them, a hundred times a
test. `tests/network.rs` gives guests network cards: each of its tests runs
itself again under `unshare`, in a user and network namespace of its own
with a bridge made by `scripts/naos-net.sh bridge`, so it needs no `sudo`
and no bridge on the host. Those skip where a user can make no such
namespace, and fail there when `CI` is set. `dist/naosd.service` is an
example systemd unit and `dist/naosd.toml` an example configuration, and
`just test-unit` (`scripts/test-systemd-unit.sh`) restarts the unit under a
running guest; it needs a user systemd, and CI runs it.

## Development Environment

Managed via [mise](https://mise.jdx.dev/). Run `mise trust && mise install` to
set up Rust, `just`, and the lint and test tools, then `just ci` to confirm the
checkout is healthy.

Under mise, `cargo` runs the Rust version pinned in `mise.toml`. That is the
development toolchain. The minimum supported Rust version is separate: it is
`rust-version` in the root `Cargo.toml`, and the MSRV job in CI reads it from
there.

## Key Design Decisions

- Every member crate has `[lints] workspace = true` in its `Cargo.toml`. Without
  it the lints in the root `Cargo.toml` do not apply to that crate.
- `missing_docs` is on: every public item needs a doc comment.
- `unsafe` blocks need a `// SAFETY:` comment (`undocumented_unsafe_blocks` is
  denied).
- Dependencies are declared in the crate that uses them. Move one to
  `[workspace.dependencies]` once a second crate needs it. Do not declare a
  dependency nothing uses.
- `vm-memory` must match the version `linux-loader` depends on. See the comment
  in `crates/naos-linux/Cargo.toml`.
- `rustfmt.toml` and `[workspace.package]` must name the same edition.
- `just ci` is the single command that reproduces CI. Run it before opening a
  PR.
