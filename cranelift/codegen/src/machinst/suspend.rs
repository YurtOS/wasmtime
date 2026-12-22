//! Where the values of a `suspend_state` are while its call runs.
//!
//! The marker emits no code. The call that follows takes its values as extra
//! operands, so the register allocator keeps each in a register
//! or a stack slot. A value computed from one other value and constants is
//! replaced by that other value: the reader redoes the operations.
//! [`trace`] decides which operations those are and [`SuspendValue::evaluate`]
//! does them.

use super::abi::FrameLayout;
use super::{CodeOffset, OperandVisitor, OperandVisitorImpl, Reg, RegClass};
use crate::FxHashMap;
use crate::ir::{DataFlowGraph, InstructionData, Opcode, Type, Value, ValueDef, types};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
#[cfg(feature = "enable-serde")]
use serde_derive::{Deserialize, Serialize};

/// The most operations the reader redoes for one value. It bounds the time to
/// look at a long chain once for every marker behind it.
const MAX_OPS: usize = 8;

/// The answer to one `suspend_state`.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct MachSuspendSite {
    /// The marker's tag.
    pub tag: i64,
    /// The offset of the call's return address.
    pub ret_addr: CodeOffset,
    /// The marker's values, in order.
    pub values: Vec<SuspendValue>,
}

/// How to compute one value of a `suspend_state`.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct SuspendValue {
    /// Where the operations start.
    pub place: SuspendPlace,
    /// The type of what is at `place`.
    pub ty: Type,
    /// What to do with it, first operation first.
    pub ops: Vec<SuspendOp>,
}

/// Where a value is while the call runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum SuspendPlace {
    /// Nowhere: it has these bits.
    Constant(u64),
    /// In a general-purpose register the call preserves, by hardware number.
    Int(u8),
    /// In a floating-point register the call preserves, by hardware number.
    Float(u8),
    /// In the frame, at this offset from the frame pointer.
    Frame(i32),
}

/// An operation on one value and at most one constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct SuspendOp {
    /// Which operation.
    pub kind: SuspendOpKind,
    /// The type of the result.
    pub ty: Type,
    /// The other operand; 0 if there is none.
    pub constant: u64,
    /// Whether the constant is the first operand.
    pub constant_first: bool,
}

/// The operations of [`SuspendOp`]: the CLIF instructions of the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
#[expect(missing_docs, reason = "self-describing variants")]
pub enum SuspendOpKind {
    Uextend,
    Sextend,
    Ireduce,
    Bnot,
    Ineg,
    Iadd,
    Isub,
    Imul,
    Band,
    Bor,
    Bxor,
    Ishl,
    Ushr,
    Sshr,
}

impl SuspendValue {
    /// The value's bits, zero-extended, given the bits at `place`. Bits of
    /// `leaf` beyond its type are ignored. For values of at most 64 bits.
    pub fn evaluate(&self, leaf: u64) -> u64 {
        let mut ty = self.ty;
        let mut value = truncate(ty, leaf);
        for op in &self.ops {
            value = op.evaluate(ty, value);
            ty = op.ty;
        }
        value
    }
}

impl SuspendOp {
    fn evaluate(&self, from: Type, value: u64) -> u64 {
        let (a, b) = if self.constant_first {
            (self.constant, value)
        } else {
            (value, self.constant)
        };
        // A shift by the width or more shifts by the remainder.
        let shift = (b % u64::from(self.ty.bits())) as u32;
        let result = match self.kind {
            SuspendOpKind::Uextend | SuspendOpKind::Ireduce => value,
            SuspendOpKind::Sextend => sign_extend(from, value),
            SuspendOpKind::Bnot => !value,
            SuspendOpKind::Ineg => value.wrapping_neg(),
            SuspendOpKind::Iadd => a.wrapping_add(b),
            SuspendOpKind::Isub => a.wrapping_sub(b),
            SuspendOpKind::Imul => a.wrapping_mul(b),
            SuspendOpKind::Band => a & b,
            SuspendOpKind::Bor => a | b,
            SuspendOpKind::Bxor => a ^ b,
            SuspendOpKind::Ishl => a << shift,
            SuspendOpKind::Ushr => a >> shift,
            SuspendOpKind::Sshr => (sign_extend(self.ty, a) as i64 >> shift) as u64,
        };
        truncate(self.ty, result)
    }
}

fn truncate(ty: Type, bits: u64) -> u64 {
    match ty.bits() {
        n @ 1..64 => bits & ((1 << n) - 1),
        _ => bits,
    }
}

fn sign_extend(ty: Type, bits: u64) -> u64 {
    let shift = 64 - ty.bits();
    ((bits << shift) as i64 >> shift) as u64
}

/// Whether a `suspend_state` can name a value of this type.
pub(crate) fn supported(ty: Type) -> bool {
    small_int(ty) || ty == types::F32 || ty == types::F64 || (ty.is_vector() && ty.bits() == 128)
}

fn small_int(ty: Type) -> bool {
    ty.is_int() && ty.bits() <= 64
}

/// Follows `value` back to the value or constant it is computed from. The
/// operations on a constant are done here.
fn trace(dfg: &DataFlowGraph, mut value: Value) -> (Source<Value>, Type, Vec<SuspendOp>) {
    let result_ty = dfg.value_type(value);
    let mut ops = Vec::new();
    loop {
        let ty = dfg.value_type(value);
        if let Some(bits) = constant(dfg, value) {
            ops.reverse();
            let place = SuspendPlace::Constant(bits);
            let bits = SuspendValue { place, ty, ops }.evaluate(bits);
            return (Source::Constant(bits), result_ty, Vec::new());
        }
        match step(dfg, value) {
            Some((op, operand)) if ops.len() < MAX_OPS => {
                ops.push(op);
                value = operand;
            }
            _ => {
                ops.reverse();
                return (Source::Kept(value), ty, ops);
            }
        }
    }
}

