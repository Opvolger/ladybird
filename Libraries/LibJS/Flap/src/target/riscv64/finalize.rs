/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! RISC-V machine instruction finalization.
//!
//! Operations receive the operands of their AArch64 counterparts (see `InstructionDescription::arch`), and the
//! expansions mirror the AArch64 ones. Values narrower than 64 bits are kept zero-extended in registers, as AArch64's
//! 32-bit instructions leave them, so every 32-bit result is zero-extended again after the sign-extending RV64 *w
//! instructions.

use super::Opcode;
use crate::frontend::layout::KnownLayoutConstant;
use crate::low_ir::{Label, Relocation};
use crate::target::backend::{Backend, Riscv64Backend};
use crate::target::description::ArchitectureOpcode;
use crate::target::description::{
    BinaryOperation, BranchOperation, FloatCondition, FloatConversion as IntrinsicFloatConversion,
    FloatUnaryOperation, FloatingPointOperation, IntegerWidth, MemoryWidth, Operation, OverflowOperation, PairWidth,
    ScalarBranchCondition, ShiftOperation, SignCondition, TestCondition, ZeroCondition,
};
use crate::target::finalize_support::{
    AllocatedOperands, Emit, MemoryBranch, finalize_error,
    indexed_pair_store as decode_indexed_pair_store, interpreter_layout, machine_address, memory_branch,
    operand_register, pair_access, pair_element_size, schedule_parallel_moves, verified_label, verified_register,
};
use crate::target::ir::{AllocatedOperand, MachineInstruction, MachineMemoryAddress, MachineOpcode, MachineOperand};
use crate::target::machine_verify::machine_operand;
use crate::target::registers::PhysicalRegister;
use crate::target::registers::riscv64::{
    A0, A1, A2, A3, A4, A5, A6, A7, CANONICAL_NAN, DISPATCH_TABLE, EXECUTION_CONTEXT, FT8,
    FT9, FT10, CAGE_OFFSET_MASK, HEAP_REGION_BASE, INSTRUCTION_POINTER, PROGRAM_BASE, PROGRAM_COUNTER, RA, S11, SCRATCH0,
    SCRATCH1, SP, T0, T1, T2, T3, T4, VALUES, VM, ZERO,
};
use crate::CompileError;

/// The assembler temporary: never live inside a handler, so any expansion may clobber it.
const AT: PhysicalRegister = RA;
/// `INT32_TAG << 48`, the high bits of a boxed int32.
const BOXED_INT32_BITS: PhysicalRegister = S11;

macro_rules! rv {
    ($output:expr, $template:literal $(, $kind:ident $operand:expr)* $(,)?) => {
        $output.push(MachineInstruction {
            opcode: MachineOpcode::Riscv64(Opcode::Asm($template)),
            operands: vec![$(machine_operand!($kind $operand)),*],
        })
    };
}

fn push(emit: &mut Emit<'_>, opcode: Opcode, operands: Vec<MachineOperand>) {
    emit.output.push(MachineInstruction {
        opcode: MachineOpcode::Riscv64(opcode),
        operands,
    });
}

fn fits_12_bits(value: i64) -> bool {
    (-2048..=2047).contains(&value)
}

fn mask_for(width: IntegerWidth) -> u64 {
    match width {
        IntegerWidth::U8 => u8::MAX as u64,
        IntegerWidth::U16 => u16::MAX as u64,
        IntegerWidth::U32 => u32::MAX as u64,
        IntegerWidth::U64 => u64::MAX,
    }
}

pub(crate) fn move_immediate(emit: &mut Emit<'_>, destination: PhysicalRegister, value: i64, width: IntegerWidth) {
    let value = (value as u64 & mask_for(width)) as i64;
    rv!(emit.output, "li {}, {}", register destination, immediate value);
}

fn zero_extend_32(emit: &mut Emit<'_>, destination: PhysicalRegister, source: PhysicalRegister) {
    rv!(emit.output, "slli {}, {}, 32", register destination, register source);
    rv!(emit.output, "srli {}, {}, 32", register destination, register destination);
}

fn sign_extend_32(emit: &mut Emit<'_>, destination: PhysicalRegister, source: PhysicalRegister) {
    rv!(emit.output, "sext.w {}, {}", register destination, register source);
}

fn move_register(emit: &mut Emit<'_>, destination: PhysicalRegister, source: PhysicalRegister) {
    if destination != source {
        rv!(emit.output, "mv {}, {}", register destination, register source);
    }
}

/// `destination = source + value`, through `ra` if the value does not fit an immediate.
fn add_immediate(emit: &mut Emit<'_>, destination: PhysicalRegister, source: PhysicalRegister, value: i64) {
    if value == 0 {
        move_register(emit, destination, source);
    } else if fits_12_bits(value) {
        rv!(emit.output, "addi {}, {}, {}", register destination, register source, immediate value);
    } else {
        rv!(emit.output, "li {}, {}", register AT, immediate value);
        rv!(emit.output, "add {}, {}, {}", register destination, register source, register AT);
    }
}

/// A register holding `value`, materializing it in `scratch` unless it is zero or a pinned constant.
fn immediate_register(emit: &mut Emit<'_>, value: i64, scratch: PhysicalRegister) -> PhysicalRegister {
    if value == 0 {
        return ZERO;
    }
    if let Some(pinned) = super::pinned_constant(emit.runtime, value) {
        return pinned;
    }
    rv!(emit.output, "li {}, {}", register scratch, immediate value);
    scratch
}

fn operand_value_register(emit: &mut Emit<'_>, operand: &AllocatedOperand, scratch: PhysicalRegister) -> PhysicalRegister {
    match operand {
        AllocatedOperand::Immediate(value) => immediate_register(emit, *value, scratch),
        operand => verified_register(operand),
    }
}

/// Reduce an address to `offset(base)` with a 12-bit offset. `scratch` receives any address computation and may be the
/// base or the index; `ra` holds intermediate values. `pb + pc` is the instruction pointer, which unlike `pc` is kept
/// up to date.
fn resolve_address(
    emit: &mut Emit<'_>,
    address: MachineMemoryAddress,
    scratch: PhysicalRegister,
) -> MachineMemoryAddress {
    let displacement = address.displacement.unwrap_or(0);
    let base = match (address.index, address.scale) {
        (None, _) => address.base,
        (Some(index), scale) if address.base == PROGRAM_BASE && index == PROGRAM_COUNTER && scale.unwrap_or(1) == 1 => {
            INSTRUCTION_POINTER
        }
        (Some(index), None | Some(1)) => {
            rv!(emit.output, "add {}, {}, {}", register scratch, register address.base, register index);
            scratch
        }
        (Some(index), Some(scale)) => {
            let shift = scale.trailing_zeros() as i64;
            rv!(emit.output, "slli {}, {}, {}", register AT, register index, immediate shift);
            rv!(emit.output, "add {}, {}, {}", register scratch, register address.base, register AT);
            scratch
        }
    };
    if fits_12_bits(displacement) {
        return MachineMemoryAddress::offset(base, displacement);
    }
    rv!(emit.output, "li {}, {}", register AT, immediate displacement);
    rv!(emit.output, "add {}, {}, {}", register scratch, register base, register AT);
    MachineMemoryAddress::base(scratch)
}

fn compute_address(emit: &mut Emit<'_>, destination: PhysicalRegister, address: MachineMemoryAddress) {
    let resolved = resolve_address(emit, address, destination);
    add_immediate(emit, destination, resolved.base, resolved.displacement.unwrap_or(0));
}

fn load_with(emit: &mut Emit<'_>, width: MemoryWidth, signed: bool, destination: PhysicalRegister, address: MachineMemoryAddress) {
    let address = MachineOperand::Address(address);
    let template = match (width, signed) {
        (MemoryWidth::Byte, false) => "lbu {}, {}",
        (MemoryWidth::Byte, true) => "lb {}, {}",
        (MemoryWidth::HalfWord, false) => "lhu {}, {}",
        (MemoryWidth::HalfWord, true) => "lh {}, {}",
        (MemoryWidth::Word, false) => "lwu {}, {}",
        (MemoryWidth::Word, true) => "lw {}, {}",
        (MemoryWidth::DoubleWord, _) => "ld {}, {}",
        (MemoryWidth::Float, _) => "flw {}, {}",
        (MemoryWidth::Double, _) => "fld {}, {}",
        (MemoryWidth::Vector, _) => unreachable!("vector loads were rejected"),
    };
    push(emit, Opcode::Asm(template), vec![MachineOperand::PhysicalRegister(destination), address]);
}

pub(crate) fn load(
    emit: &mut Emit<'_>,
    width: MemoryWidth,
    signed: bool,
    destination: PhysicalRegister,
    address: MachineMemoryAddress,
    scratch: PhysicalRegister,
) {
    let address = resolve_address(emit, address, scratch);
    load_with(emit, width, signed, destination, address);
}

fn store_with(emit: &mut Emit<'_>, width: MemoryWidth, source: PhysicalRegister, address: MachineMemoryAddress) {
    let template = match width {
        MemoryWidth::Byte => "sb {}, {}",
        MemoryWidth::HalfWord => "sh {}, {}",
        MemoryWidth::Word => "sw {}, {}",
        MemoryWidth::DoubleWord => "sd {}, {}",
        MemoryWidth::Float => "fsw {}, {}",
        MemoryWidth::Double => "fsd {}, {}",
        MemoryWidth::Vector => unreachable!("vector stores were rejected"),
    };
    push(
        emit,
        Opcode::Asm(template),
        vec![MachineOperand::PhysicalRegister(source), MachineOperand::Address(address)],
    );
}

pub(crate) fn store(
    emit: &mut Emit<'_>,
    width: MemoryWidth,
    address: MachineMemoryAddress,
    source: PhysicalRegister,
    address_scratch: PhysicalRegister,
) {
    debug_assert_ne!(source, address_scratch);
    let address = resolve_address(emit, address, address_scratch);
    store_with(emit, width, source, address);
}

fn vector_error(emit: &Emit<'_>) -> Result<(), CompileError> {
    emit.error("vector memory accesses are not implemented for RISC-V")
}

