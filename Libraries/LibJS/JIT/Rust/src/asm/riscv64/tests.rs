/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::asm::FprSet;
use crate::asm::PortableMacroAssembler;

fn assemble(emit: impl FnOnce(&mut Assembler)) -> Vec<u32> {
    let (mut code, work) = (crate::asm::test_code(), crate::asm::test_work());
    let mut assembler = Assembler::new(&mut code, &work);
    emit(&mut assembler);
    let bytes = assembler.finish().expect("assembling failed");
    bytes
        .chunks(4)
        .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
        .collect()
}

type Emit = fn(&mut Assembler);

#[test]
fn encodes_like_gnu_as() {
    // The words GNU as (2.44, -march=rv64gc with .option norvc) assembles the text into.
    let cases: &[(u32, &str, Emit)] = &[
        (0x00c58533, "add a0, a1, a2", |a| a.add(A0, A1, A2)),
        (0x400d8fb3, "sub t6, s11, zero", |a| a.sub(T6, S11, ZERO)),
        (0x007312b3, "sll t0, t1, t2", |a| a.sll(T0, T1, T2)),
        (0x01c8a4b3, "slt s1, a7, t3", |a| a.slt(S1, A7, T3)),
        (0x00b03533, "sltu a0, zero, a1", |a| a.sltu(A0, ZERO, A1)),
        (0x01ff4eb3, "xor t4, t5, t6", |a| a.xor(T4, T5, T6)),
        (0x00f756b3, "srl a3, a4, a5", |a| a.srl(A3, A4, A5)),
        (0x40f756b3, "sra a3, a4, a5", |a| a.sra(A3, A4, A5)),
        (0x0149e933, "or s2, s3, s4", |a| a.or(S2, S3, S4)),
        (0x017b7ab3, "and s5, s6, s7", |a| a.and(S5, S6, S7)),
        (0x02c58533, "mul a0, a1, a2", |a| a.mul(A0, A1, A2)),
        (0x02c59533, "mulh a0, a1, a2", |a| a.mulh(A0, A1, A2)),
        (0x00c5853b, "addw a0, a1, a2", |a| a.addw(A0, A1, A2)),
        (0x40c5853b, "subw a0, a1, a2", |a| a.subw(A0, A1, A2)),
        (0x00c5953b, "sllw a0, a1, a2", |a| a.sllw(A0, A1, A2)),
        (0x00c5d53b, "srlw a0, a1, a2", |a| a.srlw(A0, A1, A2)),
        (0x40c5d53b, "sraw a0, a1, a2", |a| a.sraw(A0, A1, A2)),
        (0x02c5853b, "mulw a0, a1, a2", |a| a.mulw(A0, A1, A2)),
        (0xff010113, "addi sp, sp, -16", |a| a.addi(SP, SP, -16)),
        (0x7ff58513, "addi a0, a1, 2047", |a| a.addi(A0, A1, 2047)),
        (0x80058513, "addi a0, a1, -2048", |a| a.addi(A0, A1, -2048)),
        (0xfff5a513, "slti a0, a1, -1", |a| a.slti(A0, A1, -1)),
        (0x0015b513, "sltiu a0, a1, 1", |a| a.sltiu(A0, A1, 1)),
        (0xfff5c513, "xori a0, a1, -1", |a| a.xori(A0, A1, -1)),
        (0x7ff5e513, "ori a0, a1, 0x7ff", |a| a.ori(A0, A1, 0x7ff)),
        (0x7ff5f513, "andi a0, a1, 0x7ff", |a| a.andi(A0, A1, 0x7ff)),
        (0x03f59513, "slli a0, a1, 63", |a| a.slli(A0, A1, 63)),
        (0x0205d513, "srli a0, a1, 32", |a| a.srli(A0, A1, 32)),
        (0x4015d513, "srai a0, a1, 1", |a| a.srai(A0, A1, 1)),
        (0xffb5851b, "addiw a0, a1, -5", |a| a.addiw(A0, A1, -5)),
        (0x01f5951b, "slliw a0, a1, 31", |a| a.slliw(A0, A1, 31)),
        (0x0075d51b, "srliw a0, a1, 7", |a| a.srliw(A0, A1, 7)),
        (0x4075d51b, "sraiw a0, a1, 7", |a| a.sraiw(A0, A1, 7)),
        (0xfffff2b7, "lui t0, 0xfffff", |a| a.lui(T0, 0xfffff)),
        (0x12345f17, "auipc t5, 0x12345", |a| a.auipc(T5, 0x12345)),
        (0xfff10503, "lb a0, -1(sp)", |a| a.load(Load::Lb, A0, SP, -1)),
        (0x00211503, "lh a0, 2(sp)", |a| a.load(Load::Lh, A0, SP, 2)),
        (0x00442503, "lw a0, 4(s0)", |a| a.load(Load::Lw, A0, FP, 4)),
        (0x80043503, "ld a0, -2048(s0)", |a| a.load(Load::Ld, A0, FP, -2048)),
        (0x7fffc503, "lbu a0, 2047(t6)", |a| a.load(Load::Lbu, A0, T6, 2047)),
        (0x000fd503, "lhu a0, 0(t6)", |a| a.load(Load::Lhu, A0, T6, 0)),
        (0x008fe503, "lwu a0, 8(t6)", |a| a.load(Load::Lwu, A0, T6, 8)),
        (0xfeb10fa3, "sb a1, -1(sp)", |a| a.store(Store::Sb, A1, SP, -1)),
        (0x00b11123, "sh a1, 2(sp)", |a| a.store(Store::Sh, A1, SP, 2)),
        (0x80b12023, "sw a1, -2048(sp)", |a| a.store(Store::Sw, A1, SP, -2048)),
        (0x7e113c23, "sd ra, 2040(sp)", |a| a.store(Store::Sd, RA, SP, 2040)),
        (0x00452007, "flw ft0, 4(a0)", |a| a.load_fp(false, FT0, A0, 4)),
        (0xff853f87, "fld ft11, -8(a0)", |a| a.fld(FT11, A0, -8)),
        (0x00852227, "fsw fs0, 4(a0)", |a| a.store_fp(false, FS0, A0, 4)),
        (0xff113427, "fsd fa7, -24(sp)", |a| a.fsd(FA7, SP, -24)),
        (0x000f00e7, "jalr ra, 0(t5)", |a| a.jalr(RA, T5, 0)),
        (0x00008067, "ret", |a| a.jalr(ZERO, RA, 0)),
        (0x00000013, "nop", |a| a.nop()),
        (0xc0001073, "unimp", |a| a.unimp()),
        (0x02c58553, "fadd.d fa0, fa1, fa2, rne", |a| a.fadd_d(FA0, FA1, FA2)),
        (0x0ac58553, "fsub.d fa0, fa1, fa2, rne", |a| a.fsub_d(FA0, FA1, FA2)),
        (0x12c58553, "fmul.d fa0, fa1, fa2, rne", |a| a.fmul_d(FA0, FA1, FA2)),
        (0x1ac58553, "fdiv.d fa0, fa1, fa2, rne", |a| a.fdiv_d(FA0, FA1, FA2)),
        (0x5a058553, "fsqrt.d fa0, fa1, rne", |a| a.fsqrt_d(FA0, FA1)),
        (0x22b58553, "fmv.d fa0, fa1", |a| a.fsgnj_d(FA0, FA1, FA1)),
        (0x22b59553, "fneg.d fa0, fa1", |a| a.fsgnjn_d(FA0, FA1, FA1)),
        (0x22b5a553, "fabs.d fa0, fa1", |a| a.fsgnjx_d(FA0, FA1, FA1)),
        (0x22bf8553, "fsgnj.d fa0, ft11, fa1", |a| a.fsgnj_d(FA0, FT11, FA1)),
        (0x2ac58553, "fmin.d fa0, fa1, fa2", |a| a.fmin_d(FA0, FA1, FA2)),
        (0x2ac59553, "fmax.d fa0, fa1, fa2", |a| a.fmax_d(FA0, FA1, FA2)),
        (0x40150fd3, "fcvt.s.d ft11, fa0, rne", |a| a.fcvt_s_d(FT11, FA0)),
        (0x42050553, "fcvt.d.s fa0, fa0", |a| a.fcvt_d_s(FA0, FA0)),
        (0xa2b52f53, "feq.d t5, fa0, fa1", |a| a.feq_d(T5, FA0, FA1)),
        (0xa2b51f53, "flt.d t5, fa0, fa1", |a| a.flt_d(T5, FA0, FA1)),
        (0xa2b50f53, "fle.d t5, fa0, fa1", |a| a.fle_d(T5, FA0, FA1)),
        (0xc2051ed3, "fcvt.w.d t4, fa0, rtz", |a| a.fcvt_w_d(T4, FA0, RoundingMode::Rtz)),
        (0xc2252ed3, "fcvt.l.d t4, fa0, rdn", |a| a.fcvt_l_d(T4, FA0, RoundingMode::Rdn)),
        (0xc2253ed3, "fcvt.l.d t4, fa0, rup", |a| a.fcvt_l_d(T4, FA0, RoundingMode::Rup)),
        (0xd2050553, "fcvt.d.w fa0, a0", |a| a.fcvt_d_w(FA0, A0)),
        (0xd2250553, "fcvt.d.l fa0, a0, rne", |a| a.fcvt_d_l(FA0, A0, RoundingMode::Rne)),
        (0xe2050553, "fmv.x.d a0, fa0", |a| a.fmv_x_d(A0, FA0)),
        (0xf2000553, "fmv.d.x fa0, zero", |a| a.fmv_d_x(FA0, ZERO)),
    ];
    for (expected, text, emit) in cases {
        assert_eq!(assemble(emit), [*expected], "{text}");
        let mut listed = String::new();
        disassemble(*expected, 0, &mut listed);
        assert!(!listed.starts_with(".word"), "{text} is not listed: {listed}");
    }
}