fn constant(dfg: &DataFlowGraph, value: Value) -> Option<u64> {
    let ValueDef::Result(inst, _) = dfg.value_def(value) else {
        return None;
    };
    match dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(truncate(dfg.value_type(value), imm.bits() as u64)),
        InstructionData::UnaryIeee32 { imm, .. } => Some(imm.bits().into()),
        InstructionData::UnaryIeee64 { imm, .. } => Some(imm.bits()),
        _ => None,
    }
}

/// The operation that computes `value` and the operand that is not constant.
fn step(dfg: &DataFlowGraph, value: Value) -> Option<(SuspendOp, Value)> {
    let ty = dfg.value_type(value);
    let ValueDef::Result(inst, _) = dfg.value_def(value) else {
        return None;
    };
    use SuspendOpKind::*;
    let kind = match dfg.insts[inst].opcode() {
        Opcode::Uextend => Uextend,
        Opcode::Sextend => Sextend,
        Opcode::Ireduce => Ireduce,
        Opcode::Bnot => Bnot,
        Opcode::Ineg => Ineg,
        Opcode::Iadd => Iadd,
        Opcode::Isub => Isub,
        Opcode::Imul => Imul,
        Opcode::Band => Band,
        Opcode::Bor => Bor,
        Opcode::Bxor => Bxor,
        Opcode::Ishl => Ishl,
        Opcode::Ushr => Ushr,
        Opcode::Sshr => Sshr,
        _ => return None,
    };
    let args = dfg.inst_args(inst);
    let (operand, constant, constant_first) = match *args {
        [a] => (a, 0, false),
        [a, b] => match (constant(dfg, a), constant(dfg, b)) {
            (_, Some(c)) => (a, c, false),
            (Some(c), None) => (b, c, true),
            (None, None) => return None,
        },
        _ => return None,
    };
    let op = SuspendOp {
        kind,
        ty,
        constant,
        constant_first,
    };
    (small_int(ty) && small_int(dfg.value_type(operand))).then_some((op, operand))
}

/// The marker of a call, on its way through register allocation.
#[derive(Clone, Debug)]
pub struct SuspendState {
    tag: i64,
    /// The values to keep, each once.
    regs: Vec<Reg>,
    /// Per value of the marker, an index into `regs` or a constant.
    values: Vec<(Source<usize>, Type, Vec<SuspendOp>)>,
}

#[derive(Clone, Copy, Debug)]
enum Source<T> {
    Constant(u64),
    Kept(T),
}

impl SuspendState {
    /// `reg` gives the register of a value and counts the use.
    pub(crate) fn new(
        dfg: &DataFlowGraph,
        tag: i64,
        values: &[Value],
        reg: impl FnMut(Value) -> Reg,
    ) -> Box<Self> {
        let mut kept: Vec<Value> = Vec::new();
        let mut index = FxHashMap::default();
        let values = values
            .iter()
            .map(|&value| {
                let (source, ty, ops) = trace(dfg, value);
                let source = match source {
                    Source::Constant(bits) => Source::Constant(bits),
                    Source::Kept(leaf) => Source::Kept(*index.entry(leaf).or_insert_with(|| {
                        kept.push(leaf);
                        kept.len() - 1
                    })),
                };
                (source, ty, ops)
            })
            .collect();
        Box::new(Self {
            tag,
            regs: kept.into_iter().map(reg).collect(),
            values,
        })
    }

    /// Each value must stay readable until the call returns, so it is a late
    /// use: neither a clobbered register nor a result's will do.
    pub(crate) fn collect_operands(&mut self, collector: &mut impl OperandVisitor) {
        for reg in &mut self.regs {
            collector.any_late_use(reg);
        }
    }

    /// The answer, after register allocation.
    pub(crate) fn site(&self, ret_addr: CodeOffset, layout: &FrameLayout) -> MachSuspendSite {
        let values = self.values.iter().map(|(source, ty, ops)| SuspendValue {
            place: match *source {
                Source::Constant(bits) => SuspendPlace::Constant(bits),
                Source::Kept(index) => place(self.regs[index], layout),
            },
            ty: *ty,
            ops: ops.clone(),
        });
        MachSuspendSite {
            tag: self.tag,
            ret_addr,
            values: values.collect(),
        }
    }
}

pub(crate) fn pretty_print_suspend_state(state: &Option<Box<SuspendState>>) -> String {
    match state {
        Some(state) => format!("; suspend_state {} {:?}", state.tag, state.regs),
        None => String::new(),
    }
}

fn place(reg: Reg, layout: &FrameLayout) -> SuspendPlace {
    if let Some(slot) = reg.to_spillslot() {
        let from_sp = i64::from(layout.outgoing_args_size) + layout.spillslot_offset(slot);
        let from_fp = from_sp - i64::from(layout.sp_to_fp());
        return SuspendPlace::Frame(i32::try_from(from_fp).expect("frames are smaller than 2 GiB"));
    }
    let reg = reg.to_real_reg().expect("registers are allocated");
    match reg.class() {
        RegClass::Int => SuspendPlace::Int(reg.hw_enc()),
        RegClass::Float => SuspendPlace::Float(reg.hw_enc()),
        RegClass::Vector => unreachable!("no target keeps values in vector-class registers"),
    }
}
