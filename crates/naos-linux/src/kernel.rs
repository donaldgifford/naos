// kernel.rs
//
// Kernel loading: parse a vmlinux ELF binary and copy its segments
// into guest memory. Returns the entry point address (where RIP should
// point when the vCPU starts).
//
// This module is deliberately minimal — linux-loader does the heavy lifting.
// We wrap it to provide naos-specific error context and to isolate the
// linux-loader API surface so the rest of the VMM doesn't depend on it.

use std::fs::{self, File};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use linux_loader::loader::KernelLoader;
use linux_loader::loader::elf::Elf as ElfLoader;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// Where the kernel was loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadedKernel {
    /// The ELF entry point: the guest physical address RIP starts at.
    pub entry: GuestAddress,
    /// The first guest physical address after the loaded image.
    pub end: u64,
}

/// Where an initramfs was loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Initramfs {
    /// Guest physical address of the first byte.
    pub addr: u64,
    /// Size in bytes.
    pub size: u64,
}

/// Load a vmlinux ELF binary into guest memory.
///
/// Parses the ELF program headers, copies each `PT_LOAD` segment into guest
/// memory at the physical addresses specified in the headers, and returns
/// the kernel's entry point address (the ELF `e_entry` field).
///
/// The kernel is loaded wherever the ELF says — we do not choose the
/// address. A typical tinyconfig vmlinux loads at 0x1000000 (16 MiB),
/// but this is determined by the kernel's linker script, not by us.
pub fn load(guest_mem: &GuestMemoryMmap, kernel_path: &Path) -> Result<LoadedKernel> {
    let mut kernel_file = File::open(kernel_path)
        .with_context(|| format!("Failed to open kernel file {}", kernel_path.display()))?;

    // ElfLoader::load arguments:
    //   guest_mem     — where to copy segments into
    //   kernel_start  — None means "use the addresses from the ELF headers"
    //                   (Some would override, but we want the ELF's own layout)
    //   kernel_image  — the file to read from
    //   himem_start   — None means "no high-memory constraint"
    //                   (used for bzImage; irrelevant for raw ELF)
    let loader_result = ElfLoader::load(guest_mem, None, &mut kernel_file, None)
        .context("Failed to load vmlinux ELF")?;

    // loader_result.kernel_load is the ELF entry point (e_entry).
    // This is the guest physical address where we point RIP.
    Ok(LoadedKernel {
        entry: loader_result.kernel_load,
        end: loader_result.kernel_end,
    })
}

/// Guest page size. The kernel expects the initramfs to start on a page.
const PAGE_SIZE: u64 = 4096;

/// Load an initramfs image into guest memory and return where it went.
///
/// The image is copied as it is: the kernel recognizes a cpio archive, plain
/// or compressed, and unpacks it itself. `kernel_end` is the address
/// [`load`] returned, and `mem_size` is the size of guest RAM in bytes.
pub fn load_initramfs(
    guest_mem: &GuestMemoryMmap,
    path: &Path,
    kernel_end: u64,
    mem_size: u64,
) -> Result<Initramfs> {
    let image = fs::read(path).context("Failed to read initramfs file")?;
    let size = image.len() as u64;
    let addr = initramfs_addr(mem_size, kernel_end, size)?;
    guest_mem
        .write_slice(&image, GuestAddress(addr))
        .context("Failed to write the initramfs to guest memory")?;
    Ok(Initramfs { addr, size })
}

