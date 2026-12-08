/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! RISC-V expansions of the numeric, vector, and atomic operations that only the WebAssembly profile uses.
//!
//! RV64GC has no vector registers, so a v128 value that the allocator assigns to a floating-point register lives in
//! that register's 16-byte slot of the vector file instead (see `super::super::vector_slot`), which the entry point
//! keeps in its frame and `s6` points at. Vector operations work on those slots lane by lane, with t5, t6 and `ra` as
//! integer scratch and ft8 to ft11 as floating-point scratch. Like the AArch64 expansions, they reproduce the results of
//! the x86-64 instructions the operations are specified by (see `VectorOperation`), including how they treat NaNs,
//! out-of-range conversions, and shift counts.

use super::AT;
use crate::CompileError;
use crate::intrinsic::{
    AtomicOperation, AtomicOperationKind, NumericOperation, OrderedFloatComparison, VectorOperation,
};
use crate::low_ir::Label;
use crate::target::finalize_support::{AllocatedOperands, Emit, machine_address};
use crate::target::ir::{AllocatedOperand, MachineInstruction, MachineMemoryAddress, MachineOpcode, MachineOperand};
use crate::target::registers::PhysicalRegister;
use crate::target::registers::riscv64::{
    A0, A1, A2, A3, A4, A5, A6, A7, FT8, FT9, FT10, FT11, S6, T0, T1, T2, T3, T4, T5, T6, ZERO,
};

use super::super::{Opcode, VECTOR_SCRATCH_SLOTS, vector_slot};

/// The base of the vector file.
const VECTOR_FILE: PhysicalRegister = S6;

fn asm(emit: &mut Emit<'_>, template: &'static str, operands: Vec<MachineOperand>) {
    emit.output.push(MachineInstruction {
        opcode: MachineOpcode::Riscv64(Opcode::Asm(template)),
        operands,
    });
}

fn r(register: PhysicalRegister) -> MachineOperand {
    MachineOperand::PhysicalRegister(register)
}

fn i(value: i64) -> MachineOperand {
    MachineOperand::Immediate(value)
}

fn line(emit: &mut Emit<'_>, template: &'static str) {
    asm(emit, template, vec![]);
}

fn li(emit: &mut Emit<'_>, destination: PhysicalRegister, value: i64) {
    asm(emit, "li {}, {}", vec![r(destination), i(value)]);
}

fn mv(emit: &mut Emit<'_>, destination: PhysicalRegister, source: PhysicalRegister) {
    if destination != source {
        asm(emit, "mv {}, {}", vec![r(destination), r(source)]);
    }
}

fn zero_extend_32(emit: &mut Emit<'_>, register: PhysicalRegister) {
    asm(emit, "slli {}, {}, 32", vec![r(register), r(register)]);
    asm(emit, "srli {}, {}, 32", vec![r(register), r(register)]);
}

fn slot(emit: &Emit<'_>, register: PhysicalRegister) -> Result<i64, CompileError> {
    match vector_slot(register) {
        Some(offset) => Ok(offset),
        None => emit.error(format!("{register} cannot hold a vector on RISC-V")),
    }
}

// Lanes of the vector file.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    I8,
    I16,
    I32,
    I64,
}

impl Lane {
    fn bytes(self) -> i64 {
        match self {
            Self::I8 => 1,
            Self::I16 => 2,
            Self::I32 => 4,
            Self::I64 => 8,
        }
    }

    fn count(self) -> i64 {
        16 / self.bytes()
    }

    fn bits(self) -> i64 {
        self.bytes() * 8
    }
}

fn load_lane(emit: &mut Emit<'_>, destination: PhysicalRegister, lane: Lane, signed: bool, offset: i64) {
    let template = match (lane, signed) {
        (Lane::I8, false) => "lbu {}, {}({})",
        (Lane::I8, true) => "lb {}, {}({})",
        (Lane::I16, false) => "lhu {}, {}({})",
        (Lane::I16, true) => "lh {}, {}({})",
        (Lane::I32, false) => "lwu {}, {}({})",
        (Lane::I32, true) => "lw {}, {}({})",
        (Lane::I64, _) => "ld {}, {}({})",
    };
    asm(emit, template, vec![r(destination), i(offset), r(VECTOR_FILE)]);
}

fn store_lane(emit: &mut Emit<'_>, source: PhysicalRegister, lane: Lane, offset: i64) {
    let template = match lane {
        Lane::I8 => "sb {}, {}({})",
        Lane::I16 => "sh {}, {}({})",
        Lane::I32 => "sw {}, {}({})",
        Lane::I64 => "sd {}, {}({})",
    };
    asm(emit, template, vec![r(source), i(offset), r(VECTOR_FILE)]);
}

fn load_float(emit: &mut Emit<'_>, destination: PhysicalRegister, double: bool, offset: i64) {
    let template = if double { "fld {}, {}({})" } else { "flw {}, {}({})" };
    asm(emit, template, vec![r(destination), i(offset), r(VECTOR_FILE)]);
}

fn store_float(emit: &mut Emit<'_>, source: PhysicalRegister, double: bool, offset: i64) {
    let template = if double { "fsd {}, {}({})" } else { "fsw {}, {}({})" };
    asm(emit, template, vec![r(source), i(offset), r(VECTOR_FILE)]);
}

fn copy_slot(emit: &mut Emit<'_>, destination: i64, source: i64) {
    if destination == source {
        return;
    }
    load_lane(emit, T5, Lane::I64, false, source);
    load_lane(emit, T6, Lane::I64, false, source + 8);
    store_lane(emit, T5, Lane::I64, destination);
    store_lane(emit, T6, Lane::I64, destination + 8);
}

/// Copy a vector between two floating-point registers, as `MoveVector` does.
pub(crate) fn move_vector(out: &mut String, destination: PhysicalRegister, source: PhysicalRegister) {
    use std::fmt::Write;
    let (Some(destination), Some(source)) = (vector_slot(destination), vector_slot(source)) else {
        panic!("RISC-V vector move between registers without vector slots");
    };
    if destination == source {
        return;
    }
    let _ = writeln!(out, "    ld t5, {source}(s6)");
    let _ = writeln!(out, "    ld t6, {}(s6)", source + 8);
    let _ = writeln!(out, "    sd t5, {destination}(s6)");
    let _ = writeln!(out, "    sd t6, {}(s6)", destination + 8);
}

/// Clamp the signed value in t5 to `[low, high]`, through `ra`.
fn clamp_signed(emit: &mut Emit<'_>, low: i64, high: i64) {
    li(emit, AT, high);
    asm(emit, "ble {}, {}, 1f", vec![r(T5), r(AT)]);
    mv(emit, T5, AT);
    line(emit, "1:");
    li(emit, AT, low);
    asm(emit, "bge {}, {}, 1f", vec![r(T5), r(AT)]);
    mv(emit, T5, AT);
    line(emit, "1:");
}

// Vector memory accesses.

/// Reduce `address` to a base and a displacement that also reaches its last eight bytes.
fn vector_address(
    emit: &mut Emit<'_>,
    address: MachineMemoryAddress,
    scratch: PhysicalRegister,
) -> (PhysicalRegister, i64) {
    let address = super::resolve_address(emit, address, scratch);
    let displacement = address.displacement.unwrap_or(0);
    if displacement + 8 <= 2047 {
        return (address.base, displacement);
    }
    super::add_immediate(emit, scratch, address.base, displacement);
    (scratch, 0)
}