/// Branch to `target` if `lhs` and `rhs` satisfy `condition`.
fn branch_compare(
    emit: &mut Emit<'_>,
    condition: ScalarBranchCondition,
    lhs: PhysicalRegister,
    rhs: PhysicalRegister,
    target: &Label,
) {
    use crate::intrinsic::ComparisonRelation::*;
    let target = target.clone();
    match condition {
        ScalarBranchCondition::Equal => rv!(emit.output, "beq {}, {}, {}", register lhs, register rhs, label target),
        ScalarBranchCondition::NotEqual => rv!(emit.output, "bne {}, {}, {}", register lhs, register rhs, label target),
        ScalarBranchCondition::Signed(Less) => rv!(emit.output, "blt {}, {}, {}", register lhs, register rhs, label target),
        ScalarBranchCondition::Signed(GreaterOrEqual) => {
            rv!(emit.output, "bge {}, {}, {}", register lhs, register rhs, label target)
        }
        ScalarBranchCondition::Signed(Greater) => rv!(emit.output, "blt {}, {}, {}", register rhs, register lhs, label target),
        ScalarBranchCondition::Signed(LessOrEqual) => {
            rv!(emit.output, "bge {}, {}, {}", register rhs, register lhs, label target)
        }
        ScalarBranchCondition::Unsigned(Less) => {
            rv!(emit.output, "bltu {}, {}, {}", register lhs, register rhs, label target)
        }
        ScalarBranchCondition::Unsigned(GreaterOrEqual) => {
            rv!(emit.output, "bgeu {}, {}, {}", register lhs, register rhs, label target)
        }
        ScalarBranchCondition::Unsigned(Greater) => {
            rv!(emit.output, "bltu {}, {}, {}", register rhs, register lhs, label target)
        }
        ScalarBranchCondition::Unsigned(LessOrEqual) => {
            rv!(emit.output, "bgeu {}, {}, {}", register rhs, register lhs, label target)
        }
    }
}

fn branch_if_zero(emit: &mut Emit<'_>, value: PhysicalRegister, zero: bool, target: &Label) {
    if zero {
        rv!(emit.output, "beqz {}, {}", register value, label target.clone());
    } else {
        rv!(emit.output, "bnez {}, {}", register value, label target.clone());
    }
}

/// Branch on bit `bit` of `value`.
fn branch_bit(emit: &mut Emit<'_>, value: PhysicalRegister, bit: i64, condition: TestCondition, target: &Label) {
    let tested = if bit == 63 {
        value
    } else {
        rv!(emit.output, "slli {}, {}, {}", register AT, register value, immediate 63 - bit);
        AT
    };
    match condition {
        TestCondition::Set => rv!(emit.output, "bltz {}, {}", register tested, label target.clone()),
        TestCondition::Clear => rv!(emit.output, "bgez {}, {}", register tested, label target.clone()),
    }
}

fn append_assertion_trap(emit: &mut Emit<'_>, failure_label: Label) {
    emit.assertion_traps.push(MachineInstruction {
        opcode: MachineOpcode::Riscv64(Opcode::Label),
        operands: vec![MachineOperand::Label(failure_label)],
    });
    emit.assertion_traps.push(MachineInstruction {
        opcode: MachineOpcode::Riscv64(Opcode::Break),
        operands: Vec::new(),
    });
}

/// `ip = pb + zero_extend(pc)`.
fn set_instruction_pointer(emit: &mut Emit<'_>, program_counter: PhysicalRegister) {
    rv!(emit.output, "slli {}, {}, 32", register AT, register program_counter);
    rv!(emit.output, "srli {}, {}, 32", register AT, register AT);
    rv!(emit.output, "add {}, {}, {}", register INSTRUCTION_POINTER, register PROGRAM_BASE, register AT);
}

fn dispatch_from_instruction_pointer(emit: &mut Emit<'_>, opcode_scratch: PhysicalRegister, target_scratch: PhysicalRegister) {
    rv!(emit.output, "lbu {}, 0({})", register opcode_scratch, register INSTRUCTION_POINTER);
    dispatch_tail(emit, opcode_scratch, target_scratch);
}

fn dispatch_tail(emit: &mut Emit<'_>, opcode_scratch: PhysicalRegister, target_scratch: PhysicalRegister) {
    rv!(emit.output, "slli {}, {}, 3", register opcode_scratch, register opcode_scratch);
    rv!(emit.output, "add {}, {}, {}", register opcode_scratch, register DISPATCH_TABLE, register opcode_scratch);
    rv!(emit.output, "ld {}, 0({})", register target_scratch, register opcode_scratch);
    rv!(emit.output, "jr {}", register target_scratch);
}

fn direct_call(emit: &mut Emit<'_>, function: Relocation) {
    rv!(emit.output, "call {}", relocation function);
}

/// a0 = VM*, a1 = pc (sign-extended, as the calling convention passes 32-bit integers).
fn vm_pc_arguments(emit: &mut Emit<'_>) {
    move_register(emit, A0, VM);
    rv!(emit.output, "subw {}, {}, {}", register A1, register INSTRUCTION_POINTER, register PROGRAM_BASE);
}

fn interpreter_call_arguments(emit: &mut Emit<'_>) {
    vm_pc_arguments(emit);
    move_register(emit, A2, INSTRUCTION_POINTER);
}

fn store_slow_path_program_counter(emit: &mut Emit<'_>, scratch: PhysicalRegister) -> Result<(), CompileError> {
    let [_, _, program_counter, _, _] = interpreter_layout(emit.runtime, emit.handler)?;
    store(
        emit,
        MemoryWidth::Word,
        MachineMemoryAddress::offset(EXECUTION_CONTEXT, program_counter),
        A1,
        scratch,
    );
    Ok(())
}

/// `register = values[instruction byte at ip + offset]`, or the empty value for an absent optional operand.
fn load_operand_value(
    emit: &mut Emit<'_>,
    destination: PhysicalRegister,
    index_scratch: PhysicalRegister,
    instruction_offset: i64,
    optional: bool,
) -> Result<(), CompileError> {
    use crate::metadata::NO_OPERAND;
    let ready = emit.unique_label("value_ready");
    load(
        emit,
        MemoryWidth::Byte,
        false,
        index_scratch,
        MachineMemoryAddress::offset(INSTRUCTION_POINTER, instruction_offset),
        index_scratch,
    );
    if optional {
        let empty = emit.constant(KnownLayoutConstant::EmptyValue)?;
        rv!(emit.output, "li {}, {}", register destination, immediate empty);
        rv!(emit.output, "li {}, {}", register AT, immediate NO_OPERAND);
        rv!(emit.output, "beq {}, {}, {}", register index_scratch, register AT, label ready.clone());
    }
    rv!(emit.output, "slli {}, {}, 3", register AT, register index_scratch);
    rv!(emit.output, "add {}, {}, {}", register AT, register VALUES, register AT);
    rv!(emit.output, "ld {}, 0({})", register destination, register AT);
    push(emit, Opcode::Label, vec![MachineOperand::Label(ready)]);
    Ok(())
}

/// `values[instruction byte at ip + offset] = source`, skipping an absent optional operand.
fn store_operand_value(
    emit: &mut Emit<'_>,
    source: PhysicalRegister,
    index_scratch: PhysicalRegister,
    instruction_offset: i64,
    optional: bool,
) {
    use crate::metadata::NO_OPERAND;
    let skip = emit.unique_label("skip_output_value");
    load(
        emit,
        MemoryWidth::Byte,
        false,
        index_scratch,
        MachineMemoryAddress::offset(INSTRUCTION_POINTER, instruction_offset),
        index_scratch,
    );
    if optional {
        rv!(emit.output, "li {}, {}", register AT, immediate NO_OPERAND);
        rv!(emit.output, "beq {}, {}, {}", register index_scratch, register AT, label skip.clone());
    }
    rv!(emit.output, "slli {}, {}, 3", register AT, register index_scratch);
    rv!(emit.output, "add {}, {}, {}", register AT, register VALUES, register AT);
    rv!(emit.output, "sd {}, 0({})", register source, register AT);
    push(emit, Opcode::Label, vec![MachineOperand::Label(skip)]);
}

/// Branch to `target` unless the slow-path result in a0 continues at its instruction pointer, which is when bit 63 is
/// clear and the continuation bit is set.
fn branch_unless_continuation(emit: &mut Emit<'_>, target: &Label) -> Result<(), CompileError> {
    let continuation_bit = emit.constant(KnownLayoutConstant::SlowPathContinuationBit)?;
    rv!(emit.output, "bltz {}, {}", register A0, label target.clone());
    branch_bit(emit, A0, continuation_bit, TestCondition::Clear, target);
    Ok(())
}

fn call_with_scalar_values(
    emit: &mut Emit<'_>,
    function: Relocation,
    layout: &crate::metadata::SlowPathLayout,
) -> Result<(), CompileError> {
    use crate::metadata::ParameterMode;
    let registers = [A3, A4, A5, A6, A7];
    let inputs: Vec<_> = layout
        .fields
        .iter()
        .filter(|field| field.mode == ParameterMode::In)
        .collect();
    let stack_size = (inputs.len().saturating_sub(registers.len()) as i64 * 8 + 15) & !15;
    add_immediate(emit, SP, SP, -stack_size);
    for (index, field) in inputs.iter().enumerate() {
        load_operand_value(emit, T0, SCRATCH0, field.instruction_offset as i64, field.optional)?;
        if let Some(register) = registers.get(index) {
            move_register(emit, *register, T0);
        } else {
            let offset = (index - registers.len()) as i64 * 8;
            rv!(emit.output, "sd {}, {}", register T0, address MachineMemoryAddress::offset(SP, offset));
        }
    }
    interpreter_call_arguments(emit);
    direct_call(emit, function);
    add_immediate(emit, SP, SP, stack_size);
    let done = emit.unique_label("scalar_result_done");
    branch_unless_continuation(emit, &done)?;
    if let Some(output) = layout.fields.iter().find(|field| field.mode == ParameterMode::Out) {
        store_operand_value(emit, A1, SCRATCH0, output.instruction_offset as i64, false);
    }
    set_instruction_pointer(emit, A0);
    dispatch_from_instruction_pointer(emit, SCRATCH0, SCRATCH1);
    push(emit, Opcode::Label, vec![MachineOperand::Label(done)]);
    Ok(())
}

