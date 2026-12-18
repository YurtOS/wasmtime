//! Fold branches and selects whose condition is known.
//!
//! The egraph pass folds these too, but only after constant-phi removal has
//! run, so the block parameters that a dead edge forced on its target stay.
//! Folding first lets constant-phi removal see only the edges that remain.

use crate::cursor::{Cursor, FuncCursor};
use crate::ir::condcodes::IntCC;
use crate::ir::{DataFlowGraph, Function, InstructionData, Opcode, Type, Value, ValueDef};
use crate::timing;

/// What is known about an integer value.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Known {
    /// The value is this constant, zero-extended from its type.
    Const(u64),
    /// The value is not zero.
    NonZero,
    /// Nothing is known.
    Unknown,
}

/// How far `eval` looks through the operands of a value.
const MAX_DEPTH: u32 = 6;

/// The bits of `ty`, a scalar integer type of at most 64 bits.
fn mask(ty: Type) -> u64 {
    u64::MAX >> (64 - ty.bits())
}

/// `x`, zero-extended from `ty`, sign-extended from `ty` instead.
fn sign_extend(x: u64, ty: Type) -> i64 {
    let shift = 64 - ty.bits();
    ((x << shift) as i64) >> shift
}

fn eval(dfg: &DataFlowGraph, value: Value, depth: u32) -> Known {
    let value = dfg.resolve_aliases(value);
    let ty = dfg.value_type(value);
    // Vectors and 128-bit integers are not evaluated.
    if depth > MAX_DEPTH || !ty.is_int() || ty.bits() > 64 {
        return Known::Unknown;
    }
    let ValueDef::Result(inst, 0) = dfg.value_def(value) else {
        return Known::Unknown;
    };
    let eval_arg = |arg| eval(dfg, arg, depth + 1);
    match dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Known::Const(imm.bits() as u64 & mask(ty)),
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => eval_arg(arg),
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } => match eval_arg(arg) {
            Known::Const(c) => Known::Const(c & mask(ty)),
            _ => Known::Unknown,
        },
        InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args: [x, y],
        } => {
            let arg_ty = dfg.value_type(x);
            match (eval_arg(x), eval_arg(y)) {
                (Known::Const(a), Known::Const(b)) => {
                    let (sa, sb) = (sign_extend(a, arg_ty), sign_extend(b, arg_ty));
                    let result = match cond {
                        IntCC::Equal => a == b,
                        IntCC::NotEqual => a != b,
                        IntCC::UnsignedLessThan => a < b,
                        IntCC::UnsignedLessThanOrEqual => a <= b,
                        IntCC::UnsignedGreaterThan => a > b,
                        IntCC::UnsignedGreaterThanOrEqual => a >= b,
                        IntCC::SignedLessThan => sa < sb,
                        IntCC::SignedLessThanOrEqual => sa <= sb,
                        IntCC::SignedGreaterThan => sa > sb,
                        IntCC::SignedGreaterThanOrEqual => sa >= sb,
                    };
                    Known::Const(result.into())
                }
                (Known::NonZero, Known::Const(0)) | (Known::Const(0), Known::NonZero) => match cond
                {
                    IntCC::Equal => Known::Const(0),
                    IntCC::NotEqual => Known::Const(1),
                    _ => Known::Unknown,
                },
                _ => Known::Unknown,
            }
        }
        InstructionData::Binary {
            opcode,
            args: [x, y],
        } => match (opcode, eval_arg(x), eval_arg(y)) {
            (Opcode::Bor, Known::Const(a), Known::Const(b)) => Known::Const(a | b),
            (Opcode::Bor, Known::NonZero, _) | (Opcode::Bor, _, Known::NonZero) => Known::NonZero,
            (Opcode::Bor, Known::Const(a), _) | (Opcode::Bor, _, Known::Const(a)) if a != 0 => {
                Known::NonZero
            }
            (Opcode::Band, Known::Const(a), Known::Const(b)) => Known::Const(a & b),
            (Opcode::Band, Known::Const(0), _) | (Opcode::Band, _, Known::Const(0)) => {
                Known::Const(0)
            }
            (Opcode::Bxor, Known::Const(a), Known::Const(b)) => Known::Const(a ^ b),
            _ => Known::Unknown,
        },
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args: [c, x, y],
        } => match eval_arg(c) {
            Known::Const(0) => eval_arg(y),
            Known::Const(_) | Known::NonZero => eval_arg(x),
            Known::Unknown => Known::Unknown,
        },
        _ => Known::Unknown,
    }
}

/// Is `value` known to be zero (`Some(false)`) or non-zero (`Some(true)`)?
fn truthiness(dfg: &DataFlowGraph, value: Value) -> Option<bool> {
    match eval(dfg, value, 0) {
        Known::Const(c) => Some(c != 0),
        Known::NonZero => Some(true),
        Known::Unknown => None,
    }
}

/// Replace each `brif` whose condition is known by a `jump` to the successor
/// it takes, and each `select` whose condition is known by the operand it
/// picks. Returns whether anything changed.
pub fn do_fold_constant_branches(func: &mut Function) -> bool {
    let _tt = timing::fold_constant_branches();
    let mut changed = false;
    let mut pos = FuncCursor::new(func);
    while let Some(_block) = pos.next_block() {
        while let Some(inst) = pos.next_inst() {
            match pos.func.dfg.insts[inst] {
                InstructionData::Brif { arg, blocks, .. } => {
                    if let Some(taken) = truthiness(&pos.func.dfg, arg) {
                        let destination = blocks[if taken { 0 } else { 1 }];
                        pos.func.dfg.insts[inst] = InstructionData::Jump {
                            opcode: Opcode::Jump,
                            destination,
                        };
                        changed = true;
                    }
                }
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [c, x, y],
                } => {
                    if let Some(taken) = truthiness(&pos.func.dfg, c) {
                        let result = pos.func.dfg.first_result(inst);
                        pos.func.dfg.clear_results(inst);
                        pos.func
                            .dfg
                            .change_to_alias(result, if taken { x } else { y });
                        pos.remove_inst_and_step_back();
                        changed = true;
                    }
                }
                _ => {}
            }
        }
    }
    changed
}