pub(crate) fn vector_load(
    emit: &mut Emit<'_>,
    destination: PhysicalRegister,
    address: MachineMemoryAddress,
    scratch: PhysicalRegister,
) -> Result<(), CompileError> {
    let slot = slot(emit, destination)?;
    let (base, displacement) = vector_address(emit, address, scratch);
    asm(emit, "ld {}, {}({})", vec![r(T5), i(displacement), r(base)]);
    asm(emit, "ld {}, {}({})", vec![r(T6), i(displacement + 8), r(base)]);
    store_lane(emit, T5, Lane::I64, slot);
    store_lane(emit, T6, Lane::I64, slot + 8);
    Ok(())
}

pub(crate) fn vector_store(
    emit: &mut Emit<'_>,
    address: MachineMemoryAddress,
    source: PhysicalRegister,
    scratch: PhysicalRegister,
) -> Result<(), CompileError> {
    let slot = slot(emit, source)?;
    let (base, displacement) = vector_address(emit, address, scratch);
    load_lane(emit, T5, Lane::I64, false, slot);
    load_lane(emit, T6, Lane::I64, false, slot + 8);
    asm(emit, "sd {}, {}({})", vec![r(T5), i(displacement), r(base)]);
    asm(emit, "sd {}, {}({})", vec![r(T6), i(displacement + 8), r(base)]);
    Ok(())
}

// Control.

pub(crate) fn branch_ordered_float(
    emit: &mut Emit<'_>,
    lhs: PhysicalRegister,
    rhs: PhysicalRegister,
    comparison: OrderedFloatComparison,
    target: &Label,
) {
    // The comparisons give 0 for unordered operands, so only "not equal" holds for them.
    let (template, first, second, taken_if_set) = match comparison {
        OrderedFloatComparison::Equal => ("feq.d {}, {}, {}", lhs, rhs, true),
        OrderedFloatComparison::NotEqual => ("feq.d {}, {}, {}", lhs, rhs, false),
        OrderedFloatComparison::Less => ("flt.d {}, {}, {}", lhs, rhs, true),
        OrderedFloatComparison::LessOrEqual => ("fle.d {}, {}, {}", lhs, rhs, true),
        OrderedFloatComparison::Greater => ("flt.d {}, {}, {}", rhs, lhs, true),
        OrderedFloatComparison::GreaterOrEqual => ("fle.d {}, {}, {}", rhs, lhs, true),
    };
    asm(emit, template, vec![r(T5), r(first), r(second)]);
    let branch = if taken_if_set { "bnez {}, {}" } else { "beqz {}, {}" };
    asm(emit, branch, vec![r(T5), MachineOperand::Label(target.clone())]);
}

pub(crate) fn dispatch_secondary(emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
    let prefix = operands.immediate(0);
    let index = operands.physical_register(1);
    let template = match prefix {
        0xfb => "lla {}, asm_dispatch_table_fb",
        0xfc => "lla {}, asm_dispatch_table_fc",
        0xfd => "lla {}, asm_dispatch_table_fd",
        0xfe => "lla {}, asm_dispatch_table_fe",
        0xff => "lla {}, asm_dispatch_table_ff",
        _ => return emit.error("secondary dispatch tables only exist for the 0xfb to 0xff prefixes"),
    };
    asm(emit, template, vec![r(T5)]);
    asm(emit, "slli {}, {}, 3", vec![r(T6), r(index)]);
    asm(emit, "add {}, {}, {}", vec![r(T5), r(T5), r(T6)]);
    asm(emit, "ld {}, 0({})", vec![r(T6), r(T5)]);
    asm(emit, "jr {}", vec![r(T6)]);
    Ok(())
}

// Numeric operations.

/// The number of leading zeros of the 64-bit value in t5, which may be zero, into `destination`.
fn count_leading_zeros(emit: &mut Emit<'_>, destination: PhysicalRegister) {
    li(emit, destination, 64);
    asm(emit, "beqz {}, 2f", vec![r(T5)]);
    li(emit, destination, 0);
    for bits in [32, 16, 8, 4, 2, 1] {
        asm(emit, "srli {}, {}, {}", vec![r(T6), r(T5), i(64 - bits)]);
        asm(emit, "bnez {}, 1f", vec![r(T6)]);
        asm(emit, "addi {}, {}, {}", vec![r(destination), r(destination), i(bits)]);
        if bits != 1 {
            asm(emit, "slli {}, {}, {}", vec![r(T5), r(T5), i(bits)]);
        }
        line(emit, "1:");
    }
    line(emit, "2:");
}

/// The number of trailing zeros of the nonzero 64-bit value in t5 into `destination`.
fn count_trailing_zeros(emit: &mut Emit<'_>, destination: PhysicalRegister) {
    li(emit, destination, 0);
    for bits in [32, 16, 8, 4, 2, 1] {
        asm(emit, "slli {}, {}, {}", vec![r(T6), r(T5), i(64 - bits)]);
        asm(emit, "bnez {}, 1f", vec![r(T6)]);
        asm(emit, "addi {}, {}, {}", vec![r(destination), r(destination), i(bits)]);
        if bits != 1 {
            asm(emit, "srli {}, {}, {}", vec![r(T5), r(T5), i(bits)]);
        }
        line(emit, "1:");
    }
}

/// The number of set bits of the 64-bit value in t5 into `destination`.
fn population_count(emit: &mut Emit<'_>, destination: PhysicalRegister) {
    asm(emit, "srli {}, {}, 1", vec![r(T6), r(T5)]);
    li(emit, AT, 0x5555_5555_5555_5555);
    asm(emit, "and {}, {}, {}", vec![r(T6), r(T6), r(AT)]);
    asm(emit, "sub {}, {}, {}", vec![r(T5), r(T5), r(T6)]);
    li(emit, AT, 0x3333_3333_3333_3333);
    asm(emit, "srli {}, {}, 2", vec![r(T6), r(T5)]);
    asm(emit, "and {}, {}, {}", vec![r(T6), r(T6), r(AT)]);
    asm(emit, "and {}, {}, {}", vec![r(T5), r(T5), r(AT)]);
    asm(emit, "add {}, {}, {}", vec![r(T5), r(T5), r(T6)]);
    asm(emit, "srli {}, {}, 4", vec![r(T6), r(T5)]);
    asm(emit, "add {}, {}, {}", vec![r(T5), r(T5), r(T6)]);
    li(emit, AT, 0x0f0f_0f0f_0f0f_0f0f);
    asm(emit, "and {}, {}, {}", vec![r(T5), r(T5), r(AT)]);
    li(emit, AT, 0x0101_0101_0101_0101);
    asm(emit, "mul {}, {}, {}", vec![r(T5), r(T5), r(AT)]);
    asm(emit, "srli {}, {}, 56", vec![r(destination), r(T5)]);
}

#[derive(Clone, Copy)]
enum Rounding {
    ToZero,
    ToNearest,
    Up,
    Down,
}

