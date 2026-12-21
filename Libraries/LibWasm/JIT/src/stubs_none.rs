/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The stubs of targets the JIT has no code generator for. The engine never enters compiled code there, so only the
//! interface the runtime is written against exists.

/// The value a runtime call returns to the adapter to resume compiled code (see `stubs.rs`).
pub const ADAPTER_RESUME: u64 = u64::MAX;
