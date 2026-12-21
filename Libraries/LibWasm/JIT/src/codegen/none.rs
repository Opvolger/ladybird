/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The code generation of targets the JIT has no lowering for: every compile fails, and the engine keeps running
//! functions in its interpreter (or traps, where it has none).

use crate::ir::Func;
use crate::regalloc::Allocation;
use crate::RuntimeInfo;

pub struct Generated {
    pub code: Vec<u8>,
    pub frame_size: u32,
    /// The offsets of the return addresses of calls that check for an exception once they return.
    pub exception_sites: Vec<u32>,
}

pub fn generate(
    _func: &Func,
    _allocation: &Allocation,
    _runtime: &RuntimeInfo,
    _stack_limit: u64,
    _options: &crate::Options,
    _memory: &mut crate::CodeMemory,
) -> Result<Generated, crate::CompileFailure> {
    Err(crate::CompileFailure::CodeGeneration)
}
