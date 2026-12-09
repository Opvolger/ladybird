/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! RISC-V (RV64GC, without compressed instructions) instruction encoder.

mod disassembler;
mod macro_assembler;
#[cfg(test)]
mod tests;

pub use disassembler::disassemble;
pub use macro_assembler::MacroAssembler;

use super::Fpr;
use super::Gpr;
use super::buffer::AsmError;
use super::buffer::CodeBuffer;
use super::buffer::FixupKind;
use super::buffer::Label;
use super::buffer::RISCV_JAL_X0;
use super::buffer::RISCV_NOP;
use super::buffer::riscv_b_immediate;
use super::buffer::riscv_j_immediate;
use ak::Column;
use ak::Zone;

/// The zero register.
pub const ZERO: Gpr = Gpr(0);
/// The return address (link) register.
pub const RA: Gpr = Gpr(1);
pub const SP: Gpr = Gpr(2);
/// The global pointer and the thread pointer, which code never touches.
pub const GP: Gpr = Gpr(3);
pub const TP: Gpr = Gpr(4);
pub const T0: Gpr = Gpr(5);
pub const T1: Gpr = Gpr(6);
pub const T2: Gpr = Gpr(7);
/// s0, the frame pointer.
pub const FP: Gpr = Gpr(8);
pub const S1: Gpr = Gpr(9);
pub const A0: Gpr = Gpr(10);
pub const A1: Gpr = Gpr(11);
pub const A2: Gpr = Gpr(12);
pub const A3: Gpr = Gpr(13);
pub const A4: Gpr = Gpr(14);
pub const A5: Gpr = Gpr(15);
pub const A6: Gpr = Gpr(16);
pub const A7: Gpr = Gpr(17);
pub const S2: Gpr = Gpr(18);
pub const S3: Gpr = Gpr(19);
pub const S4: Gpr = Gpr(20);
pub const S5: Gpr = Gpr(21);
pub const S6: Gpr = Gpr(22);
pub const S7: Gpr = Gpr(23);
pub const S8: Gpr = Gpr(24);
pub const S9: Gpr = Gpr(25);
pub const S10: Gpr = Gpr(26);
pub const S11: Gpr = Gpr(27);
pub const T3: Gpr = Gpr(28);
pub const T4: Gpr = Gpr(29);
pub const T5: Gpr = Gpr(30);
pub const T6: Gpr = Gpr(31);

pub const FT0: Fpr = Fpr(0);
pub const FT1: Fpr = Fpr(1);
pub const FT2: Fpr = Fpr(2);
pub const FS0: Fpr = Fpr(8);
pub const FA0: Fpr = Fpr(10);
pub const FA1: Fpr = Fpr(11);
pub const FA2: Fpr = Fpr(12);
pub const FA7: Fpr = Fpr(17);
pub const FT11: Fpr = Fpr(31);

/// A conditional branch, by its funct3. Flipping bit 0 inverts the condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Branch {
    Eq = 0,
    Ne = 1,
    Lt = 4,
    Ge = 5,
    Ltu = 6,
    Geu = 7,
}

/// A rounding mode of a floating point instruction, by its encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingMode {
    /// To nearest, ties to even.
    Rne = 0,
    /// Toward zero.
    Rtz = 1,
    /// Toward minus infinity.
    Rdn = 2,
    /// Toward plus infinity.
    Rup = 3,
}

const OP_LOAD: u32 = 0x03;
const OP_LOAD_FP: u32 = 0x07;
const OP_IMM: u32 = 0x13;
const OP_AUIPC: u32 = 0x17;
const OP_IMM_32: u32 = 0x1b;
const OP_STORE: u32 = 0x23;
const OP_STORE_FP: u32 = 0x27;
const OP_OP: u32 = 0x33;
const OP_LUI: u32 = 0x37;
const OP_OP_32: u32 = 0x3b;
const OP_FP: u32 = 0x53;
const OP_BRANCH: u32 = 0x63;
const OP_JALR: u32 = 0x67;
const OP_JAL: u32 = 0x6f;

