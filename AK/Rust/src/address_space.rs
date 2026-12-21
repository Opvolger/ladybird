/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! How much address space a process has, for the reservations that are sized by it.
//!
//! RISC-V processors that translate 39-bit virtual addresses only (Sv39) leave user space 256 GiB, a 64th of what the
//! 48-bit address spaces of x86-64 and AArch64 leave it. Reservations that are sized for those, such as the
//! primitive storage cage or the work zones of every thread, do not fit next to each other there.
//! `address_space_is_small()` in Libraries/LibGC/PrimitiveStorage.cpp answers the same question for C++, the same way.

/// Whether user space has fewer than 48 bits of address space.
#[cfg(all(target_arch = "riscv64", target_os = "linux", not(miri)))]
pub fn address_space_is_small() -> bool {
    use std::sync::OnceLock;

    static IS_SMALL: OnceLock<bool> = OnceLock::new();
    *IS_SMALL.get_or_init(|| {
        // NB: Linux on RISC-V maps memory that nobody asked for at a particular address below 2^47 when the processor
        //     translates 48 bits or more (Sv48, Sv57), and below 2^38 when it translates 39 (see "Virtual Memory Layout
        //     on RISC-V Linux" in the kernel's documentation). New mappings go top down, so a fresh one is near the top.
        // SAFETY: A new inaccessible mapping at an address of the system's choosing has no preconditions.
        let mapping = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                4096,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if mapping == libc::MAP_FAILED {
            return true;
        }
        let is_small = mapping.addr() < (1 << 38);
        // SAFETY: The range is the mapping made above, which nothing else knows of.
        unsafe { libc::munmap(mapping, 4096) };
        is_small
    })
}

/// Whether user space has fewer than 48 bits of address space.
#[cfg(not(all(target_arch = "riscv64", target_os = "linux", not(miri))))]
pub const fn address_space_is_small() -> bool {
    false
}
