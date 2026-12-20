// memory.rs
//
// Guest memory allocation and KVM registration.
//
// This module does two things:
// 1. Allocates host memory via mmap (wrapped by vm-memory's GuestMemoryMmap)
// 2. Registers that memory with KVM so the guest can access it
//
// After this module runs, the guest has a contiguous block of RAM starting
// at physical address 0. Everything else in the VMM (kernel loading, page
// tables, boot params) writes into this memory.
//
// The guest's physical address space:
//
//   0x0000_0000   RAM, `--mem` MiB of it
//   0xd000_0000   virtio device registers, one page per device (virtio/slot.rs)
//   0xfffb_d000   three pages KVM needs for itself on Intel (the TSS address)
//
// RAM is one block with no hole in it, so it has to end before the device
// registers begin. That caps a guest at 3328 MiB.

use anyhow::{Context, Result, ensure};
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;
use vm_memory::{Address, GuestAddress, GuestMemory, GuestMemoryMmap, GuestMemoryRegion};

/// Where the virtio device registers start. Guest RAM must end at or below
/// this address.
pub const MMIO_WINDOW_BASE: u64 = 0xd000_0000;

/// Build the guest's physical memory.
///
/// Creates a single anonymous mmap region of `size_mib` MiB at guest
/// physical address 0. Returns a `GuestMemoryMmap` that provides typed,
/// bounds-checked access to the region.
///
/// We use a single contiguous region with no gaps. Real VMMs split RAM around
/// an MMIO hole (typically at 3-4 GiB) where device registers live, and put
/// the rest above 4 GiB. naos keeps one region and refuses a size that would
/// reach the device registers.
///
/// # Errors
///
/// Fails if the size is more than `MMIO_WINDOW_BASE` bytes, or if the host
/// cannot provide the memory.
pub fn build(size_mib: u64) -> Result<GuestMemoryMmap> {
    let size_bytes = size_mib
        .checked_mul(1024 * 1024)
        .context("Memory size overflow")?;
    ensure!(
        size_bytes <= MMIO_WINDOW_BASE,
        "Guest memory is limited to {} MiB, and {size_mib} MiB was asked for. \
         Above the limit it would overlap the device registers at {MMIO_WINDOW_BASE:#x}.",
        MMIO_WINDOW_BASE / (1024 * 1024),
    );
    // from_ranges wants a usize length. On 64-bit hosts this is a no-op; on a
    // 32-bit host try_from rejects a guest larger than the host address space
    // instead of silently truncating.
    let size_bytes = usize::try_from(size_bytes).context("Memory size exceeds usize")?;

    // GuestMemoryMmap::from_ranges takes a slice of (GuestAddress, usize) pairs.
    // Each pair defines one region: starting guest physical address and size.
    // Internally, this calls mmap(2) with MAP_ANONYMOUS | MAP_PRIVATE to allocate
    // the backing memory. The kernel zero-fills it (MAP_ANONYMOUS guarantees this),
    // so the guest sees zeroed RAM — same as real hardware on power-on.
    GuestMemoryMmap::from_ranges(&[(GuestAddress(0), size_bytes)])
        .context("Failed to create guest memory via mmap")
}

/// Register guest memory with KVM.
///
/// This tells KVM: "when the guest accesses physical address X, map it to
/// host virtual address Y." KVM programs the CPU's hardware page tables
/// (Extended Page Tables on Intel, Nested Page Tables on AMD) to enforce
/// this mapping. After this call, guest memory accesses go through hardware
/// translation with no VMM involvement — we don't get a vmexit on every
/// memory access, only on accesses to addresses outside registered regions,
/// which is how a device's registers work (see `mmio.rs`).
///
/// The `unsafe` here is because we're asserting to KVM that the memory
/// region is valid and will remain valid for the lifetime of the VM.
/// `GuestMemoryMmap`'s mmap is anonymous and owned by our process, so this
/// holds as long as we don't drop `guest_mem` before the VM.
pub fn register(vm: &VmFd, guest_mem: &GuestMemoryMmap) -> Result<()> {
    // We have exactly one region. Iterate over it to get the host address
    // and guest address, which we need for the KVM ioctl.
    let region = guest_mem
        .iter()
        .next()
        .context("Guest memory has no regions")?;

    let mem_region = kvm_userspace_memory_region {
        // Slot 0. KVM uses slot indices to track memory regions. We have
        // one region, so slot 0 is all we need. If we later add an MMIO
        // hole, we'd split into slot 0 (below the hole) and slot 1 (above).
        slot: 0,
        // No flags. KVM_MEM_READONLY would make this ROM; we want normal RAM.
        flags: 0,
        // Guest physical address where this region starts.
        guest_phys_addr: region.start_addr().raw_value(),
        // Size in bytes.
        memory_size: region.len(),
        // Host virtual address of the mmap'd backing memory.
        // This is the pointer KVM will use to resolve guest physical addresses.
        userspace_addr: region.as_ptr() as u64,
    };

    // SAFETY: The memory region is valid (mmap succeeded), properly aligned,
    // and will outlive the VM because GuestMemoryMmap is owned by the Vmm
    // struct alongside the VmFd.
    unsafe { vm.set_user_memory_region(mem_region) }
        .context("KVM_SET_USER_MEMORY_REGION failed")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MMIO_WINDOW_BASE, build, register};
    use kvm_ioctls::Kvm;
    use vm_memory::{GuestMemory, GuestMemoryRegion};

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn build_allocates_one_region_of_requested_size() {
        let mem = build(4).unwrap();
        let region = mem.iter().next().unwrap();
        assert_eq!(region.len(), 4 * MIB);
        assert_eq!(region.start_addr().0, 0);
    }

    #[test]
    fn build_rejects_a_size_that_overflows_bytes() {
        // size_mib * 1 MiB overflows u64, so checked_mul yields an error.
        let too_big = u64::MAX / MIB + 2;
        assert!(build(too_big).is_err());
    }

    #[test]
    fn build_rejects_memory_that_would_reach_the_device_registers() {
        let limit_mib = MMIO_WINDOW_BASE / MIB;
        assert_eq!(limit_mib, 3328);
        let error = build(limit_mib + 1).unwrap_err().to_string();
        assert!(error.contains("limited to 3328 MiB"), "{error}");
        assert!(error.contains("3329 MiB was asked for"), "{error}");
        // 4 GiB would also cover the TSS pages near the top of the 32-bit
        // address space.
        assert!(build(4096).is_err());
    }

    #[test]
    fn build_allows_memory_up_to_the_device_registers() {
        // Anonymous memory costs nothing until it is touched, so this is
        // cheap to allocate.
        let limit_mib = MMIO_WINDOW_BASE / MIB;
        let mem = build(limit_mib).unwrap();
        assert_eq!(mem.iter().next().unwrap().len(), MMIO_WINDOW_BASE);
    }

    #[test]
    fn register_succeeds_for_a_valid_region() {
        // Needs /dev/kvm; skip cleanly where it is unavailable (e.g. CI without
        // KVM, or a user not in the `kvm` group). Run under sudo to exercise it.
        let Ok(kvm) = Kvm::new() else {
            eprintln!("skipping register test: /dev/kvm not accessible");
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let mem = build(8).unwrap();
        register(&vm, &mem).unwrap();
    }
}
