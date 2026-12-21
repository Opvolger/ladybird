/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The portable macro assembler on RISC-V (RV64GC, LP64D).
//!
//! RISC-V has no flags: compares are fused into branches, overflow checks compute their condition into a scratch
//! register, and selects are branchless masks. 32-bit operations work on the low halves of their operands and
//! zero-extend their results, as the portable interface asks: comparisons of 32-bit values sign-extend both operands
//! first, which keeps both signed and unsigned order.

use super::super::Address;
use super::super::Architecture;
use super::super::AsmError;
use super::super::Condition;
use super::super::DoubleCondition;
use super::super::Fpr;
use super::super::FprSet;
use super::super::Gpr;
use super::super::GprSet;
use super::super::JumpPatch;
use super::super::Label;
use super::super::MachineFrame;
use super::super::PortableMacroAssembler;
use super::super::Scale;
use super::super::Width;
use super::super::Width::W32;
use super::super::Width::W64;
use super::super::relocation::CellConstant;
use super::super::relocation::CellEncoding;
use super::super::relocation::CompressedCell;
use super::super::relocation::EmbeddedCells;
use super::super::relocation::RelocationKind;
use super::*;
use ak::ZoneMap;
use ak::ZoneVec;

/// Scratch register for address legalization, compare operands and call targets.
const ADDRESS_SCRATCH: Gpr = T5;
/// Scratch register for immediates, values to store and compare operands.
const VALUE_SCRATCH: Gpr = T6;
/// Scratch register for large displacements and the results of overflow checks.
const EXTRA_SCRATCH: Gpr = T4;
const FP_SCRATCH: Fpr = FT11;

/// 64-bit immediates that would take more instructions than this to build come from the constant pool.
const MAX_IMMEDIATE_STEPS: usize = 3;

/// The macro assembler for RISC-V. Wraps an `Assembler`, which stays available for architecture specific code.
#[derive(Debug)]
pub struct MacroAssembler<'a> {
    pub assembler: Assembler<'a>,
    /// 64-bit constants loaded PC-relative from a pool after the code, in the order of the pool.
    constants: ZoneMap<'a, u64, Label>,
    /// The cells of `PortableMacroAssembler::move_cell()` and its kind, in the same pool.
    cell_constants: ZoneMap<'a, CellConstant, Label>,
    /// The compressed pointers of cells, as 32-bit entries of the same pool.
    compressed_constants: ZoneMap<'a, u32, Label>,
    /// See `PortableMacroAssembler::forbid_untyped_cells()`: how cells are encoded, the addresses of the cells,
    /// sorted, and whether an immediate of plain bits was one of them.
    cell_encoding: Option<CellEncoding>,
    forbidden_cells: ZoneVec<'a, u64>,
    has_untyped_cell: bool,
}

/// The encodings of the registers of a set (at most 32), in its order, as the first ones of an array and their count.
fn encodings(registers: impl Iterator<Item = u8>) -> ([u8; 32], usize) {
    let mut encodings = [0; 32];
    let mut count = 0;
    for register in registers {
        encodings[count] = register;
        count += 1;
    }
    (encodings, count)
}

/// The second operand of a compare.
#[derive(Clone, Copy)]
enum Operand {
    Register(Gpr),
    Immediate(i64),
}

/// How a double condition is computed into a register: the register holds 1 when the condition holds, or, if
/// `inverted`, when it does not.
struct DoubleFlag {
    register: Gpr,
    inverted: bool,
}