/// Round the float in `source` to an integral value in `destination`, through t5, ft10 and ft11. Values of at least
/// 2^23 (or 2^52) are integral already; NaNs become the canonical NaN.
fn round_float(
    emit: &mut Emit<'_>,
    double: bool,
    rounding: Rounding,
    destination: PhysicalRegister,
    source: PhysicalRegister,
) {
    let (to_integer, from_integer) = match (double, rounding) {
        (true, Rounding::ToZero) => ("fcvt.l.d {}, {}, rtz", "fcvt.d.l {}, {}, rtz"),
        (true, Rounding::ToNearest) => ("fcvt.l.d {}, {}, rne", "fcvt.d.l {}, {}, rne"),
        (true, Rounding::Up) => ("fcvt.l.d {}, {}, rup", "fcvt.d.l {}, {}, rup"),
        (true, Rounding::Down) => ("fcvt.l.d {}, {}, rdn", "fcvt.d.l {}, {}, rdn"),
        (false, Rounding::ToZero) => ("fcvt.w.s {}, {}, rtz", "fcvt.s.w {}, {}, rtz"),
        (false, Rounding::ToNearest) => ("fcvt.w.s {}, {}, rne", "fcvt.s.w {}, {}, rne"),
        (false, Rounding::Up) => ("fcvt.w.s {}, {}, rup", "fcvt.s.w {}, {}, rup"),
        (false, Rounding::Down) => ("fcvt.w.s {}, {}, rdn", "fcvt.s.w {}, {}, rdn"),
    };
    if double {
        asm(emit, "fabs.d {}, {}", vec![r(FT11), r(source)]);
        li(emit, T5, 0x4330_0000_0000_0000);
        asm(emit, "fmv.d.x {}, {}", vec![r(FT10), r(T5)]);
        asm(emit, "flt.d {}, {}, {}", vec![r(T5), r(FT11), r(FT10)]);
    } else {
        asm(emit, "fabs.s {}, {}", vec![r(FT11), r(source)]);
        li(emit, T5, 0x4b00_0000);
        asm(emit, "fmv.w.x {}, {}", vec![r(FT10), r(T5)]);
        asm(emit, "flt.s {}, {}, {}", vec![r(T5), r(FT11), r(FT10)]);
    }
    asm(emit, "beqz {}, 1f", vec![r(T5)]);
    asm(emit, to_integer, vec![r(T5), r(source)]);
    asm(emit, from_integer, vec![r(FT11), r(T5)]);
    // Keep the sign of results that round to zero.
    let (sign, minimum) = if double {
        ("fsgnj.d {}, {}, {}", "fmin.d {}, {}, {}")
    } else {
        ("fsgnj.s {}, {}, {}", "fmin.s {}, {}, {}")
    };
    asm(emit, sign, vec![r(destination), r(FT11), r(source)]);
    line(emit, "j 2f");
    line(emit, "1:");
    asm(emit, minimum, vec![r(destination), r(source), r(source)]);
    line(emit, "2:");
}

pub(crate) fn finalize_numeric(
    emit: &mut Emit<'_>,
    operation: NumericOperation,
    operands: &[AllocatedOperand],
) -> Result<(), CompileError> {
    use NumericOperation::*;
    match operation {
        DivideSigned32 | DivideUnsigned32 | RemainderSigned32 | RemainderUnsigned32 | DivideSigned64
        | DivideUnsigned64 | RemainderSigned64 | RemainderUnsigned64 => {
            let [destination, dividend, divisor] = operands.physical_registers();
            let template = match operation {
                DivideSigned32 => "divw {}, {}, {}",
                DivideUnsigned32 => "divuw {}, {}, {}",
                RemainderSigned32 => "remw {}, {}, {}",
                RemainderUnsigned32 => "remuw {}, {}, {}",
                DivideSigned64 => "div {}, {}, {}",
                DivideUnsigned64 => "divu {}, {}, {}",
                RemainderSigned64 => "rem {}, {}, {}",
                _ => "remu {}, {}, {}",
            };
            asm(emit, template, vec![r(destination), r(dividend), r(divisor)]);
            if matches!(
                operation,
                DivideSigned32 | DivideUnsigned32 | RemainderSigned32 | RemainderUnsigned32
            ) {
                zero_extend_32(emit, destination);
            }
        }
        CountLeadingZeros32 | CountLeadingZeros64 => {
            let [destination, source] = operands.physical_registers();
            mv(emit, T5, source);
            count_leading_zeros(emit, destination);
            if operation == CountLeadingZeros32 {
                // The operand is zero-extended, so it has 32 more leading zeros as a 64-bit value.
                asm(emit, "addi {}, {}, -32", vec![r(destination), r(destination)]);
            }
        }
        CountTrailingZeros32 | CountTrailingZeros64 => {
            let [destination, source] = operands.physical_registers();
            if operation == CountTrailingZeros32 {
                // Bit 32 stops the count at 32 for a zero operand.
                li(emit, AT, 1);
                asm(emit, "slli {}, {}, 32", vec![r(AT), r(AT)]);
                asm(emit, "or {}, {}, {}", vec![r(T5), r(source), r(AT)]);
                count_trailing_zeros(emit, destination);
            } else {
                // The source is in t5 before the destination is written, so they may be the same register.
                mv(emit, T5, source);
                li(emit, destination, 64);
                asm(emit, "beqz {}, 2f", vec![r(T5)]);
                count_trailing_zeros(emit, destination);
                line(emit, "2:");
            }
        }
        PopulationCount32 | PopulationCount64 => {
            let [destination, source] = operands.physical_registers();
            mv(emit, T5, source);
            population_count(emit, destination);
        }
        RotateLeft32 | RotateRight32 | RotateLeft64 | RotateRight64 => {
            let [destination, count] = operands.physical_registers();
            let (first, second) = match operation {
                RotateLeft32 => ("sllw {}, {}, {}", "srlw {}, {}, {}"),
                RotateRight32 => ("srlw {}, {}, {}", "sllw {}, {}, {}"),
                RotateLeft64 => ("sll {}, {}, {}", "srl {}, {}, {}"),
                _ => ("srl {}, {}, {}", "sll {}, {}, {}"),
            };
            asm(emit, first, vec![r(T5), r(destination), r(count)]);
            asm(emit, "neg {}, {}", vec![r(T6), r(count)]);
            asm(emit, second, vec![r(T6), r(destination), r(T6)]);
            asm(emit, "or {}, {}, {}", vec![r(destination), r(T5), r(T6)]);
            if matches!(operation, RotateLeft32 | RotateRight32) {
                zero_extend_32(emit, destination);
            }
        }
        Float64FromBits => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fmv.d.x {}, {}", vec![r(destination), r(source)]);
        }
        Float32FromBits => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fmv.w.x {}, {}", vec![r(destination), r(source)]);
        }
        Float64ToBits => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fmv.x.d {}, {}", vec![r(destination), r(source)]);
        }
        Float32ToBits => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fmv.x.w {}, {}", vec![r(destination), r(source)]);
            zero_extend_32(emit, destination);
        }
        TruncateFloat64ToSigned64 => {
            // Only in-range values reach this, so saturation never differs from x86-64's result.
            let [destination, source] = operands.physical_registers();
            asm(emit, "fcvt.l.d {}, {}, rtz", vec![r(destination), r(source)]);
        }
        ConvertSigned64ToFloat32 => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fcvt.s.l {}, {}", vec![r(destination), r(source)]);
        }
        ConvertSigned64ToFloat64 => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fcvt.d.l {}, {}", vec![r(destination), r(source)]);
        }
        RoundFloat64ToZero | RoundFloat64ToNearest | RoundFloat64Up | RoundFloat64Down => {
            let [destination, source] = operands.physical_registers();
            let rounding = match operation {
                RoundFloat64ToZero => Rounding::ToZero,
                RoundFloat64ToNearest => Rounding::ToNearest,
                RoundFloat64Up => Rounding::Up,
                _ => Rounding::Down,
            };
            round_float(emit, true, rounding, destination, source);
        }
        SquareRootFloat64 => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fsqrt.d {}, {}", vec![r(destination), r(source)]);
        }
        SquareRootFloat32 => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fsqrt.s {}, {}", vec![r(destination), r(source)]);
        }
        PromoteFloat32 => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fcvt.d.s {}, {}", vec![r(destination), r(source)]);
        }
        DemoteFloat64 => {
            let [destination, source] = operands.physical_registers();
            asm(emit, "fcvt.s.d {}, {}", vec![r(destination), r(source)]);
        }
        AddFloat32 | SubtractFloat32 | MultiplyFloat32 | DivideFloat32 => {
            let [destination, rhs] = operands.physical_registers();
            let template = match operation {
                AddFloat32 => "fadd.s {}, {}, {}",
                SubtractFloat32 => "fsub.s {}, {}, {}",
                MultiplyFloat32 => "fmul.s {}, {}, {}",
                _ => "fdiv.s {}, {}, {}",
            };
            asm(emit, template, vec![r(destination), r(destination), r(rhs)]);
        }
    }
    Ok(())
}