/// What `immediate_steps()` builds, step by step as the hardware runs them.
fn evaluate_steps(value: i64) -> (i64, usize) {
    let (mut code, work) = (crate::asm::test_code(), crate::asm::test_work());
    let mut assembler = Assembler::new(&mut code, &work);
    assembler.li(T0, value);
    let bytes = assembler.finish().unwrap();
    let mut register = 0i64;
    let words: Vec<u32> = bytes
        .chunks(4)
        .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
        .collect();
    for word in &words {
        let immediate = i64::from((*word as i32) >> 20);
        let source = if (word >> 15) & 31 == 0 { 0 } else { register };
        register = match (word & 0x7f, (word >> 12) & 7) {
            (0x37, _) => i64::from((word & 0xffff_f000) as i32),
            (0x13, 0) => source.wrapping_add(immediate),
            (0x1b, 0) => i64::from((source.wrapping_add(immediate)) as i32),
            (0x13, 1) => source << (immediate & 63),
            _ => panic!("unexpected instruction {word:#x}"),
        };
    }
    (register, words.len())
}

#[test]
fn immediates_are_built_exactly() {
    let mut values = vec![
        0,
        1,
        -1,
        2047,
        2048,
        -2048,
        -2049,
        0x7fff_f7ff,
        0x7fff_f800,
        0x7fff_ffff,
        -0x8000_0000,
        0x8000_0000,
        0xffff_ffff,
        0x1_0000_0000,
        0x1234_5678_9abc_def0,
        i64::MAX,
        i64::MIN,
        0x7ff8_0000_0000_0000,
        0x3ff0_0000_0000_0000,
        0x0000_003f_8000_1234,
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..2000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        values.push(state as i64);
        values.push((state >> (state % 64)) as i64);
        values.push(-((state >> 40) as i64));
    }
    for value in values {
        let (built, count) = evaluate_steps(value);
        assert_eq!(built, value, "{value:#x}");
        assert_eq!(count, immediate_steps(value).len());
        assert!(count <= 8, "{value:#x} takes {count} instructions");
        if i32::try_from(value).is_ok() {
            assert!(count <= 2, "{value:#x} takes {count} instructions");
        }
    }
}