fn call_with_values(
    emit: &mut Emit<'_>,
    function: Relocation,
    kind: crate::target::backend::HelperCallKind,
) -> Result<(), CompileError> {
    use crate::metadata::{ParameterMode, SlowPathAbi, SlowPathArray};
    use crate::target::backend::HelperCallKind;

    let Some(layout) = emit.runtime.slow_paths.get(emit.handler).cloned() else {
        interpreter_call_arguments(emit);
        direct_call(emit, function);
        return Ok(());
    };
    let abi = match kind {
        HelperCallKind::SlowPath => layout.abi(false),
        HelperCallKind::Try => SlowPathAbi::Record,
    };
    if abi == SlowPathAbi::Scalar {
        return call_with_scalar_values(emit, function, &layout);
    }
    let scalar_inputs = abi == SlowPathAbi::Mixed;
    let input_registers = [A4, A5, A6, A7];
    let input_count = layout
        .fields
        .iter()
        .filter(|field| field.mode != ParameterMode::Out)
        .count();
    let stack_arguments_size = if scalar_inputs {
        (input_count.saturating_sub(input_registers.len()) as i64 * 8 + 15) & !15
    } else {
        0
    };
    let values_offset = if layout.array.is_some() { 16 } else { 0 } + stack_arguments_size;
    let fixed_size = values_offset + layout.fields.len() as i64 * 8;
    let done = emit.unique_label("values_call_done");
    // t0 = the stack pointer before the call, which an array-sized frame saves at its bottom.
    if let Some(SlowPathArray { count_offset, .. }) = layout.array {
        move_register(emit, T0, SP);
        let allocate = emit.unique_label("values_allocate");
        let probe = emit.unique_label("values_probe");
        let allocated = emit.unique_label("values_allocated");
        let base_offset = emit.constant(KnownLayoutConstant::VmStackInfoBase)?;
        let stack_space_limit = emit.constant(KnownLayoutConstant::VmStackSpaceLimit)?;
        load(
            emit,
            MemoryWidth::Byte,
            false,
            T1,
            MachineMemoryAddress::offset(INSTRUCTION_POINTER, count_offset as i64),
            T1,
        );
        rv!(emit.output, "slli {}, {}, 3", register T1, register T1);
        add_immediate(emit, T1, T1, fixed_size + 15);
        rv!(emit.output, "andi {}, {}, -16", register T1, register T1);
        // t3 = the new stack pointer.
        rv!(emit.output, "sub {}, {}, {}", register T3, register T0, register T1);
        load(emit, MemoryWidth::DoubleWord, false, T2, MachineMemoryAddress::offset(VM, base_offset), T2);
        rv!(emit.output, "li {}, {}", register AT, immediate stack_space_limit);
        rv!(emit.output, "add {}, {}, {}", register T2, register T2, register AT);
        rv!(emit.output, "bgeu {}, {}, {}", register T3, register T2, label allocate.clone());
        if kind == HelperCallKind::SlowPath {
            vm_pc_arguments(emit);
            direct_call(
                emit,
                Relocation::function_call(crate::identity::ExternalSymbol::new(
                    crate::runtime_interface::STACK_OVERFLOW_SLOW_PATH,
                )),
            );
        } else {
            rv!(emit.output, "li {}, 1", register A0);
        }
        rv!(emit.output, "j {}", label done.clone());
        push(emit, Opcode::Label, vec![MachineOperand::Label(allocate)]);
        // Touch every page on the way down, so the guard page is hit in order.
        push(emit, Opcode::Label, vec![MachineOperand::Label(probe.clone())]);
        rv!(emit.output, "li {}, 4096", register AT);
        rv!(emit.output, "sub {}, {}, {}", register T1, register SP, register AT);
        rv!(emit.output, "bgeu {}, {}, {}", register T3, register T1, label allocated.clone());
        rv!(emit.output, "mv {}, {}", register SP, register T1);
        rv!(emit.output, "sd {}, 0({})", register ZERO, register SP);
        rv!(emit.output, "j {}", label probe);
        push(emit, Opcode::Label, vec![MachineOperand::Label(allocated)]);
        rv!(emit.output, "mv {}, {}", register SP, register T3);
        rv!(emit.output, "sd {}, 0({})", register T0, register SP);
    } else {
        add_immediate(emit, SP, SP, -((fixed_size + 15) & !15));
    }
    let mut input_index = 0;
    for field in &layout.fields {
        if field.mode == ParameterMode::Out {
            continue;
        }
        load_operand_value(emit, T0, T1, field.instruction_offset as i64, field.optional)?;
        if scalar_inputs {
            if let Some(register) = input_registers.get(input_index) {
                move_register(emit, *register, T0);
            } else {
                let offset = (input_index - input_registers.len()) as i64 * 8;
                store(emit, MemoryWidth::DoubleWord, MachineMemoryAddress::offset(SP, offset), T0, T2);
            }
        } else {
            let offset = values_offset + field.value_offset as i64;
            store(emit, MemoryWidth::DoubleWord, MachineMemoryAddress::offset(SP, offset), T0, T2);
        }
        input_index += 1;
    }
    if let Some(SlowPathArray {
        instruction_offset: array_offset,
        count_offset,
        optional,
        ..
    }) = layout.array
    {
        let next = emit.unique_label("array_value_next");
        let end = emit.unique_label("array_values_end");
        // t3 = index, t4 = count, a2 = destination, a3 = operand bytes.
        rv!(emit.output, "li {}, 0", register T3);
        load(
            emit,
            MemoryWidth::Byte,
            false,
            T4,
            MachineMemoryAddress::offset(INSTRUCTION_POINTER, count_offset as i64),
            T4,
        );
        add_immediate(emit, A2, SP, fixed_size);
        add_immediate(emit, A3, INSTRUCTION_POINTER, array_offset as i64);
        push(emit, Opcode::Label, vec![MachineOperand::Label(next.clone())]);
        rv!(emit.output, "bgeu {}, {}, {}", register T3, register T4, label end.clone());
        let ready = emit.unique_label("array_value_ready");
        rv!(emit.output, "add {}, {}, {}", register T1, register A3, register T3);
        rv!(emit.output, "lbu {}, 0({})", register T1, register T1);
        if optional {
            let empty = emit.constant(KnownLayoutConstant::EmptyValue)?;
            rv!(emit.output, "li {}, {}", register T0, immediate empty);
            rv!(emit.output, "li {}, {}", register AT, immediate crate::metadata::NO_OPERAND);
            rv!(emit.output, "beq {}, {}, {}", register T1, register AT, label ready.clone());
        }
        rv!(emit.output, "slli {}, {}, 3", register T1, register T1);
        rv!(emit.output, "add {}, {}, {}", register T1, register VALUES, register T1);
        rv!(emit.output, "ld {}, 0({})", register T0, register T1);
        push(emit, Opcode::Label, vec![MachineOperand::Label(ready)]);
        rv!(emit.output, "slli {}, {}, 3", register T1, register T3);
        rv!(emit.output, "add {}, {}, {}", register T1, register A2, register T1);
        rv!(emit.output, "sd {}, 0({})", register T0, register T1);
        rv!(emit.output, "addi {}, {}, 1", register T3, register T3);
        rv!(emit.output, "j {}", label next);
        push(emit, Opcode::Label, vec![MachineOperand::Label(end)]);
    }
    interpreter_call_arguments(emit);
    add_immediate(emit, A3, SP, values_offset);
    direct_call(emit, function);
    let restore = emit.unique_label("values_restore_stack");
    if layout.fields.iter().any(|field| field.mode != ParameterMode::In) {
        // Normal continuation guarantees the original frame. On exceptions, only input/output operands are valid,
        // and only while that frame lives.
        let exceptional = emit.unique_label("values_exceptional_outputs");
        let execution_context = emit.constant(KnownLayoutConstant::VmRunningExecutionContext)?;
        if kind == HelperCallKind::SlowPath {
            branch_unless_continuation(emit, &exceptional)?;
        } else {
            load(emit, MemoryWidth::DoubleWord, false, T0, MachineMemoryAddress::offset(VM, execution_context), T0);
            rv!(emit.output, "bne {}, {}, {}", register T0, register EXECUTION_CONTEXT, label restore.clone());
            rv!(emit.output, "bnez {}, {}", register A0, label exceptional.clone());
        }
        let copy_outputs = |emit: &mut Emit<'_>, in_out_only: bool| {
            for field in &layout.fields {
                if field.mode == ParameterMode::In || (in_out_only && field.mode != ParameterMode::InOut) {
                    continue;
                }
                let offset = values_offset + field.value_offset as i64;
                load(emit, MemoryWidth::DoubleWord, false, T0, MachineMemoryAddress::offset(SP, offset), T0);
                store_operand_value(emit, T0, T1, field.instruction_offset as i64, field.optional);
            }
        };
        copy_outputs(emit, false);
        if kind == HelperCallKind::SlowPath {
            restore_values_stack(emit, layout.array.is_some(), fixed_size);
            set_instruction_pointer(emit, A0);
            dispatch_from_instruction_pointer(emit, SCRATCH0, SCRATCH1);
        } else {
            rv!(emit.output, "j {}", label restore.clone());
        }
        push(emit, Opcode::Label, vec![MachineOperand::Label(exceptional)]);
        if kind == HelperCallKind::SlowPath && layout.fields.iter().any(|field| field.mode == ParameterMode::InOut) {
            load(emit, MemoryWidth::DoubleWord, false, T0, MachineMemoryAddress::offset(VM, execution_context), T0);
            rv!(emit.output, "bne {}, {}, {}", register T0, register EXECUTION_CONTEXT, label restore.clone());
        }
        copy_outputs(emit, true);
    }
    push(emit, Opcode::Label, vec![MachineOperand::Label(restore)]);
    restore_values_stack(emit, layout.array.is_some(), fixed_size);
    push(emit, Opcode::Label, vec![MachineOperand::Label(done)]);
    Ok(())
}

fn restore_values_stack(emit: &mut Emit<'_>, has_array: bool, fixed_size: i64) {
    if has_array {
        rv!(emit.output, "ld {}, 0({})", register T0, register SP);
        rv!(emit.output, "mv {}, {}", register SP, register T0);
    } else {
        add_immediate(emit, SP, SP, (fixed_size + 15) & !15);
    }
}

fn finish_slow_path_call(
    emit: &mut Emit<'_>,
    dispatch_register: PhysicalRegister,
    dispatch_scratch: PhysicalRegister,
) -> Result<(), CompileError> {
    let [execution_context, executable, _, bytecode, values_offset] = interpreter_layout(emit.runtime, emit.handler)?;
    push(emit, Opcode::Asm("bltz {}, .Lexit"), vec![MachineOperand::PhysicalRegister(A0)]);

    let transfer = emit.unique_label("slow_path_transfer");
    let continuation_bit = emit.constant(KnownLayoutConstant::SlowPathContinuationBit)?;
    branch_bit(emit, A0, continuation_bit, TestCondition::Clear, &transfer);
    set_instruction_pointer(emit, A0);
    dispatch_from_instruction_pointer(emit, dispatch_register, dispatch_scratch);
    push(emit, Opcode::Label, vec![MachineOperand::Label(transfer)]);

    load(
        emit,
        MemoryWidth::DoubleWord,
        false,
        EXECUTION_CONTEXT,
        MachineMemoryAddress::offset(VM, execution_context),
        dispatch_scratch,
    );
    load(
        emit,
        MemoryWidth::DoubleWord,
        false,
        dispatch_register,
        MachineMemoryAddress::offset(EXECUTION_CONTEXT, executable),
        dispatch_scratch,
    );
    load(
        emit,
        MemoryWidth::DoubleWord,
        false,
        PROGRAM_BASE,
        MachineMemoryAddress::offset(dispatch_register, bytecode),
        dispatch_scratch,
    );
    if emit.profiling {
        let dispatch_table_index = emit.constant(KnownLayoutConstant::ExecutableDispatchTableIndex)?;
        let vm_dispatch_tables = emit.constant(KnownLayoutConstant::VmDispatchTables)?;
        let dispatch_table_index_mask = emit.constant(KnownLayoutConstant::DispatchTableIndexMask)?;
        load(
            emit,
            MemoryWidth::Byte,
            false,
            dispatch_scratch,
            MachineMemoryAddress::offset(dispatch_register, dispatch_table_index),
            dispatch_scratch,
        );
        rv!(emit.output, "li {}, {}", register AT, immediate dispatch_table_index_mask);
        rv!(emit.output, "and {}, {}, {}", register dispatch_scratch, register dispatch_scratch, register AT);
        rv!(emit.output, "slli {}, {}, 3", register dispatch_scratch, register dispatch_scratch);
        rv!(emit.output, "add {}, {}, {}", register dispatch_scratch, register VM, register dispatch_scratch);
        load(
            emit,
            MemoryWidth::DoubleWord,
            false,
            DISPATCH_TABLE,
            MachineMemoryAddress::offset(dispatch_scratch, vm_dispatch_tables),
            dispatch_scratch,
        );
    }
    add_immediate(emit, VALUES, EXECUTION_CONTEXT, values_offset);
    set_instruction_pointer(emit, A0);
    dispatch_from_instruction_pointer(emit, dispatch_register, dispatch_scratch);
    Ok(())
}

