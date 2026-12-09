/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A disassembler for the RISC-V instructions the encoder emits, for listings of JIT code.

use core::fmt::Write;

const GPR_NAMES: [&str; 32] = [
    "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7", "s2",
    "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "t3", "t4", "t5", "t6",
];

const FPR_NAMES: [&str; 32] = [
    "ft0", "ft1", "ft2", "ft3", "ft4", "ft5", "ft6", "ft7", "fs0", "fs1", "fa0", "fa1", "fa2", "fa3", "fa4", "fa5",
    "fa6", "fa7", "fs2", "fs3", "fs4", "fs5", "fs6", "fs7", "fs8", "fs9", "fs10", "fs11", "ft8", "ft9", "ft10", "ft11",
];

const ROUNDING_MODES: [&str; 8] = ["rne", "rtz", "rdn", "rup", "rmm", "?", "?", "dyn"];

fn x(register: u32) -> &'static str {
    GPR_NAMES[register as usize & 31]
}

fn f(register: u32) -> &'static str {
    FPR_NAMES[register as usize & 31]
}

/// Writes the text of the instruction `word` at `pc` to `out`, and returns the target of a branch or jump.
pub fn disassemble(word: u32, pc: u64, out: &mut impl Write) -> Option<u64> {
    let opcode = word & 0x7f;
    let rd = (word >> 7) & 31;
    let funct3 = (word >> 12) & 7;
    let rs1 = (word >> 15) & 31;
    let rs2 = (word >> 20) & 31;
    let funct7 = word >> 25;
    let i_immediate = (word as i32) >> 20;
    let s_immediate = ((word as i32) >> 25 << 5) | ((word >> 7) & 31) as i32;
    let unknown = |out: &mut dyn Write| {
        let _ = write!(out, ".word {word:#010x}");
    };
    match opcode {
        0x03 => {
            let names = ["lb", "lh", "lw", "ld", "lbu", "lhu", "lwu", "?"];
            let _ = write!(out, "{} {}, {}({})", names[funct3 as usize], x(rd), i_immediate, x(rs1));
        }
        0x07 => {
            let name = if funct3 == 2 { "flw" } else { "fld" };
            let _ = write!(out, "{name} {}, {}({})", f(rd), i_immediate, x(rs1));
        }
        0x13 => {
            if word == 0x13 {
                let _ = write!(out, "nop");
                return None;
            }
            match funct3 {
                0 if i_immediate == 0 => {
                    let _ = write!(out, "mv {}, {}", x(rd), x(rs1));
                }
                0 if rs1 == 0 => {
                    let _ = write!(out, "li {}, {}", x(rd), i_immediate);
                }
                1 => {
                    let _ = write!(out, "slli {}, {}, {}", x(rd), x(rs1), i_immediate & 63);
                }
                5 => {
                    let name = if word & (1 << 30) != 0 { "srai" } else { "srli" };
                    let _ = write!(out, "{name} {}, {}, {}", x(rd), x(rs1), i_immediate & 63);
                }
                _ => {
                    let names = ["addi", "?", "slti", "sltiu", "xori", "?", "ori", "andi"];
                    let _ = write!(out, "{} {}, {}, {}", names[funct3 as usize], x(rd), x(rs1), i_immediate);
                }
            }
        }
        0x17 => {
            let _ = write!(out, "auipc {}, {:#x}", x(rd), word >> 12);
        }
        0x1b => match funct3 {
            0 if i_immediate == 0 => {
                let _ = write!(out, "sext.w {}, {}", x(rd), x(rs1));
            }
            0 => {
                let _ = write!(out, "addiw {}, {}, {}", x(rd), x(rs1), i_immediate);
            }
            1 => {
                let _ = write!(out, "slliw {}, {}, {}", x(rd), x(rs1), i_immediate & 31);
            }
            5 => {
                let name = if word & (1 << 30) != 0 { "sraiw" } else { "srliw" };
                let _ = write!(out, "{name} {}, {}, {}", x(rd), x(rs1), i_immediate & 31);
            }
            _ => unknown(out),
        },
        0x23 => {
            let names = ["sb", "sh", "sw", "sd", "?", "?", "?", "?"];
            let _ = write!(out, "{} {}, {}({})", names[funct3 as usize], x(rs2), s_immediate, x(rs1));
        }
        0x27 => {
            let name = if funct3 == 2 { "fsw" } else { "fsd" };
            let _ = write!(out, "{name} {}, {}({})", f(rs2), s_immediate, x(rs1));
        }
        0x3b if funct7 == 4 && funct3 == 0 => {
            if rs2 == 0 {
                let _ = write!(out, "zext.w {}, {}", x(rd), x(rs1));
            } else {
                let _ = write!(out, "add.uw {}, {}, {}", x(rd), x(rs1), x(rs2));
            }
        }
        0x33 if funct7 == 0x10 && matches!(funct3, 2 | 4 | 6) => {
            let _ = write!(out, "sh{}add {}, {}, {}", funct3 / 2, x(rd), x(rs1), x(rs2));
        }
        0x33 | 0x3b => {
            let word_suffix = if opcode == 0x3b { "w" } else { "" };
            let name = match (funct7, funct3) {
                (0, 0) => "add",
                (0x20, 0) => "sub",
                (0, 1) => "sll",
                (0, 2) => "slt",
                (0, 3) => "sltu",
                (0, 4) => "xor",
                (0, 5) => "srl",
                (0x20, 5) => "sra",
                (0, 6) => "or",
                (0, 7) => "and",
                (1, 0) => "mul",
                (1, 1) => "mulh",
                (1, 2) => "mulhsu",
                (1, 3) => "mulhu",
                (1, 4) => "div",
                (1, 5) => "divu",
                (1, 6) => "rem",
                (1, 7) => "remu",
                _ => {
                    unknown(out);
                    return None;
                }
            };
            let _ = write!(out, "{name}{word_suffix} {}, {}, {}", x(rd), x(rs1), x(rs2));
        }
        0x37 => {
            let _ = write!(out, "lui {}, {:#x}", x(rd), word >> 12);
        }
        0x53 => {
            let rounding = ROUNDING_MODES[funct3 as usize];
            match funct7 {
                0x01 | 0x05 | 0x09 | 0x0d => {
                    let name = ["fadd.d", "fsub.d", "fmul.d", "fdiv.d"][(funct7 >> 2) as usize];
                    let _ = write!(out, "{name} {}, {}, {}, {rounding}", f(rd), f(rs1), f(rs2));
                }
                0x2d => {
                    let _ = write!(out, "fsqrt.d {}, {}, {rounding}", f(rd), f(rs1));
                }
                0x11 => {
                    let name = match (funct3, rs1 == rs2) {
                        (0, true) => "fmv.d",
                        (1, true) => "fneg.d",
                        (2, true) => "fabs.d",
                        (0, false) => "fsgnj.d",
                        (1, false) => "fsgnjn.d",
                        _ => "fsgnjx.d",
                    };
                    if rs1 == rs2 {
                        let _ = write!(out, "{name} {}, {}", f(rd), f(rs1));
                    } else {
                        let _ = write!(out, "{name} {}, {}, {}", f(rd), f(rs1), f(rs2));
                    }
                }
                0x15 => {
                    let name = if funct3 == 0 { "fmin.d" } else { "fmax.d" };
                    let _ = write!(out, "{name} {}, {}, {}", f(rd), f(rs1), f(rs2));
                }
                0x20 => {
                    let _ = write!(out, "fcvt.s.d {}, {}, {rounding}", f(rd), f(rs1));
                }
                0x21 => {
                    let _ = write!(out, "fcvt.d.s {}, {}", f(rd), f(rs1));
                }
                0x51 => {
                    let name = ["fle.d", "flt.d", "feq.d", "?"][funct3 as usize & 3];
                    let _ = write!(out, "{name} {}, {}, {}", x(rd), f(rs1), f(rs2));
                }
                0x61 => {
                    let name = ["fcvt.w.d", "fcvt.wu.d", "fcvt.l.d", "fcvt.lu.d"][rs2 as usize & 3];
                    let _ = write!(out, "{name} {}, {}, {rounding}", x(rd), f(rs1));
                }
                0x69 => {
                    let name = ["fcvt.d.w", "fcvt.d.wu", "fcvt.d.l", "fcvt.d.lu"][rs2 as usize & 3];
                    let _ = write!(out, "{name} {}, {}, {rounding}", f(rd), x(rs1));
                }
                0x71 => {
                    let _ = write!(out, "fmv.x.d {}, {}", x(rd), f(rs1));
                }
                0x79 => {
                    let _ = write!(out, "fmv.d.x {}, {}", f(rd), x(rs1));
                }
                _ => unknown(out),
            }
        }
        0x63 => {
            let offset = ((word as i32) >> 31 << 12)
                | (((word >> 7) & 1) << 11) as i32
                | (((word >> 25) & 0x3f) << 5) as i32
                | (((word >> 8) & 0xf) << 1) as i32;
            let target = pc.wrapping_add_signed(i64::from(offset));
            let names = ["beq", "bne", "?", "?", "blt", "bge", "bltu", "bgeu"];
            let _ = write!(out, "{} {}, {}, {:#x}", names[funct3 as usize], x(rs1), x(rs2), target);
            return Some(target);
        }
        0x67 => {
            if word == 0x0000_8067 {
                let _ = write!(out, "ret");
            } else if rd == 0 {
                let _ = write!(out, "jr {}({})", i_immediate, x(rs1));
            } else {
                let _ = write!(out, "jalr {}, {}({})", x(rd), i_immediate, x(rs1));
            }
        }
        0x6f => {
            let offset = ((word as i32) >> 31 << 20)
                | (((word >> 12) & 0xff) << 12) as i32
                | (((word >> 20) & 1) << 11) as i32
                | (((word >> 21) & 0x3ff) << 1) as i32;
            let target = pc.wrapping_add_signed(i64::from(offset));
            if rd == 0 {
                let _ = write!(out, "j {target:#x}");
            } else {
                let _ = write!(out, "jal {}, {target:#x}", x(rd));
            }
            return Some(target);
        }
        0x73 if word == 0xc000_1073 => {
            let _ = write!(out, "unimp");
        }
        _ => unknown(out),
    }
    None
}
