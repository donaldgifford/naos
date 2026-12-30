# DEVELOPMENT

How to build, run, and hack on naos.

This guide currently covers `naos-linux`, the Linux/KVM hypervisor backend — the
first stage of the naos project ladder (see `ARCHITECTURE.md` for context).
`naos-macos` will get its own setup instructions when work on that crate begins;
until then, macOS is not a supported development environment for naos, for
reasons detailed at the end of this document.

The reference development machine is Donald's NixOS workstation (`workstation`),
but any modern x86_64 Linux box with `/dev/kvm` works.

## Prerequisites

naos-linux needs:

- **An x86_64 Linux host with KVM enabled.** Verify with `ls -l /dev/kvm` (the
  device must exist) and `lsmod | grep kvm` (the `kvm` and `kvm_intel` or
  `kvm_amd` modules must be loaded). Both Intel VT-x and AMD SVM hosts work —
  naos-linux uses the vendor-neutral KVM API.
- **Membership in the `kvm` group** so your user can open `/dev/kvm` without
  root. Check with `id | grep kvm`. If missing: `sudo usermod -aG kvm $USER` and
  log out/in.
- **mise.** `mise trust && mise install` installs the pinned Rust toolchain,
  `just`, and every tool the recipes use. Without mise, `rust-toolchain.toml`
  selects current stable through rustup, and you install the other tools
  yourself. A distribution's `just` can be too old for the `justfile`:
  Ubuntu 24.04 has 1.21, which stops at the first `[group]`.