// Atomic operations.

const BORROWABLE: [PhysicalRegister; 13] = [A0, A1, A2, A3, A4, A5, A6, A7, T0, T1, T2, T3, T4];

/// Compute `address` into `ra` unless it is a plain base register, through t5.
fn atomic_address(emit: &mut Emit<'_>, address: &MachineMemoryAddress) -> PhysicalRegister {
    let displacement = address.displacement.unwrap_or(0);
    if address.index.is_none() && displacement == 0 {
        return address.base;
    }
    let mut base = address.base;
    if let Some(index) = address.index {
        let shift = i64::from(address.scale.unwrap_or(1).trailing_zeros());
        if shift == 0 {
            asm(emit, "add {}, {}, {}", vec![r(AT), r(base), r(index)]);
        } else {
            asm(emit, "slli {}, {}, {}", vec![r(T5), r(index), i(shift)]);
            asm(emit, "add {}, {}, {}", vec![r(AT), r(base), r(T5)]);
        }
        base = AT;
    }
    if displacement != 0 {
        if (-2048..=2047).contains(&displacement) {
            asm(emit, "addi {}, {}, {}", vec![r(AT), r(base), i(displacement)]);
        } else {
            li(emit, T5, displacement);
            asm(emit, "add {}, {}, {}", vec![r(AT), r(base), r(T5)]);
        }
    }
    AT
}

pub(crate) fn finalize_atomic(
    emit: &mut Emit<'_>,
    operation: AtomicOperation,
    operands: &[AllocatedOperand],
) -> Result<(), CompileError> {
    use crate::intrinsic::IntegerWidth;
    let width = operation.width();
    let kind = operation.kind();
    if kind == AtomicOperationKind::Fence {
        line(emit, "fence rw, rw");
        return Ok(());
    }
    let destination = operands.physical_register(0);
    let address = machine_address(operands.operand(1));
    let replacement = (kind == AtomicOperationKind::CompareExchange).then(|| operands.physical_register(2));

    if kind == AtomicOperationKind::Load {
        let base = atomic_address(emit, &address);
        let template = match width {
            IntegerWidth::U8 => "lbu {}, 0({})",
            IntegerWidth::U16 => "lhu {}, 0({})",
            IntegerWidth::U32 => "lwu {}, 0({})",
            IntegerWidth::U64 => "ld {}, 0({})",
        };
        line(emit, "fence rw, rw");
        asm(emit, template, vec![r(destination), r(base)]);
        line(emit, "fence r, rw");
        return Ok(());
    }

    if matches!(width, IntegerWidth::U32 | IntegerWidth::U64) {
        let base = atomic_address(emit, &address);
        let double = width == IntegerWidth::U64;
        match kind {
            AtomicOperationKind::Exchange | AtomicOperationKind::FetchAdd => {
                let template = match (kind, double) {
                    (AtomicOperationKind::Exchange, true) => "amoswap.d.aqrl {}, {}, ({})",
                    (AtomicOperationKind::Exchange, false) => "amoswap.w.aqrl {}, {}, ({})",
                    (_, true) => "amoadd.d.aqrl {}, {}, ({})",
                    (_, false) => "amoadd.w.aqrl {}, {}, ({})",
                };
                asm(emit, template, vec![r(destination), r(destination), r(base)]);
            }
            AtomicOperationKind::CompareExchange => {
                let replacement = replacement.expect("compare-exchange has a replacement");
                let (load, store) = if double {
                    ("lr.d.aqrl {}, ({})", "sc.d.aqrl {}, {}, ({})")
                } else {
                    ("lr.w.aqrl {}, ({})", "sc.w.aqrl {}, {}, ({})")
                };
                line(emit, "1:");
                asm(emit, load, vec![r(T5), r(base)]);
                if !double {
                    // The expected value is zero-extended, and lr.w sign-extends.
                    zero_extend_32(emit, T5);
                }
                asm(emit, "bne {}, {}, 2f", vec![r(T5), r(destination)]);
                asm(emit, store, vec![r(T6), r(replacement), r(base)]);
                asm(emit, "bnez {}, 1b", vec![r(T6)]);
                line(emit, "2:");
                mv(emit, destination, T5);
            }
            _ => unreachable!(),
        }
        if !double {
            zero_extend_32(emit, destination);
        }
        return Ok(());
    }

    // Bytes and half-words go through the aligned word that holds them, with two borrowed registers for the field's
    // shift and mask, which are saved in the vector file's scratch slots.
    let (base_register, index_register) = (address.base, address.index);
    let mut borrowed = BORROWABLE.into_iter().filter(|register| {
        *register != destination
            && Some(*register) != replacement
            && *register != base_register
            && Some(*register) != index_register
    });
    let shift = borrowed.next().expect("a register to borrow");
    let mask = borrowed.next().expect("a register to borrow");
    let save = VECTOR_SCRATCH_SLOTS[3];
    store_lane(emit, shift, Lane::I64, save);
    store_lane(emit, mask, Lane::I64, save + 8);

    let field_mask = if width == IntegerWidth::U8 { 0xff } else { 0xffff };
    let base = atomic_address(emit, &address);
    mv(emit, AT, base);
    asm(emit, "andi {}, {}, 3", vec![r(shift), r(AT)]);
    asm(emit, "slli {}, {}, 3", vec![r(shift), r(shift)]);
    li(emit, mask, field_mask);
    asm(emit, "sll {}, {}, {}", vec![r(mask), r(mask), r(shift)]);
    asm(emit, "andi {}, {}, -4", vec![r(AT), r(AT)]);
    let truncate = |emit: &mut Emit<'_>, register: PhysicalRegister| {
        let bits = 64 - if width == IntegerWidth::U8 { 8 } else { 16 };
        asm(emit, "slli {}, {}, {}", vec![r(register), r(register), i(bits)]);
        asm(emit, "srli {}, {}, {}", vec![r(register), r(register), i(bits)]);
    };
    // new = old ^ ((old ^ field) & mask) merges the field in t6 into the old word in t5.
    let merge = |emit: &mut Emit<'_>| {
        asm(emit, "xor {}, {}, {}", vec![r(T6), r(T6), r(T5)]);
        asm(emit, "and {}, {}, {}", vec![r(T6), r(T6), r(mask)]);
        asm(emit, "xor {}, {}, {}", vec![r(T6), r(T6), r(T5)]);
    };
    match kind {
        AtomicOperationKind::CompareExchange => {
            let replacement = replacement.expect("compare-exchange has a replacement");
            truncate(emit, destination);
            line(emit, "1:");
            asm(emit, "lr.w.aqrl {}, ({})", vec![r(T5), r(AT)]);
            asm(emit, "srl {}, {}, {}", vec![r(T6), r(T5), r(shift)]);
            truncate(emit, T6);
            asm(emit, "bne {}, {}, 2f", vec![r(T6), r(destination)]);
            asm(emit, "sll {}, {}, {}", vec![r(T6), r(replacement), r(shift)]);
            merge(emit);
            asm(emit, "sc.w.aqrl {}, {}, ({})", vec![r(T6), r(T6), r(AT)]);
            asm(emit, "bnez {}, 1b", vec![r(T6)]);
            line(emit, "j 3f");
            line(emit, "2:");
            mv(emit, destination, T6);
            line(emit, "3:");
        }
        AtomicOperationKind::Exchange | AtomicOperationKind::FetchAdd => {
            line(emit, "1:");
            asm(emit, "lr.w.aqrl {}, ({})", vec![r(T5), r(AT)]);
            asm(emit, "sll {}, {}, {}", vec![r(T6), r(destination), r(shift)]);
            if kind == AtomicOperationKind::FetchAdd {
                asm(emit, "add {}, {}, {}", vec![r(T6), r(T6), r(T5)]);
            }
            merge(emit);
            asm(emit, "sc.w.aqrl {}, {}, ({})", vec![r(T6), r(T6), r(AT)]);
            asm(emit, "bnez {}, 1b", vec![r(T6)]);
            asm(emit, "and {}, {}, {}", vec![r(T5), r(T5), r(mask)]);
            asm(emit, "srl {}, {}, {}", vec![r(destination), r(T5), r(shift)]);
        }
        _ => unreachable!(),
    }
    load_lane(emit, shift, Lane::I64, false, save);
    load_lane(emit, mask, Lane::I64, false, save + 8);
    Ok(())
}