/// Choose the guest physical address for an initramfs of `size` bytes.
///
/// It goes at the top of guest RAM, rounded down to a page boundary: as far
/// from the kernel image as possible. The loaded ELF ends at `kernel_end`, but
/// the kernel then grows upward from there while it boots (its early page
/// tables and allocations), so "does not overlap the file" would be too weak a
/// test. Fail if the image would start below the first page boundary at or
/// after `kernel_end`.
fn initramfs_addr(mem_size: u64, kernel_end: u64, size: u64) -> Result<u64> {
    ensure!(size > 0, "The initramfs file is empty");
    let addr = mem_size.checked_sub(size).with_context(|| {
        format!("The initramfs ({size} bytes) is larger than guest RAM ({mem_size} bytes)")
    })? & !(PAGE_SIZE - 1);
    let lowest = kernel_end.next_multiple_of(PAGE_SIZE);
    ensure!(
        addr >= lowest,
        "The initramfs ({size} bytes) does not fit in guest RAM above the kernel, \
         which ends at {kernel_end:#x}; give the guest more memory with --mem"
    );
    Ok(addr)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{initramfs_addr, load, load_initramfs};
    use std::path::PathBuf;
    use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryMmap};

    const ELF_HEADER_LEN: u64 = 64;
    const PROGRAM_HEADER_LEN: u64 = 56;

    fn guest_mem() -> GuestMemoryMmap {
        GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 32 * 1024 * 1024)]).unwrap()
    }

    /// A unique temp path per process+test so parallel tests never collide.
    fn temp_path(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("naos_{}_{}.bin", tag, std::process::id()));
        path
    }

    /// Build the smallest valid `x86_64` ELF the loader will accept: an ELF64
    /// header plus a single `PT_LOAD` segment of NOPs at `entry`.
    fn minimal_elf64(entry: u64) -> Vec<u8> {
        elf64_running(entry, &[])
    }

    /// The same, with `code` at the entry point and NOPs after it: a
    /// "kernel" of up to sixteen bytes, for tests that need a guest that
    /// does one small thing.
    pub(crate) fn elf64_running(entry: u64, code: &[u8]) -> Vec<u8> {
        let mut segment = [0x90_u8; 16]; // NOPs
        segment[..code.len()].copy_from_slice(code);
        let p_offset = ELF_HEADER_LEN + PROGRAM_HEADER_LEN;

        let mut elf = Vec::new();
        // e_ident: magic, ELFCLASS64, little-endian, version, System V ABI.
        elf.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
        elf.extend_from_slice(&[0; 8]); // ABI version + padding (16 bytes total)
        elf.extend_from_slice(&2_u16.to_le_bytes()); // e_type = ET_EXEC
        elf.extend_from_slice(&62_u16.to_le_bytes()); // e_machine = EM_X86_64
        elf.extend_from_slice(&1_u32.to_le_bytes()); // e_version
        elf.extend_from_slice(&entry.to_le_bytes()); // e_entry
        elf.extend_from_slice(&ELF_HEADER_LEN.to_le_bytes()); // e_phoff
        elf.extend_from_slice(&0_u64.to_le_bytes()); // e_shoff
        elf.extend_from_slice(&0_u32.to_le_bytes()); // e_flags
        elf.extend_from_slice(&64_u16.to_le_bytes()); // e_ehsize
        elf.extend_from_slice(&56_u16.to_le_bytes()); // e_phentsize
        elf.extend_from_slice(&1_u16.to_le_bytes()); // e_phnum
        elf.extend_from_slice(&0_u16.to_le_bytes()); // e_shentsize
        elf.extend_from_slice(&0_u16.to_le_bytes()); // e_shnum
        elf.extend_from_slice(&0_u16.to_le_bytes()); // e_shstrndx
        assert_eq!(elf.len() as u64, ELF_HEADER_LEN);

        // One PT_LOAD program header.
        elf.extend_from_slice(&1_u32.to_le_bytes()); // p_type = PT_LOAD
        elf.extend_from_slice(&5_u32.to_le_bytes()); // p_flags = R+X
        elf.extend_from_slice(&p_offset.to_le_bytes()); // p_offset
        elf.extend_from_slice(&entry.to_le_bytes()); // p_vaddr
        elf.extend_from_slice(&entry.to_le_bytes()); // p_paddr
        elf.extend_from_slice(&16_u64.to_le_bytes()); // p_filesz
        elf.extend_from_slice(&16_u64.to_le_bytes()); // p_memsz
        elf.extend_from_slice(&0x1000_u64.to_le_bytes()); // p_align
        assert_eq!(elf.len() as u64, p_offset);

        elf.extend_from_slice(&segment);
        elf
    }

    #[test]
    fn load_fails_on_missing_file() {
        let err = load(&guest_mem(), &PathBuf::from("/nonexistent/naos/vmlinux")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to open kernel file /nonexistent/naos/vmlinux"
        );
    }

    #[test]
    fn load_fails_on_a_non_elf_file() {
        let path = temp_path("not_elf");
        std::fs::write(&path, b"definitely not an ELF binary").unwrap();
        let result = load(&guest_mem(), &path);
        let _ = std::fs::remove_file(&path);
        assert!(result.is_err());
    }

    #[test]
    fn load_returns_entry_address_of_a_valid_elf() {
        let entry = 0x10_0000;
        let path = temp_path("minimal_elf");
        std::fs::write(&path, minimal_elf64(entry)).unwrap();
        let result = load(&guest_mem(), &path);
        let _ = std::fs::remove_file(&path);
        let kernel = result.unwrap();
        assert_eq!(kernel.entry.raw_value(), entry);
        // The 16-byte segment is loaded at the entry address.
        assert_eq!(kernel.end, entry + 16);
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn initramfs_goes_at_the_top_of_ram_on_a_page_boundary() {
        // Exactly one page: it occupies the last page.
        assert_eq!(
            initramfs_addr(256 * MIB, 20 * MIB, 4096).unwrap(),
            256 * MIB - 4096
        );
        // One byte still takes a whole page, and one byte more than a page
        // takes two.
        assert_eq!(
            initramfs_addr(256 * MIB, 20 * MIB, 1).unwrap(),
            256 * MIB - 4096
        );
        assert_eq!(
            initramfs_addr(256 * MIB, 20 * MIB, 4097).unwrap(),
            256 * MIB - 8192
        );
    }

    #[test]
    fn initramfs_may_start_right_after_the_kernel_but_not_inside_it() {
        // Kernel ends mid-page at 16 MiB + 1; the first usable page is the next.
        let kernel_end = 16 * MIB + 1;
        let mem_size = 32 * MIB;
        let room = mem_size - (16 * MIB + 4096);
        assert_eq!(
            initramfs_addr(mem_size, kernel_end, room).unwrap(),
            16 * MIB + 4096
        );
        let err = initramfs_addr(mem_size, kernel_end, room + 1).unwrap_err();
        assert!(err.to_string().contains("does not fit"), "{err}");
    }

    #[test]
    fn initramfs_larger_than_ram_is_rejected() {
        let err = initramfs_addr(32 * MIB, 16 * MIB, 32 * MIB + 1).unwrap_err();
        assert!(err.to_string().contains("larger than guest RAM"), "{err}");
    }

    #[test]
    fn empty_initramfs_is_rejected() {
        let err = initramfs_addr(32 * MIB, 16 * MIB, 0).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[test]
    fn load_initramfs_copies_the_image_into_guest_memory() {
        let path = temp_path("initramfs");
        let image: Vec<u8> = (0..5000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &image).unwrap();
        let mem = guest_mem(); // 32 MiB
        let result = load_initramfs(&mem, &path, 16 * MIB, 32 * MIB);
        let _ = std::fs::remove_file(&path);

        let initramfs = result.unwrap();
        assert_eq!(initramfs.size, 5000);
        assert_eq!(initramfs.addr, 32 * MIB - 8192);
        let mut copied = vec![0_u8; image.len()];
        mem.read_slice(&mut copied, GuestAddress(initramfs.addr))
            .unwrap();
        assert_eq!(copied, image);
    }

    #[test]
    fn load_initramfs_fails_on_missing_file() {
        let err = load_initramfs(
            &guest_mem(),
            &PathBuf::from("/nonexistent/naos/initramfs"),
            16 * MIB,
            32 * MIB,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Failed to read initramfs file"));
    }
}