fn push_parallel_register_moves(
    emit: &mut Emit<'_>,
    requested_moves: &[(PhysicalRegister, PhysicalRegister)],
    scratch: PhysicalRegister,
) {
    for (destination, source) in schedule_parallel_moves(requested_moves, scratch) {
        move_register(emit, destination, source);
    }
}

/// `destination = lhs op rhs` for a 64-bit add, subtract, and, or, or xor, with an immediate or register `rhs`.
fn binary64(
    emit: &mut Emit<'_>,
    operation: BinaryOperation,
    destination: PhysicalRegister,
    lhs: PhysicalRegister,
    rhs: &AllocatedOperand,
    scratch: PhysicalRegister,
) {
    if let AllocatedOperand::Immediate(value) = rhs {
        let immediate = match operation {
            BinaryOperation::Subtract => value.checked_neg(),
            _ => Some(*value),
        };
        if let Some(immediate) = immediate.filter(|value| fits_12_bits(*value)) {
            match operation {
                BinaryOperation::Add | BinaryOperation::Subtract => {
                    rv!(emit.output, "addi {}, {}, {}", register destination, register lhs, immediate immediate)
                }
                BinaryOperation::And => {
                    rv!(emit.output, "andi {}, {}, {}", register destination, register lhs, immediate immediate)
                }
                BinaryOperation::Or => {
                    rv!(emit.output, "ori {}, {}, {}", register destination, register lhs, immediate immediate)
                }
                BinaryOperation::Xor => {
                    rv!(emit.output, "xori {}, {}, {}", register destination, register lhs, immediate immediate)
                }
                BinaryOperation::Multiply => unreachable!("multiplication has its own expansion"),
            }
            return;
        }
    }
    let rhs = operand_value_register(emit, rhs, scratch);
    match operation {
        BinaryOperation::Add => rv!(emit.output, "add {}, {}, {}", register destination, register lhs, register rhs),
        BinaryOperation::Subtract => rv!(emit.output, "sub {}, {}, {}", register destination, register lhs, register rhs),
        BinaryOperation::And => rv!(emit.output, "and {}, {}, {}", register destination, register lhs, register rhs),
        BinaryOperation::Or => rv!(emit.output, "or {}, {}, {}", register destination, register lhs, register rhs),
        BinaryOperation::Xor => rv!(emit.output, "xor {}, {}, {}", register destination, register lhs, register rhs),
        BinaryOperation::Multiply => rv!(emit.output, "mul {}, {}, {}", register destination, register lhs, register rhs),
    }
}

fn multiply(emit: &mut Emit<'_>, operands: &[AllocatedOperand]) {
    match operands {
        [destination, source, scratch] => {
            // A two-operand multiply multiplies the sign-extended low halves, like AArch64's smull.
            let destination = verified_register(destination);
            let source = verified_register(source);
            let scratch = verified_register(scratch);
            sign_extend_32(emit, scratch, source);
            sign_extend_32(emit, destination, destination);
            rv!(emit.output, "mul {}, {}, {}", register destination, register destination, register scratch);
        }
        [destination, source, AllocatedOperand::Immediate(value), _scratch]
            if *value > 0 && (*value as u64).is_power_of_two() =>
        {
            let shift = i64::from((*value as u64).trailing_zeros());
            rv!(emit.output, "slli {}, {}, {}", register verified_register(destination), register verified_register(source), immediate shift);
        }
        [destination, source, multiplier, scratch] => {
            let destination = verified_register(destination);
            let source = verified_register(source);
            let scratch = verified_register(scratch);
            let multiplier = operand_value_register(emit, multiplier, scratch);
            rv!(emit.output, "mul {}, {}, {}", register destination, register source, register multiplier);
        }
        _ => unreachable!("allocated operation and operands were verified"),
    }
}

impl Backend for Riscv64Backend {
    fn branch_float(
        &self,
        emit: &mut Emit<'_>,
        lhs: PhysicalRegister,
        rhs: PhysicalRegister,
        _emit_compare: bool,
        condition: FloatCondition,
        target: &Label,
    ) {
        // Every condition but Unordered is false for unordered operands, like AArch64's after fcmp.
        let target = target.clone();
        match condition {
            FloatCondition::Unordered => {
                rv!(emit.output, "feq.d {}, {}, {}", register AT, register lhs, register lhs);
                rv!(emit.output, "beqz {}, {}", register AT, label target.clone());
                rv!(emit.output, "feq.d {}, {}, {}", register AT, register rhs, register rhs);
                rv!(emit.output, "beqz {}, {}", register AT, label target);
                return;
            }
            FloatCondition::Equal => rv!(emit.output, "feq.d {}, {}, {}", register AT, register lhs, register rhs),
            FloatCondition::Less => rv!(emit.output, "flt.d {}, {}, {}", register AT, register lhs, register rhs),
            FloatCondition::LessOrEqual => rv!(emit.output, "fle.d {}, {}, {}", register AT, register lhs, register rhs),
            FloatCondition::Greater => rv!(emit.output, "flt.d {}, {}, {}", register AT, register rhs, register lhs),
            FloatCondition::GreaterOrEqual => {
                rv!(emit.output, "fle.d {}, {}, {}", register AT, register rhs, register lhs)
            }
        }
        rv!(emit.output, "bnez {}, {}", register AT, label target);
    }

    fn branch_zero(
        &self,
        emit: &mut Emit<'_>,
        value: PhysicalRegister,
        width: IntegerWidth,
        condition: ZeroCondition,
        target: &Label,
    ) {
        let value = match width {
            IntegerWidth::U64 => value,
            _ => {
                sign_extend_32(emit, AT, value);
                AT
            }
        };
        branch_if_zero(emit, value, condition == ZeroCondition::Zero, target);
    }

    fn branch_sign(
        &self,
        emit: &mut Emit<'_>,
        value: PhysicalRegister,
        width: IntegerWidth,
        condition: SignCondition,
        target: &Label,
    ) {
        let value = match width {
            IntegerWidth::U64 => value,
            _ => {
                sign_extend_32(emit, AT, value);
                AT
            }
        };
        match condition {
            SignCondition::Negative => rv!(emit.output, "bltz {}, {}", register value, label target.clone()),
            SignCondition::NotNegative => rv!(emit.output, "bgez {}, {}", register value, label target.clone()),
        }
    }

    fn box_int32(
        &self,
        emit: &mut Emit<'_>,
        destination: PhysicalRegister,
        source: PhysicalRegister,
        clean: bool,
    ) -> Result<(), CompileError> {
        if clean {
            move_register(emit, destination, source);
        } else {
            zero_extend_32(emit, destination, source);
        }
        rv!(emit.output, "or {}, {}, {}", register destination, register destination, register BOXED_INT32_BITS);
        Ok(())
    }

    fn update_bit(&self, emit: &mut Emit<'_>, destination: PhysicalRegister, bit: u32, operation: Operation) {
        let bit_value = (1_u64 << bit) as i64;
        if operation == Operation::ToggleBit {
            if fits_12_bits(bit_value) {
                rv!(emit.output, "xori {}, {}, {}", register destination, register destination, immediate bit_value);
            } else {
                rv!(emit.output, "li {}, {}", register AT, immediate bit_value);
                rv!(emit.output, "xor {}, {}, {}", register destination, register destination, register AT);
            }
        } else if fits_12_bits(!bit_value) {
            rv!(emit.output, "andi {}, {}, {}", register destination, register destination, immediate !bit_value);
        } else {
            rv!(emit.output, "li {}, {}", register AT, immediate !bit_value);
            rv!(emit.output, "and {}, {}, {}", register destination, register destination, register AT);
        }
    }

    fn extract_tag(&self, emit: &mut Emit<'_>, destination: PhysicalRegister, source: PhysicalRegister) {
        rv!(emit.output, "srli {}, {}, 48", register destination, register source);
    }

    fn unbox_object(
        &self,
        emit: &mut Emit<'_>,
        destination: PhysicalRegister,
        source: PhysicalRegister,
    ) -> Result<(), CompileError> {
        let mask = emit.constant(KnownLayoutConstant::HeapRegionOffsetMask)? as u64;
        if mask != 0 && (mask.wrapping_add(1)).is_power_of_two() {
            let shift = i64::from(mask.leading_zeros());
            rv!(emit.output, "slli {}, {}, {}", register destination, register source, immediate shift);
            rv!(emit.output, "srli {}, {}, {}", register destination, register destination, immediate shift);
        } else {
            rv!(emit.output, "li {}, {}", register AT, immediate mask as i64);
            rv!(emit.output, "and {}, {}, {}", register destination, register source, register AT);
        }
        rv!(emit.output, "add {}, {}, {}", register destination, register destination, register HEAP_REGION_BASE);
        Ok(())
    }

    fn decompress_cell_pointer(
        &self,
        emit: &mut Emit<'_>,
        destination: PhysicalRegister,
        source: PhysicalRegister,
        nullable: bool,
    ) {
        rv!(emit.output, "slli {}, {}, 32", register AT, register source);
        rv!(emit.output, "srli {}, {}, 29", register AT, register AT);
        if !nullable {
            rv!(emit.output, "add {}, {}, {}", register destination, register HEAP_REGION_BASE, register AT);
            return;
        }
        let done = emit.unique_label("decompressed");
        rv!(emit.output, "mv {}, {}", register destination, register AT);
        rv!(emit.output, "beqz {}, {}", register AT, label done.clone());
        rv!(emit.output, "add {}, {}, {}", register destination, register HEAP_REGION_BASE, register AT);
        push(emit, Opcode::Label, vec![MachineOperand::Label(done)]);
    }