// Vector operations.

pub(crate) fn finalize_vector(
    emit: &mut Emit<'_>,
    operation: VectorOperation,
    operands: &[AllocatedOperand],
) -> Result<(), CompileError> {
    use crate::intrinsic::VectorOperationKind;
    match operation.kind() {
        VectorOperationKind::FromU64Pair => {
            let [destination, low, high] = operands.physical_registers();
            let destination = slot(emit, destination)?;
            store_lane(emit, low, Lane::I64, destination);
            store_lane(emit, high, Lane::I64, destination + 8);
        }
        VectorOperationKind::Binary => {
            let [destination, rhs] = operands.physical_registers();
            let (destination, rhs) = (slot(emit, destination)?, slot(emit, rhs)?);
            vector_binary(emit, operation, destination, rhs);
        }
        VectorOperationKind::Unary => {
            let [destination, source] = operands.physical_registers();
            let (destination, source) = (slot(emit, destination)?, slot(emit, source)?);
            vector_unary(emit, operation, destination, source);
        }
        VectorOperationKind::ToGeneralPurpose | VectorOperationKind::ToGeneralPurpose32 => {
            let [destination, source] = operands.physical_registers();
            let source = slot(emit, source)?;
            vector_to_general_purpose(emit, operation, destination, source);
        }
    }
    Ok(())
}

/// Apply `body` to every lane of `destination` and `rhs`: t5 holds the destination's lane and t6 the right operand's,
/// and the destination's lane becomes t5. Each lane is read before it is written, so the operands may be the same.
fn lanes(emit: &mut Emit<'_>, lane: Lane, signed: bool, destination: i64, rhs: i64, body: impl Fn(&mut Emit<'_>)) {
    for index in 0..lane.count() {
        let offset = index * lane.bytes();
        load_lane(emit, T5, lane, signed, destination + offset);
        load_lane(emit, T6, lane, signed, rhs + offset);
        body(emit);
        store_lane(emit, T5, lane, destination + offset);
    }
}

fn op(emit: &mut Emit<'_>, template: &'static str) {
    asm(emit, template, vec![r(T5), r(T5), r(T6)]);
}

/// A lane of all ones if the 0 or 1 in t5 is 1.
fn widen_condition(emit: &mut Emit<'_>) {
    asm(emit, "neg {}, {}", vec![r(T5), r(T5)]);
}

fn float_lanes(emit: &mut Emit<'_>, double: bool, destination: i64, rhs: i64, body: impl Fn(&mut Emit<'_>, i64)) {
    let (count, size) = if double { (2, 8) } else { (4, 4) };
    for index in 0..count {
        let offset = index * size;
        load_float(emit, FT10, double, destination + offset);
        load_float(emit, FT11, double, rhs + offset);
        body(emit, destination + offset);
    }
}

