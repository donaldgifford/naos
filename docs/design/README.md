# Design Documents

This directory contains detailed design documents for feature implementation.

## What are Design Documents?

Design documents describe **how a feature or system will be built**. Each design
document includes:

- **Overview**: What is being designed and why
- **Goals and Non-Goals**: Scope boundaries
- **Detailed Design**: Architecture, APIs, data models
- **Testing Strategy**: How the design will be validated
- **Migration Plan**: How to roll out the changes

## Creating a New Design Document

```bash
docz create design "Your Design Title"
```

## Design Status

- **Draft**: Initial draft, still being written
- **In Review**: Ready for review and feedback
- **Approved**: Approved and ready for implementation
- **Implemented**: Design has been fully implemented
- **Abandoned**: Design was not pursued

<!-- BEGIN DOCZ AUTO-GENERATED -->
## All Design

<!-- markdownlint-capture -->
<!-- markdownlint-disable MD013 -->
| ID | Title | Status | Date | Author | Link |
| --- | --- | --- | --- | --- | --- |
| DESIGN-0001 | Event loop and concurrency model | Implemented | 2026-07-05 | Donald Gifford | [0001-event-loop-and-concurrency-model.md](0001-event-loop-and-concurrency-model.md) |
| DESIGN-0002 | Interactive serial console | Implemented | 2026-07-05 | Donald Gifford | [0002-interactive-serial-console.md](0002-interactive-serial-console.md) |
| DESIGN-0003 | virtio-mmio device model | Implemented | 2026-07-05 | Donald Gifford | [0003-virtio-mmio-device-model.md](0003-virtio-mmio-device-model.md) |
| DESIGN-0004 | Block storage via virtio-blk | Implemented | 2026-07-05 | Donald Gifford | [0004-block-storage-via-virtio-blk.md](0004-block-storage-via-virtio-blk.md) |
| DESIGN-0005 | Guest networking and SSH | Implemented | 2026-07-05 | Donald Gifford | [0005-guest-networking-and-ssh.md](0005-guest-networking-and-ssh.md) |
| DESIGN-0006 | VM definition and control socket | Implemented | 2026-12-24 | Donald Gifford | [0006-vm-definition-and-control-socket.md](0006-vm-definition-and-control-socket.md) |
| DESIGN-0007 | naos manager | Implemented | 2026-12-26 | Donald Gifford | [0007-naos-manager.md](0007-naos-manager.md) |
<!-- markdownlint-restore -->
<!-- END DOCZ AUTO-GENERATED -->
