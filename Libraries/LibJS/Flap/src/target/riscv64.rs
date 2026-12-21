/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The RISC-V (RV64GC, LP64D) backend.
//!
//! It follows the AArch64 backend closely: the same values live in callee-saved registers, operations get the same
//! operands and scratch registers (see `InstructionDescription::arch`), and the same handler and dispatch structure is
//! emitted. RISC-V has no condition flags, so every comparison is fused into the branch that consumes it.
//!
//! Register roles (AArch64 counterpart in parentheses):
//!
//! - s1 dispatch table (x19), s2 `pc` (x25), s3 `pb` (x26), s4 `values` (x27), s5 `exec_ctx` (x28),
//!   s6 heap region base (x24), s7 `ip` = `pb + pc` (x21), s8 `VM*` (x20), s9 `INT32_TAG` (x22),
//!   s10 primitive storage cage offset mask (x23), s11 `INT32_TAG << 48`, s0 frame base (x29), fs0 canonical NaN bits (d8).
//! - t5, t6 and ft11 are instruction-expansion scratch (x9, x10, d16).
//! - `ra` is never live inside handlers: every call overwrites it and the exit path restores it from the frame, so
//!   expansions use it as an assembler temporary.
//!
//! Most instructions are emitted as assembly templates (`Opcode::Asm`), whose `{}` placeholders take the operands in
//! order. The finalizer only emits templates whose immediates fit their encodings; branch targets out of range are
//! relaxed by the assembler.

use super::description::{IntegerWidth, Operation};
use super::emitter::{emit_file_header, emit_handlers, emit_label, emit_program, resolve_label, w};
use super::ir::{
    MachineFunction as Handler, MachineInstruction, MachineOperand as Operand, MachineProgram as Program,
    RuntimeConstants,
};
use super::machine_verify::{define_machine_opcodes, operands_match};
use super::registers::PhysicalRegister;
use crate::frontend::layout::KnownLayoutConstant;
use crate::runtime_interface::{BREAKPOINT_CHECK, FALLBACK_HANDLER};
use crate::{Architecture, CompileOptions, ObjectFormat};
use std::fmt::Write;

use super::description::OperandKind::{GprIn as R, Label as L, RegisterIn as AR};
use super::emitter::SimpleInstruction;

pub(crate) mod finalize;