fn vector_binary(emit: &mut Emit<'_>, operation: VectorOperation, destination: i64, rhs: i64) {
    use VectorOperation::*;
    let scratch = VECTOR_SCRATCH_SLOTS[0];
    match operation {
        And | Or | Xor | AndNot => lanes(emit, Lane::I64, false, destination, rhs, |emit| match operation {
            And => op(emit, "and {}, {}, {}"),
            Or => op(emit, "or {}, {}, {}"),
            Xor => op(emit, "xor {}, {}, {}"),
            // pandn complements its left operand.
            _ => {
                asm(emit, "not {}, {}", vec![r(T5), r(T5)]);
                op(emit, "and {}, {}, {}");
            }
        }),
        AddI8 | AddI16 | AddI32 | AddI64 | SubtractI8 | SubtractI16 | SubtractI32 | SubtractI64 | MultiplyI16
        | MultiplyI32 => {
            let lane = match operation {
                AddI8 | SubtractI8 => Lane::I8,
                AddI16 | SubtractI16 | MultiplyI16 => Lane::I16,
                AddI32 | SubtractI32 | MultiplyI32 => Lane::I32,
                _ => Lane::I64,
            };
            let template = match operation {
                AddI8 | AddI16 | AddI32 | AddI64 => "add {}, {}, {}",
                SubtractI8 | SubtractI16 | SubtractI32 | SubtractI64 => "sub {}, {}, {}",
                _ => "mul {}, {}, {}",
            };
            lanes(emit, lane, false, destination, rhs, |emit| op(emit, template));
        }
        EqualI8 | EqualI16 | EqualI32 | EqualI64 => {
            let lane = match operation {
                EqualI8 => Lane::I8,
                EqualI16 => Lane::I16,
                EqualI32 => Lane::I32,
                _ => Lane::I64,
            };
            lanes(emit, lane, false, destination, rhs, |emit| {
                op(emit, "xor {}, {}, {}");
                asm(emit, "seqz {}, {}", vec![r(T5), r(T5)]);
                widen_condition(emit);
            });
        }
        GreaterSignedI8 | GreaterSignedI16 | GreaterSignedI32 | GreaterSignedI64 => {
            let lane = match operation {
                GreaterSignedI8 => Lane::I8,
                GreaterSignedI16 => Lane::I16,
                GreaterSignedI32 => Lane::I32,
                _ => Lane::I64,
            };
            lanes(emit, lane, true, destination, rhs, |emit| {
                asm(emit, "slt {}, {}, {}", vec![r(T5), r(T6), r(T5)]);
                widen_condition(emit);
            });
        }
        AddSaturateSignedI8 | SubtractSaturateSignedI8 | AddSaturateSignedI16 | SubtractSaturateSignedI16 => {
            let (lane, low, high) = if matches!(operation, AddSaturateSignedI8 | SubtractSaturateSignedI8) {
                (Lane::I8, -128, 127)
            } else {
                (Lane::I16, -32768, 32767)
            };
            let template = if matches!(operation, AddSaturateSignedI8 | AddSaturateSignedI16) {
                "add {}, {}, {}"
            } else {
                "sub {}, {}, {}"
            };
            lanes(emit, lane, true, destination, rhs, |emit| {
                op(emit, template);
                clamp_signed(emit, low, high);
            });
        }
        AddSaturateUnsignedI8 | SubtractSaturateUnsignedI8 | AddSaturateUnsignedI16 | SubtractSaturateUnsignedI16 => {
            let (lane, high) = if matches!(operation, AddSaturateUnsignedI8 | SubtractSaturateUnsignedI8) {
                (Lane::I8, 255)
            } else {
                (Lane::I16, 65535)
            };
            let template = if matches!(operation, AddSaturateUnsignedI8 | AddSaturateUnsignedI16) {
                "add {}, {}, {}"
            } else {
                "sub {}, {}, {}"
            };
            lanes(emit, lane, false, destination, rhs, |emit| {
                op(emit, template);
                clamp_signed(emit, 0, high);
            });
        }
        AverageUnsignedI8 | AverageUnsignedI16 => {
            let lane = if operation == AverageUnsignedI8 {
                Lane::I8
            } else {
                Lane::I16
            };
            lanes(emit, lane, false, destination, rhs, |emit| {
                op(emit, "add {}, {}, {}");
                asm(emit, "addi {}, {}, 1", vec![r(T5), r(T5)]);
                asm(emit, "srli {}, {}, 1", vec![r(T5), r(T5)]);
            });
        }
        // pmuludq multiplies the low halves of the 64-bit lanes.
        MultiplyUnsignedLowI32 => {
            for offset in [0, 8] {
                load_lane(emit, T5, Lane::I32, false, destination + offset);
                load_lane(emit, T6, Lane::I32, false, rhs + offset);
                op(emit, "mul {}, {}, {}");
                store_lane(emit, T5, Lane::I64, destination + offset);
            }
        }
        MultiplyHighSignedI16 => lanes(emit, Lane::I16, true, destination, rhs, |emit| {
            op(emit, "mul {}, {}, {}");
            asm(emit, "srai {}, {}, 16", vec![r(T5), r(T5)]);
        }),
        MultiplyHighUnsignedI16 => lanes(emit, Lane::I16, false, destination, rhs, |emit| {
            op(emit, "mul {}, {}, {}");
            asm(emit, "srli {}, {}, 16", vec![r(T5), r(T5)]);
        }),
        // pmulhrsw is (a * b + 0x4000) >> 15, truncated to 16 bits, so -0x8000 * -0x8000 gives -0x8000.
        MultiplyHighRoundScaleI16 => lanes(emit, Lane::I16, true, destination, rhs, |emit| {
            op(emit, "mul {}, {}, {}");
            li(emit, AT, 0x4000);
            asm(emit, "add {}, {}, {}", vec![r(T5), r(T5), r(AT)]);
            asm(emit, "srai {}, {}, 15", vec![r(T5), r(T5)]);
        }),
        // pmaddwd adds adjacent products of signed 16-bit lanes into 32-bit lanes, wrapping. Each result lane only
        // reads the bytes it replaces.
        MultiplyAddI16 => {
            for index in 0..4 {
                let offset = index * 4;
                load_lane(emit, T5, Lane::I16, true, destination + offset);
                load_lane(emit, T6, Lane::I16, true, rhs + offset);
                op(emit, "mul {}, {}, {}");
                load_lane(emit, T6, Lane::I16, true, destination + offset + 2);
                load_lane(emit, AT, Lane::I16, true, rhs + offset + 2);
                asm(emit, "mul {}, {}, {}", vec![r(T6), r(T6), r(AT)]);
                op(emit, "add {}, {}, {}");
                store_lane(emit, T5, Lane::I32, destination + offset);
            }
        }
        // pmaddubsw multiplies unsigned bytes of its left operand with signed bytes of its right one, and adds
        // adjacent products into 16-bit lanes with signed saturation.
        MultiplyAddUnsignedSignedI8 => {
            for index in 0..8 {
                let offset = index * 2;
                load_lane(emit, T5, Lane::I8, false, destination + offset);
                load_lane(emit, T6, Lane::I8, true, rhs + offset);
                op(emit, "mul {}, {}, {}");
                load_lane(emit, T6, Lane::I8, false, destination + offset + 1);
                load_lane(emit, AT, Lane::I8, true, rhs + offset + 1);
                asm(emit, "mul {}, {}, {}", vec![r(T6), r(T6), r(AT)]);
                op(emit, "add {}, {}, {}");
                clamp_signed(emit, -32768, 32767);
                store_lane(emit, T5, Lane::I16, destination + offset);
            }
        }
        MinimumSignedI8 | MinimumUnsignedI8 | MaximumSignedI8 | MaximumUnsignedI8 | MinimumSignedI16
        | MinimumUnsignedI16 | MaximumSignedI16 | MaximumUnsignedI16 | MinimumSignedI32 | MinimumUnsignedI32
        | MaximumSignedI32 | MaximumUnsignedI32 => {
            let lane = match operation {
                MinimumSignedI8 | MinimumUnsignedI8 | MaximumSignedI8 | MaximumUnsignedI8 => Lane::I8,
                MinimumSignedI16 | MinimumUnsignedI16 | MaximumSignedI16 | MaximumUnsignedI16 => Lane::I16,
                _ => Lane::I32,
            };
            let signed = matches!(
                operation,
                MinimumSignedI8
                    | MaximumSignedI8
                    | MinimumSignedI16
                    | MaximumSignedI16
                    | MinimumSignedI32
                    | MaximumSignedI32
            );
            let minimum = matches!(
                operation,
                MinimumSignedI8
                    | MinimumUnsignedI8
                    | MinimumSignedI16
                    | MinimumUnsignedI16
                    | MinimumSignedI32
                    | MinimumUnsignedI32
            );
            // Keep the left operand's lane unless the right one is smaller (or larger).
            let template = match (minimum, signed) {
                (true, true) => "ble {}, {}, 1f",
                (true, false) => "bleu {}, {}, 1f",
                (false, true) => "bge {}, {}, 1f",
                (false, false) => "bgeu {}, {}, 1f",
            };
            lanes(emit, lane, signed, destination, rhs, |emit| {
                asm(emit, template, vec![r(T5), r(T6)]);
                mv(emit, T5, T6);
                line(emit, "1:");
            });
        }
        // The shifts take their count from the low 64 bits of the right operand, and shift every bit out for counts
        // of at least the lane width.
        ShiftLeftI16
        | ShiftRightUnsignedI16
        | ShiftRightSignedI16
        | ShiftLeftI32
        | ShiftRightUnsignedI32
        | ShiftRightSignedI32
        | ShiftLeftI64
        | ShiftRightUnsignedI64 => {
            let lane = match operation {
                ShiftLeftI16 | ShiftRightUnsignedI16 | ShiftRightSignedI16 => Lane::I16,
                ShiftLeftI32 | ShiftRightUnsignedI32 | ShiftRightSignedI32 => Lane::I32,
                _ => Lane::I64,
            };
            let arithmetic = matches!(operation, ShiftRightSignedI16 | ShiftRightSignedI32);
            let template = match operation {
                ShiftLeftI16 | ShiftLeftI32 | ShiftLeftI64 => "sll {}, {}, {}",
                ShiftRightSignedI16 | ShiftRightSignedI32 => "sra {}, {}, {}",
                _ => "srl {}, {}, {}",
            };
            load_lane(emit, AT, Lane::I64, false, rhs);
            li(emit, T6, lane.bits());
            asm(emit, "bltu {}, {}, 1f", vec![r(AT), r(T6)]);
            if arithmetic {
                // Shifting by the lane width less one already fills a lane with its sign.
                asm(emit, "addi {}, {}, -1", vec![r(AT), r(T6)]);
            } else {
                store_lane(emit, ZERO, Lane::I64, destination);
                store_lane(emit, ZERO, Lane::I64, destination + 8);
                line(emit, "j 2f");
            }
            line(emit, "1:");
            for index in 0..lane.count() {
                let offset = destination + index * lane.bytes();
                load_lane(emit, T5, lane, arithmetic, offset);
                asm(emit, template, vec![r(T5), r(T5), r(AT)]);
                store_lane(emit, T5, lane, offset);
            }
            line(emit, "2:");
        }
        // pshufb picks the byte its index's low four bits select, or zero if the index has its top bit set.
        Shuffle8 => {
            for index in 0..16 {
                li(emit, T6, 0);
                load_lane(emit, T5, Lane::I8, true, rhs + index);
                asm(emit, "bltz {}, 1f", vec![r(T5)]);
                asm(emit, "andi {}, {}, 15", vec![r(T5), r(T5)]);
                asm(emit, "add {}, {}, {}", vec![r(T5), r(T5), r(VECTOR_FILE)]);
                asm(emit, "lbu {}, {}({})", vec![r(T6), i(destination), r(T5)]);
                line(emit, "1:");
                store_lane(emit, T6, Lane::I8, scratch + index);
            }
            copy_slot(emit, destination, scratch);
        }
        NarrowSignedI16 | NarrowUnsignedI16 | NarrowSignedI32 | NarrowUnsignedI32 => {
            let (wide, narrow, low, high) = match operation {
                NarrowSignedI16 => (Lane::I16, Lane::I8, -128, 127),
                NarrowUnsignedI16 => (Lane::I16, Lane::I8, 0, 255),
                NarrowSignedI32 => (Lane::I32, Lane::I16, -32768, 32767),
                _ => (Lane::I32, Lane::I16, 0, 65535),
            };
            for (half, source) in [destination, rhs].into_iter().enumerate() {
                for index in 0..wide.count() {
                    load_lane(emit, T5, wide, true, source + index * wide.bytes());
                    clamp_signed(emit, low, high);
                    let output = (half as i64 * wide.count() + index) * narrow.bytes();
                    store_lane(emit, T5, narrow, scratch + output);
                }
            }
            copy_slot(emit, destination, scratch);
        }
        InterleaveLowI8 | InterleaveHighI8 | InterleaveLowI16 | InterleaveHighI16 | InterleaveLowI32
        | InterleaveHighI32 | InterleaveLowI64 | InterleaveHighI64 => {
            let lane = match operation {
                InterleaveLowI8 | InterleaveHighI8 => Lane::I8,
                InterleaveLowI16 | InterleaveHighI16 => Lane::I16,
                InterleaveLowI32 | InterleaveHighI32 => Lane::I32,
                _ => Lane::I64,
            };
            let high = matches!(
                operation,
                InterleaveHighI8 | InterleaveHighI16 | InterleaveHighI32 | InterleaveHighI64
            );
            let half = lane.count() / 2;
            let first = if high { half } else { 0 };
            for index in 0..half {
                let input = (first + index) * lane.bytes();
                load_lane(emit, T5, lane, false, destination + input);
                load_lane(emit, T6, lane, false, rhs + input);
                store_lane(emit, T5, lane, scratch + 2 * index * lane.bytes());
                store_lane(emit, T6, lane, scratch + (2 * index + 1) * lane.bytes());
            }
            copy_slot(emit, destination, scratch);
        }
        AddF32 | SubtractF32 | MultiplyF32 | DivideF32 | AddF64 | SubtractF64 | MultiplyF64 | DivideF64 => {
            let double = matches!(operation, AddF64 | SubtractF64 | MultiplyF64 | DivideF64);
            let template = match operation {
                AddF32 => "fadd.s {}, {}, {}",
                SubtractF32 => "fsub.s {}, {}, {}",
                MultiplyF32 => "fmul.s {}, {}, {}",
                DivideF32 => "fdiv.s {}, {}, {}",
                AddF64 => "fadd.d {}, {}, {}",
                SubtractF64 => "fsub.d {}, {}, {}",
                MultiplyF64 => "fmul.d {}, {}, {}",
                _ => "fdiv.d {}, {}, {}",
            };
            float_lanes(emit, double, destination, rhs, |emit, offset| {
                asm(emit, template, vec![r(FT10), r(FT10), r(FT11)]);
                store_float(emit, FT10, double, offset);
            });
        }
        // minps and maxps give their right operand unless the left one compares strictly smaller or larger, so for
        // NaNs and for zeros of either sign.
        MinimumF32 | MaximumF32 | MinimumF64 | MaximumF64 => {
            let double = matches!(operation, MinimumF64 | MaximumF64);
            let minimum = matches!(operation, MinimumF32 | MinimumF64);
            let (template, lane) = if double {
                ("flt.d {}, {}, {}", Lane::I64)
            } else {
                ("flt.s {}, {}, {}", Lane::I32)
            };
            let rhs_offset = rhs - destination;
            float_lanes(emit, double, destination, rhs, |emit, offset| {
                let (first, second) = if minimum { (FT10, FT11) } else { (FT11, FT10) };
                asm(emit, template, vec![r(T5), r(first), r(second)]);
                asm(emit, "bnez {}, 1f", vec![r(T5)]);
                load_lane(emit, T6, lane, false, offset + rhs_offset);
                store_lane(emit, T6, lane, offset);
                line(emit, "1:");
            });
        }
        EqualF32 | NotEqualF32 | LessF32 | LessOrEqualF32 | UnorderedF32 | EqualF64 | NotEqualF64 | LessF64
        | LessOrEqualF64 | UnorderedF64 => {
            let double = matches!(
                operation,
                EqualF64 | NotEqualF64 | LessF64 | LessOrEqualF64 | UnorderedF64
            );
            let lane = if double { Lane::I64 } else { Lane::I32 };
            let (equal, less, less_or_equal) = if double {
                ("feq.d {}, {}, {}", "flt.d {}, {}, {}", "fle.d {}, {}, {}")
            } else {
                ("feq.s {}, {}, {}", "flt.s {}, {}, {}", "fle.s {}, {}, {}")
            };
            float_lanes(emit, double, destination, rhs, |emit, offset| {
                match operation {
                    EqualF32 | EqualF64 => {
                        asm(emit, equal, vec![r(T5), r(FT10), r(FT11)]);
                        widen_condition(emit);
                    }
                    NotEqualF32 | NotEqualF64 => {
                        asm(emit, equal, vec![r(T5), r(FT10), r(FT11)]);
                        asm(emit, "addi {}, {}, -1", vec![r(T5), r(T5)]);
                    }
                    LessF32 | LessF64 => {
                        asm(emit, less, vec![r(T5), r(FT10), r(FT11)]);
                        widen_condition(emit);
                    }
                    LessOrEqualF32 | LessOrEqualF64 => {
                        asm(emit, less_or_equal, vec![r(T5), r(FT10), r(FT11)]);
                        widen_condition(emit);
                    }
                    _ => {
                        asm(emit, equal, vec![r(T5), r(FT10), r(FT10)]);
                        asm(emit, equal, vec![r(T6), r(FT11), r(FT11)]);
                        op(emit, "and {}, {}, {}");
                        asm(emit, "addi {}, {}, -1", vec![r(T5), r(T5)]);
                    }
                }
                store_lane(emit, T5, lane, offset);
            });
        }
        _ => unreachable!("'{}' is not a binary vector operation", operation.name()),
    }
}