    fn float_operation(
        &self,
        emit: &mut Emit<'_>,
        _opcode: ArchitectureOpcode,
        operation: FloatingPointOperation,
        operands: &[AllocatedOperand],
    ) {
        use crate::intrinsic::FloatBinaryOperation;
        let [destination, source] = operands.physical_registers();
        match operation {
            FloatingPointOperation::Binary(operation) => {
                let template = match operation {
                    FloatBinaryOperation::Add => "fadd.d {}, {}, {}",
                    FloatBinaryOperation::Subtract => "fsub.d {}, {}, {}",
                    FloatBinaryOperation::Multiply => "fmul.d {}, {}, {}",
                    FloatBinaryOperation::Divide => "fdiv.d {}, {}, {}",
                };
                push(
                    emit,
                    Opcode::Asm(template),
                    vec![
                        MachineOperand::PhysicalRegister(destination),
                        MachineOperand::PhysicalRegister(destination),
                        MachineOperand::PhysicalRegister(source),
                    ],
                );
            }
            FloatingPointOperation::Unary(FloatUnaryOperation::SquareRoot) => {
                rv!(emit.output, "fsqrt.d {}, {}", register destination, register source);
            }
            FloatingPointOperation::Unary(operation @ (FloatUnaryOperation::Floor | FloatUnaryOperation::Ceil)) => {
                // Values of magnitude 2^52 and up (and NaN) are already integral; the rest round through an integer,
                // keeping the sign so that results of zero keep the sign of the input.
                let done = emit.unique_label("rounded");
                rv!(emit.output, "fabs.d {}, {}", register FT9, register source);
                rv!(emit.output, "li {}, 0x4330000000000000", register AT);
                rv!(emit.output, "fmv.d.x {}, {}", register FT10, register AT);
                rv!(emit.output, "flt.d {}, {}, {}", register AT, register FT9, register FT10);
                rv!(emit.output, "fmv.d {}, {}", register FT8, register source);
                rv!(emit.output, "beqz {}, {}", register AT, label done.clone());
                if operation == FloatUnaryOperation::Floor {
                    rv!(emit.output, "fcvt.l.d {}, {}, rdn", register AT, register source);
                } else {
                    rv!(emit.output, "fcvt.l.d {}, {}, rup", register AT, register source);
                }
                rv!(emit.output, "fcvt.d.l {}, {}", register FT8, register AT);
                rv!(emit.output, "fsgnj.d {}, {}, {}", register FT8, register FT8, register source);
                push(emit, Opcode::Label, vec![MachineOperand::Label(done)]);
                rv!(emit.output, "fmv.d {}, {}", register destination, register FT8);
            }
            FloatingPointOperation::Convert(conversion) => match conversion {
                IntrinsicFloatConversion::Int32ToFloat64 => {
                    rv!(emit.output, "fcvt.d.w {}, {}", register destination, register source)
                }
                IntrinsicFloatConversion::Uint32ToFloat64 => {
                    rv!(emit.output, "fcvt.d.wu {}, {}", register destination, register source)
                }
                IntrinsicFloatConversion::Int64ToFloat64 => {
                    rv!(emit.output, "fcvt.d.l {}, {}", register destination, register source)
                }
                IntrinsicFloatConversion::Float32ToFloat64 => {
                    rv!(emit.output, "fcvt.d.s {}, {}", register destination, register source)
                }
                IntrinsicFloatConversion::Float64ToFloat32 => {
                    rv!(emit.output, "fcvt.s.d {}, {}", register destination, register source)
                }
                IntrinsicFloatConversion::Float64ToInt32
                | IntrinsicFloatConversion::Float64ToInt64
                | IntrinsicFloatConversion::JavaScriptToInt32 => {
                    unreachable!("checked conversions have their own expansion")
                }
            },
            FloatingPointOperation::CanonicalizeNan => unreachable!("NaN canonicalization has its own expansion"),
        }
    }

    fn checked_float_conversion(
        &self,
        emit: &mut Emit<'_>,
        operation: FloatingPointOperation,
        destination: PhysicalRegister,
        source: PhysicalRegister,
        scratches: &[AllocatedOperand],
        failure: &Label,
    ) {
        let [fpr_scratch] = scratches.physical_registers();
        let failure = failure.clone();
        if operation == FloatingPointOperation::Convert(IntrinsicFloatConversion::Float64ToInt64) {
            rv!(emit.output, "fcvt.l.d {}, {}, rtz", register destination, register source);
            // Reject saturation to i64::MAX, which rounds back to +2^63 as a double.
            rv!(emit.output, "addi {}, {}, 1", register AT, register destination);
            rv!(emit.output, "blt {}, {}, {}", register AT, register destination, label failure.clone());
            rv!(emit.output, "fcvt.d.l {}, {}", register fpr_scratch, register destination);
        } else {
            rv!(emit.output, "fcvt.w.d {}, {}, rtz", register destination, register source);
            rv!(emit.output, "fcvt.d.w {}, {}", register fpr_scratch, register destination);
            zero_extend_32(emit, destination, destination);
        }
        rv!(emit.output, "feq.d {}, {}, {}", register AT, register source, register fpr_scratch);
        rv!(emit.output, "beqz {}, {}", register AT, label failure);
    }

    fn helper_call(&self, emit: &mut Emit<'_>, function: Relocation, _argument_count: usize) {
        direct_call(emit, function);
    }

    fn interpreter_call(&self, emit: &mut Emit<'_>, function: Relocation) -> Result<(), CompileError> {
        call_with_values(emit, function, crate::target::backend::HelperCallKind::Try)
    }

    fn raw_native_call(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) {
        let [function, scratch] = [operands.physical_register(0), operands.physical_register(3)];
        move_register(emit, scratch, function);
        move_register(emit, A0, VM);
        rv!(emit.output, "jalr {}", register scratch);
    }

    fn slow_path_call(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        let function = operands.relocation(0);
        let [dispatch_register, dispatch_scratch] = [operands.physical_register(1), operands.physical_register(2)];
        vm_pc_arguments(emit);
        store_slow_path_program_counter(emit, dispatch_scratch)?;
        call_with_values(emit, function, crate::target::backend::HelperCallKind::SlowPath)?;
        finish_slow_path_call(emit, dispatch_register, dispatch_scratch)
    }

    fn binary_slow_path_call(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        let function = operands.relocation(0);
        let [destination, lhs, rhs] = [
            operands.physical_register(1),
            operands.physical_register(2),
            operands.physical_register(3),
        ];
        let [dispatch_register, dispatch_scratch] = [operands.physical_register(4), operands.physical_register(5)];
        let length = emit.binary_slow_path_instruction_length()?;

        rv!(emit.output, "addi {}, {}, -16", register SP, register SP);
        rv!(emit.output, "sw {}, 8({})", register destination, register SP);
        push_parallel_register_moves(emit, &[(A3, lhs), (A4, rhs)], dispatch_scratch);
        rv!(emit.output, "li {}, {}", register A5, immediate length);
        rv!(emit.output, "mv {}, {}", register A2, register SP);
        vm_pc_arguments(emit);
        store_slow_path_program_counter(emit, dispatch_scratch)?;
        direct_call(emit, function);
        let restore = emit.unique_label("binary_result_restore");
        branch_unless_continuation(emit, &restore)?;
        rv!(emit.output, "lwu {}, 8({})", register T0, register SP);
        rv!(emit.output, "ld {}, 0({})", register T1, register SP);
        rv!(emit.output, "slli {}, {}, 3", register T0, register T0);
        rv!(emit.output, "add {}, {}, {}", register T0, register VALUES, register T0);
        rv!(emit.output, "sd {}, 0({})", register T1, register T0);
        rv!(emit.output, "addi {}, {}, 16", register SP, register SP);
        set_instruction_pointer(emit, A0);
        dispatch_from_instruction_pointer(emit, dispatch_register, dispatch_scratch);
        push(emit, Opcode::Label, vec![MachineOperand::Label(restore)]);
        rv!(emit.output, "addi {}, {}, 16", register SP, register SP);
        finish_slow_path_call(emit, dispatch_register, dispatch_scratch)
    }

    fn jump_slow_path_call(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        let function = operands.relocation(0);
        let [lhs, rhs, true_target, false_target] = [
            operands.physical_register(1),
            operands.physical_register(2),
            operands.physical_register(3),
            operands.physical_register(4),
        ];
        let [dispatch_register, dispatch_scratch] = [operands.physical_register(5), operands.physical_register(6)];
        push_parallel_register_moves(
            emit,
            &[(A2, lhs), (A3, rhs), (A4, true_target), (A5, false_target)],
            dispatch_scratch,
        );
        vm_pc_arguments(emit);
        store_slow_path_program_counter(emit, dispatch_scratch)?;
        direct_call(emit, function);
        finish_slow_path_call(emit, dispatch_register, dispatch_scratch)
    }

    fn dispatch_current(&self, emit: &mut Emit<'_>, scratches: &[AllocatedOperand]) -> Result<(), CompileError> {
        let [opcode_scratch, target_scratch] = scratches.physical_registers();
        if emit.profile.program_counter_addressing() == crate::profile::ProgramCounterAddressing::BaseRelative {
            set_instruction_pointer(emit, PROGRAM_COUNTER);
        }
        dispatch_from_instruction_pointer(emit, opcode_scratch, target_scratch);
        Ok(())
    }

    fn dispatch_variable(
        &self,
        emit: &mut Emit<'_>,
        size: PhysicalRegister,
        scratches: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let [opcode_scratch, target_scratch] = scratches.physical_registers();
        if emit.profile.program_counter_addressing() == crate::profile::ProgramCounterAddressing::Absolute {
            rv!(emit.output, "add {}, {}, {}", register INSTRUCTION_POINTER, register INSTRUCTION_POINTER, register size);
        } else {
            rv!(emit.output, "slli {}, {}, 32", register AT, register size);
            rv!(emit.output, "srli {}, {}, 32", register AT, register AT);
            rv!(emit.output, "add {}, {}, {}", register INSTRUCTION_POINTER, register INSTRUCTION_POINTER, register AT);
        }
        dispatch_from_instruction_pointer(emit, opcode_scratch, target_scratch);
        Ok(())
    }