/// A load, by its funct3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Load {
    Lb = 0,
    Lh = 1,
    Lw = 2,
    Ld = 3,
    Lbu = 4,
    Lhu = 5,
    Lwu = 6,
}

/// A store, by its funct3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    Sb = 0,
    Sh = 1,
    Sw = 2,
    Sd = 3,
}

/// Whether `value` fits a sign-extended 12-bit immediate.
pub const fn fits_i12(value: i64) -> bool {
    -2048 <= value && value < 2048
}

/// The low 12 bits of `value`, sign-extended.
pub const fn low12(value: i64) -> i64 {
    (value << 52) >> 52
}

/// One step of materializing an immediate (see `immediate_steps()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImmediateStep {
    /// `lui rd, imm20`.
    Lui(u32),
    /// `addi rd, rd, imm` (from the zero register as the first step).
    Addi(i32),
    /// `addiw rd, rd, imm`.
    Addiw(i32),
    /// `slli rd, rd, amount`.
    Slli(u32),
}

/// The steps that build `value` in a register.
#[derive(Debug, Clone, Copy)]
pub struct ImmediateSteps {
    steps: [ImmediateStep; 8],
    count: usize,
}

impl ImmediateSteps {
    fn push(&mut self, step: ImmediateStep) {
        self.steps[self.count] = step;
        self.count += 1;
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// The shortest `lui`/`addi(w)`/`slli` sequence for `value` that this encoder knows (the recursive scheme of LLVM's
/// RISCVMatInt, without its extensions).
pub fn immediate_steps(value: i64) -> ImmediateSteps {
    fn build(value: i64, steps: &mut ImmediateSteps) {
        if i32::try_from(value).is_ok() {
            let low = low12(value);
            let high = ((value - low) >> 12) as u32 & 0xfffff;
            if high != 0 {
                steps.push(ImmediateStep::Lui(high));
                if low != 0 {
                    steps.push(ImmediateStep::Addiw(low as i32));
                }
            } else {
                steps.push(ImmediateStep::Addi(low as i32));
            }
            return;
        }
        let low = low12(value);
        let mut high = value.wrapping_sub(low) >> 12;
        let mut shift = 12;
        let zeros = high.trailing_zeros();
        high >>= zeros;
        shift += zeros;
        build(high, steps);
        steps.push(ImmediateStep::Slli(shift));
        if low != 0 {
            steps.push(ImmediateStep::Addi(low as i32));
        }
    }
    let mut steps = ImmediateSteps {
        steps: [ImmediateStep::Addi(0); 8],
        count: 0,
    };
    build(value, &mut steps);
    steps
}

const fn r_type(opcode: u32, funct3: u32, funct7: u32, rd: u8, rs1: u8, rs2: u8) -> u32 {
    (funct7 << 25) | ((rs2 as u32 & 31) << 20) | ((rs1 as u32 & 31) << 15) | (funct3 << 12) | ((rd as u32 & 31) << 7) | opcode
}

const fn i_type(opcode: u32, funct3: u32, rd: u8, rs1: u8, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20) | ((rs1 as u32 & 31) << 15) | (funct3 << 12) | ((rd as u32 & 31) << 7) | opcode
}

const fn s_type(opcode: u32, funct3: u32, rs1: u8, rs2: u8, imm: i32) -> u32 {
    let imm = imm as u32 & 0xfff;
    ((imm >> 5) << 25) | ((rs2 as u32 & 31) << 20) | ((rs1 as u32 & 31) << 15) | (funct3 << 12) | ((imm & 31) << 7) | opcode
}

const fn b_type(branch: Branch, rs1: Gpr, rs2: Gpr) -> u32 {
    ((rs2.0 as u32 & 31) << 20) | ((rs1.0 as u32 & 31) << 15) | ((branch as u32) << 12) | OP_BRANCH
}

/// RISC-V machine code assembler.
///
/// Conditional branches reach +-4 KiB. A branch to a bound label emits the short form when it reaches and the inverted
/// branch over a `jal` otherwise; a branch to a label not bound yet takes two words, which the fixup turns into either
/// form once the label is bound (see `FixupKind::RvBranchPair`).
///
/// It uses the instructions of the Zba extension when the processor has them (see `has_zba()`).
#[derive(Debug)]
pub struct Assembler<'a> {
    buffer: CodeBuffer<'a>,
    zba: bool,
}

