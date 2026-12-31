# Changelog

All notable changes to this project are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
this project adheres to [Semantic Versioning](https://semver.org/).

## [unreleased]

### Bug Fixes

- A release that was cut off can be finished

### Documentation

- INV-0003, integrating rondo for metrics from inside the VMM
- INV-0003 names the rondo issues and is exact about its Rust version
- INV-0003 says the minimum Rust version as it now is

### Testing

- A write that finished before the first pause is tried again
- A VMM was asked to shut down, whichever request was read last

### Miscellaneous Tasks

- The text of the licence, and no tmp/
- Each crate carries the licence, and the install steps were run
- Rust 1.101 to build with, and 1.100 as the minimum
- Remove .forge-lock.hcl

## [0.2.0] - 2026-12-29

### Features

- [**breaking**] Naos, the command-line client, is a crate of its own

### Testing

- Naos with no naosd, which also has its binary built for the manager's tests

### Miscellaneous Tasks

- The crates can be published, and a tag publishes them

## [0.1.0] - 2026-12-29

### Features

- Naos-linux mvp
- *(naos-linux)* Add the event-loop thread
- *(naos-linux)* Stop a running vCPU from the host
- *(naos-linux)* Boot an initramfs
- Build a busybox guest image
- Send keyboard input to the guest
- Add the MMIO bus and the virtio-mmio register file
- Add the virtio-mmio queue registers
- Serve requests from a virtqueue
- Activate a virtio device and give it an interrupt
- Carry virtio kicks and interrupts through KVM
- Give virtio devices a slot and tell the guest about it
- Add a loopback virtio device for tests
- Add a virtio disk that reports its size
- Bound one pass over a virtqueue
- Serve reads, writes and flushes on the virtio disk
- Boot from the virtio disk
- Take a request off a virtqueue and return it later
- Let a virtio device have an eventfd of its own
- Serve the virtio disk through io_uring
- Add a direct cache mode for the virtio disk
- Add a virtio network card
- Connect the network card to a tap, and SSH into the guest
- Define a VM in one place, from flags or a JSON file
- Give naos-net.sh a tap name and a host address
- A control socket, and a VM that pauses, resumes and stops on request
- Build the VM again in the same process, behind a hidden test flag
- A reusable VMM, and create, start, reboot and delete on the socket
- Watch a VM's changes, and info says who is answering
- The types of the manager's API
- Naos-manager, with where a host's VMs are kept and their records
- The manager runs a VMM for each VM that is started
- Naosd serves the API on a Unix socket, and naos is its client
- A VM outlives the manager, and the next manager finds it again
- Naos stop --all
- An example systemd unit, and a test that restarts it under a guest
- An address's network, and what is on it, can be asked from outside naos-api
- A VM that asks for a network card gets one
- Naos-net.sh bridge, and just net-bridge
- A VM's console and the events of every VM, followed

### Bug Fixes

- Correct build-test-kernel script filenames
- Seed guest CPUID so the kernel can enter long mode
- Create in-kernel PIT so timer calibration completes
- Hand the kernel a two-entry e820 map
- Treat a guest reset request as a clean exit
- *(naos-linux)* Report the vCPU's own APIC ID in CPUID
- Give the test kernel the KVM clock
- Report an unusable virtqueue instead of stalling
- Check the virtio device count before building the command line
- Stop naos when the guest halts for good or panics
- Give the test kernel futexes, which a glibc SSH server needs
- Net-down turns forwarding off again if net-nat turned it on
- Let the guest through Docker's filter when net-nat is used
- Naos-net.sh touches only taps, and a tap has one address
- A private socket from its first moment, and a second signal kills
- A VM that fails leaves a reusable naos with a stopped VM, not dead
- Naos-api builds with no feature on
- A guest that resets is not reported stopped on its way round
- A VMM that ends at once fails the start with what it said
- What a review of the manager's networks found

### Refactor

- *(naos-linux)* Run the vCPU on its own thread
- Let a virtio device say how much of a request it wrote
- Let a device watch any descriptor, edge-triggered
- A VM's definition and the control protocol move to naos-api

### Documentation

- Record architecture decisions as ADRs (docz)
- Add M2–M4 milestone design docs (docz)
- Restructure design open questions as lettered decisions
- Split milestone designs into ADR-aligned designs
- Resolve DESIGN-0001 open questions
- DESIGN-0001 Q3 = dedicated event-loop thread (topology b)
- Resolve DESIGN-0002 open questions
- Ground device-locking in Firecracker/CH source; resolve DESIGN-0003
- Resolve DESIGN-0004 open questions
- Resolve DESIGN-0005 open questions
- Add phased implementation docs IMPL-0001..0005
- Resolve all IMPL open questions (all option a)
- Add INV-0001 on what naos can learn from virtax
- Fix the vCPU wakeup protocol before M2
- Mark IMPL-0001 in progress
- Complete IMPL-0001 and move Phase 4 to its first users
- Complete IMPL-0002
- Refresh IMPL-0003 and IMPL-0004 against the current code
- Build the IMPL-0004 disk image from the busybox tree
- Start IMPL-0003
- Record IMPL-0003 Phase 5 and the interrupt-line limit
- Mark IMPL-0003 completed
- Refresh IMPL-0004 against the virtio device model
- Start IMPL-0004
- Refresh IMPL-0005 against the current code
- Record the open decisions in IMPL-0005
- Networking and SSH, and close IMPL-0005
- Mark the designs implemented and the milestone ladder climbed
- Propose one process per VM (ADR-0011)
- Rewrite ADR-0011 as one VM per VMM process, which may outlive it
- ADR-0011 keeps both rules, one-shot by default and reusable by choice
- Draft DESIGN-0006, VM definition and control socket
- Redo DESIGN-0006 from the docz template
- Accept ADR-0011 and record the decisions in DESIGN-0006
- Draft IMPL-0006, the plan for the VM definition and control socket
- Record IMPL-0006 decisions and compare with the reference VMMs
- Shape IMPL-0006's control path after Cloud Hypervisor
- Decide IMPL-0006's last two questions and answer the device-thread one
- Keep IMPL-0006 out of the way of more vCPUs and device threads
- Review ADR-0007 as a two-layer control proposal
- Record where ADR-0007's questions stand; it stays Proposed
- The definition file, a console in a file, and two guests
- The control socket and its requests
- What the review and the repeated runs of phase 2 found
- What a VM owns and what gives it back
- The two rules, the states, and what Phase 4 found
- What a failed VM leads to under each rule
- Design the naos manager
- Both a socket and a port for the manager's API, and its style
- Record the answers to questions 14 and 18 of DESIGN-0007
- The manager's API is HTTP and JSON, and hosts are federated
- The VMM stays a program of its own, apart from the manager
- Bring ADR-0007 into line with the manager's design
- Say what Firecracker and Cloud Hypervisor do, under each question
- Answers to questions 4, 5 and 7 of the manager's design
- A VMM is known by an id it reports, in the manager's design
- Answers to questions 1, 2, 3 and 10 of the manager's design
- The rest of the answers to the manager's design
- Answers to ADR-0012, and that joining hosts is the manager's alone
- SWIM for membership and Raft for consensus, in ADR-0012
- Name the gossip and consensus the manager's design leaves room for
- Approve the manager's design and accept ADR-0007
- Plan the manager's implementation
- Answers to the questions of the manager's plan
- One pull request for each phase of the manager's plan
- The manager's stack works as designed (INV-0002)
- The shared crate, and IMPL-0007 Phase 1 done
- Watch, --id, and IMPL-0007 Phase 2 done
- The manager, and IMPL-0007 Phase 3 done
- A VM that outlives its manager, and the systemd unit
- IMPL-0007 Phase 4, what was built and tested
- Networks, naosd.toml, and IMPL-0007 Phase 5 done
- The manager's guide, DESIGN-0007 implemented, and IMPL-0007 done

### Testing

- Add unit + integration test suite for naos-linux
- Fail a hung guest before nextest kills the test
- Fail the vCPU tests with a breakpoint, not an MMIO read
- Build the test kernel with the virtio-mmio driver
- Run guests against the loopback virtio device
- Build the test kernel with the block layer and virtio_blk
- Prove the virtio disk keeps data intact and durable
- Check the link's flags, not its state line
- Show the SSH server's log when it cannot be reached
- Test net-nat with a guest and a second network namespace
- Boot guests from a definition file, with a file console, and two at once
- Observe the disk's engine, its cache mode and the device order
- Drive a guest through the control socket
- The guest's clock on both clock sources, writes from four writers, and a paused console
- Twenty VMs in one process leave it no bigger
- Both rules against real guests, and the leak tests on --reusable
- Wait for the pipe to fill, and not three seconds, before the first signal
- Give the rebuild tests the time the coverage build needs
- Info says stopping while a VM is being stopped
- The rebuild test reads only whole lines of the console
- The manager against a stand-in VMM, and against real guests
- Two races in the manager's stand-in VMM tests
- Naosd is killed a hundred times under running guests
- The adoption test waits for the request it looks for
- A second assertion waits for its request, and a time has more room
- Guests with network cards, in a namespace with a bridge of its own
- Two waits that a slow runner showed were missing
- The stand-in waits for what it is asked about

### Miscellaneous Tasks

- Add just to mise.toml
- Add coverage tooling (cargo-llvm-cov, llvm-tools, just recipes)
- Add GitHub Actions workflow
- Align repo tooling with the rust/std forge blueprint
- Run the KVM tests on GitHub-hosted runners
- Boot a pinned test kernel on every pull request
- Build the docs in the lint job
- Add an ext4 disk image to boot from
- Copy the guest test files into new worktrees
- Just and CI act on every crate of the host