    fn dispatch_next(
        &self,
        emit: &mut Emit<'_>,
        size: u32,
        scratches: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let [opcode_scratch, target_scratch] = scratches.physical_registers();
        let size = i64::from(size);
        if !fits_12_bits(size) {
            return finalize_error(emit.handler, "RISC-V next-dispatch size exceeds its immediate range");
        }
        rv!(emit.output, "lbu {}, {}", register opcode_scratch, address MachineMemoryAddress::offset(INSTRUCTION_POINTER, size));
        rv!(emit.output, "addi {}, {}, {}", register INSTRUCTION_POINTER, register INSTRUCTION_POINTER, immediate size);
        dispatch_tail(emit, opcode_scratch, target_scratch);
        Ok(())
    }

    fn finalize_nonzero_assertion(
        &self,
        emit: &mut Emit<'_>,
        operands: &[AllocatedOperand],
        failure_label: Option<Label>,
    ) -> Result<(), CompileError> {
        let Some(failure_label) = failure_label else {
            return Ok(());
        };
        rv!(emit.output, "beqz {}, {}", register operands.physical_register(0), label failure_label.clone());
        append_assertion_trap(emit, failure_label);
        Ok(())
    }

    fn finalize_scalar_compare_branch(
        &self,
        emit: &mut Emit<'_>,
        operation: Operation,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let (width, condition) = operation.scalar_branch().expect("allocated scalar branch was verified");
        if let [
            AllocatedOperand::Immediate(lhs),
            AllocatedOperand::Immediate(rhs),
            _scratch,
            AllocatedOperand::Label(target),
        ] = operands
        {
            let mask = mask_for(width);
            let equal = (*lhs as u64 & mask) == (*rhs as u64 & mask);
            if condition == ScalarBranchCondition::Equal && equal
                || condition == ScalarBranchCondition::NotEqual && !equal
            {
                push(emit, Opcode::Branch, vec![MachineOperand::Label(target.clone())]);
            }
            return Ok(());
        }
        let (lhs, rhs) = if let Some(lhs) = operands.operand(0).physical_register() {
            (lhs, operands.operand(1).clone())
        } else if matches!(operation, Operation::Branch(BranchOperation::Equality { .. }))
            && let Some(rhs) = operands.operand(1).physical_register()
        {
            (rhs, operands.operand(0).clone())
        } else {
            return emit.error("scalar comparison requires at least one register operand");
        };
        let scratch = operands.physical_register(2);
        let target = operands.label(3);
        if width == IntegerWidth::U64 {
            let rhs = operand_value_register(emit, &rhs, scratch);
            branch_compare(emit, condition, lhs, rhs, &target);
            return Ok(());
        }
        // Narrower comparisons compare sign-extended low words, which orders them like the words themselves for
        // signed and unsigned conditions alike.
        let rhs = match rhs {
            AllocatedOperand::Immediate(value) => {
                let value = (value as u64 & u32::MAX as u64) as u32 as i32 as i64;
                immediate_register(emit, value, scratch)
            }
            rhs => {
                sign_extend_32(emit, scratch, verified_register(&rhs));
                scratch
            }
        };
        sign_extend_32(emit, AT, lhs);
        branch_compare(emit, condition, AT, rhs, &target);
        Ok(())
    }

    fn finalize_bit_branch(
        &self,
        emit: &mut Emit<'_>,
        operation: Operation,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let condition = match operation {
            Operation::Branch(BranchOperation::Bits {
                width: MemoryWidth::DoubleWord,
                condition,
            }) => condition,
            Operation::Branch(BranchOperation::Bit(condition)) => condition,
            _ => unreachable!("allocated operation and operands were verified"),
        };
        match (operation, operands) {
            (Operation::Branch(BranchOperation::Bits { .. }), [value, mask, scratch, AllocatedOperand::Label(target)]) => {
                let value = verified_register(value);
                let scratch = verified_register(scratch);
                if let AllocatedOperand::Immediate(mask) = mask {
                    let unsigned_mask = *mask as u64;
                    if unsigned_mask.is_power_of_two() {
                        branch_bit(emit, value, i64::from(unsigned_mask.trailing_zeros()), condition, target);
                        return Ok(());
                    }
                    if fits_12_bits(*mask) {
                        rv!(emit.output, "andi {}, {}, {}", register AT, register value, immediate *mask);
                    } else {
                        rv!(emit.output, "li {}, {}", register scratch, immediate *mask);
                        rv!(emit.output, "and {}, {}, {}", register AT, register value, register scratch);
                    }
                } else {
                    rv!(emit.output, "and {}, {}, {}", register AT, register value, register verified_register(mask));
                }
                branch_if_zero(emit, AT, condition == TestCondition::Clear, target);
            }
            (_, [value, AllocatedOperand::Immediate(bit), AllocatedOperand::Label(target)]) => {
                branch_bit(emit, verified_register(value), *bit, condition, target);
            }
            _ => unreachable!("allocated operation and operands were verified"),
        }
        Ok(())
    }

    fn finalize_value_representation_branch(
        &self,
        emit: &mut Emit<'_>,
        operation: Operation,
        operands: &[AllocatedOperand],
    ) {
        let value = operands.physical_register(0);
        let representation = operands.immediate(1);
        let scratch = operands.physical_register(2);
        let (condition, compared) = match operation {
            Operation::Branch(BranchOperation::Tag(condition)) => {
                // The contract has one scratch, like AArch64's, which compares against the shifted value directly; the
                // tag goes into the reserved instruction-expansion scratch.
                rv!(emit.output, "srli {}, {}, 48", register scratch, register value);
                (condition, (scratch, immediate_register(emit, representation, SCRATCH1)))
            }
            Operation::Branch(BranchOperation::Singleton(condition)) => {
                (condition, (value, immediate_register(emit, representation, scratch)))
            }
            _ => unreachable!("allocated operation and operands were verified"),
        };
        let target = operands.label(3);
        let condition = condition.select(ScalarBranchCondition::Equal, ScalarBranchCondition::NotEqual);
        branch_compare(emit, condition, compared.0, compared.1, &target);
    }

    fn branch_memory(
        &self,
        emit: &mut Emit<'_>,
        operation: Operation,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        use crate::target::description::MemoryBranchKind;

        let kind = operation.memory_branch().expect("allocated memory branch was verified");
        let is_test = matches!(kind, MemoryBranchKind::TestByte(_));
        let address = machine_address(operands.operand(0));
        let branch = memory_branch(operation, operands, is_test.then_some(3), emit.handler)?;
        let load_scratch = operands.physical_register(2);
        let target = operands.label(if is_test { 4 } else { 3 });
        let (width, signed) = match branch {
            MemoryBranch::CompareRegister {
                width: IntegerWidth::U32,
                ..
            } => (MemoryWidth::Word, true),
            MemoryBranch::CompareRegister {
                width: IntegerWidth::U64,
                ..
            } => (MemoryWidth::DoubleWord, false),
            MemoryBranch::CompareRegister { .. } => {
                return emit.error("RISC-V memory comparison width must be 32 or 64 bits");
            }
            MemoryBranch::CompareByte { .. } | MemoryBranch::TestByte { .. } => (MemoryWidth::Byte, false),
        };
        load(emit, width, signed, load_scratch, address, load_scratch);
        match branch {
            MemoryBranch::CompareRegister { width, condition, rhs } => {
                let rhs = if width == IntegerWidth::U32 {
                    sign_extend_32(emit, AT, rhs);
                    AT
                } else {
                    rhs
                };
                let condition = condition.select(ScalarBranchCondition::Equal, ScalarBranchCondition::NotEqual);
                branch_compare(emit, condition, load_scratch, rhs, &target);
            }
            MemoryBranch::CompareByte { condition, immediate } => {
                let rhs = immediate_register(emit, immediate & 0xff, AT);
                let condition = condition.select(ScalarBranchCondition::Equal, ScalarBranchCondition::NotEqual);
                branch_compare(emit, condition, load_scratch, rhs, &target);
            }
            MemoryBranch::TestByte {
                condition, immediate, ..
            } => {
                rv!(emit.output, "andi {}, {}, {}", register load_scratch, register load_scratch, immediate immediate & 0xff);
                branch_if_zero(emit, load_scratch, condition == TestCondition::Clear, &target);
            }
        }
        Ok(())
    }