/// Whether the processors of the machine have the Zba extension (address generation: `add.uw` and `sh1add`-`sh3add`),
/// as the kernel reports it. glibc's `__riscv_hwprobe()` answers from the vDSO.
#[cfg(target_arch = "riscv64")]
pub fn has_zba() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};

    #[repr(C)]
    struct Pair {
        key: i64,
        value: u64,
    }
    unsafe extern "C" {
        fn __riscv_hwprobe(pairs: *mut Pair, pair_count: usize, cpu_count: usize, cpus: *mut u64, flags: u32) -> i32;
    }
    const RISCV_HWPROBE_KEY_IMA_EXT_0: i64 = 4;
    const RISCV_HWPROBE_EXT_ZBA: u64 = 1 << 3;
    // NB: 0 until the first call asks the kernel, then 1 without Zba and 2 with it.
    static HAS_ZBA: AtomicU8 = AtomicU8::new(0);
    match HAS_ZBA.load(Ordering::Relaxed) {
        0 => {}
        known => return known == 2,
    }
    let mut pair = Pair {
        key: RISCV_HWPROBE_KEY_IMA_EXT_0,
        value: 0,
    };
    // SAFETY: One pair, for all processors (no CPU set).
    let result = unsafe { __riscv_hwprobe(&raw mut pair, 1, 0, core::ptr::null_mut(), 0) };
    let has_zba = result == 0 && pair.key == RISCV_HWPROBE_KEY_IMA_EXT_0 && pair.value & RISCV_HWPROBE_EXT_ZBA != 0;
    HAS_ZBA.store(if has_zba { 2 } else { 1 }, Ordering::Relaxed);
    has_zba
}

/// Code for other hosts (tests) uses the base instructions alone.
#[cfg(not(target_arch = "riscv64"))]
pub fn has_zba() -> bool {
    false
}

impl<'a> Assembler<'a> {
    /// An assembler that writes its code into `code`, in place of what it holds, and keeps its labels in `work`.
    pub fn new(code: &'a mut Column<u8>, work: &'a Zone) -> Self {
        Self {
            buffer: CodeBuffer::new(code, work),
            zba: has_zba(),
        }
    }

    /// Whether this assembler uses the instructions of the Zba extension.
    pub fn uses_zba(&self) -> bool {
        self.zba
    }

    /// Makes this assembler use the instructions of the Zba extension, or not, whatever the processor has.
    pub fn set_uses_zba(&mut self, zba: bool) {
        self.zba = zba;
    }

    pub fn offset(&self) -> usize {
        self.buffer.offset()
    }