#[test]
fn branches_to_labels_are_relaxed() {
    // A forward branch that reaches becomes the branch and a nop.
    let words = assemble(|a| {
        let label = a.new_label();
        a.branch(Branch::Lt, A0, A1, label);
        a.nop();
        a.bind(label);
    });
    assert_eq!(words, [0x00b5_4663, RISCV_NOP, RISCV_NOP]);

    // One that does not becomes the inverted branch over a jal.
    let words = assemble(|a| {
        let label = a.new_label();
        a.branch(Branch::Eq, A0, ZERO, label);
        for _ in 0..1024 {
            a.nop();
        }
        a.bind(label);
    });
    // bne a0, zero, +8; jal zero, +4100
    assert_eq!(words[..2], [0x0005_1463, RISCV_JAL_X0 | riscv_j_immediate(4 + 4096)]);

    // A backward branch that reaches is one word, one that does not is two.
    let words = assemble(|a| {
        let label = a.new_label();
        a.bind(label);
        a.nop();
        a.branch(Branch::Geu, T0, T1, label);
    });
    assert_eq!(words, [RISCV_NOP, 0xfe62_fee3]);
    let words = assemble(|a| {
        let label = a.new_label();
        a.bind(label);
        for _ in 0..1024 {
            a.nop();
        }
        // Exactly 4 KiB back still reaches.
        a.branch(Branch::Ne, T0, T1, label);
        a.branch(Branch::Ne, T0, T1, label);
    });
    assert_eq!(words[1024], 0x8062_9063);
    assert_eq!(words[1025..], [0x0062_8463, RISCV_JAL_X0 | riscv_j_immediate(-4 * 1026)]);
}