    fn finalize_any_equal_branch(
        &self,
        emit: &mut Emit<'_>,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let [value, comparison_values @ .., scratch, AllocatedOperand::Label(target)] = operands else {
            unreachable!("allocated operand shape was verified");
        };
        let value = verified_register(value);
        let scratch = verified_register(scratch);
        for comparison_value in comparison_values {
            let rhs = operand_value_register(emit, comparison_value, scratch);
            rv!(emit.output, "beq {}, {}, {}", register value, register rhs, label target.clone());
        }
        Ok(())
    }

    fn finalize_canonicalize_nan(
        &self,
        emit: &mut Emit<'_>,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let (fixup_label, return_label) = emit.unique_label_pair("canon_nan");
        let [destination, source] = operands.physical_registers();
        rv!(emit.output, "fmv.x.d {}, {}", register destination, register source);
        rv!(emit.output, "feq.d {}, {}, {}", register AT, register source, register source);
        rv!(emit.output, "beqz {}, {}", register AT, label fixup_label.clone());
        push(emit, Opcode::Label, vec![MachineOperand::Label(return_label.clone())]);
        emit.cold.push(MachineInstruction {
            opcode: MachineOpcode::Riscv64(Opcode::Label),
            operands: vec![MachineOperand::Label(fixup_label)],
        });
        rv!(emit.cold, "fmv.x.d {}, {}", register destination, register CANONICAL_NAN);
        emit.cold.push(MachineInstruction {
            opcode: MachineOpcode::Riscv64(Opcode::Branch),
            operands: vec![MachineOperand::Label(return_label)],
        });
        Ok(())
    }

    fn move_instruction(
        &self,
        emit: &mut Emit<'_>,
        opcode: ArchitectureOpcode,
        width: IntegerWidth,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        if opcode == ArchitectureOpcode::Riscv64(Opcode::Pseudo) {
            move_immediate(emit, operands.physical_register(0), operands.immediate(1), width);
            return Ok(());
        }
        let [destination, source] = operands.physical_registers();
        if width == IntegerWidth::U32 {
            zero_extend_32(emit, destination, source);
        } else {
            move_register(emit, destination, source);
        }
        Ok(())
    }

    fn finalize_effective_address(
        &self,
        emit: &mut Emit<'_>,
        _opcode: ArchitectureOpcode,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let destination = operands.physical_register(0);
        match operands.operand(1) {
            AllocatedOperand::Address(address) => compute_address(emit, destination, address.clone()),
            source => move_register(emit, destination, verified_register(source)),
        }
        Ok(())
    }

    fn finalize_vm_load(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) {
        move_register(emit, operands.physical_register(0), VM);
    }

    fn finalize_cage_offset_mask(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) {
        let destination = operands.physical_register(0);
        rv!(emit.output, "and {}, {}, {}", register destination, register destination, register CAGE_OFFSET_MASK);
    }

    fn finalize_program_counter_load(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) {
        // ip holds `pb + pc`, so the program counter is the distance between it and the bytecode base.
        let destination = operands.physical_register(0);
        rv!(emit.output, "sub {}, {}, {}", register destination, register INSTRUCTION_POINTER, register PROGRAM_BASE);
        zero_extend_32(emit, destination, destination);
    }

    fn finalize_operand_store(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        let offset = operands.immediate(0);
        let source = operands.operand(1);
        let [index, secondary_scratch] = [operands.physical_register(2), operands.physical_register(3)];
        let source = match source {
            AllocatedOperand::Immediate(value) => immediate_register(emit, *value, secondary_scratch),
            source => verified_register(source),
        };
        load(
            emit,
            MemoryWidth::Byte,
            false,
            index,
            MachineMemoryAddress::offset(INSTRUCTION_POINTER, offset),
            index,
        );
        rv!(emit.output, "slli {}, {}, 3", register index, register index);
        rv!(emit.output, "add {}, {}, {}", register index, register VALUES, register index);
        rv!(emit.output, "sd {}, 0({})", register source, register index);
        Ok(())
    }

    fn finalize_label_load(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        let destination = operands.physical_register(0);
        let offset = operands.immediate(1);
        let scratch = operands.physical_register(2);
        load(
            emit,
            MemoryWidth::Word,
            false,
            destination,
            MachineMemoryAddress::offset(INSTRUCTION_POINTER, offset),
            scratch,
        );
        Ok(())
    }

    fn goto_handler(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        let [target, opcode_scratch, target_scratch] = operands.physical_registers();
        if emit.profile.program_counter_addressing() == crate::profile::ProgramCounterAddressing::Absolute {
            move_register(emit, INSTRUCTION_POINTER, target);
        } else {
            set_instruction_pointer(emit, target);
        }
        dispatch_from_instruction_pointer(emit, opcode_scratch, target_scratch);
        Ok(())
    }

    fn dispatch_secondary(&self, emit: &mut Emit<'_>, _operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        emit.error("secondary dispatch is not implemented for RISC-V")
    }

    fn goto_bytecode_target(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) -> Result<(), CompileError> {
        let offset = operands.immediate(0);
        let [bytecode_target_scratch, opcode_scratch, dispatch_target_scratch] = [
            operands.physical_register(1),
            operands.physical_register(2),
            operands.physical_register(3),
        ];
        load(
            emit,
            MemoryWidth::Word,
            false,
            bytecode_target_scratch,
            MachineMemoryAddress::offset(INSTRUCTION_POINTER, offset),
            bytecode_target_scratch,
        );
        set_instruction_pointer(emit, bytecode_target_scratch);
        dispatch_from_instruction_pointer(emit, opcode_scratch, dispatch_target_scratch);
        Ok(())
    }

    fn finalize_execution_context_store(
        &self,
        emit: &mut Emit<'_>,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let address = machine_address(operands.operand(0));
        let address_scratch = operands.physical_register(2);
        store(emit, MemoryWidth::DoubleWord, address, EXECUTION_CONTEXT, address_scratch);
        Ok(())
    }

    fn finalize_indexed_offset_store(&self, emit: &mut Emit<'_>, operands: &[AllocatedOperand]) {
        let [base, index, source, address_scratch] = [0, 1, 4, 5].map(|index| operands.physical_register(index));
        let [scale, offset] = [2, 3].map(|index| operands.immediate(index));
        compute_address(emit, address_scratch, MachineMemoryAddress::scaled(base, index, scale, offset));
        rv!(emit.output, "sd {}, 0({})", register source, register address_scratch);
    }

    fn finalize_memory_increment(
        &self,
        emit: &mut Emit<'_>,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let address = machine_address(operands.operand(0));
        let value_scratch = operands.physical_register(1);
        let address_scratch = operands.physical_register(2);
        let address = resolve_address(emit, address, address_scratch);
        load_with(emit, MemoryWidth::Word, false, value_scratch, address.clone());
        rv!(emit.output, "addiw {}, {}, 1", register value_scratch, register value_scratch);
        store_with(emit, MemoryWidth::Word, value_scratch, address);
        Ok(())
    }

    fn finalize_memory_update(
        &self,
        emit: &mut Emit<'_>,
        operation: BinaryOperation,
        width: MemoryWidth,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let address = machine_address(operands.operand(0));
        let source = operands.operand(1);
        let value_scratch = operands.physical_register(2);
        let address_scratch = operands.physical_register(3);
        let address = resolve_address(emit, address, address_scratch);
        load_with(emit, width, false, value_scratch, address.clone());
        match operation {
            BinaryOperation::Or | BinaryOperation::Subtract => {
                binary64(emit, operation, value_scratch, value_scratch, source, AT);
            }
            _ => unreachable!("memory updates only OR or subtract"),
        }
        store_with(emit, width, value_scratch, address);
        Ok(())
    }

    fn finalize_scalar_load(
        &self,
        emit: &mut Emit<'_>,
        _opcode: ArchitectureOpcode,
        width: MemoryWidth,
        signed: bool,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        if width == MemoryWidth::Vector {
            return vector_error(emit);
        }
        let destination = operands.physical_register(0);
        let address = machine_address(operands.operand(1));
        let address_scratch = operands.physical_register(2);
        load(emit, width, signed, destination, address, address_scratch);
        if signed && matches!(width, MemoryWidth::Byte | MemoryWidth::HalfWord) {
            // AArch64 sign-extends byte and half-word loads to 32 bits only.
            zero_extend_32(emit, destination, destination);
        }
        Ok(())
    }

    fn finalize_scalar_store(
        &self,
        emit: &mut Emit<'_>,
        _opcode: ArchitectureOpcode,
        width: MemoryWidth,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        if width == MemoryWidth::Vector {
            return vector_error(emit);
        }
        let address = machine_address(operands.operand(0));
        let value_scratch = operands.physical_register(2);
        let address_scratch = operands.physical_register(3);
        let source = match operands.operand(1) {
            AllocatedOperand::Immediate(value) => immediate_register(emit, *value, value_scratch),
            source => verified_register(source),
        };
        store(emit, width, address, source, address_scratch);
        Ok(())
    }

    fn finalize_pair_load(
        &self,
        emit: &mut Emit<'_>,
        width: PairWidth,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let ([first, second], address, [base_scratch, _address_scratch]) =
            pair_access::<2>(operands, width, true, emit.handler)?;
        let element_size = pair_element_size(width);
        let memory_width = MemoryWidth::from(width);
        let mut address = resolve_address(emit, address, base_scratch);
        let mut offset = address.displacement.unwrap_or(0);
        if !fits_12_bits(offset + element_size) {
            compute_address(emit, base_scratch, address);
            address = MachineMemoryAddress::base(base_scratch);
            offset = 0;
        }
        let base = address.base;
        let first_address = MachineMemoryAddress::offset(base, offset);
        let second_address = MachineMemoryAddress::offset(base, offset + element_size);
        if first == base {
            load_with(emit, memory_width, false, second, second_address);
            load_with(emit, memory_width, false, first, first_address);
        } else {
            load_with(emit, memory_width, false, first, first_address);
            load_with(emit, memory_width, false, second, second_address);
        }
        Ok(())
    }

    fn finalize_pair_store(
        &self,
        emit: &mut Emit<'_>,
        width: PairWidth,
        indexed: bool,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        if indexed {
            let ([base, index], scale, [first, second], [address_scratch]) =
                decode_indexed_pair_store::<1>(operands, width, emit.handler)?;
            compute_address(emit, address_scratch, MachineMemoryAddress::scaled(base, index, scale, 0));
            rv!(emit.output, "sd {}, 0({})", register first, register address_scratch);
            rv!(emit.output, "sd {}, 8({})", register second, register address_scratch);
            return Ok(());
        }
        let ([first, second], address, [_value_scratch, address_scratch]) =
            pair_access::<2>(operands, width, false, emit.handler)?;
        let element_size = pair_element_size(width);
        let memory_width = MemoryWidth::from(width);
        let mut address = resolve_address(emit, address, address_scratch);
        if !fits_12_bits(address.displacement.unwrap_or(0) + element_size) {
            compute_address(emit, address_scratch, address);
            address = MachineMemoryAddress::base(address_scratch);
        }
        let offset = address.displacement.unwrap_or(0);
        store_with(emit, memory_width, first, MachineMemoryAddress::offset(address.base, offset));
        store_with(emit, memory_width, second, MachineMemoryAddress::offset(address.base, offset + element_size));
        Ok(())
    }

    fn finalize_or32_branch(
        &self,
        emit: &mut Emit<'_>,
        condition: SignCondition,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let [destination, lhs, rhs, scratch, AllocatedOperand::Label(target)] = operands else {
            unreachable!("allocated OR-branch operands were verified");
        };
        self.finalize_binary_operation(
            emit,
            BinaryOperation::Or,
            IntegerWidth::U32,
            &[destination.clone(), lhs.clone(), rhs.clone(), scratch.clone()],
        )?;
        let destination = verified_register(destination);
        self.branch_sign(emit, destination, IntegerWidth::U32, condition, target);
        Ok(())
    }

    fn add_subtract(
        &self,
        emit: &mut Emit<'_>,
        opcode: ArchitectureOpcode,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        let Opcode::AddSubtract64(subtract) = opcode.riscv64() else {
            unreachable!("64-bit add and subtract select AddSubtract64");
        };
        let destination = operands.physical_register(0);
        let scratch = operands.physical_register(2);
        let operation = if subtract {
            BinaryOperation::Subtract
        } else {
            BinaryOperation::Add
        };
        if !matches!(operands.operand(1), AllocatedOperand::Immediate(0)) {
            binary64(emit, operation, destination, destination, operands.operand(1), scratch);
        }
        Ok(())
    }

    fn finalize_binary_operation(
        &self,
        emit: &mut Emit<'_>,
        operation: BinaryOperation,
        width: IntegerWidth,
        operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        match (operation, width, operands) {
            (_, IntegerWidth::U32, [destination, lhs, rhs, scratch]) => {
                let destination = verified_register(destination);
                let lhs = verified_register(lhs);
                let scratch = verified_register(scratch);
                let rhs = match rhs {
                    AllocatedOperand::Immediate(value) => immediate_register(emit, *value as u32 as i32 as i64, scratch),
                    rhs => verified_register(rhs),
                };
                let template = match operation {
                    BinaryOperation::Add => "addw {}, {}, {}",
                    BinaryOperation::Subtract => "subw {}, {}, {}",
                    BinaryOperation::Multiply => "mulw {}, {}, {}",
                    BinaryOperation::And => "and {}, {}, {}",
                    BinaryOperation::Or => "or {}, {}, {}",
                    BinaryOperation::Xor => "xor {}, {}, {}",
                };
                push(
                    emit,
                    Opcode::Asm(template),
                    vec![
                        MachineOperand::PhysicalRegister(destination),
                        MachineOperand::PhysicalRegister(lhs),
                        MachineOperand::PhysicalRegister(rhs),
                    ],
                );
                zero_extend_32(emit, destination, destination);
            }
            (BinaryOperation::Multiply, IntegerWidth::U64, operands) => multiply(emit, operands),
            (BinaryOperation::And, IntegerWidth::U16, [destination, rhs, scratch]) => {
                let destination = verified_register(destination);
                let rhs = match rhs {
                    AllocatedOperand::Immediate(value) => AllocatedOperand::Immediate(*value & 0xffff),
                    rhs => rhs.clone(),
                };
                binary64(emit, operation, destination, destination, &rhs, verified_register(scratch));
                zero_extend_32(emit, destination, destination);
            }
            (_, IntegerWidth::U64, [destination, rhs, scratch]) => {
                let destination = verified_register(destination);
                let scratch = verified_register(scratch);
                if operation == BinaryOperation::Xor && operand_register(rhs) == Some(destination) {
                    rv!(emit.output, "li {}, 0", register destination);
                } else if operation == BinaryOperation::And
                    && matches!(rhs, AllocatedOperand::Immediate(value) if *value as u64 == 0xffff_ffff)
                {
                    zero_extend_32(emit, destination, destination);
                } else {
                    binary64(emit, operation, destination, destination, rhs, scratch);
                }
            }
            _ => unreachable!("allocated operation and operands were verified"),
        }
        Ok(())
    }

    fn finalize_overflow_operation(
        &self,
        emit: &mut Emit<'_>,
        operation: OverflowOperation,
        operands: &[AllocatedOperand],
    ) {
        // 32-bit operations overflow when the exact result of the sign-extended operands differs from the
        // sign-extended wrapped result. The destination holds the wrapped result, zero-extended, either way.
        let rhs_register = |emit: &mut Emit<'_>, rhs: &AllocatedOperand, scratch: PhysicalRegister| match rhs {
            AllocatedOperand::Immediate(value) => immediate_register(emit, *value as u32 as i32 as i64, scratch),
            AllocatedOperand::Address(address) => {
                load(emit, MemoryWidth::Word, true, scratch, address.clone(), scratch);
                scratch
            }
            rhs => verified_register(rhs),
        };
        match (operation, operands) {
            (
                OverflowOperation::AddWithOverflow | OverflowOperation::SubtractWithOverflow,
                [destination, rhs, scratch, target],
            ) => {
                let destination = verified_register(destination);
                let rhs = rhs_register(emit, rhs, verified_register(scratch));
                sign_extend_32(emit, AT, destination);
                sign_extend_32(emit, SCRATCH1, rhs);
                if operation == OverflowOperation::AddWithOverflow {
                    rv!(emit.output, "add {}, {}, {}", register AT, register AT, register SCRATCH1);
                    rv!(emit.output, "addw {}, {}, {}", register SCRATCH1, register destination, register rhs);
                } else {
                    rv!(emit.output, "sub {}, {}, {}", register AT, register AT, register SCRATCH1);
                    rv!(emit.output, "subw {}, {}, {}", register SCRATCH1, register destination, register rhs);
                }
                zero_extend_32(emit, destination, SCRATCH1);
                rv!(emit.output, "bne {}, {}, {}", register AT, register SCRATCH1, label verified_label(target));
            }
            (
                OverflowOperation::RecoverAddLhs | OverflowOperation::RecoverSubtractLhs,
                [destination, rhs, scratch],
            ) => {
                let destination = verified_register(destination);
                let rhs = rhs_register(emit, rhs, verified_register(scratch));
                if operation == OverflowOperation::RecoverAddLhs {
                    rv!(emit.output, "subw {}, {}, {}", register destination, register destination, register rhs);
                } else {
                    rv!(emit.output, "addw {}, {}, {}", register destination, register destination, register rhs);
                }
                zero_extend_32(emit, destination, destination);
            }
            (OverflowOperation::Increment | OverflowOperation::Decrement, [destination, target]) => {
                let destination = verified_register(destination);
                let delta = if operation == OverflowOperation::Increment { 1 } else { -1 };
                sign_extend_32(emit, AT, destination);
                rv!(emit.output, "addi {}, {}, {}", register AT, register AT, immediate delta);
                rv!(emit.output, "addiw {}, {}, {}", register SCRATCH1, register destination, immediate delta);
                zero_extend_32(emit, destination, SCRATCH1);
                rv!(emit.output, "bne {}, {}, {}", register AT, register SCRATCH1, label verified_label(target));
            }
            (OverflowOperation::Negate, [destination, target]) => {
                let destination = verified_register(destination);
                sign_extend_32(emit, AT, destination);
                rv!(emit.output, "neg {}, {}", register AT, register AT);
                rv!(emit.output, "negw {}, {}", register SCRATCH1, register destination);
                zero_extend_32(emit, destination, SCRATCH1);
                rv!(emit.output, "bne {}, {}, {}", register AT, register SCRATCH1, label verified_label(target));
            }
            (OverflowOperation::MultiplyWithOverflow, [destination, source, _scratch, target]) => {
                let destination = verified_register(destination);
                let source = verified_register(source);
                overflow_multiply(emit, destination, destination, source, &verified_label(target));
            }
            (OverflowOperation::MultiplyCopy, [destination, lhs, rhs, _scratch, target]) => {
                overflow_multiply(
                    emit,
                    verified_register(destination),
                    verified_register(lhs),
                    verified_register(rhs),
                    &verified_label(target),
                );
            }
            _ => unreachable!("allocated operation and operands were verified"),
        }
    }

    fn finalize_shift(
        &self,
        emit: &mut Emit<'_>,
        operation: ShiftOperation,
        width: IntegerWidth,
        operands: &[AllocatedOperand],
    ) {
        let (destination, lhs, count) = match (width, operands) {
            (IntegerWidth::U64, [destination, count]) => (verified_register(destination), verified_register(destination), count),
            (IntegerWidth::U32, [destination, lhs, count]) => (verified_register(destination), verified_register(lhs), count),
            _ => unreachable!("allocated operation and operands were verified"),
        };
        let wide = width == IntegerWidth::U64;
        match count {
            AllocatedOperand::Immediate(0) => {
                if wide {
                    move_register(emit, destination, lhs);
                } else {
                    zero_extend_32(emit, destination, lhs);
                }
                return;
            }
            AllocatedOperand::Immediate(count) => {
                let template = match (operation, wide) {
                    (ShiftOperation::Left, true) => "slli {}, {}, {}",
                    (ShiftOperation::RightLogical, true) => "srli {}, {}, {}",
                    (ShiftOperation::RightArithmetic, true) => "srai {}, {}, {}",
                    (ShiftOperation::Left, false) => "slliw {}, {}, {}",
                    (ShiftOperation::RightLogical, false) => "srliw {}, {}, {}",
                    (ShiftOperation::RightArithmetic, false) => "sraiw {}, {}, {}",
                };
                push(
                    emit,
                    Opcode::Asm(template),
                    vec![
                        MachineOperand::PhysicalRegister(destination),
                        MachineOperand::PhysicalRegister(lhs),
                        MachineOperand::Immediate(*count),
                    ],
                );
            }
            count => {
                let template = match (operation, wide) {
                    (ShiftOperation::Left, true) => "sll {}, {}, {}",
                    (ShiftOperation::RightLogical, true) => "srl {}, {}, {}",
                    (ShiftOperation::RightArithmetic, true) => "sra {}, {}, {}",
                    (ShiftOperation::Left, false) => "sllw {}, {}, {}",
                    (ShiftOperation::RightLogical, false) => "srlw {}, {}, {}",
                    (ShiftOperation::RightArithmetic, false) => "sraw {}, {}, {}",
                };
                push(
                    emit,
                    Opcode::Asm(template),
                    vec![
                        MachineOperand::PhysicalRegister(destination),
                        MachineOperand::PhysicalRegister(lhs),
                        MachineOperand::PhysicalRegister(verified_register(count)),
                    ],
                );
            }
        }
        if !wide {
            zero_extend_32(emit, destination, destination);
        }
    }

    fn finalize_divide(&self, emit: &mut Emit<'_>, width: IntegerWidth, operands: &[AllocatedOperand]) {
        let [remainder, dividend, divisor, _scratch] = operands.physical_registers();
        match width {
            IntegerWidth::U32 => {
                rv!(emit.output, "remw {}, {}, {}", register remainder, register dividend, register divisor);
                zero_extend_32(emit, remainder, remainder);
            }
            IntegerWidth::U64 => {
                rv!(emit.output, "rem {}, {}, {}", register remainder, register dividend, register divisor);
            }
            _ => unreachable!("remainder requires a 32-bit or 64-bit width"),
        }
    }

    fn branch_ordered_float(
        &self,
        emit: &mut Emit<'_>,
        _lhs: PhysicalRegister,
        _rhs: PhysicalRegister,
        _comparison: crate::intrinsic::OrderedFloatComparison,
        _target: &Label,
    ) -> Result<(), CompileError> {
        emit.error("ordered floating-point branches are not implemented for RISC-V")
    }

    fn finalize_numeric(
        &self,
        emit: &mut Emit<'_>,
        _operation: crate::intrinsic::NumericOperation,
        _operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        emit.error("numeric operations are not implemented for RISC-V")
    }

    fn finalize_vector(
        &self,
        emit: &mut Emit<'_>,
        _operation: crate::intrinsic::VectorOperation,
        _operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        emit.error("vector operations are not implemented for RISC-V")
    }

    fn finalize_atomic(
        &self,
        emit: &mut Emit<'_>,
        _operation: crate::intrinsic::AtomicOperation,
        _operands: &[AllocatedOperand],
    ) -> Result<(), CompileError> {
        emit.error("atomic operations are not implemented for RISC-V")
    }
}

/// `destination = lhs * rhs` of the sign-extended low words, branching to `target` if the product does not fit 32
/// bits. Like AArch64, the destination holds the whole product on the overflow path, and the zero-extended low word
/// otherwise.
fn overflow_multiply(
    emit: &mut Emit<'_>,
    destination: PhysicalRegister,
    lhs: PhysicalRegister,
    rhs: PhysicalRegister,
    target: &Label,
) {
    sign_extend_32(emit, AT, lhs);
    sign_extend_32(emit, SCRATCH1, rhs);
    rv!(emit.output, "mul {}, {}, {}", register destination, register AT, register SCRATCH1);
    sign_extend_32(emit, AT, destination);
    rv!(emit.output, "bne {}, {}, {}", register destination, register AT, label target.clone());
    zero_extend_32(emit, destination, destination);
}