fn vector_unary(emit: &mut Emit<'_>, operation: VectorOperation, destination: i64, source: i64) {
    use VectorOperation::*;
    let scratch = VECTOR_SCRATCH_SLOTS[0];
    match operation {
        SquareRootF32 | SquareRootF64 => {
            let double = operation == SquareRootF64;
            let (count, size, template) = if double {
                (2, 8, "fsqrt.d {}, {}")
            } else {
                (4, 4, "fsqrt.s {}, {}")
            };
            for index in 0..count {
                load_float(emit, FT10, double, source + index * size);
                asm(emit, template, vec![r(FT10), r(FT10)]);
                store_float(emit, FT10, double, destination + index * size);
            }
        }
        CeilF32 | FloorF32 | TruncF32 | NearestF32 | CeilF64 | FloorF64 | TruncF64 | NearestF64 => {
            let double = matches!(operation, CeilF64 | FloorF64 | TruncF64 | NearestF64);
            let rounding = match operation {
                CeilF32 | CeilF64 => Rounding::Up,
                FloorF32 | FloorF64 => Rounding::Down,
                TruncF32 | TruncF64 => Rounding::ToZero,
                _ => Rounding::ToNearest,
            };
            let (count, size) = if double { (2, 8) } else { (4, 4) };
            for index in 0..count {
                load_float(emit, FT8, double, source + index * size);
                round_float(emit, double, rounding, FT9, FT8);
                store_float(emit, FT9, double, destination + index * size);
            }
        }
        AbsoluteI8 | AbsoluteI16 | AbsoluteI32 => {
            let lane = match operation {
                AbsoluteI8 => Lane::I8,
                AbsoluteI16 => Lane::I16,
                _ => Lane::I32,
            };
            for index in 0..lane.count() {
                let offset = index * lane.bytes();
                load_lane(emit, T5, lane, true, source + offset);
                asm(emit, "srai {}, {}, 63", vec![r(T6), r(T5)]);
                op(emit, "xor {}, {}, {}");
                op(emit, "sub {}, {}, {}");
                store_lane(emit, T5, lane, destination + offset);
            }
        }
        ExtendLowSignedI8 | ExtendLowUnsignedI8 | ExtendLowSignedI16 | ExtendLowUnsignedI16 | ExtendLowSignedI32
        | ExtendLowUnsignedI32 => {
            let signed = matches!(operation, ExtendLowSignedI8 | ExtendLowSignedI16 | ExtendLowSignedI32);
            let (narrow, wide) = match operation {
                ExtendLowSignedI8 | ExtendLowUnsignedI8 => (Lane::I8, Lane::I16),
                ExtendLowSignedI16 | ExtendLowUnsignedI16 => (Lane::I16, Lane::I32),
                _ => (Lane::I32, Lane::I64),
            };
            for index in 0..wide.count() {
                load_lane(emit, T5, narrow, signed, source + index * narrow.bytes());
                store_lane(emit, T5, wide, scratch + index * wide.bytes());
            }
            copy_slot(emit, destination, scratch);
        }
        ConvertSignedI32ToF32 => {
            for index in 0..4 {
                load_lane(emit, T5, Lane::I32, true, source + index * 4);
                asm(emit, "fcvt.s.w {}, {}", vec![r(FT10), r(T5)]);
                store_float(emit, FT10, false, destination + index * 4);
            }
        }
        // cvttps2dq gives 0x80000000 for NaNs and values out of range, where fcvt.w.s saturates and gives 0x7fffffff
        // for NaNs. Values below the range already give 0x80000000.
        TruncateF32ToSignedI32 => {
            li(emit, T6, 0x4f00_0000);
            asm(emit, "fmv.w.x {}, {}", vec![r(FT11), r(T6)]);
            for index in 0..4 {
                load_float(emit, FT10, false, source + index * 4);
                asm(emit, "fcvt.w.s {}, {}, rtz", vec![r(T5), r(FT10)]);
                asm(emit, "flt.s {}, {}, {}", vec![r(T6), r(FT10), r(FT11)]);
                asm(emit, "bnez {}, 1f", vec![r(T6)]);
                li(emit, T5, -0x8000_0000);
                line(emit, "1:");
                store_lane(emit, T5, Lane::I32, destination + index * 4);
            }
        }
        ConvertLowSignedI32ToF64 => {
            for index in 0..2 {
                load_lane(emit, T5, Lane::I32, true, source + index * 4);
                asm(emit, "fcvt.d.w {}, {}", vec![r(FT10), r(T5)]);
                store_float(emit, FT10, true, scratch + index * 8);
            }
            copy_slot(emit, destination, scratch);
        }
        // cvttpd2dq gives 0x80000000 for NaNs and values whose truncation is out of range, and clears the upper half.
        TruncateF64ToSignedI32 => {
            li(emit, T6, 0x41e0_0000_0000_0000);
            asm(emit, "fmv.d.x {}, {}", vec![r(FT11), r(T6)]);
            for index in 0..2 {
                load_float(emit, FT10, true, source + index * 8);
                asm(emit, "fcvt.w.d {}, {}, rtz", vec![r(T5), r(FT10)]);
                asm(emit, "flt.d {}, {}, {}", vec![r(T6), r(FT10), r(FT11)]);
                asm(emit, "bnez {}, 1f", vec![r(T6)]);
                li(emit, T5, -0x8000_0000);
                line(emit, "1:");
                store_lane(emit, T5, Lane::I32, scratch + index * 4);
            }
            store_lane(emit, ZERO, Lane::I64, scratch + 8);
            copy_slot(emit, destination, scratch);
        }
        PromoteLowF32 => {
            for index in 0..2 {
                load_float(emit, FT10, false, source + index * 4);
                asm(emit, "fcvt.d.s {}, {}", vec![r(FT10), r(FT10)]);
                store_float(emit, FT10, true, scratch + index * 8);
            }
            copy_slot(emit, destination, scratch);
        }
        // cvtpd2ps clears the upper half.
        DemoteF64 => {
            for index in 0..2 {
                load_float(emit, FT10, true, source + index * 8);
                asm(emit, "fcvt.s.d {}, {}", vec![r(FT10), r(FT10)]);
                store_float(emit, FT10, false, scratch + index * 4);
            }
            store_lane(emit, ZERO, Lane::I64, scratch + 8);
            copy_slot(emit, destination, scratch);
        }
        HighHalf => {
            load_lane(emit, T5, Lane::I64, false, source + 8);
            store_lane(emit, T5, Lane::I64, destination);
            store_lane(emit, T5, Lane::I64, destination + 8);
        }
        BroadcastLowI32 => {
            load_lane(emit, T5, Lane::I32, false, source);
            for index in 0..4 {
                store_lane(emit, T5, Lane::I32, destination + index * 4);
            }
        }
        _ => unreachable!("'{}' is not a unary vector operation", operation.name()),
    }
}