#[test]
fn pc_relative_loads_reach_their_labels() {
    for distance_in_words in [2usize, 0x200, 0x201, 0x400, 0x12345] {
        let words = assemble(|a| {
            let label = a.new_label();
            a.load_label(Load::Ld, A0, label);
            for _ in 2..distance_in_words {
                a.nop();
            }
            a.bind(label);
        });
        let high = i64::from((words[0] & 0xffff_f000) as i32);
        let low = i64::from((words[1] as i32) >> 20);
        assert_eq!(high + low, 4 * distance_in_words as i64);
    }
}

#[test]
fn jump_patches_are_single_jals() {
    let patch = MacroAssembler::jump_patch(16, 4);
    assert_eq!(patch.bytes(), (RISCV_JAL_X0 | riscv_j_immediate(-12)).to_le_bytes());
}

#[test]
fn register_sets_are_consistent() {
    type M = MacroAssembler<'static>;
    assert!(M::ALLOCATABLE_GPRS.intersection(M::SCRATCH_GPRS).is_empty());
    assert!(M::ALLOCATABLE_FPRS.intersection(M::SCRATCH_FPRS).is_empty());
    assert!(M::CALLER_SAVED_GPRS.intersection(M::CALLEE_SAVED_GPRS).is_empty());
    assert!(M::CALLER_SAVED_FPRS.intersection(M::CALLEE_SAVED_FPRS).is_empty());
    for register in [ZERO, SP, GP, TP, FP, RA] {
        assert!(!M::ALLOCATABLE_GPRS.contains(register), "{register:?}");
    }
    for register in M::ARGUMENT_GPRS {
        assert!(M::ALLOCATABLE_GPRS.contains(*register));
        assert!(M::CALLER_SAVED_GPRS.contains(*register));
    }
    assert_eq!(M::ALLOCATABLE_GPRS.union(M::SCRATCH_GPRS).len(), 26);
    assert_eq!(
        M::CALLER_SAVED_FPRS.union(M::CALLEE_SAVED_FPRS),
        FprSet(u32::MAX)
    );
}

#[test]
fn encodes_zba_like_gnu_as() {
    // The words GNU as (2.44, -march=rv64gc_zba with .option norvc) assembles the text into.
    let cases: &[(u32, &str, Emit)] = &[
        (0x08c5853b, "add.uw a0, a1, a2", |a| a.add_uw(A0, A1, A2)),
        (0x080302bb, "zext.w t0, t1", |a| a.zext_w(T0, T1)),
        (0x20c5a533, "sh1add a0, a1, a2", |a| a.shift_add(1, A0, A1, A2)),
        (0x215a4f33, "sh2add t5, s4, s5", |a| a.scaled_add(T5, S4, 2, S5)),
        (0x212f6f33, "sh3add t5, t5, s2", |a| a.scaled_add(T5, T5, 3, S2)),
    ];
    for (expected, text, emit) in cases {
        let words = assemble(|a| {
            a.set_uses_zba(true);
            emit(a);
        });
        assert_eq!(words, [*expected], "{text}");
        let mut listing = String::new();
        disassemble(*expected, 0, &mut listing);
        assert_eq!(listing.replace(", ", ","), text.replace(", ", ","), "disassembly of {text}");
    }
}

#[test]
fn falls_back_to_base_instructions_without_zba() {
    assert_eq!(assemble(|a| a.zext_w(T0, T1)), [0x02031293, 0x0202d293]);
    assert_eq!(assemble(|a| a.scaled_add(T5, S4, 2, S5)), [0x002a1f13, 0x015f0f33]);
}