define_machine_opcodes! {
    Operand, operands;
    encoding (immediate, shift_fits) {
        // Templates are only emitted with encodable immediates, so no opcode checks its encoding here.
        let _: Option<i64> = immediate(0);
        let _ = shift_fits(IntegerWidth::U64, 0);
    }
    [Pseudo] => Self::Pseudo => any;
    [AddSubtract64(bool)] => Self::AddSubtract64(_) => any;
    [Label] => Self::Label => [[L]];
    [Branch] => Self::Branch => [[L]];
    [BranchToExit] => Self::BranchToExit => [[]];
    [Break] => Self::Break => [[]];
    [MoveRegister(IntegerWidth)] => Self::MoveRegister(_) => [[R, R]];
    [Negate64] => Self::Negate64 => [[R]];
    [BitwiseNot(IntegerWidth)] => Self::BitwiseNot(_) => [[R]];
    [SignExtend32To64] => Self::SignExtend32To64 => [[R, R]];
    [FloatMove] => Self::FloatMove => [[AR, AR]];
    [MoveVector] => Self::MoveVector => [[AR, AR]];
    [Asm(&'static str)] => Self::Asm(_) => any;
}

impl Opcode {
    pub(crate) fn select_for_operands(operation: Operation, operands: &[super::ir::Operand]) -> Self {
        match operation {
            Operation::Move(width) => {
                if matches!(operands.get(1), Some(super::ir::Operand::Immediate(_))) {
                    Self::Pseudo
                } else {
                    Self::MoveRegister(width)
                }
            }
            Operation::FloatMove => {
                let is_vector = |operand: &super::ir::Operand| {
                    matches!(operand, super::ir::Operand::VirtualRegister(register)
                        if register.class() == crate::types::RegisterClass::Vector)
                };
                if operands.iter().any(is_vector) {
                    Self::MoveVector
                } else {
                    Self::FloatMove
                }
            }
            Operation::IntegerBinary {
                operation: crate::intrinsic::IntegerBinaryOperation::Binary(
                    operation @ (crate::intrinsic::BinaryOperation::Add | crate::intrinsic::BinaryOperation::Subtract),
                ),
                width: IntegerWidth::U64,
            } => Self::AddSubtract64(operation == crate::intrinsic::BinaryOperation::Subtract),
            Operation::IntegerBinary { .. } | Operation::Memory(_) | Operation::Float(_) => Self::Pseudo,
            _ => Self::select(operation),
        }
    }

    pub(crate) fn select(operation: Operation) -> Self {
        match operation {
            Operation::AssertBranch(branch) => Self::select(Operation::Branch(branch)),
            Operation::AssertFailure => Self::select(Operation::Control(crate::intrinsic::ControlOperation::JumpLabel)),
            Operation::Label => Self::Label,
            Operation::Control(crate::intrinsic::ControlOperation::JumpLabel) => Self::Branch,
            Operation::Control(crate::intrinsic::ControlOperation::Exit) => Self::BranchToExit,
            Operation::UnboxInt32 => Self::SignExtend32To64,
            Operation::Negate => Self::Negate64,
            Operation::Not(width) => Self::BitwiseNot(width),
            Operation::FloatMove => Self::FloatMove,
            _ => Self::Pseudo,
        }
    }

    pub(crate) fn is_pseudo(self) -> bool {
        matches!(self, Self::Pseudo | Self::AddSubtract64(_))
    }
}

const FRAME_SIZE: i64 = 112;

/// The callee-saved registers the entry point saves, with their offsets from the stack pointer.
const SAVED_REGISTERS: [(&str, i64); 13] = [
    ("ra", 104),
    ("s0", 96),
    ("s1", 88),
    ("s2", 80),
    ("s3", 72),
    ("s4", 64),
    ("s5", 56),
    ("s6", 48),
    ("s7", 40),
    ("s8", 32),
    ("s9", 24),
    ("s10", 16),
    ("s11", 8),
];
const SAVED_FS0_OFFSET: i64 = 0;

/// The WebAssembly profile's vector file: RV64GC has no vector registers, so the v128 value of each floating-point
/// register the allocator hands out lives in a 16-byte slot of the entry frame, which s6 points at, followed by
/// scratch slots for the expansions (see `finalize::wasm`).
const VECTOR_FILE_SIZE: i64 = 128;
const WASM_FRAME_SIZE: i64 = FRAME_SIZE + VECTOR_FILE_SIZE;
pub(crate) const VECTOR_SCRATCH_SLOTS: [i64; 4] = [64, 80, 96, 112];

/// The offset from s6 of the vector slot of a floating-point register.
pub(crate) fn vector_slot(register: PhysicalRegister) -> Option<i64> {
    use super::registers::riscv64::{FA0, FA1, FA2, FA3};
    match register {
        FA0 => Some(0),
        FA1 => Some(16),
        FA2 => Some(32),
        FA3 => Some(48),
        _ => None,
    }
}

pub(crate) fn generate(program: &Program, options: &CompileOptions) -> String {
    assert_eq!(program.target, options.target);
    assert_eq!(program.target.architecture, Architecture::Riscv64);
    assert_eq!(program.target.object_format, ObjectFormat::Elf);
    let mut out = String::new();
    emit_file_header(&mut out, "//", false);
    if program.profile == crate::Profile::WebAssembly {
        return emit_program(
            out,
            program,
            "    ",
            |out| generate_wasm_entry_point(out, program),
            |_| {},
            |out| {
                emit_handlers(
                    out,
                    program,
                    "//",
                    |out, _| w!(out, ".p2align 2"),
                    emit_instruction,
                    |_| {},
                )
            },
            generate_wasm_exit_point,
        );
    }
    emit_program(
        out,
        program,
        "    ",
        |out| generate_entry_point(out, program),
        |out| generate_fallback_handler(out, program),
        |out| {
            emit_handlers(
                out,
                program,
                "//",
                |out, _| w!(out, ".p2align 2"),
                emit_instruction,
                |_| {},
            )
        },
        generate_exit_point,
    )
}

fn fits_12_bits(value: i64) -> bool {
    (-2048..=2047).contains(&value)
}

/// `op destination, offset(base)`, materializing large offsets in `ra`.
fn emit_memory(out: &mut String, mnemonic: &str, register: &str, base: &str, offset: i64) {
    if fits_12_bits(offset) {
        w!(out, "    {mnemonic} {register}, {offset}({base})");
    } else {
        w!(out, "    li ra, {offset}");
        w!(out, "    add ra, ra, {base}");
        w!(out, "    {mnemonic} {register}, 0(ra)");
    }
}

fn emit_add_immediate(out: &mut String, destination: &str, source: &str, value: i64) {
    if fits_12_bits(value) {
        w!(out, "    addi {destination}, {source}, {value}");
    } else {
        w!(out, "    li ra, {value}");
        w!(out, "    add {destination}, {source}, ra");
    }
}

fn runtime(program: &Program) -> &RuntimeConstants {
    &program.runtime
}

fn generate_entry_point(out: &mut String, program: &Program) {
    // void js_interpreter(u8 const* bytecode, u32 entry_point, Value* values, VM* vm)
    // a0 = bytecode, a1 = entry_point, a2 = values, a3 = vm
    w!(out, "    addi sp, sp, -{FRAME_SIZE}");
    w!(out, "    .cfi_def_cfa_offset {FRAME_SIZE}");
    for (register, offset) in SAVED_REGISTERS {
        w!(out, "    sd {register}, {offset}(sp)");
        w!(out, "    .cfi_offset {register}, {}", offset - FRAME_SIZE);
    }
    w!(out, "    fsd fs0, {SAVED_FS0_OFFSET}(sp)");
    w!(out, "    .cfi_offset fs0, {}", SAVED_FS0_OFFSET - FRAME_SIZE);
    // Handlers move the stack pointer around calls, so unwinding goes through the frame base instead.
    w!(out, "    mv s0, sp");
    w!(out, "    .cfi_def_cfa s0, {FRAME_SIZE}");

    let runtime = runtime(program);
    let interp_ctx = runtime[KnownLayoutConstant::VmRunningExecutionContext];
    let canon_nan = runtime[KnownLayoutConstant::CanonicalNanBits];
    let heap_region_base = runtime[KnownLayoutConstant::VmHeapRegionBase];
    let exec_executable = runtime[KnownLayoutConstant::ExecutionContextExecutable];
    let dispatch_table_index = runtime[KnownLayoutConstant::ExecutableDispatchTableIndex];
    let vm_dispatch_tables = runtime[KnownLayoutConstant::VmDispatchTables];
    let dispatch_table_index_mask = runtime[KnownLayoutConstant::DispatchTableIndexMask];
    let int32_tag = runtime[KnownLayoutConstant::Int32Tag];

    w!(out, "    mv s3, a0                // pb = bytecode base");
    w!(out, "    mv s4, a2                // values");
    w!(out, "    mv s8, a3                // vm");
    emit_memory(out, "ld", "s6", "a3", heap_region_base);
    emit_memory(out, "ld", "s5", "a3", interp_ctx);
    // Every executable names the dispatch table its frames run with.
    emit_memory(out, "ld", "t6", "s5", exec_executable);
    emit_memory(out, "lbu", "t6", "t6", dispatch_table_index);
    if fits_12_bits(dispatch_table_index_mask) {
        w!(out, "    andi t6, t6, {dispatch_table_index_mask}");
    } else {
        w!(out, "    li ra, {dispatch_table_index_mask}");
        w!(out, "    and t6, t6, ra");
    }
    w!(out, "    slli t6, t6, 3");
    w!(out, "    add t6, t6, a3");
    emit_memory(out, "ld", "s1", "t6", vm_dispatch_tables);
    w!(out, "    li t5, {canon_nan}");
    w!(out, "    fmv.d.x fs0, t5          // fs0 = CANON_NAN_BITS");
    w!(out, "    li s9, {int32_tag}       // INT32_TAG");
    // The mask is fixed before interpreter entry. Keep it across calls for typed array and feedback accesses.
    w!(out, "    lla s10, asm_cage_offset_mask");
    w!(out, "    ld s10, 0(s10)           // primitive storage cage offset mask");
    w!(out, "    slli s11, s9, 48         // INT32_TAG << 48");
    w!(out, "    slli t5, a1, 32");
    w!(out, "    srli t5, t5, 32");
    w!(out, "    add s7, s3, t5           // ip = pb + entry_point");
    emit_dispatch_from_ip(out, "s1");
    w!(out);
}

/// The entry point of the WebAssembly interpreter: `void wasm_interpreter(u8 const* ip, u64 argument)`.
///
/// Like the AArch64 one, it saves the callee-saved registers in a frame whose base becomes `fp` (s0), loads `ip` (s7)
/// and the dispatch table (s1), hands `argument` to the first handler in `vsp` (s4), and dispatches. Below the saved
/// registers, the frame holds the vector file that s6 points at. Handlers build the frames of WebAssembly functions
/// below it and restore `fp` to this frame before they exit. If the runtime has a spill area, the frame keeps it free
/// above the stack pointer.
///
/// The interpreter's body, which runs with this frame set up, starts where the entry point ends.
fn generate_wasm_entry_point(out: &mut String, program: &Program) {
    w!(out, "    addi sp, sp, -{WASM_FRAME_SIZE}");
    w!(out, "    .cfi_def_cfa_offset {WASM_FRAME_SIZE}");
    for (register, offset) in SAVED_REGISTERS {
        let offset = offset + VECTOR_FILE_SIZE;
        w!(out, "    sd {register}, {offset}(sp)");
        w!(out, "    .cfi_offset {register}, {}", offset - WASM_FRAME_SIZE);
    }
    let fs0_offset = SAVED_FS0_OFFSET + VECTOR_FILE_SIZE;
    w!(out, "    fsd fs0, {fs0_offset}(sp)");
    w!(out, "    .cfi_offset fs0, {}", fs0_offset - WASM_FRAME_SIZE);
    w!(out, "    mv s0, sp");
    w!(out, "    .cfi_def_cfa s0, {WASM_FRAME_SIZE}");
    w!(out, "    mv s6, sp                // vector file");
    let spill_area = match (
        runtime(program).get(KnownLayoutConstant::SpillAreaOffset),
        runtime(program).get(KnownLayoutConstant::SpillAreaSlots),
    ) {
        (Some(offset), Some(slots)) => (offset + slots * 8 + 15) & !15,
        _ => 0,
    };
    if spill_area != 0 {
        emit_add_immediate(out, "sp", "sp", -spill_area);
    }
    w!(out, ".Lbody:");
    w!(out, "    mv s7, a0                // ip");
    w!(out, "    mv s4, a1                // vsp = argument");
    w!(out, "    lla s1, asm_dispatch_table");
    emit_dispatch_from_ip(out, "s1");
    w!(out);
}

fn generate_wasm_exit_point(out: &mut String) {
    w!(out, ".Lexit:");
    w!(out, "    mv sp, s0");
    w!(out, "    .cfi_def_cfa sp, {WASM_FRAME_SIZE}");
    let fs0_offset = SAVED_FS0_OFFSET + VECTOR_FILE_SIZE;
    w!(out, "    fld fs0, {fs0_offset}(sp)");
    w!(out, "    .cfi_restore fs0");
    for (register, offset) in SAVED_REGISTERS {
        w!(out, "    ld {register}, {}(sp)", offset + VECTOR_FILE_SIZE);
        w!(out, "    .cfi_restore {register}");
    }
    w!(out, "    addi sp, sp, {WASM_FRAME_SIZE}");
    w!(out, "    .cfi_def_cfa_offset 0");
    w!(out, "    ret");
    w!(out);
}

fn generate_fallback_handler(out: &mut String, program: &Program) {
    let program_counter = runtime(program)[KnownLayoutConstant::ExecutionContextProgramCounter];

    w!(out, ".p2align 2");
    w!(out, "asm_debugger_trampoline:");
    w!(out, "    mv a0, s8");
    w!(out, "    subw a1, s7, s3");
    emit_memory(out, "sw", "a1", "s5", program_counter);
    w!(out, "    call CSYM({BREAKPOINT_CHECK})");
    emit_state_reload(out, program);
    // The reload may have picked up another bytecode base, so recompute ip from the synced program counter.
    emit_memory(out, "lwu", "t5", "s5", program_counter);
    w!(out, "    add s7, s3, t5");
    w!(out, "    lla t6, asm_dispatch_table");
    emit_dispatch_from_ip(out, "t6");
    w!(out);

    w!(out, ".p2align 2");
    w!(out, "asm_handler_fallback:");
    w!(out, "    mv a0, s8");
    w!(out, "    subw a1, s7, s3");
    emit_memory(out, "sw", "a1", "s5", program_counter);
    w!(out, "    mv a2, s7");
    w!(out, "    call CSYM({FALLBACK_HANDLER})");
    w!(out, "    bltz a0, .Lexit");
    emit_state_reload(out, program);
    w!(out, "    slli t5, a0, 32");
    w!(out, "    srli t5, t5, 32");
    w!(out, "    add s7, s3, t5");
    emit_dispatch_from_ip(out, "s1");
    w!(out, "asm_handler_fallback_hot_end:");
    w!(out, "asm_handler_fallback_cold:");
    w!(out, "asm_handler_fallback_cold_end:");
    w!(out);
}

/// Reload `exec_ctx` (s5), `pb` (s3), and `values` (s4) from the VM.
fn emit_state_reload(out: &mut String, program: &Program) {
    let runtime = runtime(program);
    let interp_ctx = runtime[KnownLayoutConstant::VmRunningExecutionContext];
    let exec_executable = runtime[KnownLayoutConstant::ExecutionContextExecutable];
    let exec_bytecode = runtime[KnownLayoutConstant::ExecutableBytecodeData];
    let sizeof_execctx = runtime[KnownLayoutConstant::SizeOfExecutionContext];
    emit_memory(out, "ld", "s5", "s8", interp_ctx);
    emit_memory(out, "ld", "t5", "s5", exec_executable);
    emit_memory(out, "ld", "s3", "t5", exec_bytecode);
    emit_add_immediate(out, "s4", "s5", sizeof_execctx);
}

/// Dispatch on the opcode byte at ip (s7) through the dispatch table in `table`.
fn emit_dispatch_from_ip(out: &mut String, table: &str) {
    w!(out, "    lbu t5, 0(s7)");
    w!(out, "    slli t5, t5, 3");
    w!(out, "    add t5, {table}, t5");
    w!(out, "    ld t6, 0(t5)");
    w!(out, "    jr t6");
}

fn generate_exit_point(out: &mut String) {
    // Keep this at the end of the proc so its CFI state does not affect later handler PCs.
    w!(out, ".Lexit:");
    w!(out, "    mv sp, s0");
    w!(out, "    .cfi_def_cfa sp, {FRAME_SIZE}");
    w!(out, "    fld fs0, {SAVED_FS0_OFFSET}(sp)");
    w!(out, "    .cfi_restore fs0");
    for (register, offset) in SAVED_REGISTERS {
        w!(out, "    ld {register}, {offset}(sp)");
        w!(out, "    .cfi_restore {register}");
    }
    w!(out, "    addi sp, sp, {FRAME_SIZE}");
    w!(out, "    .cfi_def_cfa_offset 0");
    w!(out, "    ret");
    w!(out);
}

fn format_operand(operand: &Operand, handler: &Handler) -> String {
    match operand {
        Operand::PhysicalRegister(register) => register.as_str().to_string(),
        Operand::Immediate(value) => value.to_string(),
        Operand::Label(_) => resolve_label(operand, handler),
        Operand::Relocation(relocation) => format!("CSYM({relocation})"),
        Operand::Address(address) => {
            assert!(
                address.index.is_none() && address.scale.is_none(),
                "finalized RISC-V address has an index"
            );
            format!("{}({})", address.displacement.unwrap_or(0), address.base)
        }
    }
}

fn emit_template(out: &mut String, template: &str, instruction: &MachineInstruction, handler: &Handler) {
    let mut text = String::new();
    let mut operands = instruction.operands.iter();
    let mut pieces = template.split("{}");
    if let Some(first) = pieces.next() {
        text.push_str(first);
    }
    for piece in pieces {
        let operand = operands
            .next()
            .unwrap_or_else(|| panic!("RISC-V template '{template}' has more placeholders than operands"));
        text.push_str(&format_operand(operand, handler));
        text.push_str(piece);
    }
    assert!(
        operands.next().is_none(),
        "RISC-V template '{template}' has fewer placeholders than operands"
    );
    if text.ends_with(':') {
        w!(out, "{text}");
    } else {
        w!(out, "    {text}");
    }
}

fn emit_instruction(out: &mut String, instruction: &MachineInstruction, handler: &Handler) {
    let opcode = instruction.opcode.riscv64();
    debug_assert!(!opcode.is_pseudo());
    debug_assert!(opcode.simple_instruction().is_none());
    let register = |index: usize| instruction.physical_register(index);
    match opcode {
        Opcode::Label => emit_label(out, instruction, handler),
        Opcode::Branch => w!(out, "    j {}", resolve_label(instruction.operand(0), handler)),
        Opcode::BranchToExit => w!(out, "    j .Lexit"),
        Opcode::Break => w!(out, "    ebreak"),
        Opcode::MoveRegister(IntegerWidth::U32) => {
            w!(out, "    slli {}, {}, 32", register(0), register(1));
            w!(out, "    srli {}, {}, 32", register(0), register(0));
        }
        Opcode::MoveRegister(_) => {
            if register(0) != register(1) {
                w!(out, "    mv {}, {}", register(0), register(1));
            }
        }
        Opcode::Negate64 => w!(out, "    neg {}, {}", register(0), register(0)),
        Opcode::BitwiseNot(width) => {
            w!(out, "    not {}, {}", register(0), register(0));
            if width == IntegerWidth::U32 {
                w!(out, "    slli {}, {}, 32", register(0), register(0));
                w!(out, "    srli {}, {}, 32", register(0), register(0));
            }
        }
        Opcode::SignExtend32To64 => w!(out, "    sext.w {}, {}", register(0), register(1)),
        Opcode::FloatMove => {
            use super::registers::RegisterClass::{FloatingPoint, GeneralPurpose};
            let (destination, source) = (register(0), register(1));
            match (destination.class(), source.class()) {
                (FloatingPoint, FloatingPoint) => {
                    if destination != source {
                        w!(out, "    fmv.d {destination}, {source}");
                    }
                }
                (GeneralPurpose, FloatingPoint) => w!(out, "    fmv.x.d {destination}, {source}"),
                (FloatingPoint, GeneralPurpose) => w!(out, "    fmv.d.x {destination}, {source}"),
                (GeneralPurpose, GeneralPurpose) => {
                    if destination != source {
                        w!(out, "    mv {destination}, {source}");
                    }
                }
            }
        }
        Opcode::MoveVector => finalize::move_vector(out, register(0), register(1)),
        Opcode::Asm(template) => emit_template(out, template, instruction, handler),
        Opcode::Pseudo | Opcode::AddSubtract64(_) => unreachable!("target pseudo reached the RISC-V machine printer"),
    }
}

/// The physical register holding a pinned tag constant equal to `value`, if any.
pub(crate) fn pinned_constant(runtime: &RuntimeConstants, value: i64) -> Option<PhysicalRegister> {
    use super::registers::riscv64::INT32_TAG;
    [(runtime.get(KnownLayoutConstant::Int32Tag), INT32_TAG)]
    .into_iter()
    .find_map(|(constant, register)| (constant == Some(value)).then_some(register))
}

// The machine opcode macro generates printers for opcodes that declare them; this backend prints every opcode itself.
#[allow(dead_code)]
fn unused_simple_instruction(opcode: Opcode) -> Option<SimpleInstruction> {
    opcode.simple_instruction()
}