/// The sign bits of the eight bytes of the 64-bit value in `register`, in its low byte.
fn byte_signs(emit: &mut Emit<'_>, register: PhysicalRegister) {
    li(emit, AT, 0x8080_8080_8080_8080_u64 as i64);
    asm(emit, "and {}, {}, {}", vec![r(register), r(register), r(AT)]);
    li(emit, AT, 0x0002_0408_1020_4081);
    asm(emit, "mul {}, {}, {}", vec![r(register), r(register), r(AT)]);
    asm(emit, "srli {}, {}, 56", vec![r(register), r(register)]);
}

fn vector_to_general_purpose(
    emit: &mut Emit<'_>,
    operation: VectorOperation,
    destination: PhysicalRegister,
    source: i64,
) {
    use VectorOperation::*;
    match operation {
        Low64 => load_lane(emit, destination, Lane::I64, false, source),
        High64 => load_lane(emit, destination, Lane::I64, false, source + 8),
        ByteMask => {
            load_lane(emit, T5, Lane::I64, false, source);
            byte_signs(emit, T5);
            load_lane(emit, T6, Lane::I64, false, source + 8);
            byte_signs(emit, T6);
            asm(emit, "slli {}, {}, 8", vec![r(T6), r(T6)]);
            asm(emit, "or {}, {}, {}", vec![r(destination), r(T5), r(T6)]);
        }
        SignMaskF32 | SignMaskF64 => {
            let lane = if operation == SignMaskF32 { Lane::I32 } else { Lane::I64 };
            for index in 0..lane.count() {
                let register = if index == 0 { T6 } else { T5 };
                load_lane(emit, register, lane, true, source + index * lane.bytes());
                asm(emit, "srli {}, {}, 63", vec![r(register), r(register)]);
                if index != 0 {
                    asm(emit, "slli {}, {}, {}", vec![r(T5), r(T5), i(index)]);
                    asm(emit, "or {}, {}, {}", vec![r(T6), r(T6), r(T5)]);
                }
            }
            mv(emit, destination, T6);
        }
        _ => unreachable!("'{}' does not give a general-purpose value", operation.name()),
    }
}