    pub fn buffer(&self) -> &CodeBuffer<'a> {
        &self.buffer
    }

    pub fn buffer_mut(&mut self) -> &mut CodeBuffer<'a> {
        &mut self.buffer
    }

    pub fn new_label(&mut self) -> Label {
        self.buffer.new_label()
    }

    pub fn bind(&mut self, label: Label) {
        self.buffer.bind(label);
    }

    pub fn label_offset(&self, label: Label) -> Option<usize> {
        self.buffer.label_offset(label)
    }

    pub fn finish(self) -> Result<&'a [u8], AsmError> {
        self.buffer.finish()
    }

    /// Emits one instruction word.
    pub fn emit(&mut self, word: u32) {
        self.buffer.emit_u32(word);
    }

    pub fn data_u32(&mut self, value: u32) {
        self.buffer.emit_u32(value);
    }

    pub fn data_u64(&mut self, value: u64) {
        self.buffer.emit_u64(value);
    }

    /// Pads with zero bytes until the offset is a multiple of `alignment`.
    pub fn align_data(&mut self, alignment: usize) {
        self.buffer.align_with(alignment, 0);
    }

    // Integer register-register operations.

    fn op(&mut self, funct3: u32, funct7: u32, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.emit(r_type(OP_OP, funct3, funct7, rd.0, rs1.0, rs2.0));
    }

    fn op32(&mut self, funct3: u32, funct7: u32, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.emit(r_type(OP_OP_32, funct3, funct7, rd.0, rs1.0, rs2.0));
    }

    pub fn add(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(0, 0, rd, rs1, rs2);
    }

    pub fn sub(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(0, 0x20, rd, rs1, rs2);
    }

    pub fn sll(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(1, 0, rd, rs1, rs2);
    }

    pub fn slt(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(2, 0, rd, rs1, rs2);
    }

    pub fn sltu(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(3, 0, rd, rs1, rs2);
    }

    pub fn xor(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(4, 0, rd, rs1, rs2);
    }

    pub fn srl(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(5, 0, rd, rs1, rs2);
    }

    pub fn sra(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(5, 0x20, rd, rs1, rs2);
    }

    pub fn or(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(6, 0, rd, rs1, rs2);
    }

    pub fn and(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(7, 0, rd, rs1, rs2);
    }

    pub fn mul(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(0, 1, rd, rs1, rs2);
    }

    /// The high 64 bits of the signed 128-bit product.
    pub fn mulh(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op(1, 1, rd, rs1, rs2);
    }

    pub fn addw(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op32(0, 0, rd, rs1, rs2);
    }

    // Zba.

    /// `add.uw rd, rs1, rs2`: rd = zero-extended low 32 bits of rs1 + rs2 (Zba).
    pub fn add_uw(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op32(0, 4, rd, rs1, rs2);
    }

    /// `sh<shift>add rd, rs1, rs2`: rd = (rs1 << shift) + rs2, for a shift of 1 to 3 (Zba).
    pub fn shift_add(&mut self, shift: u32, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        assert!((1..=3).contains(&shift));
        self.op(shift * 2, 0x10, rd, rs1, rs2);
    }

    pub fn subw(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op32(0, 0x20, rd, rs1, rs2);
    }

    pub fn sllw(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op32(1, 0, rd, rs1, rs2);
    }

    pub fn srlw(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op32(5, 0, rd, rs1, rs2);
    }

    pub fn sraw(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op32(5, 0x20, rd, rs1, rs2);
    }

    pub fn mulw(&mut self, rd: Gpr, rs1: Gpr, rs2: Gpr) {
        self.op32(0, 1, rd, rs1, rs2);
    }

    // Integer register-immediate operations.

    fn op_imm(&mut self, funct3: u32, rd: Gpr, rs1: Gpr, imm: i32) {
        assert!(fits_i12(i64::from(imm)), "12-bit immediate {imm} out of range");
        self.emit(i_type(OP_IMM, funct3, rd.0, rs1.0, imm));
    }

    pub fn addi(&mut self, rd: Gpr, rs1: Gpr, imm: i32) {
        self.op_imm(0, rd, rs1, imm);
    }

    pub fn slti(&mut self, rd: Gpr, rs1: Gpr, imm: i32) {
        self.op_imm(2, rd, rs1, imm);
    }

    pub fn sltiu(&mut self, rd: Gpr, rs1: Gpr, imm: i32) {
        self.op_imm(3, rd, rs1, imm);
    }

    pub fn xori(&mut self, rd: Gpr, rs1: Gpr, imm: i32) {
        self.op_imm(4, rd, rs1, imm);
    }

    pub fn ori(&mut self, rd: Gpr, rs1: Gpr, imm: i32) {
        self.op_imm(6, rd, rs1, imm);
    }

    pub fn andi(&mut self, rd: Gpr, rs1: Gpr, imm: i32) {
        self.op_imm(7, rd, rs1, imm);
    }

    pub fn slli(&mut self, rd: Gpr, rs1: Gpr, amount: u32) {
        assert!(amount < 64);
        self.emit(i_type(OP_IMM, 1, rd.0, rs1.0, amount as i32));
    }

    pub fn srli(&mut self, rd: Gpr, rs1: Gpr, amount: u32) {
        assert!(amount < 64);
        self.emit(i_type(OP_IMM, 5, rd.0, rs1.0, amount as i32));
    }

    pub fn srai(&mut self, rd: Gpr, rs1: Gpr, amount: u32) {
        assert!(amount < 64);
        self.emit(i_type(OP_IMM, 5, rd.0, rs1.0, 0x400 | amount as i32));
    }

    pub fn addiw(&mut self, rd: Gpr, rs1: Gpr, imm: i32) {
        assert!(fits_i12(i64::from(imm)), "12-bit immediate {imm} out of range");
        self.emit(i_type(OP_IMM_32, 0, rd.0, rs1.0, imm));
    }

    pub fn slliw(&mut self, rd: Gpr, rs1: Gpr, amount: u32) {
        assert!(amount < 32);
        self.emit(i_type(OP_IMM_32, 1, rd.0, rs1.0, amount as i32));
    }

    pub fn srliw(&mut self, rd: Gpr, rs1: Gpr, amount: u32) {
        assert!(amount < 32);
        self.emit(i_type(OP_IMM_32, 5, rd.0, rs1.0, amount as i32));
    }

    pub fn sraiw(&mut self, rd: Gpr, rs1: Gpr, amount: u32) {
        assert!(amount < 32);
        self.emit(i_type(OP_IMM_32, 5, rd.0, rs1.0, 0x400 | amount as i32));
    }

    /// `lui rd, imm20`: rd = sign-extended `imm20 << 12`.
    pub fn lui(&mut self, rd: Gpr, imm20: u32) {
        assert!(imm20 < (1 << 20));
        self.emit((imm20 << 12) | ((rd.0 as u32 & 31) << 7) | OP_LUI);
    }

    /// `auipc rd, imm20`: rd = pc + sign-extended `imm20 << 12`.
    pub fn auipc(&mut self, rd: Gpr, imm20: u32) {
        assert!(imm20 < (1 << 20));
        self.emit((imm20 << 12) | ((rd.0 as u32 & 31) << 7) | OP_AUIPC);
    }

    // Pseudo-instructions.

    /// `mv rd, rs`.
    pub fn mv(&mut self, rd: Gpr, rs: Gpr) {
        self.addi(rd, rs, 0);
    }

    /// `sext.w rd, rs`: sign-extends the low 32 bits.
    pub fn sext_w(&mut self, rd: Gpr, rs: Gpr) {
        self.addiw(rd, rs, 0);
    }

    /// `zext.w rd, rs`: zero-extends the low 32 bits (two instructions without Zba).
    pub fn zext_w(&mut self, rd: Gpr, rs: Gpr) {
        if self.zba {
            self.add_uw(rd, rs, ZERO);
        } else {
            self.slli(rd, rs, 32);
            self.srli(rd, rd, 32);
        }
    }

    /// rd = (index << shift) + base, in one instruction with Zba when the shift is 1 to 3. `rd` may be `index`, but
    /// not `base` unless the shift is 0.
    pub fn scaled_add(&mut self, rd: Gpr, index: Gpr, shift: u32, base: Gpr) {
        match shift {
            0 => self.add(rd, base, index),
            1..=3 if self.zba => self.shift_add(shift, rd, index, base),
            _ => {
                debug_assert!(rd != base, "the shift would clobber the base");
                self.slli(rd, index, shift);
                self.add(rd, rd, base);
            }
        }
    }

    /// `neg rd, rs`.
    pub fn neg(&mut self, rd: Gpr, rs: Gpr) {
        self.sub(rd, ZERO, rs);
    }

    /// `not rd, rs`.
    pub fn not(&mut self, rd: Gpr, rs: Gpr) {
        self.xori(rd, rs, -1);
    }

    /// `seqz rd, rs`.
    pub fn seqz(&mut self, rd: Gpr, rs: Gpr) {
        self.sltiu(rd, rs, 1);
    }

    /// `snez rd, rs`.
    pub fn snez(&mut self, rd: Gpr, rs: Gpr) {
        self.sltu(rd, ZERO, rs);
    }

    /// Builds `value` in `rd` (see `immediate_steps()`).
    pub fn li(&mut self, rd: Gpr, value: i64) {
        assert_ne!(rd, ZERO);
        let steps = immediate_steps(value);
        for (index, step) in steps.steps[..steps.count].iter().enumerate() {
            let source = if index == 0 { ZERO } else { rd };
            match *step {
                ImmediateStep::Lui(imm20) => self.lui(rd, imm20),
                ImmediateStep::Addi(imm) => self.addi(rd, source, imm),
                ImmediateStep::Addiw(imm) => self.addiw(rd, rd, imm),
                ImmediateStep::Slli(amount) => self.slli(rd, rd, amount),
            }
        }
    }

    // Loads and stores.

    pub fn load(&mut self, load: Load, rd: Gpr, base: Gpr, offset: i32) {
        assert!(fits_i12(i64::from(offset)), "load offset {offset} out of range");
        self.emit(i_type(OP_LOAD, load as u32, rd.0, base.0, offset));
    }

    pub fn store(&mut self, store: Store, src: Gpr, base: Gpr, offset: i32) {
        assert!(fits_i12(i64::from(offset)), "store offset {offset} out of range");
        self.emit(s_type(OP_STORE, store as u32, base.0, src.0, offset));
    }

    pub fn ld(&mut self, rd: Gpr, base: Gpr, offset: i32) {
        self.load(Load::Ld, rd, base, offset);
    }

    pub fn sd(&mut self, src: Gpr, base: Gpr, offset: i32) {
        self.store(Store::Sd, src, base, offset);
    }

    /// `flw` (`double == false`) or `fld`.
    pub fn load_fp(&mut self, double: bool, rd: Fpr, base: Gpr, offset: i32) {
        assert!(fits_i12(i64::from(offset)), "load offset {offset} out of range");
        self.emit(i_type(OP_LOAD_FP, if double { 3 } else { 2 }, rd.0, base.0, offset));
    }

    /// `fsw` (`double == false`) or `fsd`.
    pub fn store_fp(&mut self, double: bool, src: Fpr, base: Gpr, offset: i32) {
        assert!(fits_i12(i64::from(offset)), "store offset {offset} out of range");
        self.emit(s_type(OP_STORE_FP, if double { 3 } else { 2 }, base.0, src.0, offset));
    }

    pub fn fld(&mut self, rd: Fpr, base: Gpr, offset: i32) {
        self.load_fp(true, rd, base, offset);
    }

    pub fn fsd(&mut self, src: Fpr, base: Gpr, offset: i32) {
        self.store_fp(true, src, base, offset);
    }

    /// `auipc` and the load `word` (with its immediate zero) after it, which loads from `label` (+-2 GiB).
    fn pc_relative(&mut self, auipc_register: Gpr, word: u32, label: Label) {
        let at = self.offset();
        self.auipc(auipc_register, 0);
        self.emit(word);
        self.buffer.add_fixup(label, at, FixupKind::RvPcrel);
    }

    /// Loads the word at `label` into `rd`.
    pub fn load_label(&mut self, load: Load, rd: Gpr, label: Label) {
        self.pc_relative(rd, i_type(OP_LOAD, load as u32, rd.0, rd.0, 0), label);
    }

    /// `la rd, label`: the address of `label`.
    pub fn load_address_label(&mut self, rd: Gpr, label: Label) {
        self.pc_relative(rd, i_type(OP_IMM, 0, rd.0, rd.0, 0), label);
    }

    /// Loads the double (or float) at `label` into `rd`, through `scratch`.
    pub fn load_fp_label(&mut self, double: bool, rd: Fpr, scratch: Gpr, label: Label) {
        self.pc_relative(
            scratch,
            i_type(OP_LOAD_FP, if double { 3 } else { 2 }, rd.0, scratch.0, 0),
            label,
        );
    }

    // Branches and jumps.

    /// `b<branch> rs1, rs2, label`.
    pub fn branch(&mut self, branch: Branch, rs1: Gpr, rs2: Gpr, label: Label) {
        let word = b_type(branch, rs1, rs2);
        let at = self.offset();
        if let Some(target) = self.buffer.label_offset(label) {
            let distance = target as i64 - at as i64;
            if (-4096..4096).contains(&distance) {
                self.emit(word | riscv_b_immediate(distance));
                return;
            }
            // Skip the `jal` when the condition fails.
            self.emit((word ^ (1 << 12)) | riscv_b_immediate(8));
            self.jal(ZERO, label);
            return;
        }
        self.emit(word);
        self.emit(RISCV_JAL_X0);
        self.buffer.add_fixup(label, at, FixupKind::RvBranchPair);
    }

    /// `jal rd, label` (+-1 MiB).
    pub fn jal(&mut self, rd: Gpr, label: Label) {
        let at = self.offset();
        self.emit(OP_JAL | ((rd.0 as u32 & 31) << 7));
        self.buffer.add_fixup(label, at, FixupKind::RvJal);
    }

    /// The word of `jal x0` from `from` to `to`.
    pub fn jump_word(from: usize, to: usize) -> u32 {
        let distance = to as i64 - from as i64;
        assert!(
            (-(1 << 20)..(1 << 20)).contains(&distance),
            "jump patches reach 1 MiB"
        );
        RISCV_JAL_X0 | riscv_j_immediate(distance)
    }

    /// `jalr rd, offset(rs1)`.
    pub fn jalr(&mut self, rd: Gpr, rs1: Gpr, offset: i32) {
        self.emit(i_type(OP_JALR, 0, rd.0, rs1.0, offset));
    }

    pub fn nop(&mut self) {
        self.emit(RISCV_NOP);
    }

    /// `unimp` (`csrrw x0, cycle, x0`, which user code may not write): an illegal instruction.
    pub fn unimp(&mut self) {
        self.emit(0xc000_1073);
    }

    // Floating point.

    fn fp(&mut self, funct7: u32, funct3: u32, rd: u8, rs1: u8, rs2: u8) {
        self.emit(r_type(OP_FP, funct3, funct7, rd, rs1, rs2));
    }

    pub fn fadd_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x01, RoundingMode::Rne as u32, rd.0, rs1.0, rs2.0);
    }

    pub fn fsub_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x05, RoundingMode::Rne as u32, rd.0, rs1.0, rs2.0);
    }

    pub fn fmul_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x09, RoundingMode::Rne as u32, rd.0, rs1.0, rs2.0);
    }

    pub fn fdiv_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x0d, RoundingMode::Rne as u32, rd.0, rs1.0, rs2.0);
    }

    pub fn fsqrt_d(&mut self, rd: Fpr, rs1: Fpr) {
        self.fp(0x2d, RoundingMode::Rne as u32, rd.0, rs1.0, 0);
    }

    /// `fsgnj.d`: the magnitude of rs1 with the sign of rs2 (`fmv.d` when both are the same).
    pub fn fsgnj_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x11, 0, rd.0, rs1.0, rs2.0);
    }

    /// `fsgnjn.d`: the magnitude of rs1 with the opposite sign of rs2 (`fneg.d`).
    pub fn fsgnjn_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x11, 1, rd.0, rs1.0, rs2.0);
    }

    /// `fsgnjx.d`: rs1 with its sign xored with the sign of rs2 (`fabs.d`).
    pub fn fsgnjx_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x11, 2, rd.0, rs1.0, rs2.0);
    }

    /// `fmin.d`: -0 below +0; the other operand when one is NaN.
    pub fn fmin_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x15, 0, rd.0, rs1.0, rs2.0);
    }

    /// `fmax.d`: +0 above -0; the other operand when one is NaN.
    pub fn fmax_d(&mut self, rd: Fpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x15, 1, rd.0, rs1.0, rs2.0);
    }

    /// `fcvt.s.d`: rounds a double to a float.
    pub fn fcvt_s_d(&mut self, rd: Fpr, rs1: Fpr) {
        self.fp(0x20, RoundingMode::Rne as u32, rd.0, rs1.0, 1);
    }

    /// `fcvt.d.s`: widens a float to a double.
    pub fn fcvt_d_s(&mut self, rd: Fpr, rs1: Fpr) {
        self.fp(0x21, 0, rd.0, rs1.0, 0);
    }

    pub fn feq_d(&mut self, rd: Gpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x51, 2, rd.0, rs1.0, rs2.0);
    }

    pub fn flt_d(&mut self, rd: Gpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x51, 1, rd.0, rs1.0, rs2.0);
    }

    pub fn fle_d(&mut self, rd: Gpr, rs1: Fpr, rs2: Fpr) {
        self.fp(0x51, 0, rd.0, rs1.0, rs2.0);
    }

    /// `fcvt.w.d`: to a sign-extended int32, saturating; NaN gives `i32::MAX`.
    pub fn fcvt_w_d(&mut self, rd: Gpr, rs1: Fpr, mode: RoundingMode) {
        self.fp(0x61, mode as u32, rd.0, rs1.0, 0);
    }

    /// `fcvt.l.d`: to an int64, saturating; NaN gives `i64::MAX`.
    pub fn fcvt_l_d(&mut self, rd: Gpr, rs1: Fpr, mode: RoundingMode) {
        self.fp(0x61, mode as u32, rd.0, rs1.0, 2);
    }

    /// `fcvt.d.w`: from the int32 in the low half of rs1 (exact).
    pub fn fcvt_d_w(&mut self, rd: Fpr, rs1: Gpr) {
        self.fp(0x69, 0, rd.0, rs1.0, 0);
    }

    /// `fcvt.d.l`.
    pub fn fcvt_d_l(&mut self, rd: Fpr, rs1: Gpr, mode: RoundingMode) {
        self.fp(0x69, mode as u32, rd.0, rs1.0, 2);
    }

    /// `fmv.x.w`: the bits of a float, sign-extended.
    pub fn fmv_x_w(&mut self, rd: Gpr, rs1: Fpr) {
        self.fp(0x70, 0, rd.0, rs1.0, 0);
    }

    /// `fmv.w.x`: a float from the low 32 bits of rs1.
    pub fn fmv_w_x(&mut self, rd: Fpr, rs1: Gpr) {
        self.fp(0x78, 0, rd.0, rs1.0, 0);
    }

    /// `fmv.x.d`: the bits of a double.
    pub fn fmv_x_d(&mut self, rd: Gpr, rs1: Fpr) {
        self.fp(0x71, 0, rd.0, rs1.0, 0);
    }

    /// `fmv.d.x`: a double from its bits.
    pub fn fmv_d_x(&mut self, rd: Fpr, rs1: Gpr) {
        self.fp(0x79, 0, rd.0, rs1.0, 0);
    }
}
