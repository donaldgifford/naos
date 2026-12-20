# naos

A microVM monitor for Linux/KVM, written in Rust from first principles.

naos currently boots an x86_64 Linux kernel under KVM with its serial console on
your terminal. Given an initramfs, you get a shell in the guest that you can
type at; without one, the guest panics because it has no init process. Block
storage and networking are designed but not built yet.

## Setup

You need an x86_64 Linux host with access to `/dev/kvm`. Tools are pinned in
`mise.toml` and installed by [mise](https://mise.jdx.dev):

```bash
mise trust && mise install
just ci
```

`just ci` runs everything CI runs (formatting, clippy, cargo-deny, tests) plus
the docs build and the YAML, Markdown, and workflow linters.

## Usage

```bash
just kernel-linux                                # build the test kernel once
just run --kernel testdata/vmlinux --mem 256     # boot it
```

`just` with no arguments lists every recipe. See
[DEVELOPMENT.md](DEVELOPMENT.md) for the test kernel prerequisites and
troubleshooting.

## Layout

```text
crates/naos-linux/   KVM backend for x86_64 guests
crates/naos-macos/   placeholder for the Hypervisor.framework backend
docs/                ADRs, designs, implementation plans, investigations
scripts/             test kernel builds and repo maintenance
```

[ARCHITECTURE.md](ARCHITECTURE.md) explains the goals and the project stages.
[CONTRIBUTING.md](CONTRIBUTING.md) covers branches, commits, and releases.

## License

Apache-2.0