- **Build essentials for the test kernel:** `gcc`, `make`, `flex`, `bison`,
  `bc`, `libelf-dev` (or your distro's equivalent), `libssl-dev`. On NixOS these
  come in via a one-shot `nix-shell -p` invocation documented below — we are
  deliberately not putting naos itself behind a flake.

Quick sanity check before going further:

```bash
ls -l /dev/kvm                    # crw-rw---- root kvm
id | tr ',' '\n' | grep kvm       # should show kvm group
rustc --version                   # any recent stable
```

If all three pass, you can build naos.

## First build

```bash
git clone <naos-repo-url> ~/code/naos
cd ~/code/naos
just check
```

`just check` runs the format check, clippy, and the tests against the crate for
your host (`naos-linux` on Linux, `naos-macos` on macOS). If it succeeds, your
toolchain and dependencies are wired up correctly. See "Running commands:
justfile" below for how the recipes pick a crate.

To build for real:

```bash
just build
```

The workspace currently contains one crate: `crates/naos-linux`. Additional
crates (`naos-macos`, `naos-vmm`, and others) will appear under `crates/` as the
project ladder progresses — see `ARCHITECTURE.md`.

To run the test suite:

```bash
just test
```

The test suite is small by design — see the naos-linux design doc under
`docs/decisions/` for what's covered and what isn't.

## Building the test kernel

naos-linux boots a Linux vmlinux ELF. We build our own from source against
`tinyconfig` rather than fetching a prebuilt, for the same reason naos itself is
built from first principles: we want to know exactly what's in the kernel we're
booting and why.

`scripts/build-test-kernel-x86_64.sh` does the whole job. It downloads a pinned
kernel version into `target/test-kernel/`, checks its SHA-256, configures and
builds it, and copies the result to `testdata/vmlinux`. That file is gitignored.
When `naos-macos` is ready, it will need its own aarch64 test kernel under
`testdata/aarch64/`.

### Build dependencies

On Debian/Ubuntu:

```bash
sudo apt install build-essential flex bison bc libelf-dev libssl-dev
```

On NixOS, run the build inside a shell that has them:

```bash
nix-shell -p gcc gnumake flex bison bc elfutils openssl pkg-config curl xz \
  --run ./scripts/build-test-kernel-x86_64.sh
```

### Build

```bash
just kernel-linux
```

The first build takes a few minutes, depending on the machine. Later runs reuse
the source tree and rebuild only what changed. `cargo clean` removes the source
tree but leaves `testdata/vmlinux` alone.

To build a kernel tree of your own instead of the pinned version, set
`NAOS_KERNEL_SRC` to its path. The script overwrites its `.config`.

### Configuration

The script starts from `tinyconfig` and enables only what naos needs. Do not add
an option without a reason:

- **64BIT** — naos-linux boots the vCPU directly into long mode; we need a
  64-bit kernel.
- **PRINTK / EARLY_PRINTK** — without these, the kernel boots silently and we
  see nothing. EARLY_PRINTK is what gets us output before the full console
  subsystem initializes.
- **TTY / SERIAL_8250 / SERIAL_8250_CONSOLE** — drives the 16550 UART that
  naos-linux emulates. Without these the kernel boots but never writes to our
  serial port.
- **BINFMT_ELF** — lets the kernel run an ELF program, which is what `/init` in
  an initramfs is.
- **BLK_DEV_INITRD** — initramfs support. Without it the kernel ignores the
  image naos loads for `--initramfs`.
- **RD_GZIP** — lets that image be gzip-compressed, the usual form.
- **BINFMT_SCRIPT** — lets the kernel run a `#!` script, which is what `/init`
  in the busybox image is.
- **PROC_FS / SYSFS / DEVTMPFS** — the three filesystems that `/init` mounts.
  `ps` and `free` read `/proc`, and devtmpfs fills `/dev` with device nodes.
- **HYPERVISOR_GUEST / PARAVIRT / KVM_GUEST** — let the guest ask KVM for the
  TSC frequency and use `kvm-clock`. Without them the kernel times the TSC
  against the emulated PIT, and that measurement fails when the host is busy
  (issue #17).
- **VIRTIO_MENU / VIRTIO_MMIO / VIRTIO_MMIO_CMDLINE_DEVICES** — the driver for
  virtio devices that sit at a fixed memory address, and the
  `virtio_mmio.device=` kernel parameter that tells it where they are. naos has
  no PCI bus, ACPI tables or device tree, so that parameter is the only way a
  guest can find a device. `VIRTIO_MENU` only makes the other two selectable.
- **BLOCK / VIRTIO_BLK** — the kernel's block layer, which `tinyconfig` leaves
  out, and the driver for a virtio disk. Together they give a guest started with
  `--drive` its `/dev/vda`.
- **EXT4_FS** — the file system on the disk image that `just rootfs` builds.
  Without it the kernel finds `/dev/vda` but cannot mount it as its root.

### Upgrading the kernel

Change `KERNEL_VERSION` and `KERNEL_SHA256` together in the script. CI caches
the built kernel under a hash of the script, so any edit to it triggers a fresh
build there.

## Running naos-linux

With a built binary and a test kernel in place:

```bash
cd ~/code/naos
just run --kernel testdata/vmlinux --mem 256
```

Or equivalently, without `just`:

```bash
cargo run -p naos-linux -- --kernel testdata/vmlinux --mem 256
```

What success looks like: a stream of Linux kernel boot messages on stdout,
ending in a kernel panic about a missing init process, followed by naos-linux
exiting cleanly with status 0. That panic is the success signal — it means the
kernel booted, ran, and got far enough to look for userspace. See the naos-linux
design doc for the rationale.

A minimal expected trace looks roughly like:

```text
[    0.000000] Linux version 6.12.0 ...
[    0.000000] Command line: console=ttyS0 reboot=k panic=1 pci=off
[    0.000000] BIOS-provided physical RAM map:
...
[    0.123456] No filesystem could mount root, tried:
[    0.123789] Kernel panic - not syncing: VFS: Unable to mount root fs on "" or unknown-block(0,0)
```

If you see those lines, the boot works: the kernel got as far as it can with
nothing to boot into. A kernel built without a block layer ends with
`No working init found` instead.

### Booting with an initramfs

Pass `--initramfs` to give the kernel a root filesystem to start from. It takes
a cpio archive in the "newc" format, plain or gzip-compressed.

naos copies the image to the top of guest RAM and tells the kernel where it is.
The kernel unpacks it and runs `/init`. The default command line changes to
`console=ttyS0 reboot=k panic=1 pci=off rdinit=/init`; pass `--cmdline` to
replace it.

### The busybox guest image

`just initramfs` builds a small root filesystem to boot: a static
[busybox](https://busybox.net/) with a shell and two dozen commands, an SSH
server ([dropbear](https://matt.ucc.asn.au/dropbear/dropbear.html)), and an
`/init` that mounts `/proc`, `/sys` and `/dev`, starts the SSH server if the
guest has a network card, and starts the shell. The script downloads pinned
versions of both into `target/initramfs/`, checks their SHA-256, and writes
`testdata/initramfs.cpio.gz` (about 370 KB).

It also makes a key pair, `testdata/ssh-test-key`, if there is none, and puts
the public half in the image as the one key that may log in as root. See
[Networking and SSH](#networking-and-ssh).

On Debian/Ubuntu:

```bash
sudo apt install build-essential bzip2 cpio openssh-client
just initramfs
```

On NixOS, the static C library has to come from a separate compiler, or it
breaks the tools the build runs on the host:

```bash
nix-shell -p gcc gnumake pkgsStatic.stdenv.cc curl bzip2 cpio gzip \
  --run 'CROSS_COMPILE=x86_64-unknown-linux-musl- ./scripts/build-initramfs.sh'
```

Then boot it:

```bash
just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz
```

You get a `#` prompt in the guest. While naos runs, your terminal is in raw
mode: every key goes to the guest, including Ctrl-C, which interrupts the
guest's program and not naos. Ctrl-a is the escape key, as in QEMU:

| Keys            | Effect                       |
| --------------- | ---------------------------- |
| `Ctrl-a x`      | Stop the VM. naos exits 0.   |
| `Ctrl-a Ctrl-a` | Send one Ctrl-a to the guest |

If a signal kills naos (`pkill naos-linux`, for example), it cannot put the
terminal back. Type `reset` and press Enter, even though you will not see the
letters.

To run commands without typing, pipe them in, or pass them to the shell on the
kernel command line. Everything after `--` goes to init as arguments:

```bash
just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz \
  --cmdline 'console=ttyS0 reboot=k pci=off rdinit=/bin/sh -- -c "uname -a; ls /; reboot -f"'
```

How a guest stops naos:

- `reboot -f` resets the machine, and naos exits 0. Leaving the shell that
  `/init` started does the same.
- `Ctrl-a x` stops naos whatever the guest is doing.
- `poweroff -f` and `halt -f` stop naos too, and it exits 0. The guest has no
  way to power off, so the kernel halts the CPU with interrupts disabled. naos
  checks for that once a second, so it can take a second to notice.
- A kernel panic stops naos, because the default command lines have `panic=1`:
  the kernel resets a second after it panics, and the panic stays on your
  terminal. naos still exits 0. With a `--cmdline` of your own that leaves
  `panic=1` out, a panicked guest spins and naos waits for `Ctrl-a x`.

To change what is in the image, edit `BUSYBOX_OPTIONS` or the `/init` text in
`scripts/build-initramfs.sh`.

### Booting from a disk

Pass `--drive` (or `--rootfs`, the same flag) to give the guest a raw disk
image. The guest sees it as `/dev/vda`, and what it writes goes to the file.

naos puts `root=/dev/vda rw` in front of the kernel command line, so with no
initramfs the kernel mounts the disk as its root file system and runs
`/sbin/init` from it. To use the disk for something else, pass your own `root=`
in `--cmdline`: the kernel takes the last one. With `--initramfs` as well, the
initramfs is the root and the disk is only a disk.

Disk requests go to the kernel through `io_uring`, so a slow disk does not hold
up the console. Some hosts do not allow it: an old kernel, a container's
system-call filter, or the `kernel.io_uring_disabled` sysctl. naos then stops
with an error at startup, and `--drive-engine sync` makes it serve requests one
at a time instead.

`--drive-cache direct` takes the host's page cache out of the way: reads and
writes go straight to the storage (`O_DIRECT`). Use it for an image on a block
device or on network storage, where a second cache under the guest's own only
costs memory. The default, `buffered`, is the better choice for an image file on
a local disk. naos stops at startup if the storage cannot do direct I/O on
512-byte sectors.

`just rootfs` builds a disk image to boot from: a 16 MiB ext4 file system
holding the same busybox tree as the initramfs, written to
`testdata/rootfs.ext4`. Run `just initramfs` first, because the script packs the
tree that one leaves in `target/initramfs/rootfs`. It needs `mkfs.ext4` from
e2fsprogs, which fills the image from the directory, so nothing is mounted and
it does not need root.

```bash
just rootfs                                                   # Debian/Ubuntu
nix-shell -p e2fsprogs --run ./scripts/build-rootfs-image.sh  # NixOS
just run --kernel testdata/vmlinux --drive testdata/rootfs.ext4
```

You get the same shell as with the initramfs, but files you write are still
there on the next boot. Run `sync` before `reboot -f`: a forced reboot does not
write out what the guest has cached. Boot a copy if you want to keep the image
as built.

### Networking and SSH

`--tap <NAME>` gives the guest a network card connected to a tap device on the
host. A tap is a network interface with no hardware behind it: what the host
sends out through it naos hands to the guest, and what the guest sends arrives
at the host as if a card had received it.

naos attaches to a tap and does not make one, because making one needs root.
`just net-up` makes it, with `sudo`, and makes it yours:

```bash
just net-up       # naos-tap0, with the address 10.0.15.1/30
just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz --tap naos-tap0
```

From another terminal:

```bash
ssh -i testdata/ssh-test-key root@10.0.15.2
```

The guest boots at `10.0.15.2`, with the host, `10.0.15.1`, as its gateway. naos
puts that on the kernel command line
(`ip=10.0.15.2::10.0.15.1:255.255.255.252::eth0:off`), so the address is there
before init runs and needs nothing in the image. A `ip=` of your own in
`--cmdline` replaces it. A tap carries one guest: a second naos on the same tap
stops with an error. For a second guest see "Two guests at once" below.

The guest makes a new host key at every boot from the initramfs, so `ssh` will
complain that the host has changed. For a guest you restart often:

```bash
ssh -i testdata/ssh-test-key -o StrictHostKeyChecking=no \
  -o UserKnownHostsFile=/dev/null root@10.0.15.2
```

The key in `testdata/` is for tests. Anyone who can read this checkout can log
in to a guest built from it, so keep such a guest on this link.

The card's MAC address is made from the tap's name, so it is the same on every
run. `--mac 02:00:00:12:34:56` sets another.

`just net-down` removes the tap. `just net-nat`, run after `net-up`, lets the
guest reach the rest of the network through the host: it turns on IPv4
forwarding and adds an `nftables` masquerade rule. It needs the `nft` command.

Forwarding is a setting of the whole host. While it is on, the host passes
packets on between all its interfaces, not only for the guest, and a firewall
that does not filter forwarded traffic will not stop that. `net-down` removes
the rule, and turns forwarding off again if `net-nat` was what turned it on.

On a host with Docker, which drops forwarded packets it has no rule for,
`net-nat` also adds two rules to Docker's `DOCKER-USER` chain to let the guest
through, and `net-down` removes them. Any other firewall that drops forwarded
packets you must open yourself.

`just test-net-nat` tests it: a guest must reach an address in a second network
namespace with the rule and not without it, and `net-down` must put forwarding
back. CI runs it. It removes `naos-tap0` and `naos-tap1` when it is done, so
make them again afterwards. It needs `sudo` and `nft`; the top of
`scripts/test-net-nat.sh` says how to run it with neither.

To put the guest on your LAN instead, with an address from your own DHCP server,
a bridge does it. naos does not set one up. In outline: make a bridge, add your
Ethernet interface and `naos-tap0` to it, move the host's address from the
Ethernet interface to the bridge, and boot the guest with `ip=dhcp` in
`--cmdline`. Wi-Fi interfaces mostly cannot be bridged.

The network tests (`tests/net_e2e.rs`) skip without `naos-tap0`, so run
`just net-up` once for `just test` to include them. The SSH tests also need the
key and an `ssh` client, and the test of two guests needs the second tap below.

#### Two guests at once

Each guest needs a tap of its own, on a network of its own. `just net-up` takes
a tap's name and the host's address on it, and `--ip` and `--gateway` tell naos
the guest's address there:

```bash
just net-up naos-tap1 10.0.15.5/30
just run --kernel testdata/vmlinux --initramfs testdata/initramfs.cpio.gz \
  --tap naos-tap1 --ip 10.0.15.6/30 --gateway 10.0.15.5
```

The gateway is the host's address on the tap. naos refuses a guest address
that is the first or the last of its network, and a gateway outside it. `just
net-nat naos-tap1` and `just net-down naos-tap1` act on that tap alone:
forwarding stays on until the last tap's NAT rule is gone.

Which names and addresses to use is yours to choose. naos does not hand them
out.

### A VM defined in a file

`--config <FILE>` reads the VM's definition from a JSON file, in place of flags:

```json
{
  "kernel": "testdata/vmlinux",
  "initramfs": "testdata/initramfs.cpio.gz",
  "memory_mib": 256,
  "drive": { "path": "testdata/rootfs.ext4", "engine": "uring", "cache": "buffered" },
  "net": {
    "tap": "naos-tap0",
    "mac": "02:00:00:12:34:56",
    "address": "10.0.15.2/30",
    "gateway": "10.0.15.1"
  },
  "console": { "file": "/tmp/guest.log" }
}
```

```bash
just run --config vm.json
```

Only `kernel` is needed, and `path` and `tap` where there is a `drive` or a
`net`. Everything else takes the default its flag has. The other fields are
`cmdline`, and `"console": "stdio"` for the terminal, which is the default. A
field naos does not know is an error and not ignored, so that a misspelt name
shows.

A flag given with `--config` overrides what the file says, and changes nothing
else: `just run --config vm.json --mem 512` is the file's VM with more memory.

### A console in a file

`--console file:<PATH>`, or `"console": { "file": "<PATH>" }` in a definition,
sends the guest's serial output to a file. naos then reads nothing from its
standard input and leaves the terminal alone, so it can run in the background
or from a service manager:

```bash
just run --config vm.json --console file:/tmp/guest.log &
tail -f /tmp/guest.log
```

The output is appended, so a second run does not wipe out the first one's log.
A file naos makes can be read by you alone: a console shows whatever the guest
prints. The guest gets no input, and Ctrl-a x is not there to stop it. Get in
by SSH and stop the guest from inside (`reboot -f` in the test image), or stop
it from outside through the control socket, below.

### The control socket

`--api-socket <PATH>` makes a Unix socket on which a running naos takes
requests. `naos-linux ctl` is the client: it sends one request and prints the
answer.

```bash
just run --config vm.json --console file:/tmp/guest.log --api-socket /tmp/naos.sock &

naos=target/debug/naos-linux
$naos ctl --api-socket /tmp/naos.sock info      # the state and the definition
$naos ctl --api-socket /tmp/naos.sock pause
$naos ctl --api-socket /tmp/naos.sock resume
$naos ctl --api-socket /tmp/naos.sock stop
```

| Request         | What it does                                                    |
| --------------- | --------------------------------------------------------------- |
| `info`          | Prints the VM's state and status, naos's rule, the definition   |
| `watch`         | Prints what `info` does on one line, and again at every change  |
| `pause`         | Stops the guest where it is                                     |
| `resume`        | Lets a paused guest go on                                       |
| `stop`          | Ends the VM, as pulling its plug would                          |
| `create <FILE>` | Gives a naos that has no VM the definition in `FILE`            |
| `start`         | Starts the VM that was created                                  |
| `reboot`        | Stops the guest and starts it again (`--reusable` only)         |
| `delete`        | Forgets a VM that is not running (`--reusable` only)            |
| `shutdown`      | Ends naos, stopping the VM first                                |

`ctl` exits with status 0 when the request was done, and with 1 and the reason
on standard error when it was refused (`resume` of a guest that is not paused,
say) or the socket could not be reached.

`pause` returns when the guest has stopped: nothing runs its code, nothing
serves its devices, and what the disk was doing is finished. While it is paused
its clock stands still, so the guest does not see the time the pause took. What
arrives for its network card waits in the tap, and what is typed at its console
waits too. That includes Ctrl-a x: a paused guest is resumed or stopped with
`ctl`, or naos is ended with a signal. `stop` is not a request to the
guest: nothing in the guest is told, and what it had not written to its disk
is lost, as with a power cut. `reboot` is the same and then a start: the guest
is not asked, it is stopped and started again from its definition.

The socket's file can be opened by you alone, and whoever can open it controls
the VM. naos removes it when it ends, whichever way that is: a request, the
guest stopping by itself, Ctrl-a x, or `SIGTERM` or `SIGINT`, which naos takes
as a request to end in good order (the terminal is put back, and the exit
status is 0). If naos cannot end in good order, because the guest's output
goes to a pipe that nothing reads, say, a second signal kills it where it
stands. That and `SIGKILL` leave the file behind, and the next naos given the
same path replaces it. A path that another naos is listening on is refused.
The path can be about 95 bytes long at most, which is the kernel's limit for a
socket less the room naos needs to make it under a temporary name.

The protocol is one JSON object per line each way, and is not stable yet:

```console
$ printf '{"request": "pause"}\n{"request": "pause"}\n' | nc -U /tmp/naos.sock
{"ok":null}
{"error":"the VM is already paused"}
```

### One VM, or one after another

What naos does when its VM ends is a rule it is started with, and `info`
reports it.

**One-shot** is the default, and is what naos has always done: the process
runs one VM and ends when the VM does, whether the guest reset, halted, or was
stopped with `stop`. It takes one VM in its life. `reboot` and `delete` are
refused, and so is a second `create`. Use it when something else decides what
runs next: a shell, a test, a supervisor that starts a new process for each
VM. A process that ends with its guest is also the one whose exit status says
how the guest did.

**Reusable** is `--reusable`, and needs `--api-socket`, since such a naos
ends only when it is told to:

```bash
just run --config vm.json --console file:/tmp/guest.log \
  --api-socket /tmp/naos.sock --reusable &
```

- A guest that resets (`reboot` in the guest, or a panic with `panic=1`) is
  booted again from the same definition, in the same process. So is one that
  is sent `ctl reboot`. Each boot is a new VM: new memory, the devices made
  again, the same disk image and tap.
- A guest that halts (`poweroff`) leaves a stopped VM. So does `ctl stop`.
  naos is still there, and `info` still shows the definition.
- A stopped VM is not started again. `delete` forgets it, and then `create`
  gives naos another definition, which need not be the same, and `start`
  starts it.
- naos ends on `shutdown`, on `SIGTERM` or `SIGINT`, and on Ctrl-a x when the
  guest's console is the terminal. Ctrl-a x is the way out for whoever is at
  the terminal, so it ends naos and not only the guest.
- A VM that fails, because one of its threads hit something naos does not
  handle, does not end naos either. It leaves a stopped VM, and `info` gives
  status `error` and what went wrong. A one-shot naos ends with that error
  and a non-zero status, as it always has.

Use it when the process is worth keeping: its socket path and its process id
stay the same across the guest's reboots, and whatever started it does not
have to notice a reboot and start it again.

Under either rule naos can be started with no VM: give it `--api-socket` and
neither `--kernel` nor `--config`, and it waits.

```bash
just run --api-socket /tmp/naos.sock --reusable &

naos=target/debug/naos-linux
$naos ctl --api-socket /tmp/naos.sock info            # "state": "empty"
$naos ctl --api-socket /tmp/naos.sock create vm.json  # "created"
$naos ctl --api-socket /tmp/naos.sock start           # "running"
$naos ctl --api-socket /tmp/naos.sock stop            # "stopped"
$naos ctl --api-socket /tmp/naos.sock delete          # "deleted"
```

`ctl create` reads the file and sends the definition, and naos checks it; the
paths in it are opened by naos at `start`, from the directory naos was started
in, so absolute paths are the safe ones. A definition whose console is the
terminal means the terminal naos was started on. That terminal is in raw mode
only while a guest runs: between two VMs it is as naos found it.

The requests that act on a VM are `create`, `start`, `stop` and `delete`, and
each has a state it leads to and a state for while it is under way:

| Request  | While it is under way | When it is done |
| -------- | --------------------- | --------------- |
| `create` | `creating`            | `created`       |
| `start`  | `starting`            | `running`       |
| `stop`   | `stopping`            | `stopped`       |
| `delete` | `deleting`            | `deleted`       |

```mermaid
stateDiagram-v2
    [*] --> empty: started with no VM
    [*] --> running: started with a VM
    empty --> created: create
    deleted --> created: create
    created --> running: start
    running --> paused: pause
    paused --> running: resume
    running --> stopped: stop, or the guest halts
    paused --> stopped: stop
    running --> running: reboot, or the guest resets (reusable)
    paused --> running: reboot (reusable)
    created --> deleted: delete (reusable)
    stopped --> deleted: delete (reusable)
```

`empty` and `deleted` both mean that there is no VM, and both take `create`:
`deleted` says that there was one. A one-shot naos ends where the diagram says
`stopped`. A request the diagram has no arrow for is refused with the reason,
and changes nothing.

`info` is answered at once, even while naos is busy with another request, so
it is how to see one of the states in the middle column: `starting` while a
kernel is read into a new guest's memory, `stopping` while a VM's threads
finish. `creating` and `deleting` are over as soon as they begin. Any other
request waits its turn behind the one under way.

Beside the state, `info` gives a `status`: `none`, or `error` with the reason
in `error`, when the last thing asked of the VM was tried and failed. The
state is then the one the failure left:

```console
$ naos-linux ctl --api-socket /tmp/naos.sock start
Error: Failed to open kernel file /srv/vmlinux
$ naos-linux ctl --api-socket /tmp/naos.sock info
{
  "state": "created",
  "status": "error",
  "error": "Failed to open kernel file /srv/vmlinux",
  ...
```

- A `start` that fails leaves the VM `created`. Put right what it complained
  of and `start` again, or `delete` it and `create` another.
- A `reboot` whose start fails has already stopped the VM, which is then
  `stopped`, and its error says so. So is a guest that reset and could not be
  started again.
- A VM that failed while it ran is `stopped`. If it is a `stop` or a `reboot`
  that finds it so, the request is answered with the error, and a `reboot`
  does not start it again.
- The status goes back to `none` when something asked of the VM succeeds. A
  request that was refused for the state the VM is in does not change it.

`info` also says who is answering: the `pid` of the naos process, the
`protocol` it speaks, which is `1`, and, if naos was started with `--id`, that
name as `id`. naos makes nothing of the name. It is for whoever starts several
to tell that what answers on a socket is the one they started:

```console
$ naos-linux --api-socket /tmp/web.sock --reusable --id web &
$ naos-linux ctl --api-socket /tmp/web.sock info
{
  "state": "empty",
  ...
  "id": "web",
  "pid": 41873,
  "protocol": 1
}
```

An id is any text on one line. An empty one, or one with a control character
in it, is refused when naos is started.

### Watching a VM

`watch` is `info` that goes on. It prints what `info` says as one line, and
then one more line each time any of it changes, until it is interrupted or
naos ends:

```console
$ naos-linux ctl --api-socket /tmp/web.sock watch
{"state":"empty","status":"none","error":null,"rule":"reusable","config":null,"id":"web","pid":41873,"protocol":1}
{"state":"creating","status":"none","error":null,"rule":"reusable","config":null,...}
{"state":"created","status":"none","error":null,"rule":"reusable","config":{"kernel":"vmlinux",...},...}
{"state":"starting",...}
{"state":"running",...}
```

Every change is a line, in the order it happened, including the states in the
middle column that `info` can only catch by asking at the right moment. A
guest that halts by itself is seen to go through `stopping` to `stopped`, and
under `--reusable` one that resets is seen to stop and start again.

On the socket, `watch` is `{"request": "watch"}`, answered with `{"ok":
{...}}` as `info` is, and then with a line of that shape for each change. Two
things follow from the connection being held open:

- A connection that has sent `watch` may send nothing more. If it does, it is
  told so and closed. Use another connection for requests.
- naos does not wait for a watcher. One that stops reading is dropped when
  what it has not read fills the socket's buffer, and has to connect again:
  its first line is then what is so now.

## Running the manager

`naos-linux` is one VM in one process, and needs nothing else. `naosd` is for
a host with several: it keeps a record of each VM, starts a `naos-linux` for
each one that runs, and serves an HTTP API on a Unix socket. `naos` is the
client of that API. `naosd` is in `crates/naos-manager`, and `naos` in
`crates/naos`.

```bash
just build
target/debug/naosd &
target/debug/naos create web --kernel testdata/vmlinux \
    --initramfs testdata/initramfs.cpio.gz --mem 128
target/debug/naos start web
target/debug/naos ls
target/debug/naos stop web
target/debug/naos rm web
```

```text
NAME  STATE    MEMORY   ADDRESS  STATUS
web   running  128 MiB
```

The commands are `create`, `start`, `stop` (and `stop --all`), `reboot`,
`pause`, `resume`, `rm`, `ls`, `info`, `logs` and `host`. Each is one
request, and waits for it: `naos start` returns when the guest is running or
the start has failed. `--json` prints what the API answered. A request that
is refused prints the reason and exits with 1.

A VM is in one state, and each command is allowed in some of them:

| State | Means | Allowed |
| --- | --- | --- |
| `created` | Recorded, and never started, or its last start failed | `start`, `rm` |
| `starting` | Its VMM is being started | |
| `running` | The guest runs | `stop`, `reboot`, `pause` |
| `paused` | The guest is held where it was | `stop`, `reboot`, `resume` |
| `stopping` | Its VMM is being ended | |
| `stopped` | It ran, and has no VMM now | `start`, `rm` |

Beside the state is a status: nothing, or `error` with a message that says
what went wrong, which `ls` shows in its last column. `creating`, `deleting`
and `deleted` are states too, and last no longer than the request that
makes them. `ls`, `info` and `logs` are always allowed.

Things to know:

- A VM is `created` first and `started` after. A VM that is `stopped` keeps
  its record and its console, and starts again. `rm` forgets it; its disk
  image is not touched.
- As an ordinary user `naosd` keeps its state under `$XDG_STATE_HOME/naos`
  (`~/.local/state/naos`) and its sockets under `$XDG_RUNTIME_DIR/naos`, and
  `naos` finds it there. As a service it uses `/var/lib/naos` and `/run/naos`.
  `--state-dir` and `--runtime-dir` choose others, and `naos --socket` the
  socket to speak to.
- Each VM has a directory under `vms/` in the state directory: `vm.json` is
  its record, `definition.json` is what its VMM was last started with,
  `console.log` is the guest's serial output and `vmm.log` is what the VMM
  itself printed. When a start fails, the reason `naos` prints is the last
  error in `vmm.log`.
- `naosd` runs the `naos-linux` beside its own binary. `--vmm`, `$NAOS_VMM` or
  `vmm` in its configuration names another, the first of them that is there.
- Its configuration is `/etc/naos/naosd.toml`, or the file `--config` names.
  It need not be there. A key in it that `naosd` does not know stops `naosd`
  with an error that names the key. `dist/naosd.toml` is an example.
- The paths in `naos create` are made absolute before they are sent, and
  `naosd` reads the files as its own user. The API refuses a relative path.
- The socket is `naosd.sock`, mode `0660`: who is in its group may use the
  manager. There are no credentials on it.
- A VM has a network card only on a host with a network: see
  [Networks](#networks). Without one, `naos create --net` is refused with
  the reason.
- **A VM does not depend on `naosd`.** `SIGTERM` and `SIGINT` end `naosd` and
  stop no VM, and neither does killing it. The next `naosd` finds each VMM
  again: it asks on the VM's socket, and what answers with the VM's id is
  adopted, in the state it says. To stop the VMs, `naos stop --all`.
- What the next `naosd` cannot adopt, it says. A VMM that is gone leaves its
  VM `stopped` with the error "the VMM was gone when naosd started", which is
  also what every VM says after the host reboots. A VMM whose process runs
  and whose socket is silent leaves its VM as it was with the error "the VMM
  is not answering", and `naos stop` still ends it. Something else that
  answers on the socket is left alone.
- `naos stop` asks in steps, each with ten seconds: `shutdown` on the socket,
  `SIGTERM`, a second `SIGTERM`, and `SIGKILL`. A VMM in good order ends at
  the first.
- A guest that halts by itself is shown `stopped`, and its VMM is ended, with
  nobody asking. A VMM that dies is shown `stopped` with an error.
- `vmm.pid` beside a VMM's socket holds its pid and its start time. It is for
  the VMM that does not answer, which cannot say who it is.
- A second `naosd` on the same state directory refuses to start.

### Following a VM

`naos logs web` prints what the guest has printed, which is the file
`console.log`: every run of the VM, one after the other. `naos logs -f web`
goes on printing as the guest does, until it is interrupted, the VM is
removed or `naosd` ends. It can be started before the VM is, and it goes on
through a reboot and through a stop and a start.

Every change of a VM's state or status is an event, and `/v1/events` sends
them as they happen, as server-sent events:

```bash
curl -N --unix-socket "$XDG_RUNTIME_DIR/naos/naosd.sock" http://localhost/v1/events
```

```text
event: vm
data: {"id":"…","name":"web","state":"starting","status":"none",…}

event: vm
data: {"id":"…","name":"web","state":"running","status":"none",…}
```

Each is the whole VM, as `naos info --json` prints it. A client is sent
what happens after it connects and nothing from before, so one that wants
to miss nothing connects first and asks for the VMs after. A client of
either that stops reading for thirty seconds is dropped: nothing in `naosd`
waits for a reader. A client of the events that falls 256 events behind is
dropped as well, and connects again.

### The API

The API is plain HTTP and JSON, so `curl` speaks it:

```bash
curl --unix-socket "$XDG_RUNTIME_DIR/naos/naosd.sock" http://localhost/v1/vms
```

`openapi/naosd.json` describes it. The document is made from the Rust types
and handlers, and a test fails when the committed one is not what the code
makes. After a change to the API run `just openapi` and commit the result.

### Networks

A VM that is created with `--net` has a network card, and says nothing else
about it: the manager chooses its address, its MAC address and its tap. For
that the host needs one bridge, which the host makes and `naosd` is told of.

```bash
just net-bridge                  # the bridge naos0, at 10.0.16.1/24
just net-nat naos0               # optional: guests reach the rest of the network
```

```toml
# /etc/naos/naosd.toml
[network]
kind = "bridge"
bridge = "naos0"
subnet = "10.0.16.0/24"
gateway = "10.0.16.1"
```

```bash
naos create web --kernel testdata/vmlinux --drive testdata/rootfs.ext4 --net
naos start web
naos ls
```

```text
NAME  STATE    MEMORY   ADDRESS    STATUS
web   running  256 MiB  10.0.16.2
```

- An address is the lowest of the subnet that no VM has, and never the
  network's own, the one for broadcasts, or the gateway's. It is the VM's
  from `create` to `rm`, across stops and starts and across restarts of
  `naosd`, and after `rm` it is the next VM's. When none is left, `create` is
  refused. Which are taken is read from the VMs' records and kept nowhere
  else.
- The guest learns its address as it does under `naos-linux --tap`: from
  the kernel's `ip=` parameter, which the VMM puts on the command line.
- The MAC address is made from the VM's id, unless the API was given one
  (`spec.network.mac`).
- A tap is made when the VM is started and removed when its VMM has ended,
  however that came about. It is called `naos-` and a number, which is the
  address's place in the subnet: `naos-2` for `10.0.16.2`. A tap that is
  left because `naosd` and the VMM were both killed is removed by the next
  `naosd`.
- Making a tap needs `CAP_NET_ADMIN`, and nothing else in `naosd` does. The
  systemd unit gives it. A VMM is started without it, and with no other
  capability. A `naosd` that lacks it starts all the same, says so, and
  refuses a VM that asks for a card.
- `naosd` checks at startup that the bridge is there and that the gateway is
  an address on the subnet, and does not start otherwise. It never makes or
  changes the bridge, an address on it, forwarding or NAT.
- `just net-down naos0` removes the bridge, once nothing is attached to it.
- The network is one a host has for all its VMs. Changing the subnet under
  VMs that exist leaves them with addresses that are not on it, and such a
  VM is refused a start with that reason.

The tests of this (`tests/network.rs`) need no bridge on the host and no
`sudo`: each runs itself again in a user namespace and a network namespace
of its own, where it has `CAP_NET_ADMIN` and `scripts/naos-net.sh bridge`
has made the bridge. They skip on a host where a user can make no such
namespace. On Ubuntu that is the default, and
`sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` changes it,
which is what CI does.

### As a systemd service

`dist/naosd.service` is an example unit: `naosd` as its own user, with its
state in `/var/lib/naos`, its sockets in `/run/naos`, and `CAP_NET_ADMIN`
for the taps of VMs that have network cards. `dist/naosd.toml` is an
example of its configuration, `/etc/naos/naosd.toml`.

From nothing to two VMs that reach each other, as root where it says
`sudo`. These steps were run as they are written on a new Ubuntu 24.04 on
2026-12-30, with the test kernel, the initramfs and the key from the
sections above:

```bash
just build --release
sudo install -m 0755 target/release/naosd target/release/naos \
    target/release/naos-linux /usr/local/bin/
sudo useradd --system --user-group --groups kvm --shell /usr/sbin/nologin naos
sudo install -D -m 0644 dist/naosd.toml /etc/naos/naosd.toml
sudo install -m 0644 dist/naosd.service /etc/systemd/system/
sudo scripts/naos-net.sh bridge          # naos0, at 10.0.16.1/24
sudo systemctl daemon-reload
sudo systemctl enable --now naosd
sudo usermod --append --groups naos "$USER"   # and log in again
```

The kernel and the initramfs must be where the user `naos` can read them,
which a home directory often is not:

```bash
sudo install -D -m 0644 -t /srv/naos testdata/vmlinux testdata/initramfs.cpio.gz
naos create a --kernel /srv/naos/vmlinux --initramfs /srv/naos/initramfs.cpio.gz --net
naos create b --kernel /srv/naos/vmlinux --initramfs /srv/naos/initramfs.cpio.gz --net
naos start a
naos start b
naos ls                                  # a at 10.0.16.2, b at 10.0.16.3
ssh -i testdata/ssh-test-key root@10.0.16.2 ping -c 1 10.0.16.3
```

The bridge is not kept across a reboot of the host: make it again before
`naosd` starts, or have the host's own network configuration make it.
`naosd` does not start without the bridge its configuration names.

**What a person in the group `naos` can do.** Everything the manager can:
there are no credentials on the socket, and the group is the only gate.
That is to create, start, stop and remove any VM, and to read any VM's
console. A VM's kernel, initramfs and disk are opened by a VMM that runs as
the user `naos`, so such a person can boot, and so read and write, any
file that user can. They cannot become `naos` or root through the API: a
VMM is given no capability, and `naosd` runs no command a request names.
Treat membership as you would a login as the user `naos`.

Two of the unit's settings are what lets a guest run through
`systemctl restart naosd`:

- `KillMode=process`. systemd otherwise kills everything a unit started when
  the unit stops, and that is every VMM.
- `RuntimeDirectoryPreserve=yes`. systemd otherwise removes `/run/naos` when
  the unit stops, and every VMM's socket with it.

`just test-unit` checks both: it runs `naosd` as a unit of your own systemd
with those settings read from the file, starts a guest, restarts the unit,
stops it and starts it, and fails if the guest was ever started again. It
needs `systemctl --user` to work, KVM, and the test kernel and initramfs.

## When it doesn't work

The failure modes cluster into a few categories. Diagnose in this order:

**1. naos-linux exits before any kernel output.** Setup failure — KVM
unavailable, kernel file missing, ELF parse failure, memory mmap failure. The
error message and chain on stderr should tell you which step. If it's a
permissions error on `/dev/kvm`, check the `kvm` group membership.

**2. naos-linux runs but no kernel output appears.** Either the vCPU isn't
reaching the kernel entry point, or the kernel is running but can't use the
serial port. Check:

- The kernel was built with `SERIAL_8250_CONSOLE` enabled.
- The default cmdline includes `console=ttyS0` (it does, unless you overrode
  `--cmdline`).
- The vCPU isn't immediately exiting with an unexpected exit reason — naos-linux
  logs these to stderr.

**3. naos-linux exits with an unexpected vCPU exit.** This means the guest is
hitting an instruction or I/O port naos-linux doesn't handle. Log the exit
variant and the guest RIP if available. Usually this points at a bug in
`boot.rs` (wrong sregs, page tables not mapping the kernel) or a missing port in
the serial range check.

**4. The kernel boots, prints messages, but hangs instead of panicking.**
Usually means `panic=1` isn't on the cmdline, or the kernel found something
(like an initrd) it didn't expect to find. Confirm the cmdline naos-linux is
passing.

Useful host-side tools:

- `dmesg | grep -i kvm` on the host — KVM module errors (e.g. nested virt
  issues) show up here.
- `strace -e ioctl cargo run -p naos-linux -- ...` — surfaces every KVM ioctl
  naos-linux issues. Verbose, but the gold standard for "what is the VMM
  actually asking the kernel to do."
- `RUST_BACKTRACE=1` — gets you a stack trace when naos-linux errors out.

## Editor setup

naos is a Cargo workspace with multiple crates, and the two backend crates
(`naos-linux` and `naos-macos`) deliberately do not compile on each other's
host. Without configuration, rust-analyzer tries to index the whole workspace
and fails loudly on the host-wrong crate — red squiggles across a crate you are
not even working on, and wasted CPU indexing code that cannot build.

The fix is to tell rust-analyzer explicitly which crate to index, per-machine,
via its `linkedProjects` setting. The repo ships a `.nvim.lua` at the root that
does this automatically for Neovim users.

### Why `.nvim.lua` and not a user-level config

A few alternatives were considered and rejected:

- **User-level `rust-analyzer.toml` at `~/.config/rust-analyzer/`.** Applies
  globally to every project on the machine, cannot be scoped to the naos repo
  specifically. Wrong tool.
- **Repo-level `rust-analyzer.toml` with both crates in `linkedProjects`.**
  rust-analyzer would still try to index both and fail on the host-wrong one.
  Does not solve the problem.
- **`neoconf.nvim` with explicit allowlisting.** More ceremony, requires a
  plugin. Overkill for a personal project on trusted machines.
- **Committed `.nvim.lua` with OS-detection logic.** This is what the repo uses.
  The config lives with the project, is version-controlled, and adapts to
  whichever machine you are on without per-machine tweaking.

The `.nvim.lua` uses `vim.loop.os_uname().sysname` to detect whether it is
running on Linux or macOS and sets `linkedProjects` to the appropriate crate. On
unknown platforms it does nothing, letting rust-analyzer fall back to default
behavior rather than hard-failing.

### Neovim + rustaceanvim (the supported path)

The reference editor setup is Neovim with LazyVim's `lang.rust` extra, which
installs `rustaceanvim` as the Rust LSP client. If you already run LazyVim with
`lang.rust` enabled in your `lazyvim.json`, `rustaceanvim` is what powers your
Rust editing — no additional setup needed beyond the steps below.

To verify `rustaceanvim` is active: open any Rust file in Neovim, then run
`:LspInfo`. You should see `rustaceanvim` (not bare `rust_analyzer`) attached.
If you see something else, the `.nvim.lua` may still work but the exact Lua
syntax in the committed `.nvim.lua` is targeted at `rustaceanvim`'s config shape
— you may need to adapt it.

For the committed `.nvim.lua` to take effect, your Neovim config must have
`exrc` enabled:

```lua
-- Somewhere in your LazyVim config, e.g. lua/config/options.lua
vim.o.exrc = true
```

`exrc` tells Neovim to load project-local `.nvim.lua` (and `.exrc`, `.vimrc`)
from the current directory. It is off by default because loading arbitrary Lua
from any directory you `cd` into is a real security consideration. Enable it
only if you trust the contents of every directory you open Neovim inside. For
your own `~/code/` tree this is reasonable; for cloning random repos, it is not.

After enabling `exrc` and opening the naos repo in Neovim, verify rust-analyzer
is indexing the right crate:

```text
:LspInfo
```

You should see rust-analyzer attached and the workspace scoped to a single
crate. If it is indexing the whole workspace, `.nvim.lua` did not load — check
that `exrc` is set and that `.nvim.lua` exists at the repo root.

### A note on the `.nvim.lua` internals

The committed file uses `vim.g.rustaceanvim` with `default_settings` (not
`settings`) to configure rust-analyzer. This distinction matters: `rustaceanvim`
reads its baseline rust-analyzer config from `default_settings` and merges user
overrides on top. Using `settings` instead would work in plain `nvim-lspconfig`
but not in `rustaceanvim`. The file also uses
`vim.tbl_deep_extend("force", ...)` so any future additions compose cleanly with
the existing config rather than clobbering it.

### Other editors

If you use VS Code, Zed, Helix, or another editor with rust-analyzer support,
set `rust-analyzer.linkedProjects` yourself in the editor's per-workspace
config, pointing at the crate appropriate for your host. For example, in VS
Code's `.vscode/settings.json` (not committed):

```json
{
  "rust-analyzer.linkedProjects": ["crates/naos-linux/Cargo.toml"]
}
```

Swap `naos-linux` for `naos-macos` on macOS hosts. The repo's `.gitignore`
excludes `.vscode/` and `.idea/`, so any per-editor configuration you add stays
local to your machine.

## Running commands: justfile

The repo includes a `justfile` at the root with task-runner recipes. mise
installs `just`; run it with no arguments to see all recipes.

```bash
just check              # pre-commit gate: format check, clippy, tests
just ci                 # everything CI runs, plus the repo linters and docs
just build              # build this host's crates (add --release if needed)
just test               # run their tests with nextest
just run --kernel testdata/vmlinux --mem 256   # run the VMM with args
just strace             # boot the test kernel and trace KVM ioctls
just fmt                # format Rust and TOML
```

Recipes act on the crates for the current host: on Linux, `naos-api` and
`naos-linux`. To narrow a recipe to one crate, set the `crate` variable, which
must come before the recipe name:

```bash
just crate=naos-api test
```

Once `naos-macos` depends on Hypervisor.framework, building it on Linux will
fail, and the same already applies to `naos-linux` on macOS. This is expected.

## Why this guide is Linux-only (for now)

naos-linux targets KVM, which is a Linux kernel subsystem (`/dev/kvm`), not a
userspace API. The `kvm-ioctls` and `kvm-bindings` crates are thin wrappers over
Linux ioctls and are gated `#[cfg(target_os = "linux")]` at the crate root —
they refuse to compile on macOS. There is no shim, wrapper, or translation layer
that makes them work on Darwin.

Apple Silicon adds a second wall: even inside a Linux VM on a Mac (Lima, UTM,
etc.), the guest is aarch64, not x86_64. naos-linux is x86_64-only and you
cannot nest a different CPU architecture — there is no x86_64 silicon underneath
an M-series chip to virtualize.

**This is why `naos-macos` exists as a separate crate** (see `ARCHITECTURE.md`).
Rather than trying to make naos-linux work on macOS — which is impossible —
stage 2 of the project builds a second VMM from scratch, targeting
Hypervisor.framework directly and running aarch64 Linux guests natively on Apple
Silicon. When that crate is ready, this document will gain a macOS section with
its own setup instructions.

Until then, if you are on a Mac and want to hack on naos-linux, SSH to
`workstation` (or any x86_64 Linux box with KVM) and do everything there.
Editing on the Mac and running on the Linux box is a fine setup — it is what
most VMM developers with Apple Silicon machines do.

## Repo conventions

- **Workspace root** is `~/code/naos` by convention. Nothing depends on this
  path.
- **Workspace manifest** at the root (`Cargo.toml`) declares member crates and
  workspace-wide lints.
- **Toolchain** is pinned in `mise.toml`. `rust-toolchain.toml` covers machines
  without mise and follows current stable. The minimum supported version is
  `rust-version` in the root `Cargo.toml`.
- **Repo tooling** follows the `rust/std` blueprint in forge-registry. Run
  `forge check` to see where naos differs from it.
- **Crates** live under `crates/`. Stage 1 ships `crates/naos-linux`;
  `crates/naos-macos` and `crates/naos-vmm` appear as their stages begin. See
  `ARCHITECTURE.md` for the ladder.
- **Test artifacts** (like the test vmlinux) live under `testdata/` and are
  gitignored. aarch64 test kernels for `naos-macos` will live under
  `testdata/aarch64/` when that crate is built.
- **Build scripts** live under `scripts/`. The justfile wraps them with
  host-aware recipes.
- **Documentation** lives in two places: `ARCHITECTURE.md` and `DEVELOPMENT.md`
  at the repo root for project-level and operational context, and design docs
  under `docs/decisions/` managed via the `docz` CLI for per-component design.
- **Project-local editor config** is limited to `.nvim.lua` (committed). Other
  editor-specific configs (`.vscode/`, `.idea/`, etc.) are gitignored.
- **Nix.** naos itself is not behind a flake. The kernel build dependencies are
  pulled in via a one-shot `nix-shell -p` when needed. This is a deliberate
  choice — keeping naos toolchain-agnostic means it builds the same way on any
  Linux distro.