impl MacroAssembler<'_> {
    /// Completes code that tests assemble, like `PortableMacroAssembler::finish()`, without the cells it holds.
    #[cfg(test)]
    pub fn finish(self) -> Result<usize, AsmError> {
        PortableMacroAssembler::finish(self, &mut Vec::new())
    }

    /// Turns a portable address into a base register and a 12-bit offset, using `ADDRESS_SCRATCH` and
    /// `EXTRA_SCRATCH` when needed.
    fn legalize(&mut self, address: &Address) -> (Gpr, i32) {
        let mut base = address.base;
        if let Some((index, scale)) = address.index {
            if scale == Scale::One {
                self.assembler.add(ADDRESS_SCRATCH, base, index);
            } else {
                self.assembler.slli(ADDRESS_SCRATCH, index, u32::from(scale.log2()));
                self.assembler.add(ADDRESS_SCRATCH, ADDRESS_SCRATCH, base);
            }
            base = ADDRESS_SCRATCH;
        }
        let displacement = i64::from(address.displacement);
        if fits_i12(displacement) {
            return (base, displacement as i32);
        }
        let low = low12(displacement);
        self.assembler.li(EXTRA_SCRATCH, displacement - low);
        self.assembler.add(ADDRESS_SCRATCH, base, EXTRA_SCRATCH);
        (ADDRESS_SCRATCH, low as i32)
    }

    fn load(&mut self, load: Load, dst: Gpr, address: &Address) {
        let (base, offset) = self.legalize(address);
        self.assembler.load(load, dst, base, offset);
    }

    fn store(&mut self, store: Store, src: Gpr, address: &Address) {
        let (base, offset) = self.legalize(address);
        self.assembler.store(store, src, base, offset);
    }

    /// Stores `imm` with `store`, from the zero register where it can.
    fn store_imm(&mut self, store: Store, address: &Address, imm: u64) {
        let source = if imm == 0 {
            ZERO
        } else {
            self.mov_imm(VALUE_SCRATCH, imm as i64);
            VALUE_SCRATCH
        };
        self.store(store, source, address);
    }

    /// The label of `value` in the constant pool.
    fn constant(&mut self, value: u64) -> Label {
        *self
            .constants
            .entry(value)
            .or_insert_with(|| self.assembler.new_label())
    }

    /// The label of `cell` in the constant pool.
    fn cell_constant(&mut self, cell: CellConstant) -> Label {
        *self
            .cell_constants
            .entry(cell)
            .or_insert_with(|| self.assembler.new_label())
    }

    /// `dst = compressed`, sign-extended, from the constant pool, which `finish()` lists.
    fn load_compressed_cell(&mut self, dst: Gpr, compressed: CompressedCell) {
        let label = *self
            .compressed_constants
            .entry(compressed.bits())
            .or_insert_with(|| self.assembler.new_label());
        self.assembler.load_label(Load::Lw, dst, label);
    }

    /// Notes if the 64-bit immediate of plain bits `imm` is one of the cells of `forbid_untyped_cells()`.
    fn check_plain_bits(&mut self, imm: u64) {
        if self
            .cell_encoding
            .is_some_and(|encoding| encoding.is_one_of(&self.forbidden_cells, imm))
        {
            self.has_untyped_cell = true;
        }
    }

    /// `dst = imm`, from the constant pool if building it takes too many instructions.
    fn mov_imm(&mut self, dst: Gpr, imm: i64) {
        self.check_plain_bits(imm as u64);
        self.mov_mask(dst, imm);
    }

    /// `dst = mask`, like `mov_imm()`, for a mask of bits to test, which is never a cell.
    fn mov_mask(&mut self, dst: Gpr, imm: i64) {
        if immediate_steps(imm).len() > MAX_IMMEDIATE_STEPS {
            let label = self.constant(imm as u64);
            self.assembler.load_label(Load::Ld, dst, label);
        } else {
            self.assembler.li(dst, imm);
        }
    }

    /// `register`, or `scratch` holding `imm`, as the second operand of an operation.
    fn immediate_register(&mut self, scratch: Gpr, imm: i64) -> Gpr {
        if imm == 0 {
            return ZERO;
        }
        self.mov_imm(scratch, imm);
        scratch
    }

    /// Adds `imm` to the value of `width` at `address`.
    fn add_to_memory_imm(&mut self, width: Width, address: &Address, imm: i32) {
        let (load, store) = match width {
            W32 => (Load::Lw, Store::Sw),
            W64 => (Load::Ld, Store::Sd),
        };
        self.load(load, VALUE_SCRATCH, address);
        if fits_i12(i64::from(imm)) {
            self.assembler.addi(VALUE_SCRATCH, VALUE_SCRATCH, imm);
        } else {
            // NB: Addressing may use ADDRESS_SCRATCH, which is free once the value is loaded.
            self.assembler.li(ADDRESS_SCRATCH, i64::from(imm));
            self.assembler.add(VALUE_SCRATCH, VALUE_SCRATCH, ADDRESS_SCRATCH);
        }
        self.store(store, VALUE_SCRATCH, address);
    }

    /// `dst = lhs + imm` in 64 bits.
    fn add_imm(&mut self, dst: Gpr, lhs: Gpr, imm: i64) {
        if fits_i12(imm) {
            if imm != 0 || dst != lhs {
                self.assembler.addi(dst, lhs, imm as i32);
            }
            return;
        }
        let value = self.immediate_register(VALUE_SCRATCH, imm);
        self.assembler.add(dst, lhs, value);
    }

    /// Operands of a compare of `width`, as registers to compare in 64 bits: 32-bit operands are sign-extended into
    /// the scratch registers.
    fn compare_operands(&mut self, width: Width, lhs: Gpr, rhs: Operand) -> (Gpr, Gpr) {
        match width {
            W64 => {
                let rhs = match rhs {
                    Operand::Register(register) => register,
                    Operand::Immediate(imm) => self.immediate_register(VALUE_SCRATCH, imm),
                };
                (lhs, rhs)
            }
            W32 => {
                self.assembler.sext_w(ADDRESS_SCRATCH, lhs);
                let rhs = match rhs {
                    Operand::Register(register) => {
                        self.assembler.sext_w(VALUE_SCRATCH, register);
                        VALUE_SCRATCH
                    }
                    Operand::Immediate(imm) => self.immediate_register(VALUE_SCRATCH, i64::from(imm as i32)),
                };
                (ADDRESS_SCRATCH, rhs)
            }
        }
    }

    /// Branches to `target` if `lhs condition rhs` for registers compared in 64 bits (from `compare_operands()`).
    fn branch_registers(&mut self, condition: Condition, lhs: Gpr, rhs: Gpr, target: Label) {
        let (branch, first, second) = match condition {
            Condition::Equal | Condition::Zero => (Branch::Eq, lhs, rhs),
            Condition::NotEqual | Condition::NonZero => (Branch::Ne, lhs, rhs),
            Condition::LessThan => (Branch::Lt, lhs, rhs),
            Condition::GreaterThanOrEqual => (Branch::Ge, lhs, rhs),
            Condition::GreaterThan => (Branch::Lt, rhs, lhs),
            Condition::LessThanOrEqual => (Branch::Ge, rhs, lhs),
            Condition::Below => (Branch::Ltu, lhs, rhs),
            Condition::AboveOrEqual => (Branch::Geu, lhs, rhs),
            Condition::Above => (Branch::Ltu, rhs, lhs),
            Condition::BelowOrEqual => (Branch::Geu, rhs, lhs),
            Condition::Negative | Condition::PositiveOrZero => {
                // The sign of the difference.
                self.assembler.sub(EXTRA_SCRATCH, lhs, rhs);
                let branch = if condition == Condition::Negative {
                    Branch::Lt
                } else {
                    Branch::Ge
                };
                (branch, EXTRA_SCRATCH, ZERO)
            }
        };
        self.assembler.branch(branch, first, second, target);
    }

    fn branch_compare(&mut self, width: Width, condition: Condition, lhs: Gpr, rhs: Operand, target: Label) {
        // NB: The sign of a 32-bit difference is the sign of the difference of the sign-extended operands, as a
        //     32-bit result.
        if width == W32 && matches!(condition, Condition::Negative | Condition::PositiveOrZero) {
            let (lhs, rhs) = self.compare_operands(width, lhs, rhs);
            self.assembler.subw(EXTRA_SCRATCH, lhs, rhs);
            let branch = if condition == Condition::Negative {
                Branch::Lt
            } else {
                Branch::Ge
            };
            return self.assembler.branch(branch, EXTRA_SCRATCH, ZERO, target);
        }
        let (lhs, rhs) = self.compare_operands(width, lhs, rhs);
        self.branch_registers(condition, lhs, rhs, target);
    }

    /// `dst = (lhs condition rhs) ? 1 : 0` for registers compared in 64 bits (from `compare_operands()`).
    fn set_registers(&mut self, width: Width, condition: Condition, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        match condition {
            Condition::Equal | Condition::Zero | Condition::NotEqual | Condition::NonZero => {
                let difference = if rhs == ZERO {
                    lhs
                } else {
                    self.assembler.xor(EXTRA_SCRATCH, lhs, rhs);
                    EXTRA_SCRATCH
                };
                if matches!(condition, Condition::Equal | Condition::Zero) {
                    self.assembler.seqz(dst, difference);
                } else {
                    self.assembler.snez(dst, difference);
                }
            }
            Condition::LessThan => self.assembler.slt(dst, lhs, rhs),
            Condition::GreaterThan => self.assembler.slt(dst, rhs, lhs),
            Condition::LessThanOrEqual => {
                self.assembler.slt(dst, rhs, lhs);
                self.assembler.xori(dst, dst, 1);
            }
            Condition::GreaterThanOrEqual => {
                self.assembler.slt(dst, lhs, rhs);
                self.assembler.xori(dst, dst, 1);
            }
            Condition::Below => self.assembler.sltu(dst, lhs, rhs),
            Condition::Above => self.assembler.sltu(dst, rhs, lhs),
            Condition::BelowOrEqual => {
                self.assembler.sltu(dst, rhs, lhs);
                self.assembler.xori(dst, dst, 1);
            }
            Condition::AboveOrEqual => {
                self.assembler.sltu(dst, lhs, rhs);
                self.assembler.xori(dst, dst, 1);
            }
            Condition::Negative | Condition::PositiveOrZero => {
                match width {
                    W32 => self.assembler.subw(EXTRA_SCRATCH, lhs, rhs),
                    W64 => self.assembler.sub(EXTRA_SCRATCH, lhs, rhs),
                }
                self.assembler.slt(dst, EXTRA_SCRATCH, ZERO);
                if condition == Condition::PositiveOrZero {
                    self.assembler.xori(dst, dst, 1);
                }
            }
        }
    }

    fn compare_set(&mut self, width: Width, condition: Condition, dst: Gpr, lhs: Gpr, rhs: Operand) {
        let (lhs, rhs) = self.compare_operands(width, lhs, rhs);
        self.set_registers(width, condition, dst, lhs, rhs);
    }

    /// `dst = (lhs condition rhs) ? if_true : if_false`, as a mask (no branches).
    #[allow(clippy::too_many_arguments)]
    fn select(&mut self, width: Width, condition: Condition, lhs: Gpr, rhs: Gpr, dst: Gpr, if_true: Gpr, if_false: Gpr) {
        let (lhs, rhs) = self.compare_operands(width, lhs, Operand::Register(rhs));
        // NB: The compare reads its operands before anything is written, and `dst` is written last, so any of the
        //     registers may alias.
        self.set_registers(width, condition, ADDRESS_SCRATCH, lhs, rhs);
        self.assembler.neg(ADDRESS_SCRATCH, ADDRESS_SCRATCH);
        self.assembler.xor(VALUE_SCRATCH, if_true, if_false);
        self.assembler.and(VALUE_SCRATCH, VALUE_SCRATCH, ADDRESS_SCRATCH);
        self.assembler.xor(dst, if_false, VALUE_SCRATCH);
        if width == W32 {
            self.assembler.zext_w(dst, dst);
        }
    }

    /// Branches on `value & mask` for a Zero/NonZero/Negative/PositiveOrZero condition.
    fn branch_test(&mut self, width: Width, condition: Condition, value: Gpr, mask: u64, target: Label) {
        let all_ones = match width {
            W32 => u64::from(u32::MAX),
            W64 => u64::MAX,
        };
        let mask = mask & all_ones;
        let sign_test = matches!(condition, Condition::Negative | Condition::PositiveOrZero);
        let set = matches!(condition, Condition::NonZero | Condition::NotEqual | Condition::Negative);
        if !sign_test && mask.is_power_of_two() && mask >= 2048 {
            // Shift the bit into the sign.
            self.assembler
                .slli(ADDRESS_SCRATCH, value, 63 - mask.trailing_zeros());
            let branch = if set { Branch::Lt } else { Branch::Ge };
            return self.assembler.branch(branch, ADDRESS_SCRATCH, ZERO, target);
        }
        let masked = if mask == u64::MAX {
            value
        } else if mask == u64::from(u32::MAX) && !sign_test {
            // The low half is zero exactly when it is zero shifted to the top.
            self.assembler.slli(ADDRESS_SCRATCH, value, 32);
            ADDRESS_SCRATCH
        } else if fits_i12(mask as i64) {
            self.assembler.andi(ADDRESS_SCRATCH, value, mask as i32);
            ADDRESS_SCRATCH
        } else {
            self.mov_mask(VALUE_SCRATCH, mask as i64);
            self.assembler.and(ADDRESS_SCRATCH, value, VALUE_SCRATCH);
            ADDRESS_SCRATCH
        };
        if sign_test {
            let signed = if width == W32 {
                self.assembler.sext_w(ADDRESS_SCRATCH, masked);
                ADDRESS_SCRATCH
            } else {
                masked
            };
            let branch = if set { Branch::Lt } else { Branch::Ge };
            return self.assembler.branch(branch, signed, ZERO, target);
        }
        let branch = if set { Branch::Ne } else { Branch::Eq };
        self.assembler.branch(branch, masked, ZERO, target);
    }

    /// Computes a double condition into a scratch register.
    fn double_flag(&mut self, condition: DoubleCondition, lhs: Fpr, rhs: Fpr) -> DoubleFlag {
        let flag = ADDRESS_SCRATCH;
        let not_equal_ordered = |masm: &mut Self| {
            // Less or greater: false when unordered.
            masm.assembler.flt_d(ADDRESS_SCRATCH, lhs, rhs);
            masm.assembler.flt_d(VALUE_SCRATCH, rhs, lhs);
            masm.assembler.or(ADDRESS_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        };
        let ordered = |masm: &mut Self| {
            masm.assembler.feq_d(ADDRESS_SCRATCH, lhs, lhs);
            masm.assembler.feq_d(VALUE_SCRATCH, rhs, rhs);
            masm.assembler.and(ADDRESS_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        };
        let inverted = match condition {
            DoubleCondition::Equal => {
                self.assembler.feq_d(flag, lhs, rhs);
                false
            }
            DoubleCondition::NotEqualOrUnordered => {
                self.assembler.feq_d(flag, lhs, rhs);
                true
            }
            DoubleCondition::NotEqual => {
                not_equal_ordered(self);
                false
            }
            DoubleCondition::EqualOrUnordered => {
                not_equal_ordered(self);
                true
            }
            DoubleCondition::LessThan => {
                self.assembler.flt_d(flag, lhs, rhs);
                false
            }
            DoubleCondition::GreaterThanOrEqualOrUnordered => {
                self.assembler.flt_d(flag, lhs, rhs);
                true
            }
            DoubleCondition::LessThanOrEqual => {
                self.assembler.fle_d(flag, lhs, rhs);
                false
            }
            DoubleCondition::GreaterThanOrUnordered => {
                self.assembler.fle_d(flag, lhs, rhs);
                true
            }
            DoubleCondition::GreaterThan => {
                self.assembler.flt_d(flag, rhs, lhs);
                false
            }
            DoubleCondition::LessThanOrEqualOrUnordered => {
                self.assembler.flt_d(flag, rhs, lhs);
                true
            }
            DoubleCondition::GreaterThanOrEqual => {
                self.assembler.fle_d(flag, rhs, lhs);
                false
            }
            DoubleCondition::LessThanOrUnordered => {
                self.assembler.fle_d(flag, rhs, lhs);
                true
            }
            DoubleCondition::Ordered => {
                ordered(self);
                false
            }
            DoubleCondition::Unordered => {
                ordered(self);
                true
            }
        };
        DoubleFlag {
            register: flag,
            inverted,
        }
    }

    /// `dst = fmin/fmax(lhs, rhs)`, or NaN if either is NaN.
    fn min_max_double(&mut self, max: bool, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        let nan = self.assembler.new_label();
        let done = self.assembler.new_label();
        self.assembler.feq_d(ADDRESS_SCRATCH, lhs, lhs);
        self.assembler.feq_d(VALUE_SCRATCH, rhs, rhs);
        self.assembler.and(ADDRESS_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        self.assembler.branch(Branch::Eq, ADDRESS_SCRATCH, ZERO, nan);
        if max {
            self.assembler.fmax_d(dst, lhs, rhs);
        } else {
            self.assembler.fmin_d(dst, lhs, rhs);
        }
        self.assembler.jal(ZERO, done);
        self.assembler.bind(nan);
        // The canonical NaN.
        self.assembler.fadd_d(dst, lhs, rhs);
        self.assembler.bind(done);
    }

    /// Rounds `src` to an integral double with `mode` (toward minus or plus infinity).
    fn round_double(&mut self, mode: RoundingMode, dst: Fpr, src: Fpr) {
        let keep = self.assembler.new_label();
        let done = self.assembler.new_label();
        // Doubles of magnitude 2^52 and up (and infinities and NaN) are integral already: their biased exponent is
        // 1023 + 52 or more.
        self.assembler.fmv_x_d(ADDRESS_SCRATCH, src);
        self.assembler.srli(ADDRESS_SCRATCH, ADDRESS_SCRATCH, 52);
        self.assembler.andi(ADDRESS_SCRATCH, ADDRESS_SCRATCH, 0x7ff);
        self.assembler.li(VALUE_SCRATCH, 1023 + 52);
        self.assembler
            .branch(Branch::Geu, ADDRESS_SCRATCH, VALUE_SCRATCH, keep);
        self.assembler.fcvt_l_d(ADDRESS_SCRATCH, src, mode);
        self.assembler
            .fcvt_d_l(FP_SCRATCH, ADDRESS_SCRATCH, RoundingMode::Rne);
        // The sign of the input, for the zeros: floor(-0) and ceil(-0.5) are -0.
        self.assembler.fsgnj_d(dst, FP_SCRATCH, src);
        self.assembler.jal(ZERO, done);
        self.assembler.bind(keep);
        self.move_double(dst, src);
        self.assembler.bind(done);
    }

    /// Reverses the order of the low `bytes` bytes of `src` into `dst`, zero-extending. `dst` may be `src`.
    fn byte_swap(&mut self, bytes: u32, dst: Gpr, src: Gpr) {
        // NB: RV64GC has no rev8 (Zbb does), so each byte moves on its own.
        for index in 0..bytes {
            let byte = if index == 0 {
                ADDRESS_SCRATCH
            } else {
                self.assembler.srli(ADDRESS_SCRATCH, src, 8 * index);
                ADDRESS_SCRATCH
            };
            if index != 7 {
                self.assembler.andi(ADDRESS_SCRATCH, if index == 0 { src } else { byte }, 0xff);
            }
            let shift = 8 * (bytes - 1 - index);
            if shift != 0 {
                self.assembler.slli(ADDRESS_SCRATCH, ADDRESS_SCRATCH, shift);
            }
            if index == 0 {
                self.assembler.mv(EXTRA_SCRATCH, ADDRESS_SCRATCH);
            } else {
                self.assembler.or(EXTRA_SCRATCH, EXTRA_SCRATCH, ADDRESS_SCRATCH);
            }
        }
        self.assembler.mv(dst, EXTRA_SCRATCH);
    }

    /// Moves 2^`exponent`, a normal double, into `dst`, without the constant pool or the scratch registers other than
    /// `EXTRA_SCRATCH`.
    fn move_power_of_two_to_double(&mut self, dst: Fpr, exponent: i32) {
        self.assembler.li(EXTRA_SCRATCH, i64::from(1023 + exponent));
        self.assembler.slli(EXTRA_SCRATCH, EXTRA_SCRATCH, 52);
        self.assembler.fmv_d_x(dst, EXTRA_SCRATCH);
    }

    /// Branches to `overflow` unless `result`, the exact 64-bit result of a 32-bit operation on sign-extended
    /// operands, fits in 32 bits; then moves it, zero-extended, to `dst`.
    fn finish_overflow32(&mut self, dst: Gpr, result: Gpr, overflow: Label) {
        self.assembler.sext_w(VALUE_SCRATCH, result);
        self.assembler.branch(Branch::Ne, result, VALUE_SCRATCH, overflow);
        self.assembler.zext_w(dst, result);
    }

    /// Bytes of the saved registers of `frame`, between its frame pointer and its locals.
    fn save_area_size(frame: &MachineFrame) -> i32 {
        (frame.caller_stack_offset - 16 - frame.locals_size) as i32
    }

    /// Saves (or restores, if `restore`) the registers of `frame` while the stack pointer is at the bottom of the save
    /// area, in the order of AArch64's pairs: the first pair just below the frame pointer, the lower register of a pair
    /// at the lower address.
    fn save_registers(&mut self, frame: &MachineFrame, restore: bool) {
        let mut offset = Self::save_area_size(frame);
        let (gprs, gpr_count) = encodings(frame.saved_gprs.iter().map(|register| register.0));
        let (fprs, fpr_count) = encodings(frame.saved_fprs.iter().map(|register| register.0));
        for (class, is_fpr) in [(&gprs[..gpr_count], false), (&fprs[..fpr_count], true)] {
            for pair in class.chunks(2) {
                offset -= 16;
                for (index, encoding) in pair.iter().enumerate() {
                    let at = offset + 8 * index as i32;
                    match (is_fpr, restore) {
                        (false, false) => self.assembler.sd(Gpr(*encoding), SP, at),
                        (false, true) => self.assembler.ld(Gpr(*encoding), SP, at),
                        (true, false) => self.assembler.fsd(Fpr(*encoding), SP, at),
                        (true, true) => self.assembler.fld(Fpr(*encoding), SP, at),
                    }
                }
            }
        }
        debug_assert_eq!(offset, 0);
    }
}

impl PortableMacroAssembler for MacroAssembler<'_> {
    type In<'a> = MacroAssembler<'a>;

    const ARCHITECTURE: Architecture = Architecture::Riscv64;
    const HAS_VECTOR_FPRS: bool = false;
    const ARGUMENT_GPRS: &'static [Gpr] = &[A0, A1, A2, A3, A4, A5, A6, A7];
    const ARGUMENT_FPRS: &'static [Fpr] = &[
        FA0,
        FA1,
        FA2,
        Fpr(13),
        Fpr(14),
        Fpr(15),
        Fpr(16),
        FA7,
    ];
    const RETURN_GPRS: [Gpr; 2] = [A0, A1];
    /// ra, s0 (the frame pointer), s1 and s2-s11. The prologue always saves ra and the frame pointer.
    const CALLEE_SAVED_GPRS: GprSet = GprSet(0x0ffc_0302);
    /// fs0-fs1 and fs2-fs11.
    const CALLEE_SAVED_FPRS: FprSet = FprSet(0x0ffc_0300);
    /// t0-t2, a0-a7 and t3-t6. ra is saved by the prologue, gp and tp are never touched.
    const CALLER_SAVED_GPRS: GprSet = GprSet(0xf003_fce0);
    /// ft0-ft7, fa0-fa7 and ft8-ft11.
    const CALLER_SAVED_FPRS: FprSet = FprSet(0xf003_fcff);
    const SCRATCH_GPRS: GprSet = GprSet::of(&[EXTRA_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH]);
    const SCRATCH_FPRS: FprSet = FprSet::of(&[FP_SCRATCH]);
    /// t0-t2, s1, a0-a7, s2-s11 and t3.
    const ALLOCATABLE_GPRS: GprSet = GprSet(0x1fff_fee0);
    const ALLOCATABLE_FPRS: FprSet = FprSet(0x7fff_ffff);
    const SHIFT_AMOUNT_GPR: Option<Gpr> = None;
    const STACK_POINTER: Gpr = SP;
    const FRAME_POINTER: Gpr = FP;

    fn new<'a>(code: &'a mut Column<u8>, work: &'a Zone) -> MacroAssembler<'a> {
        MacroAssembler {
            assembler: Assembler::new(code, work),
            constants: ZoneMap::new_in(work),
            cell_constants: ZoneMap::new_in(work),
            compressed_constants: ZoneMap::new_in(work),
            cell_encoding: None,
            forbidden_cells: ZoneVec::new_in(work),
            has_untyped_cell: false,
        }
    }

    fn offset(&self) -> usize {
        self.assembler.offset()
    }

    fn new_label(&mut self) -> Label {
        self.assembler.new_label()
    }

    fn bind(&mut self, label: Label) {
        self.assembler.bind(label);
    }

    fn label_offset(&self, label: Label) -> Option<usize> {
        self.assembler.label_offset(label)
    }

    fn patchable_nop(&mut self) -> usize {
        let offset = self.assembler.offset();
        self.assembler.nop();
        offset
    }

    fn jump_patch(from: usize, to: usize) -> JumpPatch {
        JumpPatch::new(&Assembler::jump_word(from, to).to_le_bytes())
    }

    fn finish(mut self, cells: &mut impl core::iter::Extend<(u32, RelocationKind)>) -> Result<usize, AsmError> {
        if self.has_untyped_cell {
            return Err(AsmError::UntypedCell);
        }
        let data_offset = self.assembler.offset();
        if !self.constants.is_empty() {
            self.assembler.align_data(8);
            for (value, label) in self.constants.iter() {
                self.assembler.bind(*label);
                self.assembler.data_u64(*value);
            }
        }
        cells.extend(self.assembler.buffer().cell_places().iter().copied());
        if !self.cell_constants.is_empty() {
            self.assembler.align_data(8);
            for (cell, label) in self.cell_constants.iter() {
                self.assembler.bind(*label);
                cells.extend([(
                    u32::try_from(self.assembler.offset()).expect("code fits in 4 GiB"),
                    cell.kind(),
                )]);
                self.assembler.data_u64(cell.bits());
            }
        }
        if !self.compressed_constants.is_empty() {
            self.assembler.align_data(4);
            for (compressed, label) in self.compressed_constants.iter() {
                self.assembler.bind(*label);
                cells.extend([(
                    u32::try_from(self.assembler.offset()).expect("code fits in 4 GiB"),
                    RelocationKind::PoolCompressed,
                )]);
                self.assembler.data_u32(*compressed);
            }
            // NB: Listings read the data as 8-byte words.
            self.assembler.align_data(8);
        }
        self.assembler.finish()?;
        Ok(data_offset)
    }

    fn forbid_untyped_cells(&mut self, cells: &EmbeddedCells<'_>) {
        self.cell_encoding = Some(cells.encoding());
        self.forbidden_cells.clear();
        self.forbidden_cells.extend(cells.addresses());
    }

    fn unreachable(&mut self) {
        self.assembler.unimp();
    }

    fn move64(&mut self, dst: Gpr, src: Gpr) {
        if dst != src {
            self.assembler.mv(dst, src);
        }
    }

    fn move32(&mut self, dst: Gpr, src: Gpr) {
        self.assembler.zext_w(dst, src);
    }

    fn move_imm64(&mut self, dst: Gpr, imm: u64) {
        self.mov_imm(dst, imm as i64);
    }

    fn move_cell(&mut self, dst: Gpr, cell: CellConstant) {
        let label = self.cell_constant(cell);
        self.assembler.load_label(Load::Ld, dst, label);
    }

    fn move_imm32(&mut self, dst: Gpr, imm: u32) {
        self.assembler.li(dst, i64::from(imm));
    }

    fn sign_extend32_to_64(&mut self, dst: Gpr, src: Gpr) {
        self.assembler.sext_w(dst, src);
    }

    fn load8(&mut self, dst: Gpr, address: &Address) {
        self.load(Load::Lbu, dst, address);
    }

    fn load8_sign_extend(&mut self, dst: Gpr, address: &Address) {
        self.load(Load::Lb, dst, address);
    }

    fn load16(&mut self, dst: Gpr, address: &Address) {
        self.load(Load::Lhu, dst, address);
    }

    fn load16_sign_extend(&mut self, dst: Gpr, address: &Address) {
        self.load(Load::Lh, dst, address);
    }

    fn load32(&mut self, dst: Gpr, address: &Address) {
        self.load(Load::Lwu, dst, address);
    }

    fn load64(&mut self, dst: Gpr, address: &Address) {
        self.load(Load::Ld, dst, address);
    }

    fn store8(&mut self, address: &Address, src: Gpr) {
        self.store(Store::Sb, src, address);
    }

    fn store16(&mut self, address: &Address, src: Gpr) {
        self.store(Store::Sh, src, address);
    }

    fn store32(&mut self, address: &Address, src: Gpr) {
        self.store(Store::Sw, src, address);
    }

    fn store64(&mut self, address: &Address, src: Gpr) {
        self.store(Store::Sd, src, address);
    }

    fn store_imm8(&mut self, address: &Address, imm: u8) {
        self.store_imm(Store::Sb, address, u64::from(imm));
    }

    fn store_imm16(&mut self, address: &Address, imm: u16) {
        self.store_imm(Store::Sh, address, u64::from(imm));
    }

    fn store_imm32(&mut self, address: &Address, imm: u32) {
        // NB: Sign-extended, which builds in fewer instructions and stores the same 32 bits.
        self.store_imm(Store::Sw, address, imm as i32 as i64 as u64);
    }

    fn store_imm64(&mut self, address: &Address, imm: u64) {
        self.store_imm(Store::Sd, address, imm);
    }

    fn store_cell32(&mut self, address: &Address, compressed: CompressedCell) {
        self.load_compressed_cell(VALUE_SCRATCH, compressed);
        self.store(Store::Sw, VALUE_SCRATCH, address);
    }

    fn store_cell64(&mut self, address: &Address, cell: CellConstant) {
        self.move_cell(VALUE_SCRATCH, cell);
        self.store(Store::Sd, VALUE_SCRATCH, address);
    }

    fn load_imm128(&mut self, _dst: Fpr, _imm: u128) {
        unreachable!("RISC-V has no 128-bit floating point registers (see HAS_VECTOR_FPRS)");
    }

    fn store128(&mut self, _address: &Address, _src: Fpr) {
        unreachable!("RISC-V has no 128-bit floating point registers (see HAS_VECTOR_FPRS)");
    }

    fn add32_to_memory_imm(&mut self, address: &Address, imm: i32) {
        self.add_to_memory_imm(W32, address, imm);
    }

    fn add64_to_memory_imm(&mut self, address: &Address, imm: i32) {
        self.add_to_memory_imm(W64, address, imm);
    }

    fn load_effective_address(&mut self, dst: Gpr, address: &Address) {
        let mut base = address.base;
        if let Some((index, scale)) = address.index {
            if scale == Scale::One {
                self.assembler.add(ADDRESS_SCRATCH, base, index);
            } else {
                self.assembler.slli(ADDRESS_SCRATCH, index, u32::from(scale.log2()));
                self.assembler.add(ADDRESS_SCRATCH, ADDRESS_SCRATCH, base);
            }
            base = ADDRESS_SCRATCH;
        }
        let displacement = i64::from(address.displacement);
        if fits_i12(displacement) {
            if displacement != 0 || dst != base {
                self.assembler.addi(dst, base, displacement as i32);
            }
            return;
        }
        self.assembler.li(VALUE_SCRATCH, displacement);
        self.assembler.add(dst, base, VALUE_SCRATCH);
    }

    fn load_double(&mut self, dst: Fpr, address: &Address) {
        let (base, offset) = self.legalize(address);
        self.assembler.fld(dst, base, offset);
    }

    fn store_double(&mut self, address: &Address, src: Fpr) {
        let (base, offset) = self.legalize(address);
        self.assembler.fsd(src, base, offset);
    }

    fn load_float_as_double(&mut self, dst: Fpr, address: &Address) {
        let (base, offset) = self.legalize(address);
        self.assembler.load_fp(false, dst, base, offset);
        self.assembler.fcvt_d_s(dst, dst);
    }

    fn store_double_as_float(&mut self, address: &Address, src: Fpr) {
        self.assembler.fcvt_s_d(FP_SCRATCH, src);
        let (base, offset) = self.legalize(address);
        self.assembler.store_fp(false, FP_SCRATCH, base, offset);
    }

    fn add32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.add(dst, lhs, rhs);
        self.assembler.zext_w(dst, dst);
    }

    fn add32_imm(&mut self, dst: Gpr, lhs: Gpr, imm: i32) {
        self.add_imm(dst, lhs, i64::from(imm));
        self.assembler.zext_w(dst, dst);
    }

    fn add64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.add(dst, lhs, rhs);
    }

    fn add64_imm(&mut self, dst: Gpr, lhs: Gpr, imm: i64) {
        self.add_imm(dst, lhs, imm);
    }

    fn sub32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.sub(dst, lhs, rhs);
        self.assembler.zext_w(dst, dst);
    }

    fn sub32_imm(&mut self, dst: Gpr, lhs: Gpr, imm: i32) {
        self.add_imm(dst, lhs, -i64::from(imm));
        self.assembler.zext_w(dst, dst);
    }

    fn sub64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.sub(dst, lhs, rhs);
    }

    fn sub64_imm(&mut self, dst: Gpr, lhs: Gpr, imm: i64) {
        match imm.checked_neg() {
            Some(negated) => self.add_imm(dst, lhs, negated),
            None => {
                self.mov_imm(VALUE_SCRATCH, imm);
                self.assembler.sub(dst, lhs, VALUE_SCRATCH);
            }
        }
    }

    fn and32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.and(dst, lhs, rhs);
        self.assembler.zext_w(dst, dst);
    }

    fn and32_imm(&mut self, dst: Gpr, lhs: Gpr, imm: u32) {
        if imm < 2048 {
            // The zero upper bits of the immediate clear the upper half.
            self.assembler.andi(dst, lhs, imm as i32);
        } else if fits_i12(i64::from(imm as i32)) {
            self.assembler.andi(dst, lhs, imm as i32);
            self.assembler.zext_w(dst, dst);
        } else {
            self.assembler.li(VALUE_SCRATCH, i64::from(imm));
            self.assembler.and(dst, lhs, VALUE_SCRATCH);
        }
    }

    fn and64_imm(&mut self, dst: Gpr, lhs: Gpr, imm: u64) {
        if fits_i12(imm as i64) {
            self.assembler.andi(dst, lhs, imm as i32);
        } else if imm == u64::from(u32::MAX) {
            self.assembler.zext_w(dst, lhs);
        } else {
            self.mov_mask(VALUE_SCRATCH, imm as i64);
            self.assembler.and(dst, lhs, VALUE_SCRATCH);
        }
    }

    fn or32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.or(dst, lhs, rhs);
        self.assembler.zext_w(dst, dst);
    }

    fn or32_imm(&mut self, dst: Gpr, lhs: Gpr, imm: u32) {
        if fits_i12(i64::from(imm as i32)) {
            self.assembler.ori(dst, lhs, imm as i32);
        } else {
            self.assembler.li(VALUE_SCRATCH, i64::from(imm as i32));
            self.assembler.or(dst, lhs, VALUE_SCRATCH);
        }
        self.assembler.zext_w(dst, dst);
    }

    fn or64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.or(dst, lhs, rhs);
    }

    fn or64_imm(&mut self, dst: Gpr, lhs: Gpr, imm: u64) {
        if fits_i12(imm as i64) {
            self.assembler.ori(dst, lhs, imm as i32);
        } else {
            self.mov_imm(VALUE_SCRATCH, imm as i64);
            self.assembler.or(dst, lhs, VALUE_SCRATCH);
        }
    }

    fn xor32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.xor(dst, lhs, rhs);
        self.assembler.zext_w(dst, dst);
    }

    fn xor32_imm(&mut self, dst: Gpr, lhs: Gpr, imm: u32) {
        if fits_i12(i64::from(imm as i32)) {
            self.assembler.xori(dst, lhs, imm as i32);
        } else {
            self.assembler.li(VALUE_SCRATCH, i64::from(imm as i32));
            self.assembler.xor(dst, lhs, VALUE_SCRATCH);
        }
        self.assembler.zext_w(dst, dst);
    }

    fn xor64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.xor(dst, lhs, rhs);
    }

    fn xor64_imm(&mut self, dst: Gpr, lhs: Gpr, imm: u64) {
        if fits_i12(imm as i64) {
            self.assembler.xori(dst, lhs, imm as i32);
        } else {
            self.mov_imm(VALUE_SCRATCH, imm as i64);
            self.assembler.xor(dst, lhs, VALUE_SCRATCH);
        }
    }

    fn mul32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.mulw(dst, lhs, rhs);
        self.assembler.zext_w(dst, dst);
    }

    fn mul32_imm(&mut self, dst: Gpr, lhs: Gpr, imm: u32) {
        self.assembler.li(VALUE_SCRATCH, i64::from(imm as i32));
        self.assembler.mulw(dst, lhs, VALUE_SCRATCH);
        self.assembler.zext_w(dst, dst);
    }

    fn mul64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.assembler.mul(dst, lhs, rhs);
    }

    fn neg32(&mut self, dst: Gpr, src: Gpr) {
        self.assembler.neg(dst, src);
        self.assembler.zext_w(dst, dst);
    }

    fn count_leading_zeros32(&mut self, dst: Gpr, src: Gpr) {
        // NB: RV64GC has no clz (Zbb does). The low 32 bits convert to a double exactly, whose biased exponent is
        //     1023 + 31 - clz for a nonzero value, and 0 for zero, which this maps to 32.
        self.assembler.zext_w(ADDRESS_SCRATCH, src);
        self.assembler
            .fcvt_d_l(FP_SCRATCH, ADDRESS_SCRATCH, RoundingMode::Rne);
        self.assembler.fmv_x_d(ADDRESS_SCRATCH, FP_SCRATCH);
        self.assembler.srli(ADDRESS_SCRATCH, ADDRESS_SCRATCH, 52);
        self.assembler.seqz(EXTRA_SCRATCH, ADDRESS_SCRATCH);
        self.assembler.neg(EXTRA_SCRATCH, EXTRA_SCRATCH);
        self.assembler.andi(EXTRA_SCRATCH, EXTRA_SCRATCH, 1023 + 31 - 32);
        self.assembler.li(VALUE_SCRATCH, 1023 + 31);
        self.assembler.sub(VALUE_SCRATCH, VALUE_SCRATCH, ADDRESS_SCRATCH);
        self.assembler.sub(dst, VALUE_SCRATCH, EXTRA_SCRATCH);
    }

    fn shl32(&mut self, dst: Gpr, src: Gpr, amount: Gpr) {
        self.assembler.sllw(dst, src, amount);
        self.assembler.zext_w(dst, dst);
    }

    fn shl32_imm(&mut self, dst: Gpr, src: Gpr, amount: u8) {
        let amount = u32::from(amount & 31);
        if amount == 0 {
            return self.move32(dst, src);
        }
        // Shifting into the top half and back zero-extends on the way.
        self.assembler.slli(dst, src, 32 + amount);
        self.assembler.srli(dst, dst, 32);
    }

    fn shl64(&mut self, dst: Gpr, src: Gpr, amount: Gpr) {
        self.assembler.sll(dst, src, amount);
    }

    fn shl64_imm(&mut self, dst: Gpr, src: Gpr, amount: u8) {
        let amount = u32::from(amount & 63);
        if amount == 0 {
            return self.move64(dst, src);
        }
        self.assembler.slli(dst, src, amount);
    }

    fn shr32(&mut self, dst: Gpr, src: Gpr, amount: Gpr) {
        self.assembler.srlw(dst, src, amount);
        self.assembler.zext_w(dst, dst);
    }

    fn shr32_imm(&mut self, dst: Gpr, src: Gpr, amount: u8) {
        let amount = u32::from(amount & 31);
        if amount == 0 {
            return self.move32(dst, src);
        }
        // srliw sign-extends bit 31, which is zero after a shift by one or more.
        self.assembler.srliw(dst, src, amount);
    }

    fn shr64_imm(&mut self, dst: Gpr, src: Gpr, amount: u8) {
        let amount = u32::from(amount & 63);
        if amount == 0 {
            return self.move64(dst, src);
        }
        self.assembler.srli(dst, src, amount);
    }

    fn sar32(&mut self, dst: Gpr, src: Gpr, amount: Gpr) {
        self.assembler.sraw(dst, src, amount);
        self.assembler.zext_w(dst, dst);
    }

    fn sar32_imm(&mut self, dst: Gpr, src: Gpr, amount: u8) {
        let amount = u32::from(amount & 31);
        if amount == 0 {
            return self.move32(dst, src);
        }
        self.assembler.sraiw(dst, src, amount);
        self.assembler.zext_w(dst, dst);
    }

    fn byte_swap32(&mut self, dst: Gpr, src: Gpr) {
        self.byte_swap(4, dst, src);
    }

    fn byte_swap64(&mut self, dst: Gpr, src: Gpr) {
        self.byte_swap(8, dst, src);
    }

    fn branch_add32_overflow(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, overflow: Label) {
        self.assembler.sext_w(ADDRESS_SCRATCH, lhs);
        self.assembler.sext_w(VALUE_SCRATCH, rhs);
        self.assembler
            .add(EXTRA_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        self.finish_overflow32(dst, EXTRA_SCRATCH, overflow);
    }

    fn branch_add32_imm_overflow(&mut self, dst: Gpr, lhs: Gpr, imm: i32, overflow: Label) {
        self.assembler.sext_w(ADDRESS_SCRATCH, lhs);
        if fits_i12(i64::from(imm)) {
            self.assembler.addi(EXTRA_SCRATCH, ADDRESS_SCRATCH, imm);
        } else {
            self.assembler.li(VALUE_SCRATCH, i64::from(imm));
            self.assembler
                .add(EXTRA_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        }
        self.finish_overflow32(dst, EXTRA_SCRATCH, overflow);
    }

    fn branch_sub32_overflow(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, overflow: Label) {
        self.assembler.sext_w(ADDRESS_SCRATCH, lhs);
        self.assembler.sext_w(VALUE_SCRATCH, rhs);
        self.assembler
            .sub(EXTRA_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        self.finish_overflow32(dst, EXTRA_SCRATCH, overflow);
    }

    fn branch_sub32_imm_overflow(&mut self, dst: Gpr, lhs: Gpr, imm: i32, overflow: Label) {
        self.assembler.sext_w(ADDRESS_SCRATCH, lhs);
        let negated = -i64::from(imm);
        if fits_i12(negated) {
            self.assembler
                .addi(EXTRA_SCRATCH, ADDRESS_SCRATCH, negated as i32);
        } else {
            self.assembler.li(VALUE_SCRATCH, i64::from(imm));
            self.assembler
                .sub(EXTRA_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        }
        self.finish_overflow32(dst, EXTRA_SCRATCH, overflow);
    }

    fn branch_mul32_overflow(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, overflow: Label) {
        self.assembler.sext_w(ADDRESS_SCRATCH, lhs);
        self.assembler.sext_w(VALUE_SCRATCH, rhs);
        self.assembler
            .mul(EXTRA_SCRATCH, ADDRESS_SCRATCH, VALUE_SCRATCH);
        self.finish_overflow32(dst, EXTRA_SCRATCH, overflow);
    }

    fn branch32(&mut self, condition: Condition, lhs: Gpr, rhs: Gpr, target: Label) {
        self.branch_compare(W32, condition, lhs, Operand::Register(rhs), target);
    }

    fn branch32_imm(&mut self, condition: Condition, lhs: Gpr, imm: i32, target: Label) {
        self.branch_compare(W32, condition, lhs, Operand::Immediate(i64::from(imm)), target);
    }

    fn branch64(&mut self, condition: Condition, lhs: Gpr, rhs: Gpr, target: Label) {
        self.branch_compare(W64, condition, lhs, Operand::Register(rhs), target);
    }

    fn branch_if_stack_pointer_below(&mut self, limit: &Address, target: Label) {
        self.load(Load::Ld, VALUE_SCRATCH, limit);
        self.assembler.branch(Branch::Ltu, SP, VALUE_SCRATCH, target);
    }

    fn branch64_imm(&mut self, condition: Condition, lhs: Gpr, imm: i64, target: Label) {
        self.branch_compare(W64, condition, lhs, Operand::Immediate(imm), target);
    }

    fn branch64_cell(&mut self, condition: Condition, lhs: Gpr, cell: CellConstant, target: Label) {
        self.move_cell(VALUE_SCRATCH, cell);
        self.branch_registers(condition, lhs, VALUE_SCRATCH, target);
    }

    fn branch32_memory_imm(&mut self, condition: Condition, address: &Address, imm: i32, target: Label) {
        // NB: The load sign-extends, like the compare of 32-bit values does.
        self.load(Load::Lw, ADDRESS_SCRATCH, address);
        let rhs = self.immediate_register(VALUE_SCRATCH, i64::from(imm));
        self.branch_compare(W64, condition, ADDRESS_SCRATCH, Operand::Register(rhs), target);
    }

    fn branch32_memory_cell(
        &mut self,
        condition: Condition,
        address: &Address,
        compressed: CompressedCell,
        target: Label,
    ) {
        self.load(Load::Lw, ADDRESS_SCRATCH, address);
        self.load_compressed_cell(VALUE_SCRATCH, compressed);
        self.branch_compare(
            W64,
            condition,
            ADDRESS_SCRATCH,
            Operand::Register(VALUE_SCRATCH),
            target,
        );
    }

    fn branch32_cell(&mut self, condition: Condition, lhs: Gpr, compressed: CompressedCell, target: Label) {
        self.assembler.sext_w(ADDRESS_SCRATCH, lhs);
        self.load_compressed_cell(VALUE_SCRATCH, compressed);
        self.branch_compare(
            W64,
            condition,
            ADDRESS_SCRATCH,
            Operand::Register(VALUE_SCRATCH),
            target,
        );
    }

    fn branch16_memory_imm(&mut self, condition: Condition, address: &Address, imm: u16, target: Label) {
        // NB: Both sides are zero-extended 16-bit values, which compare in 64 bits like in 32.
        self.load(Load::Lhu, ADDRESS_SCRATCH, address);
        let rhs = self.immediate_register(VALUE_SCRATCH, i64::from(imm));
        self.branch_compare(W64, condition, ADDRESS_SCRATCH, Operand::Register(rhs), target);
    }

    fn branch_test8_memory(&mut self, condition: Condition, address: &Address, target: Label) {
        let branch = match condition {
            Condition::Zero | Condition::Equal => Branch::Eq,
            Condition::NonZero | Condition::NotEqual => Branch::Ne,
            _ => unreachable!("a byte is tested for zero or nonzero only"),
        };
        self.load(Load::Lbu, ADDRESS_SCRATCH, address);
        self.assembler.branch(branch, ADDRESS_SCRATCH, ZERO, target);
    }

    fn branch32_memory(&mut self, condition: Condition, address: &Address, rhs: Gpr, target: Label) {
        self.load(Load::Lw, ADDRESS_SCRATCH, address);
        self.branch_compare(W32, condition, ADDRESS_SCRATCH, Operand::Register(rhs), target);
    }

    fn branch64_memory(&mut self, condition: Condition, address: &Address, rhs: Gpr, target: Label) {
        self.load(Load::Ld, ADDRESS_SCRATCH, address);
        self.branch_compare(W64, condition, ADDRESS_SCRATCH, Operand::Register(rhs), target);
    }

    fn branch64_memory_imm(&mut self, condition: Condition, address: &Address, imm: i64, target: Label) {
        self.load(Load::Ld, ADDRESS_SCRATCH, address);
        self.branch_compare(W64, condition, ADDRESS_SCRATCH, Operand::Immediate(imm), target);
    }

    fn branch_test32(&mut self, condition: Condition, value: Gpr, mask: u32, target: Label) {
        self.branch_test(W32, condition, value, u64::from(mask), target);
    }

    fn branch_test64(&mut self, condition: Condition, value: Gpr, mask: u64, target: Label) {
        self.branch_test(W64, condition, value, mask, target);
    }

    fn compare32_set(&mut self, condition: Condition, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.compare_set(W32, condition, dst, lhs, Operand::Register(rhs));
    }

    fn compare32_imm_set(&mut self, condition: Condition, dst: Gpr, lhs: Gpr, imm: i32) {
        self.compare_set(W32, condition, dst, lhs, Operand::Immediate(i64::from(imm)));
    }

    fn compare64_set(&mut self, condition: Condition, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        self.compare_set(W64, condition, dst, lhs, Operand::Register(rhs));
    }

    fn compare64_imm_set(&mut self, condition: Condition, dst: Gpr, lhs: Gpr, imm: i64) {
        self.compare_set(W64, condition, dst, lhs, Operand::Immediate(imm));
    }

    fn select32(&mut self, condition: Condition, lhs: Gpr, rhs: Gpr, dst: Gpr, if_true: Gpr, if_false: Gpr) {
        self.select(W32, condition, lhs, rhs, dst, if_true, if_false);
    }

    fn jump(&mut self, target: Label) {
        self.assembler.jal(ZERO, target);
    }

    fn call(&mut self, target: Label) {
        self.assembler.jal(RA, target);
    }

    fn call_register(&mut self, target: Gpr) {
        self.assembler.jalr(RA, target, 0);
    }

    fn call_absolute(&mut self, address: u64) {
        self.mov_imm(ADDRESS_SCRATCH, address as i64);
        self.assembler.jalr(RA, ADDRESS_SCRATCH, 0);
    }

    fn ret(&mut self) {
        self.assembler.jalr(ZERO, RA, 0);
    }

    fn move_double(&mut self, dst: Fpr, src: Fpr) {
        if dst != src {
            self.assembler.fsgnj_d(dst, src, src);
        }
    }

    fn move_double_imm(&mut self, dst: Fpr, value: f64) {
        let bits = value.to_bits();
        if bits == 0 {
            self.assembler.fmv_d_x(dst, ZERO);
        } else if immediate_steps(bits as i64).len() <= 2 {
            self.assembler.li(ADDRESS_SCRATCH, bits as i64);
            self.assembler.fmv_d_x(dst, ADDRESS_SCRATCH);
        } else {
            let label = self.constant(bits);
            self.assembler
                .load_fp_label(true, dst, ADDRESS_SCRATCH, label);
        }
    }

    fn move_gpr_to_double(&mut self, dst: Fpr, src: Gpr) {
        self.assembler.fmv_d_x(dst, src);
    }

    fn move_double_to_gpr(&mut self, dst: Gpr, src: Fpr) {
        self.assembler.fmv_x_d(dst, src);
    }

    fn move_float_bits_to_double(&mut self, dst: Fpr, src: Gpr) {
        self.assembler.fmv_w_x(FP_SCRATCH, src);
        self.assembler.fcvt_d_s(dst, FP_SCRATCH);
    }

    fn move_double_as_float_bits(&mut self, dst: Gpr, src: Fpr) {
        self.assembler.fcvt_s_d(FP_SCRATCH, src);
        self.assembler.fmv_x_w(dst, FP_SCRATCH);
        self.assembler.zext_w(dst, dst);
    }

    fn add_double(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        self.assembler.fadd_d(dst, lhs, rhs);
    }

    fn sub_double(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        self.assembler.fsub_d(dst, lhs, rhs);
    }

    fn mul_double(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        self.assembler.fmul_d(dst, lhs, rhs);
    }

    fn div_double(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        self.assembler.fdiv_d(dst, lhs, rhs);
    }

    fn min_double(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        self.min_max_double(false, dst, lhs, rhs);
    }

    fn max_double(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        self.min_max_double(true, dst, lhs, rhs);
    }

    fn sqrt_double(&mut self, dst: Fpr, src: Fpr) {
        self.assembler.fsqrt_d(dst, src);
    }

    fn floor_double(&mut self, dst: Fpr, src: Fpr) {
        self.round_double(RoundingMode::Rdn, dst, src);
    }

    fn ceil_double(&mut self, dst: Fpr, src: Fpr) {
        self.round_double(RoundingMode::Rup, dst, src);
    }

    fn trunc_double(&mut self, dst: Fpr, src: Fpr) {
        self.round_double(RoundingMode::Rtz, dst, src);
    }

    fn round_double_to_float(&mut self, dst: Fpr, src: Fpr) {
        self.assembler.fcvt_s_d(FP_SCRATCH, src);
        self.assembler.fcvt_d_s(dst, FP_SCRATCH);
    }

    fn round_double_to_half(&mut self, dst: Fpr, src: Fpr) {
        // NB: RV64GC has no halves (Zfh does), and rounding to a float first would round twice. So this rounds the
        //     magnitude to a multiple of its half quantum, as x86-64 does: 2^(e - 10) for the exponent e of the
        //     magnitude, and 2^-24 (the quantum of subnormal halves) below the smallest normal half, 2^-14. Scaling
        //     by a power of two is exact; only the conversion to an integer rounds, to nearest, ties to even.
        //     Infinities get a finite quantum and stay infinite; fmax.d gives NaN the smallest quantum, and the
        //     division keeps it NaN.
        self.assembler.fmv_x_d(ADDRESS_SCRATCH, src);
        self.assembler.fsgnjx_d(FP_SCRATCH, src, src);
        self.move_power_of_two_to_double(dst, -14);
        self.assembler.fmax_d(dst, dst, FP_SCRATCH);
        self.assembler.fmv_x_d(VALUE_SCRATCH, dst);
        self.assembler.srli(VALUE_SCRATCH, VALUE_SCRATCH, 52);
        self.assembler.addi(VALUE_SCRATCH, VALUE_SCRATCH, -10);
        self.assembler.slli(VALUE_SCRATCH, VALUE_SCRATCH, 52);
        self.assembler.fmv_d_x(dst, VALUE_SCRATCH);
        self.assembler.fdiv_d(FP_SCRATCH, FP_SCRATCH, dst);
        // The nearest integer, for a magnitude below 2^52 (larger ones, infinity and NaN are integral already).
        let integral = self.assembler.new_label();
        self.assembler.fmv_x_d(EXTRA_SCRATCH, FP_SCRATCH);
        self.assembler.srli(EXTRA_SCRATCH, EXTRA_SCRATCH, 52);
        self.assembler.li(VALUE_SCRATCH, 1023 + 52);
        self.assembler
            .branch(Branch::Geu, EXTRA_SCRATCH, VALUE_SCRATCH, integral);
        self.assembler
            .fcvt_l_d(EXTRA_SCRATCH, FP_SCRATCH, RoundingMode::Rne);
        self.assembler
            .fcvt_d_l(FP_SCRATCH, EXTRA_SCRATCH, RoundingMode::Rne);
        self.assembler.bind(integral);
        self.assembler.fmul_d(FP_SCRATCH, FP_SCRATCH, dst);
        // NB: Rounded magnitudes above the largest finite half, 65504, are at least 2^16, which overflow to infinity
        //     when scaled by 2^1008; the others scale there and back exactly.
        self.move_power_of_two_to_double(dst, 1008);
        self.assembler.fmul_d(FP_SCRATCH, FP_SCRATCH, dst);
        self.move_power_of_two_to_double(dst, -1008);
        self.assembler.fmul_d(FP_SCRATCH, FP_SCRATCH, dst);
        // The sign of the input.
        self.assembler.srli(ADDRESS_SCRATCH, ADDRESS_SCRATCH, 63);
        self.assembler.slli(ADDRESS_SCRATCH, ADDRESS_SCRATCH, 63);
        self.assembler.fmv_x_d(VALUE_SCRATCH, FP_SCRATCH);
        self.assembler.or(VALUE_SCRATCH, VALUE_SCRATCH, ADDRESS_SCRATCH);
        self.assembler.fmv_d_x(dst, VALUE_SCRATCH);
    }

    fn neg_double(&mut self, dst: Fpr, src: Fpr) {
        self.assembler.fsgnjn_d(dst, src, src);
    }

    fn abs_double(&mut self, dst: Fpr, src: Fpr) {
        self.assembler.fsgnjx_d(dst, src, src);
    }

    fn convert_int32_to_double(&mut self, dst: Fpr, src: Gpr) {
        self.assembler.fcvt_d_w(dst, src);
    }

    fn convert_int64_to_double(&mut self, dst: Fpr, src: Gpr) {
        self.assembler.fcvt_d_l(dst, src, RoundingMode::Rne);
    }

    fn branch_convert_double_to_int32(&mut self, dst: Gpr, src: Fpr, fail: Label) {
        // fcvt.w.d saturates and turns NaN into i32::MAX, so converting back and comparing catches every inexact
        // case (feq is false for NaN).
        self.assembler
            .fcvt_w_d(EXTRA_SCRATCH, src, RoundingMode::Rtz);
        self.assembler.fcvt_d_w(FP_SCRATCH, EXTRA_SCRATCH);
        self.assembler.feq_d(VALUE_SCRATCH, FP_SCRATCH, src);
        self.assembler.branch(Branch::Eq, VALUE_SCRATCH, ZERO, fail);
        // -0 converts to 0, but is not an int32.
        let done = self.assembler.new_label();
        self.assembler.branch(Branch::Ne, EXTRA_SCRATCH, ZERO, done);
        self.assembler.fmv_x_d(VALUE_SCRATCH, src);
        self.assembler.branch(Branch::Lt, VALUE_SCRATCH, ZERO, fail);
        self.assembler.bind(done);
        self.assembler.zext_w(dst, EXTRA_SCRATCH);
    }

    fn truncate_double_to_int64(&mut self, dst: Gpr, src: Fpr) {
        self.assembler.fcvt_l_d(dst, src, RoundingMode::Rtz);
    }

    fn branch_double(&mut self, condition: DoubleCondition, lhs: Fpr, rhs: Fpr, target: Label) {
        let flag = self.double_flag(condition, lhs, rhs);
        let branch = if flag.inverted { Branch::Eq } else { Branch::Ne };
        self.assembler.branch(branch, flag.register, ZERO, target);
    }

    fn compare_double_set(&mut self, condition: DoubleCondition, dst: Gpr, lhs: Fpr, rhs: Fpr) {
        let flag = self.double_flag(condition, lhs, rhs);
        if flag.inverted {
            self.assembler.xori(dst, flag.register, 1);
        } else {
            self.assembler.mv(dst, flag.register);
        }
    }

    fn frame(saved_gprs: GprSet, saved_fprs: FprSet, locals_size: u32) -> MachineFrame {
        let saved_gprs = saved_gprs.without(SP).without(FP).without(RA);
        let gpr_area = 16 * saved_gprs.len().div_ceil(2) as u32;
        let fpr_area = 16 * saved_fprs.len().div_ceil(2) as u32;
        let locals_size = locals_size.next_multiple_of(16);
        MachineFrame {
            saved_gprs,
            saved_fprs,
            locals_size,
            caller_stack_offset: locals_size + fpr_area + gpr_area + 16,
        }
    }

    fn emit_prologue(&mut self, frame: &MachineFrame) {
        // NB: The frame pointer points at the saved frame pointer and return address, as on AArch64 (not at the
        //     caller's stack pointer, as RISC-V C code has it): codegen addresses the frame from it.
        self.assembler.addi(SP, SP, -16);
        self.assembler.sd(FP, SP, 0);
        self.assembler.sd(RA, SP, 8);
        self.assembler.mv(FP, SP);
        let save_area = Self::save_area_size(frame);
        if save_area != 0 {
            self.assembler.addi(SP, SP, -save_area);
            self.save_registers(frame, false);
        }
        if frame.locals_size != 0 {
            self.add_imm(SP, SP, -i64::from(frame.locals_size));
        }
    }

    fn emit_epilogue(&mut self, frame: &MachineFrame) {
        if frame.locals_size != 0 {
            self.add_imm(SP, SP, i64::from(frame.locals_size));
        }
        let save_area = Self::save_area_size(frame);
        if save_area != 0 {
            self.save_registers(frame, true);
            self.assembler.addi(SP, SP, save_area);
        }
        self.assembler.ld(FP, SP, 0);
        self.assembler.ld(RA, SP, 8);
        self.assembler.addi(SP, SP, 16);
    }
}
