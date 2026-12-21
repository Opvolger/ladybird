/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The stubs of targets the JIT has no code generator for. The engine never enters compiled code there, so only the
//! interface the runtime is written against exists.

/// The value a runtime call returns to the adapter to resume compiled code (see `stubs.rs`).
pub const ADAPTER_RESUME: u64 = u64::MAX;

/// What the entry trampoline calls compiled code with, and what it returns. Laid out as on AArch64.
#[repr(C)]
#[derive(Debug, Default)]
pub struct NativeCall {
    pub entry: u64,
    pub header: u64,
    pub instance: u64,
    pub memory_base: u64,
    pub gprs: [u64; 8],
    pub xmms: [[u64; 2]; 8],
    pub image: u64,
    pub image_slots: u64,
    pub result_pointer_slot: u64,
    pub result_area_slot: u64,
    pub result_gprs: [u64; 2],
    pub result_xmms: [[u64; 2]; 2],
    pub saved_sp: u64,
}

// NB: The JIT is off on these targets (see `options()` in the engine's jit.rs), so its stubs are never made, and these
//     give no code.

pub fn trap_exit(_handler: u64) -> Vec<u8> {
    Vec::new()
}

pub fn entry_trampoline() -> (Vec<u8>, usize) {
    (Vec::new(), 0)
}

pub fn runtime_adapter(_function: u64, _runtime: &crate::RuntimeInfo) -> Vec<u8> {
    Vec::new()
}
